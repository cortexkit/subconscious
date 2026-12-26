import type { Env } from "./env";
import { isListHeld, readRefusals, rebuild, type RebuildResult } from "./rebuild";

export const DEBOUNCE_MS = 30_000;
const IMMEDIATE_ALARM_DELAY_MS = 1_000;
// The 04:00 UTC cron in wrangler.toml runs daily; allow one extra hour for a late rebuild.
const STALE_AFTER_MS = 25 * 60 * 60 * 1_000;

const PENDING_KEY = "pending";
const ACTIVE_KEY = "active_rebuild";
const LAST_REBUILD_KEY = "last_rebuild";
const MAX_ATTEMPTS = 5;
const RETRY_BASE_MS = 30_000;
const MAX_RETRY_DELAY_MS = 15 * 60 * 1_000;

interface PendingRebuild {
  queued: boolean;
  requested_at_ms: number | null;
  reasons: string[];
  alarm_at_ms: number | null;
}

interface ActiveRebuild {
  requested_at_ms: number | null;
  reasons: string[];
  attempts: number;
  started_at_ms: number;
  phase: "queued" | "running" | "retry" | "continuation";
  last_error?: string;
}

export interface LastRebuild {
  started_at_ms: number;
  finished_at_ms: number | null;
  outcome: "running" | "ok" | "failed" | "interrupted";
  refusal_count: number | null;
  error?: string;
}

type FailureCode = "signing_failed" | "storage_failed" | "other";

