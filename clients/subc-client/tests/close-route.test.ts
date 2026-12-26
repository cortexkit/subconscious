import { afterEach, describe, expect, test } from "bun:test";
import { createServer, type AddressInfo, type Socket } from "node:net";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  buildFlags,
  buildFrame,
  CLIENT_AUTH_DOMAIN,
  computeProof,
  DAEMON_ORIGIN_FLAG,
  decodeHeader,
  encodeFrame,
  FrameType,
  HEADER_LEN,
  isRouteDead,
  Priority,
  SubcClient,
  SubcCallError,
  SubcError,
  SERVER_PROOF_DOMAIN,
  type BindIdentity,
  type Frame,
} from "../src/index.js";
import { MAX_FRAME_BODY_LEN } from "../src/envelope.js";
import { rejectionOf } from "./settle.js";

// closeRoute is the per-route teardown primitive AFT's thin plugin needs: one
// process serving many OC sessions, each a distinct (target, identity) route, must
// release a route on session-end without dropping the whole client. The load-bearing
// case is the close-vs-reopen RACE — a closeRoute landing while a route.open is in
// flight must WIN (the opened channel is GOODBYE'd, not installed), proven below with
// a daemon that gates route.open.

const KEY = Uint8Array.from(Array(32).fill(0x4c));
const DAEMON_ID = Uint8Array.from(Array(16).fill(0x7d));
const SERVER_NONCE = Uint8Array.from(Array.from({ length: 32 }, (_, i) => 0xa0 + i));
const IDENTITY: BindIdentity = { project_root: "/tmp/subc-close-test", harness: "bun", session: "s1" };
const TOOL_TARGET = { kind: "tool_provider", module_id: "aft" } as const;
const MGMT_TARGET = { kind: "management_surface", module_id: "managed-provider" } as const;

