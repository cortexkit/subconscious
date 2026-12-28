import { createHash } from "node:crypto";
import { expect, test } from "bun:test";
import {
  buildFrame, FrameType, StaleRouteHandleError, SubcProvider, type OperatorReview, type OperatorReviewConfirmation,
  type RouteHandle, type SubcSocket,
} from "@cortexkit/subc-client";
import { rejectionOf } from "./settle.js";
import { deferred, frame, json, readHello, UpgradePeer } from "./upgrade-peer.js";

const legacyOps = ["operator.confirm"];
const reviewOps = [...legacyOps, "operator.confirm.review/v1", "operator.review_ready"];
const legacyConfirmed = { op: "operator.confirm", outcome: "confirmed" } as const;
const confirmed = {
  ...legacyConfirmed, request_id: "0".repeat(32), review_digest: "a".repeat(64), answered_on: "desktop",
} as const satisfies OperatorReviewConfirmation;
const review: OperatorReview = {
  format: "operator-review/v1", title: "Apply sample changes — café",
  sections: [{ heading: "Access", entries: [{ label: "Read sample calendar" }] }],
};

async function withProvider(ops: string[] | { ops: string[]; capabilities: string[] }, run: (fixture: {
  provider: SubcProvider;
  peer: UpgradePeer;
  socket: SubcSocket;
  route: RouteHandle;
  reconnect: (ops: string[]) => Promise<{ socket: SubcSocket; route: RouteHandle }>;
}) => Promise<void>): Promise<void> {
  const peer = await UpgradePeer.start(false);
  let bound = deferred<RouteHandle>();
  let provider: SubcProvider | undefined;
  async function accept(next: string[] | { ops: string[]; capabilities: string[] }) {
    const socket = await peer.nextTcp();
    await readHello(socket);
    const said = Array.isArray(next) ? { subc_ops: next } : { subc_ops: next.ops, subc_capabilities: next.capabilities };
    await peer.write(socket, peer.ack(1n, said));
    return socket;
  }
  async function bind(socket: SubcSocket) {
    bound = deferred<RouteHandle>();
    await peer.write(socket, frame(FrameType.Request, 50n, {
      op: "route.bind", route_channel: 3, epoch: 1,
      target: { kind: "management_surface", module_id: "upgrade-worker" },
      identity: { project_root: "/", harness: "test", session: "test" },
    }));
    expect((await peer.read(socket)).header).toMatchObject({ ty: FrameType.Response, corr: 50n });
    return bound.promise;
  }
  try {
    const opening = SubcProvider.connect({
      connectionFile: peer.connectionFile, manifest: peer.manifest, launchNonce: "fixture-nonce",
      reconnectOnDrop: true, handler() {}, onBound: (route) => bound.resolve(route),
    });
    const socket = await accept(ops);
    provider = await opening;
    const route = await bind(socket);
    await run({ provider, peer, socket, route, reconnect: async (nextOps) => {
      const socket = await accept(nextOps);
      return { socket, route: await bind(socket) };
    } });
  } finally {
    await provider?.close();
    await peer.stop();
  }
}

// Pong orders all earlier enqueued writes without sleeping or mistaking no reply for no request.
async function expectNoRequest(peer: UpgradePeer, socket: SubcSocket): Promise<void> {
  await peer.write(socket, frame(FrameType.Ping, 51n));
  const first = await peer.read(socket);
  expect(first.header).toMatchObject({ ty: FrameType.Pong, corr: 51n });
}

async function receiveConfirm(peer: UpgradePeer, socket: SubcSocket) {
  const request = await peer.read(socket);
  expect(request.header).toMatchObject({ ty: FrameType.Request, channel: 0, epoch: 0 });
  expect(json(request).op).toBe("operator.confirm");
  return request;
}

test("operator review sends no confirmation on an older daemon", async () => {
  await withProvider(legacyOps, async ({ provider, peer, socket, route }) => {
    expect(provider.supportsOperatorReview()).toBe(false);
    const refusal = provider.confirmOperatorReview(review, route).catch((error: unknown) => error);
    await expectNoRequest(peer, socket);
    expect(await refusal).toMatchObject({ code: "not_supported", kind: "not_sent" });
  });
});

