import { describe, expect, test } from "bun:test";
import * as sdk from "../src/index.js";
import { SubcClient, DEFAULT_REQUEST_TIMEOUT_MS, classifyRouteCloseReason, isRetryableRouteOpenCode, parseRouteCloseReason } from "../src/client.js";
import { SubcProvider, type RouteBindRequest } from "../src/provider.js";
import { buildFrame, decodeHeader, HEADER_LEN, SUBSCRIPTION_FLAG, FrameType, type Frame } from "../src/envelope.js";
import { newConnectionToken } from "../src/route-handle.js";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { rejectionOf } from "./settle.js";

const json = (value: unknown): Uint8Array => new TextEncoder().encode(JSON.stringify(value));
const target = { kind: "management_surface" as const, module_id: "example" };
const identity = { project_root: "/project", harness: "test", session: "session" };
const caller = {
  incarnation: "daemon", spawn: 7, authority_epoch: 8, claim: "own", first_party: true,
  origin: "release", approved_declarations_digest: "approved",
  declaration: { future_provider_key: { enabled: true } }, declaration_digest: "entry",
} as const;
const attestedTarget = {
  incarnation: "daemon", kind: "spawn", spawn: 7, authority_epoch: 8,
  first_party: true, approved_declarations_digest: "approved",
} as const;

function harness() {
  const client = Object.create(SubcClient.prototype) as SubcClient;
  const internals = client as any;
  const requests: Frame[] = [];
  let onRequest = (frame: Frame): void => {
    const body = JSON.parse(new TextDecoder().decode(frame.body));
    reply(frame, body.op === "server.describe" ? { op: body.op, capabilities: [] } : {
      op: body.op, route_channel: requests.length + 1, route_epoch: 1,
    });
  };
  const socket = {
    write: async (bytes: Uint8Array) => { const frame = decode(bytes); requests.push(frame); onRequest(frame); },
    writeTracked(bytes: Uint8Array) { return { queued: true, completed: this.write(bytes) }; },
    close() {}, bufferedBytes: () => 0, localPort: () => null,
  };
  Object.assign(internals, {
    sock: socket, opts: { now: Date.now, timeoutArbitrationGraceMs: 0 }, nextCorr: 1n,
    pending: new Map(), lateResponses: new Map(), routes: new Map(), liveRoutes: new Map(),
    routeModules: new Map(), routeEndReasons: new Map(), legacyChannelReasons: new Map(),
    connectionToken: newConnectionToken(), closedErr: null, generation: 1,
  });
  function reply(request: Frame, body: unknown, ty = FrameType.Response, flags = 0): void {
    internals.dispatch(buildFrame(ty, flags, 0, 0, request.header.corr, json(body)));
  }
  return { client, internals, requests, reply, setHandler(handler: typeof onRequest) { onRequest = handler; } };
}

function decode(bytes: Uint8Array): Frame {
  return { header: decodeHeader(bytes), body: bytes.subarray(HEADER_LEN) };
}

async function bind(value: unknown): Promise<RouteBindRequest> {
  const provider = Object.create(SubcProvider.prototype) as any;
  let captured!: RouteBindRequest;
  const socket = {};
  Object.assign(provider, {
    sock: socket, generation: 1, connectionToken: newConnectionToken(), liveRoutes: new Map(),
    opts: { onBind: (request: RouteBindRequest) => { captured = request; } },
    sendOn: async () => {}, reportRouteBound: async () => {},
  });
  await provider.handleControlRequest(buildFrame(FrameType.Request, 0, 0, 0, 1n, json({
    op: "route.bind", route_channel: 7, epoch: 1, target, identity, caller: value,
  })), socket, 1);
  return captured;
}

async function open(value: unknown) {
  const h = harness();
  h.setHandler((frame) => {
    const body = JSON.parse(new TextDecoder().decode(frame.body));
    h.reply(frame, body.op === "server.describe" ? { op: body.op, capabilities: [] } : {
      op: body.op, route_channel: 7, route_epoch: 1, target: value,
    });
  });
  return h.client.routeOpen(target, identity, { consumerIdentity: null });
}