const tempDirs: string[] = [];
const daemons: FakeDaemon[] = [];

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (v: T) => void;
}
function deferred<T>(): Deferred<T> {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

interface FakeState {
  routeOpens: number;
  goodbyeChannels: number[];
  openedChannels: number[];
  /** When set, route.open handling awaits this before replying (race control). */
  routeOpenGate?: Promise<void>;
  /** When set, data-request handling awaits this before replying (drain control). */
  dataGate?: Promise<void>;
  holdRequests?: boolean;
  dataRequests?: number;
  lastDataRequest?: Frame;
  holdRouteOpenReplies?: boolean;
  heldRouteOpenReply?: Frame;
  requestWindow?: number;
  nextChannel?: number;
}

interface FakeDaemon {
  port: number;
  state: FakeState;
  stop(): Promise<void>;
  send(frame: Frame): Promise<void>;
  sendBytes(bytes: Uint8Array): Promise<void>;
}

afterEach(async () => {
  for (const daemon of daemons.splice(0)) await daemon.stop();
  for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function lifecyclePush(reason: string, channels?: number[]): Frame {
  return buildFrame(FrameType.Push, buildFlags(false, Priority.Interactive, false), 0, 0, 0n,
    encodeJson({ op: "route.closed", module_id: "aft", reason, ...(channels === undefined ? {} : { channels }) }));
}
function goodbye(channel: number): Frame {
  return buildFrame(FrameType.Goodbye, buildFlags(false, Priority.Interactive, false), channel, 1, 0n, new Uint8Array());
}

test("two routes to one module retain distinct reasons without changing retry kind", async () => {
  const { client, daemon } = await connectClient();
  try {
    daemon.state.holdRequests = true;
    const a = client.call("aft", "hold", {}, { identity: IDENTITY }).catch((err: unknown) => err);
    const b = client.call("aft", "hold", {}, { identity: { ...IDENTITY, session: "s2" } }).catch((err: unknown) => err);
    await waitFor(() => daemon.state.dataRequests === 2, "both requests received");
    const first = { channel: daemon.state.openedChannels[0]! };
    const second = { channel: daemon.state.openedChannels[1]! };
    await daemon.send(lifecyclePush("scope_ended", [first.channel]));
    await daemon.send(lifecyclePush("restart", [second.channel]));
    await daemon.send(goodbye(first.channel));
    await daemon.send(goodbye(second.channel));
    expect(await a).toMatchObject({ code: "route_closed", closeReason: "scope_ended" });
    expect(await b).toMatchObject({ code: "route_closed", closeReason: "restart" });
    expect(await a).toBeInstanceOf(SubcCallError);
    expect(await a).toMatchObject({ kind: "outcome_unknown" });
    expect(await b).toMatchObject({ kind: "outcome_unknown" });
  } finally { client.close(); }
});

test("legacy channel-less pushes fall back by module but explicit empty channels do not", async () => {
  const { client, daemon } = await connectClient();
  try {
    for (const legacy of [false, true]) {
      const handle = await client.routeOpen(TOOL_TARGET, IDENTITY);
      daemon.state.holdRequests = true;
      const before = daemon.state.dataRequests ?? 0;
      const pending = client.request(handle, {}).catch((err: unknown) => err);
      await waitFor(() => daemon.state.dataRequests === before + 1, "request received");
      await daemon.send(lifecyclePush("crash", legacy ? undefined : []));
      await daemon.send(goodbye(handle.channel));
      expect(await pending).toMatchObject({ closeReason: legacy ? "crash" : "unknown" });
    }
  } finally { client.close(); }
});

test("reused channel does not inherit its previous close reason", async () => {
  const { client, daemon } = await connectClient();
  try {
    const handle = await client.routeOpen(TOOL_TARGET, IDENTITY);
    daemon.state.holdRequests = true;
    const first = client.request(handle, {}).catch((err: unknown) => err);
    await waitFor(() => daemon.state.dataRequests === 1, "first request received");
    await daemon.send(lifecyclePush("scope_ended", [handle.channel]));
    await daemon.send(goodbye(handle.channel));
    expect(await first).toMatchObject({ closeReason: "scope_ended" });
    daemon.state.nextChannel = handle.channel;
    const reused = await client.routeOpen(TOOL_TARGET, IDENTITY);
    expect(reused.channel).toBe(handle.channel);
    const second = client.request(reused, {}).catch((err: unknown) => err);
    await waitFor(() => daemon.state.dataRequests === 2, "second request received");
    await daemon.send(goodbye(reused.channel));
    expect(await second).toMatchObject({ closeReason: "unknown" });
  } finally { client.close(); }
});

for (const reason of ["scope_ended", "scope_carrier_removed", "scope_delegation_changed", "scope_parent_ended"]) {
  test(`${reason} does not reopen a scoped managed route, including after reconnect`, async () => {
    const { client, daemon } = await connectClient();
    const scope = { owner: { kind: "reserved", module_id: "owner" } as const, ref: "session", scopeEpoch: 1 };
    try {
      daemon.state.holdRequests = true;
      const pending = client.call("aft", "hold", {}, { scope }).catch((err: unknown) => err);
      await waitFor(() => daemon.state.dataRequests === 1, "scoped request received");
      const channel = daemon.state.openedChannels[0]!;
      await daemon.send(lifecyclePush(reason, [channel]));
      await daemon.send(goodbye(channel));
      expect(await pending).toMatchObject({ code: "route_closed", closeReason: reason, kind: "outcome_unknown" });
      expect(await rejectionOf(client.call("aft", "echo", {}, { scope }))).toMatchObject({ code: "route_closed", closeReason: reason, kind: "terminal" });
      expect(daemon.state.routeOpens).toBe(1);
      daemon.state.holdRequests = false;
      // An unscoped call is unaffected, and triggers a real reconnect after EOF.
      const internals = client as unknown as { sock: { close(): void }; closedErr: Error | null };
      internals.sock.close();
      await waitFor(() => internals.closedErr !== null, "client observes connection loss");
      await client.call("aft", "echo", {});
      expect(daemon.state.routeOpens).toBe(2);
      expect(await rejectionOf(client.call("aft", "echo", {}, { scope }))).toMatchObject({ closeReason: reason });
      expect(daemon.state.routeOpens).toBe(2);
      // On the new connection the old channel number means another route, whose
      // close must not permit the ended scope again.
      await daemon.send(lifecyclePush("restart", [channel]));
      // This reply arrives after the push, so the push has been handled.
      await client.call("aft", "echo", {});
      expect(await rejectionOf(client.call("aft", "echo", {}, { scope }))).toMatchObject({ closeReason: reason });
    } finally { client.close(); }
  });
}

for (const [reason, closeReason] of [
  ["crash", "crash"],
  ["disable", "disable"],
  ["capability_denied", "capability_denied"],
  ["future_policy_reason", "unknown"],
] as const) {
  test(`${reason} fails in-flight work and lets a later managed call reopen`, async () => {
    const { client, daemon } = await connectClient();
    try {
      daemon.state.holdRequests = true;
      const pending = client.call("aft", "hold", {}).catch((err: unknown) => err);
      await waitFor(() => daemon.state.dataRequests === 1, "first request received");
      const channel = daemon.state.openedChannels[0]!;
      await daemon.send(lifecyclePush(reason, [channel]));
      await daemon.send(goodbye(channel));
      expect(await pending).toMatchObject({
        code: "route_closed",
        closeReason,
        kind: "outcome_unknown",
      });

      daemon.state.holdRequests = false;
      expect(await client.call<unknown>("aft", "echo", {})).toEqual({ method: "echo", params: {} });
      expect(daemon.state.routeOpens).toBe(2);
    } finally { client.close(); }
  });
}

test("restart close still permits a scoped managed reopen", async () => {
  const { client, daemon } = await connectClient();
  const scope = { owner: { kind: "reserved", module_id: "owner" } as const, ref: "session", scopeEpoch: 1 };
  try {
    daemon.state.holdRequests = true;
    const pending = client.call("aft", "hold", {}, { scope }).catch((err: unknown) => err);
    await waitFor(() => daemon.state.dataRequests === 1, "scoped request received");
    const channel = daemon.state.openedChannels[0]!;
    await daemon.send(lifecyclePush("restart", [channel]));
    await daemon.send(goodbye(channel));
    expect(await pending).toMatchObject({ closeReason: "restart" });
    daemon.state.holdRequests = false;
    expect(await client.call<unknown>("aft", "echo", {}, { scope })).toEqual({ method: "echo", params: {} });
    expect(daemon.state.routeOpens).toBe(2);
  } finally { client.close(); }
});

test("closeManagedRoute selects only the scoped identity tuple", async () => {
  const { client, daemon } = await connectClient();
  const scope = { owner: { kind: "reserved", module_id: "owner" } as const, ref: "session", scopeEpoch: 1 };
  try {
    await client.call("managed-provider", "echo", {});
    await client.call("managed-provider", "echo", {}, { scope });
    await client.closeManagedRoute(MGMT_TARGET, IDENTITY, { scope });
    await waitFor(() => daemon.state.goodbyeChannels.length === 1, "scoped close received");
    expect(daemon.state.goodbyeChannels).toEqual([daemon.state.openedChannels[1]!]);
    await client.call("managed-provider", "echo", {});
    expect(daemon.state.routeOpens).toBe(2);
    await client.call("managed-provider", "echo", {}, { scope });
    expect(daemon.state.routeOpens).toBe(3);
  } finally { client.close(); }
});

test("caller close and connection loss have SDK-side close reasons", async () => {
  for (const local of [true, false]) {
    const { client, daemon } = await connectClient();
    try {
      const handle = await client.routeOpen(TOOL_TARGET, IDENTITY);
      daemon.state.holdRequests = true;
      const pending = client.request(handle, {}).catch((err: unknown) => err);
      await waitFor(() => daemon.state.dataRequests === 1, "request received");
      if (local) await client.closeRoute(handle); else await daemon.stop();
      const err = await pending;
      expect(err).toBeInstanceOf(SubcError);
      expect(err).toMatchObject({ closeReason: local ? "closed_by_caller" : "connection_lost" });
    } finally { client.close(); }
  }
});

describe("SubcClient.closeRoute", () => {
  test("sends a route GOODBYE and drops the cache so the next call re-opens", async () => {
    const { client, daemon } = await connectClient();
    await client.call("managed-provider", "echo", { n: 1 });
    expect(daemon.state.routeOpens).toBe(1);
    const channel = daemon.state.openedChannels[0]!;

    await client.closeManagedRoute(MGMT_TARGET, IDENTITY);
    await waitFor(() => daemon.state.goodbyeChannels.includes(channel), "module GOODBYE for the closed route");

    // A later call for the SAME key opens a FRESH route — closeRoute is not a tombstone.
    await client.call("managed-provider", "echo", { n: 2 });
    expect(daemon.state.routeOpens).toBe(2);
    client.close();
  });

  test("is an idempotent no-op when the route was never opened (and when called twice)", async () => {
    const { client, daemon } = await connectClient();
    // Never opened.
    expect(await client.closeManagedRoute(MGMT_TARGET, IDENTITY)).toBeUndefined();
    expect(daemon.state.goodbyeChannels).toEqual([]);

    await client.call("managed-provider", "echo", { n: 1 });
    await client.closeManagedRoute(MGMT_TARGET, IDENTITY);
    await waitFor(() => daemon.state.goodbyeChannels.length >= 1, "the route GOODBYE (one-way, best-effort)");
    // Second close is a no-op (entry already gone) — must not throw or double-GOODBYE.
    expect(await client.closeManagedRoute(MGMT_TARGET, IDENTITY)).toBeUndefined();
    await new Promise((r) => setTimeout(r, 30)); // give a stray second GOODBYE a chance to (wrongly) arrive.
    expect(daemon.state.goodbyeChannels.length).toBe(1);
    client.close();
  });

  test("closeRouteChannel tears down a raw routeOpen'd channel (the tool-route path)", async () => {
    const { client, daemon } = await connectClient();
    const handle = await client.routeOpen(TOOL_TARGET, IDENTITY);
    await client.request(handle, { name: "status", arguments: {} });
    await client.closeRouteChannel(handle);
    await waitFor(() => daemon.state.goodbyeChannels.includes(handle.channel), "GOODBYE for the raw tool route");
    client.close();
  });

  test("closeRoute WINS a race against an in-flight route.open (the channel is GOODBYE'd, not installed)", async () => {
    const { client, daemon } = await connectClient();
    // Gate route.open so the open hangs while we close.
    const gate = deferred<void>();
    daemon.state.routeOpenGate = gate.promise;

    // Fire a call() — it triggers openCachedRoute -> route.open, which now hangs.
    const callPromise = client.call("managed-provider", "echo", { n: 1 }).then(
      () => "resolved",
      (err) => err,
    );
    await waitFor(() => daemon.state.routeOpens >= 1, "route.open to be in flight");

    // Close while the open is in flight: channel is null, so closeRoute flips the
    // tombstone + removes the entry; the racing open must discard its channel.
    await client.closeManagedRoute(MGMT_TARGET, IDENTITY);

    // Release the gated route.open: the open completes, sees the tombstone, GOODBYEs
    // the channel it opened, and fails the call as RouteClosed.
    gate.resolve();
    const outcome = await callPromise;
    expect(outcome).toMatchObject({ code: "route_closed" });

    // The raced-open channel was GOODBYE'd (not leaked), and a fresh call re-opens.
    const racedChannel = daemon.state.openedChannels[0]!;
    await waitFor(() => daemon.state.goodbyeChannels.includes(racedChannel), "GOODBYE for the raced-open channel");
    daemon.state.routeOpenGate = undefined;
    await client.call("managed-provider", "echo", { n: 2 });
    expect(daemon.state.routeOpens).toBe(2);
    client.close();
  });

  test("drain waits for an in-flight unary to settle before tearing the route down", async () => {
    const { client, daemon } = await connectClient();
    const handle = await client.routeOpen(TOOL_TARGET, IDENTITY);

    // Gate the data response so the unary stays in flight.
    const dataGate = deferred<void>();
    daemon.state.dataGate = dataGate.promise;
    const reqPromise = client.request(handle, { name: "slow", arguments: {} });
    await waitFor(() => daemon.state.openedChannels.includes(handle.channel), "route open");

    // closeRouteChannel({ drain: true }) must NOT resolve while the unary is unsettled.
    let closeResolved = false;
    const closePromise = client.closeRouteChannel(handle, { drain: true }).then(() => {
      closeResolved = true;
    });
    await new Promise((r) => setTimeout(r, 30));
    expect(closeResolved).toBe(false); // still draining the in-flight unary.

    // Release the data response: the unary settles, then drain completes + GOODBYE fires.
    dataGate.resolve();
    await reqPromise;
    await closePromise;
    expect(closeResolved).toBe(true);
    await waitFor(() => daemon.state.goodbyeChannels.includes(handle.channel), "GOODBYE after drain completes");
    client.close();
  });
});

describe("request Error frames", () => {
  for (const delivery of ["separate write", "coalesced with route.open", "split mid-header"] as const) {
    test(`request rejects with the daemon code within 1.5s: ${delivery}`, async () => {
      const { client, daemon } = await connectClient();
      let timer: ReturnType<typeof setTimeout> | undefined;
      try {
        daemon.state.holdRequests = true;
        const handle = await client.routeOpen(TOOL_TARGET, IDENTITY);
        // A request needs an already-open route. Hold a second open's reply so
        // it can legally share a write with the first route's request error.
        let anotherOpen: Promise<unknown> | undefined;
        if (delivery === "coalesced with route.open") {
          daemon.state.holdRouteOpenReplies = true;
          anotherOpen = client.routeOpen(TOOL_TARGET, IDENTITY).then(
            (opened) => ({ kind: "opened", channel: opened.channel }),
            (error: unknown) => ({ kind: "rejected", error }),
          );
          await waitFor(() => daemon.state.heldRouteOpenReply !== undefined, "held route.open reply");
        }

        let settled = false;
        const outcome = Promise.race([
          client.request(handle, { method: "reject_me" }).then(
            (value) => { settled = true; return { kind: "resolved", value } as const; },
            (error: unknown) => { settled = true; return { kind: "rejected", error } as const; },
          ),
          new Promise<{ kind: "timed_out" }>((resolve) => {
            timer = setTimeout(() => resolve({ kind: "timed_out" }), 1_500);
          }),
        ]);
        await waitFor(() => daemon.state.lastDataRequest !== undefined, "unary request received");
        const request = daemon.state.lastDataRequest!;
        const errorBody = { code: "invalid_request", message: "fake daemon rejected the request" };
        const errorFrame = buildFrame(
          FrameType.Error, buildFlags(false, Priority.Interactive, false),
          request.header.channel, request.header.epoch, request.header.corr, encodeJson(errorBody),
        );
        const bytes = encodeFrame(errorFrame);
        if (delivery === "coalesced with route.open") {
          await daemon.sendBytes(Buffer.concat([encodeFrame(daemon.state.heldRouteOpenReply!), bytes]));
        } else if (delivery === "split mid-header") {
          const split = Math.floor(HEADER_LEN / 2);
          await daemon.sendBytes(bytes.subarray(0, split));
          // Give the reader a turn with only a partial header available.
          await new Promise((resolve) => setTimeout(resolve, 20));
          expect(settled).toBe(false);
          await daemon.sendBytes(bytes.subarray(split));
        } else {
          await daemon.send(errorFrame);
        }

        const result = await outcome;
        expect(result).toMatchObject({ kind: "rejected", error: errorBody });
        if (result.kind !== "rejected") throw new Error(`unexpected request outcome: ${result.kind}`);
        expect(result.error).toBeInstanceOf(SubcError);
        if (anotherOpen) {
          expect(await anotherOpen).toEqual({ kind: "opened", channel: daemon.state.openedChannels[1] });
          expect(daemon.state.openedChannels[1]).not.toBe(handle.channel);
        }
      } finally {
        if (timer) clearTimeout(timer);
        client.close();
      }
    });
  }
});

const establishedRouteErrors = [
  ["stale_route_epoch", true],
  ["unknown_channel", true],
  ["no_grant", false],
] as const;

test("managed call classifies established-route ERROR", async () => {
  const { client, daemon } = await connectClient();
  daemon.state.holdRequests = true;
  try {
    let requests = 0;
    for (const [code, routeDead] of establishedRouteErrors) {
      const body = { code, message: "request rejected", detail: { operation: "call" } };
      const error = rejectionOf(client.call("aft", "hold", {}));
      for (let attempt = 0; attempt < (routeDead ? 2 : 1); attempt++) {
        requests++;
        await waitFor(() => daemon.state.dataRequests === requests, "call request received");
        const { channel, epoch, corr } = daemon.state.lastDataRequest!.header;
        const flags = buildFlags(false, Priority.Interactive, false) | (routeDead ? DAEMON_ORIGIN_FLAG : 0);
        await daemon.send(buildFrame(FrameType.Error, flags, channel, epoch, corr, encodeJson(body)));
      }
      const result = await error;
      if (!(result instanceof SubcCallError)) throw new Error(`unexpected call error: ${result}`);
      expect(result).toMatchObject({ kind: "terminal", code, detail: body.detail });
      expect(result.isRouteDead()).toBe(routeDead);
    }
  } finally { client.close(); }
});

describe("subscription ended", () => {
  async function subscribed(gated = false) {
    const { client, daemon } = await connectClient();
    daemon.state.holdRequests = true;
    if (gated) daemon.state.requestWindow = 1;
    const handle = await client.routeOpen(TOOL_TARGET, IDENTITY);
    const subscription = client.subscribe(handle, { watch: true }, () => {});
    await waitFor(() => daemon.state.lastDataRequest !== undefined, "watch request received");
    const request = daemon.state.lastDataRequest!;
    const terminal = (ty: FrameType, body: Uint8Array = new Uint8Array(), daemonOrigin = false) => buildFrame(
      ty, buildFlags(false, Priority.Interactive, false) | (daemonOrigin ? DAEMON_ORIGIN_FLAG : 0),
      request.header.channel, request.header.epoch, request.header.corr, body,
    );
    return { client, daemon, handle, subscription, terminal };
  }

  test("subscription ended preserves terminal Response bytes and closed still resolves", async () => {
    const { client, daemon, subscription, terminal } = await subscribed();
    try {
      const body = Uint8Array.from([0, 255, 128, 1, 10]);
      await daemon.send(terminal(FrameType.Response, body));
      expect(await subscription.closed).toBeUndefined();
      const end = await subscription.ended;
      expect(end.kind).toBe("response");
      if (end.kind !== "response") throw new Error(`unexpected end: ${end.kind}`);
      expect(Array.from(end.body)).toEqual(Array.from(body));
      subscription.unsubscribe();
      expect(await subscription.ended).toBe(end);
    } finally { client.close(); }
  });

  test("subscription ended distinguishes an empty Response from STREAM_END", async () => {
    const { client, daemon, subscription, terminal } = await subscribed();
    try {
      await daemon.send(terminal(FrameType.Response));
      expect(await subscription.ended).toEqual({ kind: "response", body: new Uint8Array() });
      expect(await subscription.closed).toBeUndefined();
    } finally { client.close(); }
  });

  test("subscription ended reports STREAM_END and closed still resolves", async () => {
    const { client, daemon, subscription, terminal } = await subscribed();
    try {
      await daemon.send(terminal(FrameType.StreamEnd));
      expect(await subscription.ended).toEqual({ kind: "stream_end" });
      expect(await subscription.closed).toBeUndefined();
    } finally { client.close(); }
  });

  test("subscription ended reports module ERROR code and detail without rejecting", async () => {
    const { client, daemon, subscription, terminal } = await subscribed();
    const closed = subscription.closed.catch((err: unknown) => err);
    try {
      const error = { code: "no_grant", message: "not accepted: no grant", detail: { capability: "watch" } };
      await daemon.send(terminal(FrameType.Error, encodeJson(error)));
      expect(await subscription.ended).toEqual({ kind: "error", ...error });
      expect(await closed).toBeInstanceOf(SubcError);
      expect(await closed).toMatchObject(error);
      subscription.unsubscribe();
      expect(await subscription.ended).toEqual({ kind: "error", ...error });
    } finally { client.close(); }
  });

  test("subscription classifies established-route ERROR", async () => {
    for (const gated of [false, true]) {
      for (const [code, routeDead] of establishedRouteErrors) {
        const { client, daemon, subscription, terminal } = await subscribed(gated);
        const closed = rejectionOf(subscription.closed);
        try {
          const body = { code, message: "request rejected", detail: { operation: "watch" } };
          await daemon.send(terminal(FrameType.Error, encodeJson(body), routeDead));
          const end = await subscription.ended;
          expect(end).toEqual({ kind: routeDead ? "route_dead" : "error", ...body });
          expect(isRouteDead(end)).toBe(routeDead);
          const error = await closed;
          if (!(error instanceof SubcError)) throw new Error(`unexpected subscription error: ${error}`);
          expect(error).toMatchObject(body);
          expect(error.isRouteDead()).toBe(routeDead);
        } finally { client.close(); }
      }
    }
  });

  test("subscription ended reports caller unsubscribe as cancelled and ignores a late terminal", async () => {
    const { client, daemon, subscription, terminal } = await subscribed();
    try {
      subscription.unsubscribe();
      subscription.unsubscribe();
      expect(await subscription.closed).toBeUndefined();
      expect(await subscription.ended).toEqual({ kind: "cancelled" });
      await daemon.send(terminal(FrameType.Response, encodeJson({ late: true })));
      expect(await subscription.ended).toEqual({ kind: "cancelled" });
    } finally { client.close(); }
  });

  test("subscription ended retains the route close reason", async () => {
    const { client, daemon, handle, subscription } = await subscribed();
    const closed = subscription.closed.catch((err: unknown) => err);
    try {
      await daemon.send(lifecyclePush("capability_denied", [handle.channel]));
      await daemon.send(goodbye(handle.channel));
      expect(await subscription.ended).toEqual({ kind: "route_closed", reason: "capability_denied" });
      expect(await closed).toMatchObject({ code: "route_closed", closeReason: "capability_denied" });
    } finally { client.close(); }
  });

  test("subscription ended reports a request that is too large to send", async () => {
    for (const gated of [false, true]) {
      const { client, daemon } = await connectClient();
      try {
        if (gated) daemon.state.requestWindow = 1;
        const handle = await client.routeOpen(TOOL_TARGET, IDENTITY);
        const subscription = client.subscribe(handle, new Uint8Array(MAX_FRAME_BODY_LEN + 1), () => {});
        expect(await rejectionOf(subscription.closed)).toMatchObject({ code: "frame_body_too_large" });
        const timer = new Promise<"still waiting">((resolve) => { setTimeout(() => resolve("still waiting"), 500); });
        expect(await Promise.race([subscription.ended, timer])).toMatchObject({ kind: "error", code: "frame_body_too_large" });
        subscription.unsubscribe();
        expect(client["pending"].size).toBe(0);
        // The next frame the service gets on the route is an ordinary request.
        expect(await client.request(handle, { n: 1 })).toEqual({ n: 1 });
        expect(daemon.state.dataRequests).toBe(1);
      } finally { client.close(); }
    }
  });

  test("subscription ended reports connection loss without rejecting", async () => {
    const { client, daemon, subscription } = await subscribed();
    const closed = subscription.closed.catch((err: unknown) => err);
    try {
      await daemon.stop();
      expect(await subscription.ended).toEqual({ kind: "connection_lost" });
      expect(await closed).toBeInstanceOf(Error);
    } finally { client.close(); }
  });
});

async function connectClient(): Promise<{ client: SubcClient; daemon: FakeDaemon }> {
  const daemon = await startFakeDaemon();
  const { connFile } = tempConnectionFile();
  writeConnectionFile(connFile, daemon.port);
  const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
  return { client, daemon };
}

async function startFakeDaemon(): Promise<FakeDaemon> {
  const state: FakeState = { routeOpens: 0, goodbyeChannels: [], openedChannels: [] };
  const sockets = new Set<Socket>();
  const server = createServer((socket) => {
    sockets.add(socket);
    socket.once("close", () => sockets.delete(socket));
    void handleConnection(socket, state).catch(() => socket.destroy());
  });
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const port = (server.address() as AddressInfo).port;
  let stopped = false;
  const daemon: FakeDaemon = {
    port,
    state,
    send: async (frame) => {
      await daemon.sendBytes(encodeFrame(frame));
    },
    sendBytes: async (bytes) => {
      for (const socket of sockets) await writeAll(socket, bytes, Date.now() + 2_000);
    },
    stop: async () => {
      if (stopped) return;
      stopped = true;
      for (const socket of sockets) socket.destroy();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    },
  };
  daemons.push(daemon);
  return daemon;
}

async function handleConnection(socket: Socket, state: FakeState): Promise<void> {
  const reader = new SocketReader(socket);
  const deadline = Date.now() + 5_000;
  await authenticate(reader, socket, deadline);
  state.nextChannel = 41;

  for (;;) {
    const frame = await readFrame(reader, deadline);
    if (frame.header.ty === FrameType.Goodbye) {
      state.goodbyeChannels.push(frame.header.channel);
      continue;
    }
    if (frame.header.ty !== FrameType.Request) continue;

    if (frame.header.channel === 0) {
      const request = parseJson(frame.body) as { op?: string };
      const describe = serverDescribeReply(frame);
      if (describe) {
        await writeFrame(socket, describe, deadline);
        continue;
      }
      if (request.op === "route.open") {
        state.routeOpens += 1;
        const channel = state.nextChannel!++;
        state.openedChannels.push(channel);
        if (state.routeOpenGate) await state.routeOpenGate;
        const reply = responseFrame(frame, {
          op: "route.open", route_channel: channel, route_epoch: 1, request_window: state.requestWindow,
        });
        if (state.holdRouteOpenReplies) state.heldRouteOpenReply = reply;
        else await writeFrame(socket, reply, deadline);
      }
      continue;
    }

    state.dataRequests = (state.dataRequests ?? 0) + 1;
    state.lastDataRequest = frame;
    if (state.holdRequests) continue;
    // Data request on a route channel: echo it back (after the optional drain gate).
    if (state.dataGate) await state.dataGate;
    await writeFrame(socket, responseFrame(frame, parseJson(frame.body)), deadline);
  }
}

function responseFrame(request: Frame, body: unknown): Frame {
  return buildFrame(FrameType.Response, buildFlags(false, Priority.Interactive, false), request.header.channel, request.header.epoch, request.header.corr, encodeJson(body));
}

async function authenticate(reader: SocketReader, socket: Socket, deadline: number): Promise<void> {
  const hello = await readAuthMessage<{ client_nonce: number[]; role: string }>(reader, deadline);
  const clientNonce = Uint8Array.from(hello.client_nonce);
  const serverProof = computeProof(KEY, SERVER_PROOF_DOMAIN, clientNonce, SERVER_NONCE, DAEMON_ID);
  await writeAuthMessage(
    socket,
    {
      daemon_id: Array.from(DAEMON_ID),
      server_nonce: Array.from(SERVER_NONCE),
      daemon_ver: "fake-subc",
      server_proof: Array.from(serverProof),
    },
    deadline,
  );
  const auth = await readAuthMessage<{ client_auth: number[] }>(reader, deadline);
  const expected = computeProof(KEY, CLIENT_AUTH_DOMAIN, clientNonce, SERVER_NONCE, DAEMON_ID);
  expect(Buffer.from(auth.client_auth).equals(Buffer.from(expected))).toBe(true);
}

async function readAuthMessage<T>(reader: SocketReader, deadline: number): Promise<T> {
  const lenBytes = await reader.readExact(4, deadline);
  const len = new DataView(lenBytes.buffer, lenBytes.byteOffset, 4).getUint32(0, true);
  const body = len === 0 ? new Uint8Array(0) : await reader.readExact(len, deadline);
  return JSON.parse(Buffer.from(body).toString("utf8")) as T;
}

async function writeAuthMessage(socket: Socket, value: unknown, deadline: number): Promise<void> {
  const body = Buffer.from(JSON.stringify(value), "utf8");
  const len = new Uint8Array(4);
  new DataView(len.buffer).setUint32(0, body.length, true);
  await writeAll(socket, len, deadline);
  await writeAll(socket, body, deadline);
}

async function readFrame(reader: SocketReader, deadline: number): Promise<Frame> {
  const header = decodeHeader(await reader.readExact(HEADER_LEN, deadline));
  const body = header.len === 0 ? new Uint8Array(0) : await reader.readExact(header.len, deadline);
  return { header, body };
}

async function writeFrame(socket: Socket, frame: Frame, deadline: number): Promise<void> {
  await writeAll(socket, encodeFrame(frame), deadline);
}

function encodeJson(value: unknown): Uint8Array {
  return new Uint8Array(Buffer.from(JSON.stringify(value), "utf8"));
}

function parseJson(body: Uint8Array): unknown {
  return JSON.parse(Buffer.from(body).toString("utf8"));
}

async function writeAll(socket: Socket, bytes: Uint8Array, deadline: number): Promise<void> {
  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("timed out writing fake daemon bytes")), Math.max(0, deadline - Date.now()));
    socket.write(Buffer.from(bytes), (err) => {
      clearTimeout(timer);
      if (err) reject(err);
      else resolve();
    });
  });
}