test("legacy operator confirmation keeps its request and reply shapes", async () => {
  await withProvider(legacyOps, async ({ provider, peer, socket, route }) => {
    for (const operation of [undefined, "sample.save"]) {
      const result = provider.confirmOperator(review.title, route, operation);
      const request = await receiveConfirm(peer, socket);
      expect(json(request)).toEqual({
        op: "operator.confirm", summary: review.title, route_channel: 3, route_epoch: 1,
        ...(operation === undefined ? {} : { kind: "operation", operation }),
      });
      await peer.write(socket, frame(FrameType.Response, request.header.corr, legacyConfirmed));
      expect(await result).toBeUndefined();
    }
  });
});

test("a question goes out with its phrase only to a service that reads phrases", async () => {
  const words = { phrase: "sample.save", params: { name: "café" } };
  for (const capabilities of [["operator-confirm-words/v1"], ["another/v1"]]) {
    await withProvider({ ops: reviewOps, capabilities }, async ({ provider, peer, socket, route }) => {
      const sent = capabilities[0] === "another/v1" ? {} : { words };
      const plain = provider.confirmOperator(review.title, route, undefined, words);
      const first = await receiveConfirm(peer, socket);
      expect(json(first)).toEqual({
        op: "operator.confirm", summary: review.title, route_channel: 3, route_epoch: 1, ...sent,
      });
      await peer.write(socket, frame(FrameType.Response, first.header.corr, legacyConfirmed));
      await plain;
      const full = provider.confirmOperatorReview(review, route, "sample.save", words);
      const second = await receiveConfirm(peer, socket);
      expect(json(second)).toEqual({
        op: "operator.confirm", summary: review.title, route_channel: 3, route_epoch: 1, review,
        kind: "operation", operation: "sample.save", ...sent,
      });
      await peer.write(socket, frame(FrameType.Response, second.header.corr, confirmed));
      expect(await full).toEqual(confirmed);
    });
  }
});

test("operator review re-reads support on reconnect without retrying an in-flight review", async () => {
  await withProvider(reviewOps, async ({ provider, peer, socket, route, reconnect }) => {
    expect(provider.supportsOperatorReview()).toBe(true);
    const lost = rejectionOf(provider.confirmOperatorReview(review, route));
    expect(json(await receiveConfirm(peer, socket)).review).toEqual(review);
    socket.close();
    expect(await lost).toMatchObject({ code: "connection_dropped" });

    const old = await reconnect(legacyOps);
    expect(provider.supportsOperatorReview()).toBe(false);
    const refusal = provider.confirmOperatorReview(review, old.route).catch((error: unknown) => error);
    await expectNoRequest(peer, old.socket);
    expect(await refusal).toMatchObject({ code: "not_supported", kind: "not_sent" });

    old.socket.close();
    const current = await reconnect(reviewOps);
    expect(provider.supportsOperatorReview()).toBe(true);
    expect(await rejectionOf(provider.confirmOperatorReview(review, route))).toBeInstanceOf(StaleRouteHandleError);
    await expectNoRequest(peer, current.socket);
    const result = provider.confirmOperatorReview(review, current.route, "sample.save");
    const request = await receiveConfirm(peer, current.socket);
    expect(json(request)).toEqual({
      op: "operator.confirm", route_channel: 3, route_epoch: 1, summary: review.title, review,
      kind: "operation", operation: "sample.save",
    });
    await peer.write(current.socket, frame(FrameType.Response, request.header.corr, confirmed));
    expect(await result).toEqual(confirmed);
  });
});

for (const missing of ["request_id", "review_digest"] as const) {
  test(`operator review rejects confirmed without ${missing} and does not retry`, async () => {
    await withProvider(reviewOps, async ({ provider, peer, socket, route }) => {
      const refusal = rejectionOf(provider.confirmOperatorReview(review, route));
      const request = await receiveConfirm(peer, socket);
      const unbound = { ...confirmed };
      delete (unbound as Partial<typeof confirmed>)[missing];
      await peer.write(socket, frame(FrameType.Response, request.header.corr, unbound));
      expect(await refusal).toMatchObject({ code: "protocol_error" });
      await expectNoRequest(peer, socket);
    });
  });
}

