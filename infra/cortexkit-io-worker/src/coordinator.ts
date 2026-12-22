import type { Env } from "./env";
import { readRefusals, rebuild, type RebuildResult } from "./rebuild";

export const DEBOUNCE_MS = 30_000;
const IMMEDIATE_ALARM_DELAY_MS = 1_000;
// The 04:00 UTC cron in wrangler.toml runs daily; allow one extra hour for a late rebuild.
const STALE_AFTER_MS = 25 * 60 * 60 * 1_000;

const PENDING_KEY = "pending";
const LAST_REBUILD_KEY = "last_rebuild";

interface PendingRebuild {
  queued: boolean;
  requested_at_ms: number | null;
  reasons: string[];
  alarm_at_ms: number | null;
}

export interface LastRebuild {
  started_at_ms: number;
  finished_at_ms: number | null;
  outcome: "running" | "ok" | "failed";
  refusal_count: number | null;
  error?: string;
}

type FailureCode = "signing_failed" | "storage_failed" | "other";

type CompletedAttempt = { started_at_ms: number } & (
  { outcome: "ok" } | { outcome: "failed"; code: FailureCode }
);

type StoredLastRebuild = LastRebuild & {
  health?: {
    index_generated_at_ms?: number;
    previous_attempt?: CompletedAttempt;
  };
};

export interface RebuildStatus {
  pending: boolean;
  running: boolean;
  last_rebuild: LastRebuild | null;
}

type RebuildExecutor = (env: Env, onPublished: (generatedAtMs: number) => void) => Promise<RebuildResult>;

/**
 * GitHub gives webhook deliveries only ten seconds to receive a response, but
 * publishing a release emits an edited event for every uploaded asset. Keep
 * the expensive rebuild behind this single named Durable Object so that storm
 * is acknowledged promptly and cannot create concurrent KV writers.
 */
export class RebuildCoordinator {
  private running = false;
  private rebuildExecutor: RebuildExecutor = (env, onPublished) => rebuild(env, fetch, onPublished);

  constructor(
    private readonly state: DurableObjectState,
    private readonly env: Env,
  ) {}

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname === "/request" && request.method === "POST") {
      const body = await request.json().catch(() => null);
      if (!isRebuildRequest(body)) {
        return new Response("invalid rebuild request\n", { status: 400 });
      }
      await this.request(body.reason, body.immediate ?? false);
      return Response.json({ queued: true }, { status: 202 });
    }
    if (url.pathname === "/status" && request.method === "GET") {
      return Response.json(await this.status());
    }
    if (url.pathname === "/health" && request.method === "GET") {
      const lastRebuild = await this.state.storage.get<StoredLastRebuild>(LAST_REBUILD_KEY);
      return Response.json(publicHealth(lastRebuild));
    }
    return new Response("not found\n", { status: 404 });
  }

  async request(reason: string, immediate = false): Promise<void> {
    const now = Date.now();
    await this.state.storage.transaction(async (storage) => {
      const existing = await storage.get<PendingRebuild>(PENDING_KEY);
      const keepImmediateAlarm =
        !immediate &&
        existing?.queued === true &&
        existing.alarm_at_ms !== null &&
        existing.alarm_at_ms <= now;
      // An alarm scheduled for the current instant can fire before this storage
      // transaction commits. One second still skips the 30-second debounce,
      // while ensuring the queued request is durable before alarm delivery.
      const alarmAt = keepImmediateAlarm
        ? existing.alarm_at_ms!
        : now + (immediate ? IMMEDIATE_ALARM_DELAY_MS : DEBOUNCE_MS);
      const reasons = existing?.queued ? [...existing.reasons, reason].slice(-100) : [reason];
      await storage.put(PENDING_KEY, {
        queued: true,
        requested_at_ms: now,
        reasons,
        alarm_at_ms: alarmAt,
      } satisfies PendingRebuild);
      await storage.setAlarm(alarmAt);
    });
  }

  async alarm(): Promise<void> {
    if (this.running) return;
    this.running = true;
    try {
      // A rebuild can await many asset downloads. Requests received during that
      // wait set pending again, so this loop performs one serialized follow-up
      // rather than allowing a stale rebuild to overwrite a newer index.
      while (await this.claimPending()) {
        await this.rebuildOnce();
      }
    } finally {
      this.running = false;
    }
  }

  async status(): Promise<RebuildStatus> {
    const [pendingRecord, stored] = await Promise.all([
      this.state.storage.get<PendingRebuild>(PENDING_KEY),
      this.state.storage.get<StoredLastRebuild>(LAST_REBUILD_KEY),
    ]);
    const pending = pendingRecord?.queued === true;
    const running = this.running || stored?.outcome === "running";
    if (!stored) return { pending, running, last_rebuild: null };
    const { health: _health, ...lastRebuild } = stored;
    return { pending, running, last_rebuild: lastRebuild };
  }

  private async claimPending(): Promise<boolean> {
    return this.state.storage.transaction(async (storage) => {
      const pending = await storage.get<PendingRebuild>(PENDING_KEY);
      if (pending?.queued !== true) return false;
      await storage.put(PENDING_KEY, {
        queued: false,
        requested_at_ms: null,
        reasons: [],
        alarm_at_ms: null,
      } satisfies PendingRebuild);
      await storage.deleteAlarm();
      return true;
    });
  }

  private async rebuildOnce(): Promise<void> {
    const startedAt = Date.now();
    const previous = await this.state.storage.get<StoredLastRebuild>(LAST_REBUILD_KEY);
    let generatedAtMs = previous?.health?.index_generated_at_ms;
    await this.state.storage.put(LAST_REBUILD_KEY, {
      started_at_ms: startedAt,
      finished_at_ms: null,
      outcome: "running",
      refusal_count: null,
      health: { index_generated_at_ms: generatedAtMs, previous_attempt: completedAttempt(previous) },
    } satisfies StoredLastRebuild);

    let result: RebuildResult;
    try {
      result = await this.rebuildExecutor(this.env, (publishedAtMs) => { generatedAtMs = publishedAtMs; });
    } catch (error) {
      result = { ok: false, error: errorMessage(error) };
      console.error(`coordinated rebuild failed: ${result.error}`);
    }

    let refusalCount = 0;
    try {
      refusalCount = (await readRefusals(this.env.RELEASE_INDEX)).length;
    } catch (error) {
      console.error(`coordinated refusal count failed: ${errorMessage(error)}`);
    }

    const lastRebuild: StoredLastRebuild = {
      started_at_ms: startedAt,
      finished_at_ms: Date.now(),
      outcome: result.ok ? "ok" : "failed",
      refusal_count: refusalCount,
      health: { index_generated_at_ms: generatedAtMs },
    };
    if (!result.ok) lastRebuild.error = result.error;
    await this.state.storage.put(LAST_REBUILD_KEY, lastRebuild);
  }
}

