export const OPERATOR_CONFIRM_REVIEW_CAPABILITY = "operator.confirm.review/v1";

export interface OperatorReview {
  format: "operator-review/v1";
  title: string;
  sections: readonly OperatorReviewSection[];
}

export interface OperatorReviewSection {
  heading: string;
  entries: readonly OperatorReviewEntry[];
}

export interface OperatorReviewEntry {
  label: string;
  detail?: string;
}

export interface OperatorReviewConfirmation {
  op: "operator.confirm";
  outcome: "confirmed";
  request_id: string;
  review_digest: string;
  answered_on?: "desktop" | "paired_device" | "this_device";
  device?: string;
}

/** Review surface availability is a hint, not a guarantee of device eligibility. */
export interface OperatorReviewReadyReply {
  op: "operator.review_ready";
  desktop: boolean;
  paired_devices: boolean;
}

export function readOperatorReviewConfirmation(body: unknown): OperatorReviewConfirmation | undefined {
  const reply = body as Partial<OperatorReviewConfirmation> | null;
  if (reply?.op !== "operator.confirm" || reply.outcome !== "confirmed"
    || typeof reply.request_id !== "string" || !/^[0-9a-f]{32}$/.test(reply.request_id)
    || typeof reply.review_digest !== "string" || !/^[0-9a-f]{64}$/.test(reply.review_digest)
    || (reply.answered_on !== undefined && reply.answered_on !== "desktop"
      && reply.answered_on !== "paired_device" && reply.answered_on !== "this_device")
    || (reply.device !== undefined && typeof reply.device !== "string")) return undefined;

  return {
    op: reply.op, outcome: reply.outcome, request_id: reply.request_id, review_digest: reply.review_digest,
    ...(reply.answered_on === undefined ? {} : { answered_on: reply.answered_on }),
    ...(reply.device === undefined ? {} : { device: reply.device }),
  };
}