test("operator review treats an invalid capability list as unsupported", async () => {
  const ops = "operator.confirm.review/v1" as unknown as string[];
  await withProvider(ops, async ({ provider, peer, socket, route }) => {
    expect(provider.supportsOperatorReview()).toBe(false);
    const refusal = provider.confirmOperatorReview(review, route).catch((error: unknown) => error);
    await expectNoRequest(peer, socket);
    expect(await refusal).toMatchObject({ code: "not_supported", kind: "not_sent" });
  });
});

test("operator review cannot become a summary when the document serializes to undefined", async () => {
  await withProvider(reviewOps, async ({ provider, peer, socket, route }) => {
    const disappearing = { ...review, toJSON: () => undefined };
    const refusal = provider.confirmOperatorReview(disappearing, route).catch((error: unknown) => error);
    await expectNoRequest(peer, socket);
    expect(await refusal).toMatchObject({ code: "invalid_control_body", kind: "not_sent" });
  });
});

test("operator review does not expose a malformed refusal body", async () => {
  await withProvider(reviewOps, async ({ provider, peer, socket, route }) => {
    const refusal = rejectionOf(provider.confirmOperatorReview(review, route));
    const request = await receiveConfirm(peer, socket);
    await peer.write(socket, buildFrame(FrameType.Error, 0, 0, 0, request.header.corr, Buffer.from(review.title)));
    const result = await refusal;
    expect(result).toMatchObject({ code: "protocol_error" });
    expect(`${String(result)} ${JSON.stringify(result)}`).not.toContain(review.title);
  });
});

test("operator review readiness reads the daemon's typed hints", async () => {
  await withProvider(reviewOps, async ({ provider, peer, socket }) => {
    const op = "operator.review_ready";
    const ready = provider.operatorReviewReady();
    const request = await peer.read(socket);
    expect(request.header).toMatchObject({ ty: FrameType.Request, channel: 0, epoch: 0 });
    expect(json(request)).toEqual({ op });
    await peer.write(socket, frame(FrameType.Response, request.header.corr, { op, desktop: false, paired_devices: true }));
    expect(await ready).toEqual({ op, desktop: false, paired_devices: true });

    const invalid = rejectionOf(provider.operatorReviewReady());
    const next = await peer.read(socket);
    await peer.write(socket, frame(FrameType.Response, next.header.corr, { op, desktop: true }));
    expect(await invalid).toMatchObject({ code: "protocol_error" });
  });
});

test("an edit note is sent as it is, and the reply says whether it was recorded", async () => {
  const note = {
    path: "/a.jsonc", before: null, after: `sha256:${"a".repeat(64)}`, by: "command",
    agent_id: "agent_a", worker: true, description: "Tidy the settings",
  } as const;
  const op = "config.edit_note";
  await withProvider([op], async ({ provider, peer, socket }) => {
    for (const recorded of [true, false]) {
      const sent = provider.configEditNote(note);
      const request = await peer.read(socket);
      expect(request.header).toMatchObject({ ty: FrameType.Request, channel: 0, epoch: 0 });
      expect(json(request)).toEqual({ op, ...note });
      await peer.write(socket, frame(FrameType.Response, request.header.corr, { op, recorded }));
      expect(await sent).toBe(recorded);
    }
    const invalid = rejectionOf(provider.configEditNote(note));
    const next = await peer.read(socket);
    await peer.write(socket, frame(FrameType.Response, next.header.corr, { op }));
    expect(await invalid).toMatchObject({ code: "protocol_error" });
  });
  await withProvider(legacyOps, async ({ provider, peer, socket }) => {
    const refusal = provider.configEditNote(note).catch((error: unknown) => error);
    await expectNoRequest(peer, socket);
    expect(await refusal).toMatchObject({ code: "not_supported", kind: "not_sent" });
  });
});

interface FrameStep {
  kind: "frame";
  peer: string;
  direction: "to_daemon" | "from_daemon";
  type: string;
  correlation: number;
  body: Record<string, unknown>;
}

interface CanonicalStep {
  kind: "canonicalize";
  fields: Record<string, unknown> & { request_id: string };
  canonical_bytes: number;
  canonical?: string;
  review_digest?: string;
  check_code?: string;
}

interface SampleCase {
  name: string;
  sentinel?: string;
  steps: (FrameStep | CanonicalStep | { kind: "context" })[];
}