function failureCode(error: string | undefined): FailureCode {
  switch (error) {
    case "index_sign_failed":
    case "index_sign_verify_failed":
      return "signing_failed";
    case "index_read_your_write_failed":
      return "storage_failed";
    default:
      return "other";
  }
}

function completedAttempt(lastRebuild?: StoredLastRebuild): CompletedAttempt | undefined {
  if (!lastRebuild || lastRebuild.outcome === "running") return lastRebuild?.health?.previous_attempt;
  const { started_at_ms, outcome } = lastRebuild;
  return outcome === "failed" ? { started_at_ms, outcome, code: failureCode(lastRebuild.error) } : { started_at_ms, outcome };
}

function publicHealth(lastRebuild?: StoredLastRebuild) {
  const generatedAt = lastRebuild?.health?.index_generated_at_ms;
  const attempt = completedAttempt(lastRebuild);
  return {
    generated_at: generatedAt === undefined ? null : new Date(generatedAt).toISOString(),
    last_attempt_at: attempt ? new Date(attempt.started_at_ms).toISOString() : null,
    last_result: attempt?.outcome ?? null,
    ...(attempt?.outcome === "failed" ? { code: attempt.code } : {}),
    stale: generatedAt === undefined || Date.now() - generatedAt > STALE_AFTER_MS,
  };
}

function isRebuildRequest(value: unknown): value is { reason: string; immediate?: boolean } {
  if (!value || typeof value !== "object") return false;
  const request = value as { reason?: unknown; immediate?: unknown };
  return (
    typeof request.reason === "string" &&
    request.reason.length > 0 &&
    (request.immediate === undefined || typeof request.immediate === "boolean")
  );
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : "rebuild_failed";
}

export async function requestRebuild(env: Env, reason: string, immediate = false): Promise<void> {
  const id = env.REBUILD_COORDINATOR.idFromName("release-index");
  const coordinator = env.REBUILD_COORDINATOR.get(id);
  const response = await coordinator.fetch("https://rebuild-coordinator/request", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ reason, immediate }),
  });
  if (!response.ok) {
    throw new Error(`rebuild coordinator request failed: ${response.status}`);
  }
}

export async function rebuildStatus(env: Env): Promise<RebuildStatus> {
  const id = env.REBUILD_COORDINATOR.idFromName("release-index");
  const coordinator = env.REBUILD_COORDINATOR.get(id);
  const response = await coordinator.fetch("https://rebuild-coordinator/status");
  if (!response.ok) {
    throw new Error(`rebuild coordinator status failed: ${response.status}`);
  }
  return (await response.json()) as RebuildStatus;
}

export function rebuildHealth(env: Env): Promise<Response> {
  const id = env.REBUILD_COORDINATOR.idFromName("release-index");
  return env.REBUILD_COORDINATOR.get(id).fetch("https://rebuild-coordinator/health");
}
