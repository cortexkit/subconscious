import { env } from "cloudflare:workers";
import {
  createExecutionContext,
  reset,
  runDurableObjectAlarm,
  runInDurableObject,
} from "cloudflare:test";
import { beforeEach, describe, expect, it } from "vitest";
import { bytesToHex } from "../src/hex";
import type { Env } from "../src/env";
import { RebuildCoordinator, type LastRebuild } from "../src/coordinator";
import { rebuild, type RebuildResult } from "../src/rebuild";
import worker from "../src/worker";
import { fakeGitHub } from "./fake-github";
import { TEST_ADMIN_TOKEN, TEST_WEBHOOK_SECRET } from "./keys";

interface RebuildProbe {
  calls: number;
  inFlight: number;
  maxInFlight: number;
}

type TestableCoordinator = {
  request(reason: string, immediate?: boolean): Promise<void>;
  alarm(): Promise<void>;
  fetch(request: Request): Promise<Response>;
  rebuildExecutor: (env: Env, onPublished: (generatedAtMs: number) => void) => Promise<RebuildResult>;
  probe: RebuildProbe;
};

function testEnv(): Env {
  return env as unknown as Env;
}

function coordinatorStub() {
  const coordinator = testEnv().REBUILD_COORDINATOR;
  return coordinator.get(coordinator.idFromName("release-index"));
}