// Test-only RFC 8785 serialization for the JSON values in the vector file.
function canonicalJson(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(canonicalJson).join(",")}]`;
  if (value === null || typeof value !== "object") return JSON.stringify(value);
  const fields = value as Record<string, unknown>;
  return `{${Object.keys(fields).sort().map((key) => `${JSON.stringify(key)}:${canonicalJson(fields[key])}`).join(",")}}`;
}

const { samples } = await Bun.file(new URL("../../../vectors/operator-review-v1/samples.json", import.meta.url)).json() as {
  samples: { number: number; cases: SampleCase[] }[];
};

for (const sample of samples) {
  for (const scenario of sample.cases) {
    test(`operator review vector ${sample.number}: ${scenario.name}`, async () => {
      const frames = scenario.steps.filter((step) => step.kind === "frame");
      const requests = frames.filter((step) => step.peer === "module" && step.direction === "to_daemon");
      expect(requests).toHaveLength(1);
      const [recorded] = requests;
      if (!recorded) throw new Error("vector has no module request");
      const replies = frames.filter((step) => step.peer === "module" && step.direction === "from_daemon");
      const canonical = scenario.steps.find((step) => step.kind === "canonicalize");
      if (canonical) {
        const bytes = Buffer.from(canonicalJson({
          format: "operator-review-canonical/v1", ...canonical.fields,
          summary: recorded.body.summary, review: recorded.body.review,
        }));
        expect(bytes.byteLength).toBe(canonical.canonical_bytes);
        if (canonical.canonical !== undefined) {
          if (canonical.review_digest === undefined || canonical.check_code === undefined) {
            throw new Error("accepted canonical vector has no digest or check code");
          }
          const digest = createHash("sha256").update(bytes).digest("hex");
          expect(bytes.toString("base64url")).toBe(canonical.canonical);
          expect(digest).toBe(canonical.review_digest);
          expect(`${digest.slice(0, 3)}-${digest.slice(3, 6)}`.toUpperCase()).toBe(canonical.check_code);
        } else {
          expect(bytes.byteLength).toBeGreaterThan(65_536);
          expect(canonical.review_digest).toBeUndefined();
          expect(canonical.check_code).toBeUndefined();
        }
      }

      await withProvider(reviewOps, async ({ provider, peer, socket, route }) => {
        let document = recorded.body.review as OperatorReview;
        if (typeof document?.title !== "string") {
          // A review without a title cannot build a request through this API. Use a valid
          // request to exercise the recorded ERROR separately from the local rejection.
          const local = provider.confirmOperatorReview(document, route).catch((error: unknown) => error);
          await expectNoRequest(peer, socket);
          expect(await local).toMatchObject({ code: "invalid_control_body", kind: "not_sent" });
          document = review;
        }
        const result = provider.confirmOperatorReview(document, route).catch((error: unknown) => error);
        const request = await receiveConfirm(peer, socket);
        // The helper always derives summary from title, including for the raw summary-mismatch vector.
        expect(json(request)).toEqual({ ...recorded.body, review: document, summary: document.title });
        if (replies.length === 0) {
          // The canonical-only cases stop before a decision; finish with a bound confirmation.
          expect(canonical?.review_digest).toBeString();
          const reply = { ...confirmed, request_id: canonical!.fields.request_id, review_digest: canonical!.review_digest };
          await peer.write(socket, frame(FrameType.Response, request.header.corr, reply));
          expect(await result).toEqual(reply);
        } else {
          expect(replies).toHaveLength(1);
          const reply = replies[0]!;
          expect(reply.correlation).toBe(recorded.correlation);
          if (reply.type === "ERROR") {
            await peer.write(socket, frame(FrameType.Error, request.header.corr, { message: "vector refusal", ...reply.body }));
            const refusal = await result;
            expect(refusal).toBeInstanceOf(Error);
            expect(refusal).toMatchObject({ code: reply.body.code, detail: reply.body.detail });
            if (scenario.sentinel) expect(`${String(refusal)} ${JSON.stringify(refusal)}`).not.toContain(scenario.sentinel);
          } else {
            expect(reply.type).toBe("RESPONSE");
            expect(reply.body.request_id).toBe(canonical?.fields.request_id);
            expect(reply.body.review_digest).toBe(canonical?.review_digest);
            await peer.write(socket, frame(FrameType.Response, request.header.corr, reply.body));
            expect(await result).toEqual(reply.body);
          }
        }
        await expectNoRequest(peer, socket);
      });
    });
  }
}