interface Waiter {
  need: number;
  resolve: (bytes: Uint8Array) => void;
  reject: (err: Error) => void;
  timer: ReturnType<typeof setTimeout> | null;
}

class SocketReader {
  private chunks: Buffer[] = [];
  private buffered = 0;
  private waiter: Waiter | null = null;
  private closedErr: Error | null = null;

  constructor(socket: Socket) {
    socket.on("data", (chunk: Buffer) => {
      this.chunks.push(chunk);
      this.buffered += chunk.length;
      this.tryServe();
    });
    const fail = (err: Error) => {
      if (!this.closedErr) this.closedErr = err;
      this.tryServe();
    };
    socket.on("error", (err) => fail(err instanceof Error ? err : new Error(String(err))));
    socket.on("end", () => fail(new Error("fake daemon socket ended")));
    socket.on("close", () => fail(new Error("fake daemon socket closed")));
  }

  readExact(n: number, deadline: number): Promise<Uint8Array> {
    if (this.waiter) return Promise.reject(new Error("concurrent readExact is not supported"));
    if (n === 0) return Promise.resolve(new Uint8Array(0));
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.waiter = null;
        reject(new Error(`timed out waiting for ${n} fake daemon bytes`));
      }, Math.max(0, deadline - Date.now()));
      this.waiter = { need: n, resolve, reject, timer };
      this.tryServe();
    });
  }

  private tryServe(): void {
    const waiter = this.waiter;
    if (!waiter) return;
    if (this.buffered >= waiter.need) {
      const out = this.take(waiter.need);
      this.waiter = null;
      if (waiter.timer) clearTimeout(waiter.timer);
      waiter.resolve(out);
      return;
    }
    if (this.closedErr) {
      this.waiter = null;
      if (waiter.timer) clearTimeout(waiter.timer);
      waiter.reject(this.closedErr);
    }
  }

  private take(n: number): Uint8Array {
    const out = Buffer.allocUnsafe(n);
    let off = 0;
    while (off < n) {
      const head = this.chunks[0]!;
      const want = n - off;
      if (head.length <= want) {
        head.copy(out, off);
        off += head.length;
        this.chunks.shift();
      } else {
        head.copy(out, off, 0, want);
        this.chunks[0] = head.subarray(want);
        off += want;
      }
    }
    this.buffered -= n;
    return out;
  }
}

function tempConnectionFile(): { dir: string; connFile: string } {
  const dir = mkdtempSync(join(tmpdir(), "subc-close-route-"));
  tempDirs.push(dir);
  return { dir, connFile: join(dir, "subc-connection.json") };
}

function writeConnectionFile(path: string, port: number): void {
  writeFileSync(
    path,
    JSON.stringify({
      schema: 1,
      endpoints: [{ host: "127.0.0.1", port }],
      key: Array.from(KEY),
      daemon_id: Array.from(DAEMON_ID),
      pid: process.pid,
      daemon_ver: "fake-subc",
    }),
    { mode: 0o600 },
  );
  chmodSync(path, 0o600);
}

async function waitFor(predicate: () => boolean, label: string): Promise<void> {
  const deadline = Date.now() + 2_000;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  throw new Error(`timed out waiting for ${label}`);
}
import { serverDescribeReply } from "./control-fixture.js";