async function signatureHeader(body: string): Promise<string> {
  const key = await crypto.subtle.importKey(
    "raw",
    new TextEncoder().encode(TEST_WEBHOOK_SECRET),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const signature = await crypto.subtle.sign("HMAC", key, new TextEncoder().encode(body));
  return `sha256=${bytesToHex(new Uint8Array(signature))}`;
}

async function installProbe(requestDuringFirstRebuild = false): Promise<void> {
  const stub = coordinatorStub();
  await runInDurableObject(stub, (instance) => {
    const coordinator = instance as unknown as TestableCoordinator;
    coordinator.probe = { calls: 0, inFlight: 0, maxInFlight: 0 };
    coordinator.rebuildExecutor = async () => {
      coordinator.probe.calls += 1;
      coordinator.probe.inFlight += 1;
      coordinator.probe.maxInFlight = Math.max(coordinator.probe.maxInFlight, coordinator.probe.inFlight);
      try {
        if (requestDuringFirstRebuild && coordinator.probe.calls === 1) {
          await coordinator.request("during-rebuild");
        }
        return { ok: true };
      } finally {
        coordinator.probe.inFlight -= 1;
      }
    };
  });
}

async function probe(): Promise<RebuildProbe> {
  return runInDurableObject(coordinatorStub(), (instance) => {
    return (instance as unknown as TestableCoordinator).probe;
  });
}

describe("RebuildCoordinator", () => {
  beforeEach(async () => {
    await reset();
  });

  it("coalesces a webhook-sized burst without making each handler wait for rebuild", async () => {
    await installProbe();
    const body = JSON.stringify({ action: "edited" });
    const signature = await signatureHeader(body);
    const requests = Array.from(
      { length: 30 },
      () =>
        new Request("https://cortexkit.io/webhooks/github", {
          method: "POST",
          headers: {
            "content-type": "application/json",
            "X-GitHub-Event": "release",
            "X-Hub-Signature-256": signature,
          },
          body,
        }),
    );

    const responses = await Promise.all(
      requests.map((request) => worker.fetch(request, testEnv(), createExecutionContext())),
    );

    expect(responses.map((response) => response.status)).toEqual(Array(30).fill(202));
    await expect(Promise.all(responses.map((response) => response.text()))).resolves.toEqual(
      Array(30).fill('{"queued":true}'),
    );
    expect(await probe()).toEqual({ calls: 0, inFlight: 0, maxInFlight: 0 });

    expect(await runDurableObjectAlarm(coordinatorStub())).toBe(true);
    expect(await probe()).toEqual({ calls: 1, inFlight: 0, maxInFlight: 1 });
    const status = await worker.fetch(
      new Request("https://cortexkit.io/releases/v1/status", {
        headers: { Authorization: `Bearer ${TEST_ADMIN_TOKEN}` },
      }),
      testEnv(),
    );
    expect(await status.json()).toMatchObject({
      pending: false,
      running: false,
      last_rebuild: { outcome: "ok", refusal_count: 0 },
    });
  });

  it("runs one serialized follow-up when a request arrives during rebuild", async () => {
    await installProbe(true);
    const queued = await coordinatorStub().fetch("https://rebuild-coordinator/request", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ reason: "release:published" }),
    });
    expect(queued.status).toBe(202);

    expect(await runDurableObjectAlarm(coordinatorStub())).toBe(true);
    expect(await probe()).toEqual({ calls: 2, inFlight: 0, maxInFlight: 1 });
    expect(await runDurableObjectAlarm(coordinatorStub())).toBe(false);
  });

  it("queues an admin reingest immediately instead of waiting for the debounce window", async () => {
    await installProbe();
    const queued = await worker.fetch(
      new Request("https://cortexkit.io/releases/v1/reingest", {
        method: "POST",
        headers: { Authorization: `Bearer ${TEST_ADMIN_TOKEN}` },
      }),
      testEnv(),
      createExecutionContext(),
    );
    expect(queued.status).toBe(202);
    expect(await queued.text()).toBe('{"queued":true}');

    const status = await worker.fetch(
      new Request("https://cortexkit.io/releases/v1/status", {
        headers: { Authorization: `Bearer ${TEST_ADMIN_TOKEN}` },
      }),
      testEnv(),
    );
    expect(await status.json()).toMatchObject({ pending: true, running: false });
    const alarmAt = await runInDurableObject(coordinatorStub(), (_instance, state) => state.storage.getAlarm());
    expect(alarmAt).not.toBeNull();
    expect(alarmAt!).toBeLessThan(Date.now() + 2_000);
    expect(await runDurableObjectAlarm(coordinatorStub())).toBe(true);
    expect(await probe()).toEqual({ calls: 1, inFlight: 0, maxInFlight: 1 });
  });

  it.each([
    ["answers with an error", async () => new Response("busy", { status: 500 })],
    ["can't be reached", async () => { throw new Error("no coordinator"); }],
  ])("doesn't say that a rebuild is queued when the coordinator %s", async (_, answer) => {
    const env: Env = {
      ...testEnv(),
      REBUILD_COORDINATOR: { idFromName: () => "id", get: () => ({ fetch: answer }) } as unknown as Env["REBUILD_COORDINATOR"],
    };
    const body = JSON.stringify({ action: "published" });
    const reingest = new Request("https://cortexkit.io/releases/v1/reingest", {
      method: "POST",
      headers: { Authorization: `Bearer ${TEST_ADMIN_TOKEN}` },
    });
    const webhook = new Request("https://cortexkit.io/webhooks/github", {
      method: "POST",
      headers: { "X-GitHub-Event": "release", "X-Hub-Signature-256": await signatureHeader(body) },
      body,
    });
    for (const request of [reingest, webhook]) {
      const response = await worker.fetch(request, env, createExecutionContext());
      expect(response.status).toBe(503);
      expect(await response.json()).toEqual({ queued: false });
    }
  });

  it("continues a bounded rebuild on the next alarm before clearing its request", async () => {
    await runInDurableObject(coordinatorStub(), (instance) => {
      const coordinator = instance as unknown as TestableCoordinator;
      coordinator.probe = { calls: 0, inFlight: 0, maxInFlight: 0 };
      coordinator.rebuildExecutor = async () => {
        coordinator.probe.calls += 1;
        return coordinator.probe.calls === 1 ? { ok: true, continuation: true } : { ok: true };
      };
      return coordinator.request("split", true);
    });

    expect(await runDurableObjectAlarm(coordinatorStub())).toBe(true);
    expect((await probe()).calls).toBe(1);
    const active = await runInDurableObject(coordinatorStub(), (_instance, state) =>
      state.storage.get<{ phase: string }>("active_rebuild"));
    expect(active?.phase).toBe("continuation");
    expect(await runDurableObjectAlarm(coordinatorStub())).toBe(true);
    expect((await probe()).calls).toBe(2);
    expect(await runInDurableObject(coordinatorStub(), (_instance, state) =>
      state.storage.get("active_rebuild"))).toBeUndefined();
    expect(await runDurableObjectAlarm(coordinatorStub())).toBe(false);
  });

  it("reports and resumes an interrupted executor on a new object with the same storage", async () => {
    const outcome = await runInDurableObject(coordinatorStub(), async (instance, state) => {
      const first = instance as unknown as TestableCoordinator;
      let notifyStarted!: () => void;
      const started = new Promise<void>((resolve) => { notifyStarted = resolve; });
      first.rebuildExecutor = () => {
        notifyStarted();
        return new Promise<RebuildResult>(() => {});
      };
      await first.request("interrupted", true);
      void first.alarm();
      await started;

      const second = new RebuildCoordinator(state, testEnv()) as unknown as TestableCoordinator;
      const health = await (await second.fetch(new Request("https://rebuild-coordinator/health"))).json<{
        last_result: string;
        code?: string;
      }>();
      let recovered = 0;
      second.rebuildExecutor = async () => {
        recovered += 1;
        return { ok: true };
      };
      await second.alarm();
      return {
        health,
        recovered,
        active: await state.storage.get("active_rebuild"),
        last: await state.storage.get<{ outcome: string }>("last_rebuild"),
      };
    });

    expect(outcome.health).toMatchObject({ last_result: "interrupted" });
    expect(outcome.health).not.toHaveProperty("code");
    expect(outcome.recovered).toBe(1);
    expect(outcome.active).toBeUndefined();
    expect(outcome.last?.outcome).toBe("ok");
  });

  it("caps failed retries and lets the daily request reset their budget", async () => {
    const outcome = await runInDurableObject(coordinatorStub(), async (instance, state) => {
      const coordinator = instance as unknown as TestableCoordinator;
      let calls = 0;
      coordinator.rebuildExecutor = async () => {
        calls += 1;
        return { ok: false, error: "test_failure" };
      };
      await coordinator.request("failure", true);
      await coordinator.alarm();
      const beforeCron = await state.storage.get<{ attempts: number }>("active_rebuild");
      await coordinator.request("cron");
      const afterCron = await state.storage.get<{ attempts: number }>("active_rebuild");
      for (let attempt = 0; attempt < 5; attempt++) await coordinator.alarm();
      return {
        calls,
        beforeCron,
        afterCron,
        active: await state.storage.get("active_rebuild"),
        alarm: await state.storage.getAlarm(),
        last: await state.storage.get<{ outcome: string; error?: string }>("last_rebuild"),
      };
    });

    expect(outcome.beforeCron?.attempts).toBe(1);
    expect(outcome.afterCron?.attempts).toBe(0);
    expect(outcome.calls).toBe(6);
    expect(outcome.active).toBeUndefined();
    expect(outcome.alarm).toBeNull();
    expect(outcome.last).toMatchObject({ outcome: "failed", error: "test_failure" });
  });

  it.each([
    ["an immediate rebuild", "admin", true],
    ["a waiting rebuild", "release:published", false],
  ])("doesn't postpone %s when a webhook arrives meanwhile", async (_, reason, immediate) => {
    await installProbe();
    const [planned, afterWebhook] = await runInDurableObject(coordinatorStub(), async (instance, state) => {
      const coordinator = instance as unknown as TestableCoordinator;
      await coordinator.request(reason, immediate);
      const planned = await state.storage.getAlarm();
      // Let the clock move on, so that a new 30-second wait would end later.
      await new Promise((resolve) => setTimeout(resolve, 20));
      await coordinator.request("release:edited");
      return [planned, await state.storage.getAlarm()];
    });

    expect(planned).not.toBeNull();
    expect(afterWebhook).toBe(planned);
    expect(await runDurableObjectAlarm(coordinatorStub())).toBe(true);
    expect((await probe()).calls).toBe(1);
    expect(await runDurableObjectAlarm(coordinatorStub())).toBe(false);
  });

  it("brings a waiting rebuild forward when an immediate one is asked for", async () => {
    await installProbe();
    const [waiting, immediate] = await runInDurableObject(coordinatorStub(), async (instance, state) => {
      const coordinator = instance as unknown as TestableCoordinator;
      await coordinator.request("release:published");
      const waiting = await state.storage.getAlarm();
      await coordinator.request("admin", true);
      return [waiting, await state.storage.getAlarm()];
    });

    expect(immediate!).toBeLessThan(waiting! - 20_000);
  });

  it.each(["release", "cron"])("keeps the retry's earlier time when a %s request arrives meanwhile", async (reason) => {
    const [retry, afterRequest] = await runInDurableObject(coordinatorStub(), async (instance, state) => {
      const coordinator = instance as unknown as TestableCoordinator;
      coordinator.rebuildExecutor = async () => ({ ok: false, error: "test_failure" });
      await coordinator.request("failure", true);
      await coordinator.alarm();
      // Shorter than the debounce that the request would start.
      const soon = Date.now() + 10_000;
      await state.storage.setAlarm(soon);
      await coordinator.request(reason);
      return [soon, await state.storage.getAlarm()];
    });

    expect(afterRequest).toBe(retry);
  });

  it("grows the pause between failed attempts", async () => {
    const delays = await runInDurableObject(coordinatorStub(), async (instance, state) => {
      const coordinator = instance as unknown as TestableCoordinator;
      coordinator.rebuildExecutor = async () => ({ ok: false, error: "test_failure" });
      await coordinator.request("failure", true);
      await coordinator.alarm();
      const first = (await state.storage.getAlarm())! - Date.now();
      await coordinator.alarm();
      const second = (await state.storage.getAlarm())! - Date.now();
      return { first, second };
    });

    expect(delays.first).toBeGreaterThan(25_000);
    expect(delays.second).toBeGreaterThan(delays.first + 15_000);
  });
});

