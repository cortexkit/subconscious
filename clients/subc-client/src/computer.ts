/** The same public snapshot on a local computer or on a paired device. */
export interface ComputerSnapshot extends Record<string, unknown> {
  schema: string;
  read_at_ms: number;
  cortexkit: {
    version?: string;
    system: string;
    started_at_ms?: number;
    [key: string]: unknown;
  };
  parts: Array<{
    module_id: string;
    name: string;
    state: string;
    enabled: boolean;
    live: boolean;
    health: string;
    health_line: string;
    [key: string]: unknown;
  }>;
  updates: Record<string, unknown>;
  update_from_here: {
    possible: boolean;
    code?: string;
    sentence?: string;
    [key: string]: unknown;
  };
}

/** Notes for one part in the current update plan. */
export interface ComputerNotes extends Record<string, unknown> {
  part: string;
  from: string | null;
  to: string;
  changelog?: {
    entries: Array<{ version: string; published_at: string; notes: string; [key: string]: unknown }>;
    earlier_missing?: boolean;
    [key: string]: unknown;
  };
  changelog_in?: string;
}

export function isComputerSnapshot(value: unknown): value is ComputerSnapshot {
  if (!value || typeof value !== "object") return false;
  const body = value as Record<string, unknown>;
  return typeof body.schema === "string" && typeof body.read_at_ms === "number" &&
    Array.isArray(body.parts) && !!body.cortexkit && typeof body.cortexkit === "object" &&
    !!body.updates && typeof body.updates === "object" &&
    !!body.update_from_here && typeof body.update_from_here === "object";
}
