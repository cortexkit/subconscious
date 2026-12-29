export interface ApproverDevice {
  id: string;
  name?: string;
  kind?: string;
}

export interface ApproverRow {
  id: string;
  device: ApproverDevice;
  /** Currently "taken" or "waiting"; readers can keep other states as text. */
  state: string;
  this_computer?: true;
  since_ms?: number;
  last_used_ms?: number;
}

export interface ApproverList<Op extends "approver.list" | "approver.decide" = "approver.list" | "approver.decide"> {
  op: Op;
  revision: string;
  keys: ApproverRow[];
}