const HEALTH_URL = "https://cortexkit.io/releases/v1/health";

function health(method = "GET") {
  return worker.fetch(new Request(HEALTH_URL, { method }), testEnv());
}

async function seedLastRebuild(record: LastRebuild & { health?: { index_generated_at_ms: number } }) {
  await runInDurableObject(coordinatorStub(), (_instance, state) => state.storage.put("last_rebuild", record));
}

async function adminStatus() {
  return worker.fetch(new Request("https://cortexkit.io/releases/v1/status", {
    headers: { Authorization: `Bearer ${TEST_ADMIN_TOKEN}` },
  }), testEnv());
}

describe("release health", () => {
  beforeEach(async () => {
    await reset();
  });

  it("reports the confirmed publication and completed rebuild without credentials", async () => {
    const stub = coordinatorStub();
    await runInDurableObject(stub, (instance) => {
      const coordinator = instance as unknown as TestableCoordinator;
      coordinator.rebuildExecutor = (env, onPublished) => rebuild(env, fakeGitHub({
        repos: {}, blobs: {}, capture: { apiAuth: [] },
      }), onPublished);
      return coordinator.request("test", true);
    });
    expect(await runDurableObjectAlarm(stub)).toBe(true);

    const index = await worker.fetch(new Request("https://cortexkit.io/releases/v1/index.json"), testEnv());
    expect(index.status).toBe(200);
    const { generated_at_ms } = await index.json<{ generated_at_ms: number }>();
    const { last_rebuild } = await (await adminStatus()).json<{ last_rebuild: LastRebuild }>();
    expect(Object.keys(last_rebuild).sort()).toEqual(["finished_at_ms", "outcome", "refusal_count", "started_at_ms"]);

    const response = await health();
    expect(response.status).toBe(200);
    expect(response.headers.get("content-type")).toBe("application/json");
    expect(response.headers.get("cache-control")).toBe("public, max-age=60");
    expect(response.headers.has("access-control-allow-origin")).toBe(false);
    expect(await response.json()).toEqual({
      generated_at: new Date(generated_at_ms).toISOString(),
      last_attempt_at: new Date(last_rebuild.started_at_ms).toISOString(),
      last_result: "ok",
      stale: false,
    });
  });

  it.each([
    ["index_sign_failed", "signing_failed"],
    ["index_sign_verify_failed", "signing_failed"],
    ["index_read_your_write_failed", "storage_failed"],
  ])("maps stored error %s to %s", async (error, code) => {
    const generatedAt = Date.now() - 3_000;
    const startedAt = generatedAt + 1_000;
    await seedLastRebuild({
      started_at_ms: startedAt, finished_at_ms: startedAt + 100, outcome: "failed", refusal_count: 0, error,
      health: { index_generated_at_ms: generatedAt },
    });

    expect(await (await health()).json()).toEqual({
      generated_at: new Date(generatedAt).toISOString(),
      last_attempt_at: new Date(startedAt).toISOString(),
      last_result: "failed",
      code,
      stale: false,
    });
  });

  it("never exposes the secret or repository in an unfamiliar stored error", async () => {
    const fakeSecret = "github_pat_TEST_DO_NOT_EXPOSE";
    const repository = "example-org/private-release-fixture";
    const error = `index_sign_failed: ${fakeSecret} could not access ${repository}`;
    const startedAt = Date.now() - 1_000;
    await seedLastRebuild({
      started_at_ms: startedAt, finished_at_ms: startedAt + 100, outcome: "failed", refusal_count: 0, error,
    });

    const response = await health();
    expect(response.status).toBe(200);
    const body = await response.text();
    expect(body).not.toContain(fakeSecret);
    expect(body).not.toContain(repository);
    expect(JSON.parse(body)).toEqual({
      generated_at: null,
      last_attempt_at: new Date(startedAt).toISOString(),
      last_result: "failed",
      code: "other",
      stale: true,
    });
    expect(await (await adminStatus()).json()).toMatchObject({ last_rebuild: { error } });
  });

  it.each([[24.5, false], [25.5, true]])("reports an index aged %s hours as stale=%s", async (hours, stale) => {
    const now = Date.now();
    await seedLastRebuild({
      started_at_ms: now - 2_000, finished_at_ms: now - 1_000, outcome: "ok", refusal_count: 0,
      health: { index_generated_at_ms: now - hours * 60 * 60 * 1_000 },
    });
    expect(await (await health()).json()).toMatchObject({ last_result: "ok", stale });
  });

  it("reports no publication or attempt before the first rebuild", async () => {
    const response = await health();
    expect(response.status).toBe(200);
    expect(await response.json()).toEqual({
      generated_at: null,
      last_attempt_at: null,
      last_result: null,
      stale: true,
    });
  });

  it("returns the same status and headers for HEAD as for GET, with no body", async () => {
    const get = await health();
    const head = await health("HEAD");
    expect(head.status).toBe(get.status);
    expect(head.headers.get("content-type")).toBe(get.headers.get("content-type"));
    expect(head.headers.get("cache-control")).toBe(get.headers.get("cache-control"));
    expect(await head.text()).toBe("");
  });

  it.each(["POST", "OPTIONS"])("rejects %s without contacting the coordinator", async (method) => {
    const response = await worker.fetch(new Request(HEALTH_URL, { method }), {} as Env);
    expect(response.status).toBe(405);
    expect(response.headers.get("allow")).toBe("GET, HEAD");
    expect(await response.json()).toEqual({ error: "method_not_allowed" });
  });
});