describe("reader skew", () => {
  test("catalog fields decode with filtered declaration objects and legacy absence", async () => {
    const h = harness();
    const entry = {
      module_id: "example", roles: [], control_ops: [], incarnation: "daemon", spawn: Number.MAX_SAFE_INTEGER,
      first_party: true, origin: "future-origin", requested_declarations_digest: "requested",
      approved_declarations_digest: "approved", approved_declarations: { provider: { future: [1, 2] } },
      requested_declarations: { provider: { other: true } },
      hosts_third_party_code: false, effective_declarations_digest: "requested",
      effective_declarations: { provider: { other: true } },
    };
    h.setHandler((frame) => h.reply(frame, { op: "catalog.list", modules: [entry, { module_id: "old", roles: [], control_ops: [] }] }));
    const [current, legacy] = await h.client.catalogList("example");
    expect(current).toEqual({ ...entry, origin: "other" });
    for (const key of ["incarnation", "spawn", "first_party", "origin", "approved_declarations_digest", "requested_declarations_digest", "approved_declarations", "requested_declarations", "hosts_third_party_code", "effective_declarations_digest", "effective_declarations"]) {
      expect((legacy as any)[key]).toBeUndefined();
    }
  });

  test("catalog refuses unsafe spawn", async () => {
    const h = harness();
    h.setHandler((frame) => h.reply(frame, { modules: [{ module_id: "example", spawn: Number.MAX_SAFE_INTEGER + 1 }] }));
    let failure: unknown;
    try { await h.client.catalogList(); } catch (error) { failure = error; }
    expect(failure).toBeInstanceOf(TypeError);
  });

  test("catalog decodes open lifecycle states and treats legacy warming entries as running", async () => {
    const h = harness();
    const declarations = { roles: [], control_ops: ["inspect"] };
    const stopped = { ...declarations, module_id: "stopped", state: "stopped", ready: false };
    h.setHandler((frame) => h.reply(frame, { op: "catalog.list", modules: [
      { ...declarations, module_id: "warming", state: "running", ready: false },
      stopped,
      { ...declarations, module_id: "future", state: "paused", ready: true },
      { ...declarations, module_id: "legacy-ready", ready: true },
      { ...declarations, module_id: "legacy-warming", ready: false },
      { ...declarations, module_id: "legacy" },
    ] }));
    const entries = await h.client.catalogList();
    expect(entries.map((entry) => entry.state)).toEqual(["running", "stopped", "paused", undefined, undefined, undefined]);
    expect(entries.map((entry) => entry.ready)).toEqual([false, false, true, true, false, undefined]);
    expect(entries.map(sdk.isCatalogEntryRunning)).toEqual([true, false, false, true, true, true]);
    expect(entries[1]).toEqual(stopped);
  });

  test("catalog snapshot reads the recorded completeness samples", async () => {
    const h = harness();
    const samples = join(import.meta.dir, "../../../vectors/catalog-complete-v1");
    const sample = async (name: string, moduleId?: string) => {
      const body = JSON.parse(readFileSync(join(samples, `catalog-list.${name}.reply.json`), "utf8"));
      const request = JSON.parse(readFileSync(join(samples,
        moduleId === undefined ? "catalog-list.request.json" : "catalog-list.message-bus.request.json"), "utf8"));
      h.setHandler((frame) => {
        expect(JSON.parse(new TextDecoder().decode(frame.body))).toEqual(request);
        return h.reply(frame, body);
      });
      const snapshot = await h.client.catalogSnapshot(moduleId);
      expect(snapshot.generation).toBe(body.generation);
      return [snapshot.modules.map((entry) => entry.module_id), snapshot.catalog_complete];
    };
    expect(await sample("starting")).toEqual([["sample-notes"], false]);
    expect(await sample("complete")).toEqual([["ckbus", "sample-notes"], true]);
    expect(await sample("replacing")).toEqual([["ckbus", "sample-notes"], false]);
    expect(await sample("no-message-bus")).toEqual([["sample-notes"], true]);
    expect(await sample("message-bus.starting", "ckbus")).toEqual([[], false]);
    expect(await sample("message-bus.absent", "ckbus")).toEqual([[], true]);
  });

  test("catalog snapshot treats a missing completeness as unknown and refuses an unreadable list", async () => {
    const h = harness();
    const reply = { op: "catalog.list", generation: 3, modules: [], subc_ops: [] };
    for (const body of [reply, { ...reply, catalog_complete: "true" }, { ...reply, catalog_complete: null }]) {
      h.setHandler((frame) => h.reply(frame, body));
      const snapshot = await h.client.catalogSnapshot();
      expect(snapshot).toEqual({ generation: 3, modules: [] });
      expect(snapshot.catalog_complete).toBeUndefined();
    }
    for (const broken of [{ modules: undefined }, { modules: {} }, { generation: undefined }, { generation: -1 }]) {
      h.setHandler((frame) => h.reply(frame, { ...reply, ...broken, catalog_complete: true }));
      let failure: unknown;
      try { await h.client.catalogSnapshot(); } catch (error) { failure = error; }
      expect(failure).toBeInstanceOf(sdk.SubcError);
    }
  });

  test("catalog reads configured enablement and treats absence as unknown", async () => {
    const h = harness();
    h.setHandler((frame) => h.reply(frame, { op: "catalog.list", modules: [
      { module_id: "runtime-stopped", state: "disabled", configured_enabled: true, roles: [], control_ops: [] },
      { module_id: "settings-disabled", state: "disabled", configured_enabled: false, roles: [], control_ops: [] },
      { module_id: "legacy", roles: [], control_ops: [] },
    ] }));
    const entries = await h.client.catalogList();
    expect(entries.map((entry) => entry.configured_enabled)).toEqual([true, false, undefined]);
  });

  test("catalog capability resolution ignores stopped claimants", async () => {
    const h = harness();
    const declarations = { roles: [], control_ops: [] };
    h.setHandler((frame) => h.reply(frame, { op: "catalog.list", modules: [
      { ...declarations, module_id: "stopped", state: "stopped", ready: false,
        capabilities: { provides: ["stopped/v1", "mixed/v1"] } },
      { ...declarations, module_id: "running", state: "running", ready: false,
        capabilities: { provides: ["mixed/v1", "many/v1"] } },
      { ...declarations, module_id: "second", state: "running", ready: true,
        capabilities: { provides: ["many/v1"] } },
      { ...declarations, module_id: "legacy", ready: false,
        capabilities: { provides: ["legacy/v1"] } },
    ] }));
    expect(await h.client.resolveProviders("stopped/v1")).toEqual([]);
    expect(await rejectionOf(h.client.resolveProvider("stopped/v1"))).toMatchObject({ code: "capability_unprovided" });
    expect(await h.client.resolveProviders("mixed/v1")).toEqual(["running"]);
    expect(await h.client.resolveProvider("mixed/v1")).toBe("running");
    expect(await rejectionOf(h.client.resolveProvider("many/v1"))).toMatchObject({ code: "capability_ambiguous" });
    expect(await h.client.resolveProvider("legacy/v1")).toBe("legacy");
  });

  test("caller is carried into the provider bind with opaque declarations", async () => {
    expect((await bind(caller)).caller).toEqual(caller);
  });

  test("absent incomplete and unparseable callers are unmarked", async () => {
    for (const field of ["incarnation", "spawn", "authority_epoch", "claim", "first_party", "origin", "approved_declarations_digest"]) {
      const incomplete: Record<string, unknown> = { ...caller };
      delete incomplete[field];
      expect((await bind(incomplete)).caller).toBeUndefined();
      expect((await bind({ ...caller, [field]: {} })).caller).toBeUndefined();
    }
    for (const value of [undefined, null, [], "caller", { ...caller, declaration: [] }, { ...caller, declaration_digest: 2 }]) {
      expect((await bind(value)).caller).toBeUndefined();
    }
  });

  test("caller refuses unsafe spawn and authority epoch even if incomplete", async () => {
    for (const field of ["spawn", "authority_epoch"]) {
      const value: Record<string, unknown> = { ...caller, [field]: Number.MAX_SAFE_INTEGER + 1 };
      delete value.origin;
      let failure: unknown;
      try { await bind(value); } catch (error) { failure = error; }
      expect(failure).toBeInstanceOf(TypeError);
    }
    expect((await bind({ ...caller, spawn: Number.MAX_SAFE_INTEGER, authority_epoch: Number.MAX_SAFE_INTEGER })).caller?.spawn).toBe(Number.MAX_SAFE_INTEGER);
  });

  test("unknown caller claim cannot be own or marked", async () => {
    const decoded = (await bind({ ...caller, claim: "future-claim" })).caller!;
    expect(decoded.claim).not.toBe("own");
    expect(decoded.first_party).toBe(false);
    expect(decoded.declaration).toBeUndefined();
  });

  test("unknown caller origin reads as other", async () => {
    expect((await bind({ ...caller, origin: "future-origin" })).caller?.origin).toBe("other");
  });

  test("route open captures target attestation and treats missing or incomplete target as unmarked", async () => {
    expect((await open(attestedTarget)).target).toEqual(attestedTarget);
    expect((await open(undefined)).target).toBeUndefined();
    for (const field of Object.keys(attestedTarget)) {
      const incomplete: Record<string, unknown> = { ...attestedTarget };
      delete incomplete[field];
      expect((await open(incomplete)).target).toBeUndefined();
    }
  });

  test("route target refuses unsafe spawn and authority epoch even if incomplete", async () => {
    for (const field of ["spawn", "authority_epoch"]) {
      const value: Record<string, unknown> = { ...attestedTarget, [field]: Number.MAX_SAFE_INTEGER + 1 };
      delete value.incarnation;
      let failure: unknown;
      try { await open(value); } catch (error) { failure = error; }
      expect(failure).toBeInstanceOf(TypeError);
    }
  });

  test("route open exposes the effective digest only on spawn targets", async () => {
    const target = { ...attestedTarget, effective_declarations_digest: "effective" };
    expect((await open(target)).target).toEqual(target);
    expect((await open(attestedTarget)).target?.effective_declarations_digest).toBeUndefined();
    expect((await open({ ...target, effective_declarations_digest: 42 })).target).toEqual(attestedTarget);
    expect((await open({ ...target, kind: "prefix" })).target?.effective_declarations_digest).toBeUndefined();
  });

  test("unknown target kind is not spawn and cannot retain spawn authority", async () => {
    const decoded = (await open({ ...attestedTarget, kind: "future-kind" })).target!;
    expect(decoded.kind).not.toBe("spawn");
    expect(decoded.first_party).toBe(false);
    expect(decoded.spawn).toBeUndefined();
    expect(decoded.authority_epoch).toBeUndefined();
    expect(decoded.approved_declarations_digest).toBeUndefined();
  });

  test("authority changed is reopenable", () => {
    expect(parseRouteCloseReason("authority_changed")).toBe("authority_changed");
    expect(classifyRouteCloseReason("authority_changed")).toBe("may_reopen");
  });

  test("daemon shutdown is recognized but is not a negotiated client close reason", () => {
    expect(parseRouteCloseReason("daemon_shutdown")).toBe("daemon_shutdown");
    expect(classifyRouteCloseReason("daemon_shutdown")).toBe("must_not_reopen");
    expect(sdk.ACCEPTS_CLOSE_REASONS as readonly string[]).not.toContain("daemon_shutdown");
  });

  test("stale authority epoch refusal is retryable", () => {
    expect(isRetryableRouteOpenCode("stale_authority_epoch")).toBe(true);
  });

  test("close reason declaration covers every mapped client golden reason", () => {
    const tables = JSON.parse(readFileSync(new URL("../../../crates/subc-protocol/tests/golden/decision_tables.json", import.meta.url), "utf8"));
    const known = Object.keys(tables.route_close_disposition).filter((reason) => reason !== "daemon_shutdown" && parseRouteCloseReason(reason) !== "unknown");
    const declared: readonly string[] = sdk.ACCEPTS_CLOSE_REASONS;
    expect([...declared].sort()).toEqual(known.sort());
    expect(sdk.ACCEPTS_CLOSE_REASONS).toContain("authority_changed");
    for (const reason of sdk.ACCEPTS_CLOSE_REASONS) expect(parseRouteCloseReason(reason)).toBe(reason);
  });

  test("catalog watch uses channel zero subscription stream data and cancel", async () => {
    const h = harness();
    h.setHandler(() => {});
    const generations: number[] = [];
    const watch = h.client.catalogWatch((event) => { generations.push(event.generation); });
    const request = h.requests[0]!;
    expect(request.header.channel).toBe(0);
    expect(request.header.epoch).toBe(0);
    expect(request.header.flags & SUBSCRIPTION_FLAG).toBe(SUBSCRIPTION_FLAG);
    expect(JSON.parse(new TextDecoder().decode(request.body))).toEqual({ op: "catalog.watch" });
    h.reply(request, { op: "catalog.watch", generation: 1, future: true }, FrameType.StreamData);
    h.reply(request, { op: "catalog.watch", generation: 4 }, FrameType.StreamData);
    expect(generations).toEqual([1, 4]);
    expect(h.internals.pending.size).toBe(1);
    watch.unsubscribe();
    await watch.closed;
    expect(await watch.ended).toEqual({ kind: "cancelled" });
    expect(h.requests[1]!.header.ty).toBe(FrameType.Cancel);
    expect(h.requests[1]!.header.corr).toBe(request.header.corr);
    expect(h.requests[1]!.header.channel).toBe(0);
    expect(h.internals.pending.size).toBe(0);
  });

  test("restore status and watch use channel zero and preserve whole snapshots", async () => {
    const h = harness();
    const fixture = (name: string) => JSON.parse(readFileSync(new URL(`../../../vectors/restore-run-v1/${name}.json`, import.meta.url), "utf8"));
    const running = fixture("status-running");
    h.setHandler((frame) => h.reply(frame, running));
    expect(await h.client.restore({ op: "restore.status" })).toEqual(running);
    expect(h.requests[0]!.header.channel).toBe(0);
    expect(JSON.parse(new TextDecoder().decode(h.requests[0]!.body))).toEqual({ op: "restore.status" });

    h.setHandler(() => {});
    const snapshots: sdk.RestoreStatus[] = [];
    const watch = h.client.restoreWatch((status) => snapshots.push(status));
    const request = h.requests[1]!;
    expect(request.header.channel).toBe(0);
    expect(request.header.flags & SUBSCRIPTION_FLAG).toBe(SUBSCRIPTION_FLAG);
    const recorded = fixture("watch");
    expect(JSON.parse(new TextDecoder().decode(request.body))).toEqual(recorded.request);
    for (const event of recorded.events) h.reply(request, event, FrameType.StreamData);
    expect(snapshots).toEqual(recorded.events.map((event: sdk.RestoreStatusEvent) => event.status));
    watch.unsubscribe();
    await watch.closed;
    expect(h.requests[2]!.header.ty).toBe(FrameType.Cancel);
  });

  test("computer read and watch return portable snapshots and preserve a lag error", async () => {
    const h = harness();
    const samples = JSON.parse(readFileSync(new URL("../../../vectors/computer-read-v1/snapshots.json", import.meta.url), "utf8"));
    const body = { ...samples.wire_read_reply, future: { kind: "new" } };
    h.setHandler((frame) => h.reply(frame, body));
    expect(await h.client.computerRead()).toEqual({ ...samples.healthy, future: { kind: "new" } });
    expect(h.requests[0]!.header.channel).toBe(0);
    expect(JSON.parse(new TextDecoder().decode(h.requests[0]!.body))).toEqual({ op: "computer.read" });

    h.setHandler(() => {});
    const snapshots: sdk.ComputerSnapshot[] = [];
    const watch = h.client.computerWatch((status) => snapshots.push(status));
    const request = h.requests[1]!;
    expect(request.header.channel).toBe(0);
    expect(request.header.flags & SUBSCRIPTION_FLAG).toBe(SUBSCRIPTION_FLAG);
    expect(JSON.parse(new TextDecoder().decode(request.body))).toEqual({ op: "computer.watch" });
    h.reply(request, { kind: "future_event" }, FrameType.StreamData);
    for (const event of samples.wire_watch_events) h.reply(request, event, FrameType.StreamData);
    expect(snapshots).toEqual([samples.healthy, samples.degraded_stopped_and_update_waiting, samples.update_running]);
    const ended = watch.closed.catch((error: unknown) => error);
    h.reply(request, { code: "computer_watch_lagged", message: "Subscribe again." }, FrameType.Error);
    expect(await ended).toMatchObject({ code: "computer_watch_lagged" });
  });

  test("computer notes preserves its update row and passes through no_update", async () => {
    const h = harness();
    const samples = JSON.parse(readFileSync(new URL("../../../vectors/computer-read-v1/notes.json", import.meta.url), "utf8"));
    h.setHandler((frame) => h.reply(frame, samples.cut_reply));
    const { op: _op, ...expected } = samples.cut_reply;
    expect(await h.client.computerNotes(samples.request.part)).toEqual(expected);
    expect(h.requests[0]!.header.channel).toBe(0);
    expect(JSON.parse(new TextDecoder().decode(h.requests[0]!.body))).toEqual(samples.request);
    h.setHandler((frame) => h.reply(frame, samples.refusal, FrameType.Error));
    expect(await rejectionOf(h.client.computerNotes("missing"))).toMatchObject({ code: "no_update" });
  });

  test("approver list and decide use channel zero and preserve the wire lists", async () => {
    const h = harness();
    const fixture = (name: string) => JSON.parse(readFileSync(new URL(`../../../vectors/approver-list-v1/${name}.json`, import.meta.url), "utf8"));
    const list = fixture("two-devices");
    h.setHandler((frame) => h.reply(frame, list.response));
    expect(await h.client.approverList()).toEqual(list.response);
    const decision = fixture("allow-yes");
    h.setHandler((frame) => h.reply(frame, decision.response));
    expect(await h.client.approverDecide(decision.request.id, true, decision.request.revision)).toEqual(decision.response);
    for (const [i, sample] of [list, decision].entries()) {
      expect(h.requests[i]!.header.channel).toBe(0);
      expect(JSON.parse(new TextDecoder().decode(h.requests[i]!.body))).toEqual(sample.request);
    }
  });

  test("catalog watch settles on stream end response and error without losing sibling calls", async () => {
    for (const terminal of [FrameType.StreamEnd, FrameType.Response, FrameType.Error]) {
      const h = harness();
      h.setHandler(() => {});
      const watch = h.client.catalogWatch(() => { throw new Error("observer failure"); });
      const request = h.requests[0]!;
      h.reply(request, { op: "catalog.watch", generation: 1 }, FrameType.StreamData);
      h.reply(request, { code: "watch_ended", message: "ended" }, terminal);
      let failure: unknown;
      try { await watch.closed; } catch (error) { failure = error; }
      expect((await watch.ended).kind).toBe(terminal === FrameType.Error ? "error" : terminal === FrameType.Response ? "response" : "stream_end");
      expect(!!failure).toBe(terminal === FrameType.Error);
      expect(h.internals.closedErr).toBeNull();
      h.setHandler((frame) => h.reply(frame, { modules: [] }));
      expect(await h.client.catalogList()).toEqual([]);
    }
  });

  test("an old catalog watch cannot cancel a reused correlation after reconnect", async () => {
    const h = harness();
    h.setHandler(() => {});
    const old = h.client.catalogWatch(() => {});
    const closed = old.closed.catch(() => {});
    h.internals.readLoop = async () => {};
    h.internals.replaceConnection({ sock: h.internals.sock, conn: {} });
    await closed;
    const current = h.client.catalogWatch(() => {});
    expect(h.requests[0]!.header.corr).toBe(h.requests[1]!.header.corr);
    old.unsubscribe();
    expect(h.requests).toHaveLength(2);
    current.unsubscribe();
    await current.closed;
    expect(h.requests[2]!.header.ty).toBe(FrameType.Cancel);
  });

  test("capability discovery is lazy shared and cached and declares every route open", async () => {
    const h = harness();
    expect(h.requests).toHaveLength(0);
    let describes = 0;
    h.setHandler((frame) => {
      const body = JSON.parse(new TextDecoder().decode(frame.body));
      if (body.op === "server.describe") describes++;
      h.reply(frame, body.op === "server.describe" ? {
        op: body.op, capabilities: ["route-close-reasons/v1"], pid: 4242, uptime_ms: 90_123,
      } : {
        op: body.op, route_channel: h.requests.length, route_epoch: 1,
      });
    });
    await Promise.all([h.client.routeOpen(target, identity), h.client.routeOpen(target, identity)]);
    await h.client.routeOpen(target, identity);
    expect(describes).toBe(1);
    for (const request of h.requests.slice(1)) {
      expect(JSON.parse(new TextDecoder().decode(request.body)).accepts_close_reasons).toEqual(sdk.ACCEPTS_CLOSE_REASONS);
    }
    h.internals.readLoop = async () => {};
    h.internals.replaceConnection({ sock: h.internals.sock, conn: {} });
    await h.client.routeOpen(target, identity);
    expect(describes).toBe(2);
  });

  test("missing refused failed and timed out describe never cost a route and are cached", async () => {
    for (const mode of ["missing", "refused", "failed", "timeout"]) {
      const h = harness();
      let describes = 0;
      h.setHandler((frame) => {
        const body = JSON.parse(new TextDecoder().decode(frame.body));
        if (body.op === "server.describe") {
          describes++;
          if (mode === "timeout") {
            const pending = [...h.internals.pending.values()][0] as any;
            clearTimeout(pending.timer);
            h.internals.arbitrateTimeout(`0:0:${frame.header.corr}`, pending, 0, frame.header.corr, DEFAULT_REQUEST_TIMEOUT_MS);
          } else if (mode === "refused") h.reply(frame, { code: "unsupported_op", message: "old daemon" }, FrameType.Error);
          else if (mode === "failed") throw new Error("describe unavailable");
          else h.reply(frame, { op: body.op });
        } else {
          expect(body.accepts_close_reasons).toBeUndefined();
          h.reply(frame, { route_channel: h.requests.length, route_epoch: 1 });
        }
      });
      await h.client.routeOpen(target, identity);
      await h.client.routeOpen(target, identity);
      expect(describes).toBe(1);
    }
  });

  test("an unanswered capability probe costs only two seconds and preserves the route deadline", async () => {
    expect(sdk.CAPABILITY_PROBE_TIMEOUT).toBe(2_000);
    const h = harness();
    const budgets: number[] = [];
    const control = h.internals.controlRpc.bind(h.client);
    h.internals.controlRpc = (body: Uint8Array, accept: unknown, late: unknown, timeout: number) => {
      budgets.push(timeout);
      return control(body, accept, late, timeout);
    };
    h.setHandler((frame) => {
      const body = JSON.parse(new TextDecoder().decode(frame.body));
      if (body.op === "route.open") {
        expect(body.accepts_close_reasons).toBeUndefined();
        h.reply(frame, { route_channel: 7, route_epoch: 1 });
      }
    });
    const start = performance.now();
    await h.client.routeOpen(target, identity);
    const elapsed = performance.now() - start;
    // The timer spends exactly two seconds; allow only scheduling/dispatch overhead.
    expect(budgets[0]).toBe(2_000);
    expect(elapsed).toBeLessThan(2_100);
    expect(budgets[1]).toBeLessThanOrEqual(DEFAULT_REQUEST_TIMEOUT_MS - 2_000);
    console.log(`unanswered capability probe: ${elapsed.toFixed(1)}ms, route budget ${budgets[1]}ms`);
    await h.client.routeOpen(target, identity);
    expect(h.requests.filter((frame) => JSON.parse(new TextDecoder().decode(frame.body)).op === "server.describe")).toHaveLength(1);
  });

  test("capability probe uses the smaller remaining route deadline", async () => {
    const h = harness();
    const budgets: number[] = [];
    const control = h.internals.controlRpc.bind(h.client);
    h.internals.controlRpc = (body: Uint8Array, accept: unknown, late: unknown, timeout: number) => {
      budgets.push(timeout);
      return control(body, accept, late, timeout);
    };
    let now = 0;
    Object.assign(h.internals.opts, { now: () => now, sleep: async () => {} });
    // The probe stays unanswered for all of the route's time.
    h.setHandler(() => { now = 25; });
    expect(await rejectionOf(h.internals.sendRouteOpen(target, identity, {}, 25))).toMatchObject({ code: "request_deadline" });
    // Only the probe was sent: no time was left for a route.open.
    expect(budgets).toEqual([25]);
  });

  test("reconnect during discovery probes the new connection before opening", async () => {
    const h = harness();
    let reconnect = true;
    h.setHandler((frame) => {
      const body = JSON.parse(new TextDecoder().decode(frame.body));
      if (body.op === "server.describe" && reconnect) {
        reconnect = false;
        h.internals.readLoop = async () => {};
        h.internals.replaceConnection({ sock: h.internals.sock, conn: {} });
      } else if (body.op === "server.describe") h.reply(frame, { capabilities: ["route-close-reasons/v1"] });
      else {
        expect(body.accepts_close_reasons).toEqual(sdk.ACCEPTS_CLOSE_REASONS);
        h.reply(frame, { route_channel: 7, route_epoch: 1 });
      }
    });
    await h.client.routeOpen(target, identity);
    expect(h.requests.map((frame) => JSON.parse(new TextDecoder().decode(frame.body)).op)).toEqual([
      "server.describe", "server.describe", "route.open",
    ]);
  });
});
