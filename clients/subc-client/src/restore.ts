/** Channel-zero restore wire types. See the daemon's `restore-run/v1` capability. */
export const RESTORE_RUN_CAPABILITY = "restore-run/v1";

type Open<T extends string> = T | (string & {});

export type RestoreHow = "copy" | "command" | "running" | "nothing";
export type RestorePhase = "here" | "prepare" | "check" | "place" | "start" | "undo";
export type RestoreFinishedStep = { module: string; phase: RestorePhase; counts: boolean } & (
  | { status: "done" }
  | { status: "refused"; code: string }
);
export type RestoreOutcome = "done" | "partial" | "stopped" | "undone";
export type RestoreStep = {
  module: string;
  phase: RestorePhase;
  folder?: string;
  undo?: string;
  document_sha256?: string;
  storage?: unknown;
};

export type RestoreCauseValue = string | number
  | { id: string; name?: string }
  | { names: string[]; total: number }
  | { text: string; from?: string }
  | { nanos: number; currency: string };

export type RestoreCause = {
  code: string;
  group: string;
  module?: string;
  values?: Record<string, RestoreCauseValue>;
  started?: Open<"yes" | "no" | "unknown">;
};

export type RestoreTodoRow = Required<Pick<RestoreCause, "module" | "code" | "group" | "values">> & {
  id: string;
  done: boolean;
};

export type RestorePlan = {
  schema: "cortexkit.restore-plan/v1";
  this_computer: boolean;
  lost?: { name: string; machine_id: string; account_device?: string };
  here: { machine_id: string };
  joined: boolean;
  backup: { account_id: string; device: string; manifest_id: string; commit_hash: string; made_at_ms: number };
  modules: Array<{
    module: string;
    version: string;
    how: RestoreHow;
    after: string[];
    replaces: "folder" | "entries";
    aside?: string[];
    bytes: number;
    entries: string[];
    comes_back: Array<{ what: string; count: number }>;
    lost_here: Array<{ what: string; ids?: string[]; names?: string[]; count?: number; ids_sha256?: string }>;
  }>;
  secrets?: Record<string, string[]>;
  settings?: { plan_sha256: string; changes: number; left_out: Array<{ module: string; key: string; why: string }> };
  left_out: Array<{ module: string; code: string }>;
  space: Array<{ disk: string; needed_bytes: number; free_bytes: number }>;
};

export type RestoreRunReply = {
  op: "restore.run";
  run: string;
  state: "running" | "finished" | "stopped" | "expired";
  finished: RestoreFinishedStep[];
  confirmed_at_ms?: number;
  plan_sha256?: string;
  plan?: RestorePlan;
  step?: RestoreStep;
};

export type RestoreStatusState = Open<"running" | "stopped" | "partial" | "done" | "undone" | "expired">;
export type RestoreAction = Open<"stop" | "undo" | "try_again" | "dismiss">;
export type RestoreModuleState = Open<"waiting" | "held" | "preparing" | "prepared" | "placing" | "back" | "left_out" | "as_before">;

export type RestoreRecentRun = {
  run: string;
  state: RestoreStatusState;
  lost: { name: string };
  /** When the confirmed backup was made. Older services leave it out, and so do the short rows kept for earlier runs. */
  backup_made_at_ms?: number;
  started_at_ms: number;
  ended_at_ms: number;
  changed: boolean;
  lost_removed: boolean;
};

export type RestoreRunStatus = Omit<RestoreRecentRun, "lost" | "ended_at_ms"> & {
  lost: { name: string; this_computer: boolean };
  confirmed_at_ms: number;
  ended_at_ms?: number;
  expires_at_ms: number;
  step?: { phase: string; module?: string };
  alive: boolean;
  undoing?: boolean;
  can: RestoreAction[];
  modules: Array<{ module: string; state: RestoreModuleState; done_bytes?: number; total_bytes?: number; causes?: RestoreCause[] }>;
  causes: RestoreCause[];
  summary?: string;
};

export type RestoreStatus = {
  blocks_update?: boolean;
  prior_undo_confirmed_at_ms?: number;
  run?: RestoreRunStatus;
  recent: RestoreRecentRun[];
  todo?: { run: string; rows: RestoreTodoRow[] };
};

export type RestoreDoneResult = { status: "done" }
  | { status: "refused"; code: string; values?: Record<string, RestoreCauseValue>; causes?: RestoreCause[] };

/** A step for the driver of a run. `opening` closes it in `restore.done`. */
export type RestoreOpenStep = RestoreStep & {
  opening: number;
  attempt: number;
  how?: RestoreHow;
  undo_exists?: boolean;
};

/** What the driver of a run does now. It stays the same until the opening is closed. */
export type RestoreNext = { do: "step"; step: RestoreOpenStep }
  | { do: "ready"; opening: number }
  | { do: "wait"; ms: number; why: string }
  | { do: "end"; outcome: RestoreOutcome };

export type RestoreRequest =
  | { op: "restore.begin"; plan: RestorePlan }
  | { op: "restore.progress"; run: string; opening: number; done?: number; total?: number; what?: string }
  | { op: "restore.done"; run: string; opening: number; result: RestoreDoneResult; journal_rows: number }
  | { op: "restore.run"; run: string }
  | { op: "restore.drive"; run: string; secret: string; journal_rows: number }
  | { op: "restore.next" | "restore.stop" | "restore.undo" | "restore.resume" | "restore.dismiss"; run: string }
  | { op: "restore.todo_add"; run: string; rows: RestoreTodoRow[] }
  | { op: "restore.todo"; id: string; done: boolean }
  | { op: "restore.status" | "restore.active" | "restore.formats" };

export type RestoreReply<Op extends RestoreRequest["op"]> = Op extends "restore.begin"
  ? { run: string; plan_sha256: string }
  : Op extends "restore.drive" ? { run: string; plan: RestorePlan; plan_sha256: string; undoing: boolean; installed_check: boolean; record_lost?: boolean }
  : Op extends "restore.next" ? RestoreNext
  : Op extends "restore.progress" ? { stop: boolean }
  : Op extends "restore.run" ? RestoreRunReply
  : Op extends "restore.active" ? { op: Op; run?: string }
  : Op extends "restore.formats" ? { op: Op; modules: Array<{ module: string; version: string; stores: Record<string, number>; formats: Record<string, number> }> }
  : Op extends "restore.status" ? { op: Op } & RestoreStatus
  : { op: Op };

export type RestoreStatusEvent = { kind: "status"; status: RestoreStatus };

export function readRestoreStatusEvent(bytes: Uint8Array): RestoreStatusEvent | undefined {
  const event = JSON.parse(new TextDecoder().decode(bytes)) as Partial<RestoreStatusEvent> | null;
  if (event?.kind !== "status" || !Array.isArray(event.status?.recent)) return undefined;
  return event as RestoreStatusEvent;
}