type CompletedAttempt = { started_at_ms: number } & (
  { outcome: "ok" } | { outcome: "failed"; code: FailureCode } | { outcome: "interrupted" }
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

export class RebuildCoordinator {
  private running = false;
  private rebuildExecutor: RebuildExecutor = (env, onPublished) => rebuild(
    env,
    fetch,
    onPublished,
    { storage: this.state.storage },
  );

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
      const [lastRebuild, active] = await Promise.all([
        this.state.storage.get<StoredLastRebuild>(LAST_REBUILD_KEY),
        this.state.storage.get<ActiveRebuild>(ACTIVE_KEY),
      ]);
      const interruptedAt = !this.running && active?.phase === "running" && lastRebuild?.outcome === "running"
        ? active.started_at_ms
        : undefined;
      return Response.json({
        ...publicHealth(lastRebuild, interruptedAt),
        ...(isListHeld(this.env) ? { held: true } : {}),
      });
    }
    return new Response("not found\n", { status: 404 });
  }

  async request(reason: string, immediate = false): Promise<void> {
    const now = Date.now();
    await this.state.storage.transaction(async (storage) => {
      const active = await storage.get<ActiveRebuild>(ACTIVE_KEY);
      if (reason === "cron" && active && !this.running) {
        // A new day gets a fresh retry budget instead of remaining in backoff.
        await storage.put(ACTIVE_KEY, { ...active, attempts: 0 } satisfies ActiveRebuild);
        await storage.setAlarm(now + DEBOUNCE_MS);
        return;
      }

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
      const scheduled = active ? await storage.getAlarm() : null;
      // A webhook during backoff must not postpone the active rebuild's retry.
      await storage.setAlarm(scheduled === null ? alarmAt : Math.min(scheduled, alarmAt));
    });
  }

  async alarm(): Promise<void> {
    if (this.running) {
      const active = await this.state.storage.get<ActiveRebuild>(ACTIVE_KEY);
      if (active) await this.state.storage.setAlarm(Date.now() + retryDelay(active.attempts));
      return;
    }
    this.running = true;
    try {
      while (true) {
        const claim = await this.claimWork();
        if (!claim) return;
        const interrupted = claim.interrupted ? await this.noteInterrupted(claim.active) : null;
        if (claim.active.attempts >= MAX_ATTEMPTS) {
          if (interrupted) {
            await this.finish(interrupted);
          } else {
            await this.completeFailure(claim.active, claim.active.last_error ?? "rebuild_failed");
          }
          continue;
        }
        if (await this.rebuildOnce(claim.active) === "paused") return;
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
    if (!stored) return { pending, running: this.running, last_rebuild: null };
    const { health: _health, ...lastRebuild } = stored;
    return { pending, running: this.running, last_rebuild: lastRebuild };
  }

  private async claimWork(): Promise<{ active: ActiveRebuild; interrupted: boolean } | null> {
    return this.state.storage.transaction(async (storage) => {
      const active = await storage.get<ActiveRebuild>(ACTIVE_KEY);
      if (active) {
        // Only an execution left in the running phase was interrupted. Planned
        // continuations and handled failures both have an explicit paused phase.
        return { active, interrupted: active.phase === "running" };
      }
      const pending = await storage.get<PendingRebuild>(PENDING_KEY);
      if (pending?.queued !== true) {
        await storage.deleteAlarm();
        return null;
      }
      const claimed: ActiveRebuild = {
        requested_at_ms: pending.requested_at_ms,
        reasons: pending.reasons,
        attempts: 0,
        started_at_ms: 0,
        phase: "queued",
      };
      // Move, rather than clear, the request. It remains durable in ACTIVE_KEY
      // until its rebuild reaches a terminal outcome.
      await storage.put(ACTIVE_KEY, claimed);
      await storage.put(PENDING_KEY, {
        queued: false,
        requested_at_ms: null,
        reasons: [],
        alarm_at_ms: null,
      } satisfies PendingRebuild);
      return { active: claimed, interrupted: false };
    });
  }

  private async rebuildOnce(active: ActiveRebuild): Promise<"paused" | "finished"> {
    const startedAt = Date.now();
    const previous = await this.state.storage.get<StoredLastRebuild>(LAST_REBUILD_KEY);
    let generatedAtMs = previous?.health?.index_generated_at_ms;
    const runningActive: ActiveRebuild = {
      ...active,
      attempts: active.attempts + 1,
      started_at_ms: startedAt,
      phase: "running",
    };
    const runningRecord: StoredLastRebuild = {
      started_at_ms: startedAt,
      finished_at_ms: null,
      outcome: "running",
      refusal_count: null,
      health: { index_generated_at_ms: generatedAtMs, previous_attempt: completedAttempt(previous) },
    };
    await this.state.storage.transaction(async (storage) => {
      await storage.put(ACTIVE_KEY, runningActive);
      await storage.put(LAST_REBUILD_KEY, runningRecord);
      // This durable watchdog also covers runtimes that do not redeliver an
      // alarm automatically after terminating its handler.
      await storage.setAlarm(startedAt + retryDelay(runningActive.attempts));
    });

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

    if (result.ok && result.continuation) {
      const { last_error: _lastError, ...withoutError } = runningActive;
      await this.state.storage.transaction(async (storage) => {
        await storage.put(ACTIVE_KEY, {
          ...withoutError,
          attempts: 0,
          phase: "continuation",
        } satisfies ActiveRebuild);
        await storage.put(LAST_REBUILD_KEY, {
          ...runningRecord,
          health: { ...runningRecord.health, index_generated_at_ms: generatedAtMs },
        });
        await storage.setAlarm(Date.now() + IMMEDIATE_ALARM_DELAY_MS);
      });
      return "paused";
    }

    const lastRebuild: StoredLastRebuild = {
      started_at_ms: startedAt,
      finished_at_ms: Date.now(),
      outcome: result.ok ? "ok" : "failed",
      refusal_count: refusalCount,
      health: { index_generated_at_ms: generatedAtMs },
    };
    if (!result.ok) lastRebuild.error = result.error;

    if (!result.ok && runningActive.attempts < MAX_ATTEMPTS) {
      await this.state.storage.transaction(async (storage) => {
        await storage.put(ACTIVE_KEY, {
          ...runningActive,
          phase: "retry",
          last_error: lastRebuild.error,
        } satisfies ActiveRebuild);
        await storage.put(LAST_REBUILD_KEY, lastRebuild);
        await storage.setAlarm(Date.now() + retryDelay(runningActive.attempts));
      });
      return "paused";
    }

    await this.finish(lastRebuild);
    return "finished";
  }

  private async noteInterrupted(active: ActiveRebuild): Promise<StoredLastRebuild> {
    const previous = await this.state.storage.get<StoredLastRebuild>(LAST_REBUILD_KEY);
    const interrupted: StoredLastRebuild = {
      started_at_ms: active.started_at_ms,
      finished_at_ms: Date.now(),
      outcome: "interrupted",
      refusal_count: null,
      health: {
        index_generated_at_ms: previous?.health?.index_generated_at_ms,
        previous_attempt: completedAttempt(previous),
      },
    };
    await this.state.storage.put(LAST_REBUILD_KEY, interrupted);
    return interrupted;
  }

  private async completeFailure(active: ActiveRebuild, error: string): Promise<void> {
    const previous = await this.state.storage.get<StoredLastRebuild>(LAST_REBUILD_KEY);
    await this.finish({
      started_at_ms: active.started_at_ms,
      finished_at_ms: Date.now(),
      outcome: "failed",
      refusal_count: null,
      error,
      health: { index_generated_at_ms: previous?.health?.index_generated_at_ms },
    });
  }

  private async finish(lastRebuild: StoredLastRebuild): Promise<void> {
    await this.state.storage.transaction(async (storage) => {
      // The result and release of the durable request commit together. A kill
      // can therefore repeat an attempt, but cannot lose its only retry state.
      await storage.put(LAST_REBUILD_KEY, lastRebuild);
      await storage.delete(ACTIVE_KEY);
      const pending = await storage.get<PendingRebuild>(PENDING_KEY);
      if (pending?.queued !== true) await storage.deleteAlarm();
    });
  }
}

function retryDelay(attempts: number): number {
  return Math.min(RETRY_BASE_MS * 2 ** Math.max(0, attempts - 1), MAX_RETRY_DELAY_MS);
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
  if (outcome === "failed") return { started_at_ms, outcome, code: failureCode(lastRebuild.error) };
  return { started_at_ms, outcome };
}

function publicHealth(lastRebuild?: StoredLastRebuild, interruptedAt?: number) {
  const generatedAt = lastRebuild?.health?.index_generated_at_ms;
  const attempt: CompletedAttempt | undefined = interruptedAt === undefined
    ? completedAttempt(lastRebuild)
    : { started_at_ms: interruptedAt, outcome: "interrupted" };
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
