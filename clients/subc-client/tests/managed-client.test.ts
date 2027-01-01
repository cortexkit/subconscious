import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { createServer, type AddressInfo, type Server, type Socket } from "node:net";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  buildFlags,
  buildFrame,
  CLIENT_AUTH_DOMAIN,
  computeProof,
  decodeHeader,
  encodeFrame,
  FrameType,
  HEADER_LEN,
  Priority,
  ReverseRequestRegistry,
  SERVER_PROOF_DOMAIN,
  SUBSCRIPTION_FLAG,
  SocketClosedError,
  SubcCallError,
  DaemonUnavailableError,
  DAEMON_ORIGIN_FLAG,
  SubcClient,
  type BindIdentity,
  type ConnectOptions,
  type CatalogEntry,
  type CatalogEventDeclaration,
  type Frame,
  type ManifestProvenance,
  type RouteScope,
} from "../src/index.js";
import { DEFAULT_REQUEST_TIMEOUT_MS } from "../src/client.js";
import { SocketReader, writeAll } from "./fake-daemon-socket.js";
import { rejectionOf } from "./settle.js";
import { deferred } from "./upgrade-peer.js";

const KEY = Uint8Array.from(Array(32).fill(0x4c));
const DAEMON_ID = Uint8Array.from(Array(16).fill(0x7d));
const SERVER_NONCE = Uint8Array.from(Array.from({ length: 32 }, (_, i) => 0xa0 + i));
const IDENTITY: BindIdentity = { project_root: "/tmp/subc-client-test", harness: "bun", session: "managed" };
const BACKOFF = { baseMs: 5, capMs: 10, maxAttempts: 4 };
const DAEMON_UNAVAILABLE_MESSAGE = "CortexKit isn't answering on this computer. This tool call was not sent. Try again once later; CortexKit may still be starting. If it still doesn't answer, ask the person using this computer to check it with `ck doctor`.";

const tempDirs: string[] = [];
const daemons: FakeDaemon[] = [];

// Let restart tests spend time in retry pauses without sleeping in real time.
function fakeClock() {
  let t = 0;
  const sleeps: number[] = [];
  return {
    now: () => t,
    sleep: async (ms: number) => {
      sleeps.push(ms);
      t += ms;
    },
    sleeps,
  };
}

function goodbyeClock() {
  let now = 0;
  const entered = deferred<number>();
  const released = deferred<void>();
  return {
    now: () => now,
    entered: entered.promise,
    sleep: (ms: number) => {
      entered.resolve(ms);
      return released.promise;
    },
    expire: () => { now += 250; released.resolve(); },
  };
}

interface FakeStats {
  routeOpens: number;
  dataRequests: number;
  dataBodies: unknown[];
  dataFlags: number[];
  reverseReplies: Frame[];
  requestFrames: { channel: number; controlOp?: string }[];
  // The capability that each catalog.list asked for, in order.
  catalogProvides: unknown[];
  // The consumer_identity sent on each route.open, in order (undefined when absent),
  // so a test can assert the principal survives a reconnect reopen.
  routeOpenConsumerIdentities: (unknown | undefined)[];
  routeOpenBodies: Buffer[];
  // Count of accepted TCP connections — a test asserts a healthy-socket deadline
  // does NOT trigger a reconnect (count stays 1).
  connections: number;
  closedConnections: number;
  // Channel-0 Pings received, so a test can prove that the client checked the link.
  pings: number;
  // Channels the client closed with GOODBYE, in order.
  goodbyes: number[];
}

interface FakeDaemonOptions {
  stats: FakeStats;
  listenPath?: string;
  silentHandshake?: boolean;
  // Daemon-side HMAC key — a daemon started with a different key models the
  // key rotation that happens on every real daemon restart.
  key?: Uint8Array;
  daemonId?: Uint8Array;
  // "delay-body": reply with the frame HEADER immediately, then the body after
  //   `delayBodyMs` — so the client's read loop is mid-frame (bytes present) when a
  //   short request deadline fires, deterministically exercising timeout arbitration.
  // "silent-hold": accept the data request and never reply, keeping the socket
  //   healthy — a genuine deadline with no drop. (The fake still answers Pings,
  //   like the real daemon: the liveness probe must EXONERATE this socket.)
  // "half-open": accept the FIRST data request then go deaf — never answer
  //   anything again on that connection, Pings included, while keeping TCP
  //   open. The post-sleep/wake peer-vanished shape: the liveness probe must
  //   CONVICT it. Later connections serve normally so recovery is provable.
  // "unknown-channel-once": reject the FIRST data request with the daemon
  //   router's unknown_channel ERROR (a stale bind after a module restart), then
  //   serve subsequent requests normally — the re-opened route works.
  // "module-reloading-once": reject the FIRST data request with the daemon's
  //   drain refusal (module_reloading), refuse the next two route.opens with
  //   module_reloading while the module "restarts", then serve normally.
  // "module-reloading-always": reject EVERY data request with module_reloading.
  dataMode?: "echo" | "drop" | "error" | "delay-body" | "silent-hold" | "half-open" | "unknown-channel-once" | "unknown-channel-always" | "stale-epoch-once" | "module-reloading-once" | "module-reloading-always";
  delayBodyMs?: number;
  routeOpenError?: { code: string; message: string };
  // Refuse this module on every connection at or after the selected connection;
  // unlike fail-first, a refused identity never becomes healthy by attempt count.
  routeOpenRefuseModule?: {
    module_id: string;
    code: string;
    message: string;
    refuseFromConnection?: number;
  };
  // Drop the transport while opening this module, so reconnect tests can prove a
  // dead socket remains connection-wide rather than looking like a route refusal.
  routeOpenDropModule?: { module_id: string; dropFromConnection?: number };
  // Reject the first N route.open requests with this code (a booting-target
  // simulation), then serve subsequent ones normally.
  routeOpenFailFirst?: { count: number; code: string; message: string; detail?: unknown };
  // Take over every route.open answer. The hook is not awaited: it answers
  // through `answer` whenever it likes (no argument accepts the open, an error
  // body refuses it), so a test can hold opens outstanding or script refusals
  // against a fake clock.
  onRouteOpen?: (
    moduleId: string | undefined,
    answer: (error?: { code: string; message: string; detail?: unknown }) => Promise<void>,
  ) => void;
  // This connection goes deaf at its first route.open, as "half-open" does at the
  // first data request. Later connections serve normally.
  deafAtRouteOpenOnConnection?: number;
  // The same, at the first catalog.watch.
  deafAtWatchOnConnection?: number;
  // The same, at the first server.describe.
  deafAtDescribeOnConnection?: number;
  // Leave every server.describe to the test, which answers through `answer`.
  onDescribe?: (answer: () => Promise<void>) => void;
  closeAfterDataResponses?: number;
  // Before answering catalog.list, emit daemon-originated channel-0 control
  // pushes: first a well-formed route.closing, then one with an UNPARSEABLE
  // body. Models the #31 push family arriving interleaved with control traffic,
  // including the garbage arm the MUST-ignore clause exists for.
  controlPushesBeforeCatalogList?: boolean;
  // Accept catalog.list and never answer it (keep reading). Models a daemon whose
  // connection loop is still working on it — the case where OUR ping going
  // unanswered is explained by OUR own in-flight control op.
  holdCatalogList?: boolean;
  catalogModules?: CatalogEntry[];
  // Answer as a current service does: with these members, and narrowed by `provides`.
  catalogReply?: { generation: number; catalog_complete?: boolean };
  onHeldData?: (reply: () => Promise<void>) => void;
  onData?: (request: Frame, send: (frame: Frame) => Promise<void>) => Promise<void>;
  reuseRouteChannel?: boolean;
  // Ask this during the given data request of a connection, the first by default.
  // Without a `corr`, the question has the same number as that data request.
  reverseRequest?: { body: Uint8Array; corr?: bigint; atDataRequest?: number };
  // Called once the question is sent. `withdraw` takes it back with a Cancel.
  onReverseRequest?: (withdraw: () => Promise<void>) => void;
  // Grant this request window with every route.open.
  requestWindow?: number;
}

interface FakeDaemon {
  port: number;
  stop(): Promise<void>;
}

function newStats(): FakeStats {
  return {
    routeOpens: 0,
    dataRequests: 0,
    dataBodies: [],
    dataFlags: [],
    reverseReplies: [],
    requestFrames: [],
    catalogProvides: [],
    routeOpenConsumerIdentities: [],
    routeOpenBodies: [],
    connections: 0,
    closedConnections: 0,
    pings: 0,
    goodbyes: [],
  };
}

afterEach(async () => {
  for (const daemon of daemons.splice(0)) await daemon.stop();
  for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function localAddress(dir: string, name: string): string {
  return process.platform === "win32"
    ? `\\\\.\\pipe\\subc-sdk-${process.pid}-${name}-${Math.random().toString(16).slice(2)}`
    : join(dir, `${name}.sock`);
}

function publishLocal(connFile: string, port: number, address?: string): void {
  writeConnectionFile(connFile, port);
  if (address === undefined) return;
  const record = JSON.parse(readFileSync(connFile, "utf8"));
  record.local_endpoint = process.platform === "win32"
    ? { kind: "pipe", name: address }
    : { kind: "unix", path: address };
  writeFileSync(connFile, JSON.stringify(record), { mode: 0o600 });
}

describe("local transport", () => {
  test("default transport stays TCP even with local metadata", async () => {
    const { dir, connFile } = tempConnectionFile();
    const stats = newStats();
    const tcp = await startFakeDaemon({ stats });
    publishLocal(connFile, tcp.port, localAddress(dir, "unreachable"));
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      expect(await client.call<unknown>("local-test", "echo", { n: 1 })).toEqual({ method: "echo", params: { n: 1 } });
      expect(stats.connections).toBe(1);
    } finally { client.close(); }
  });

  test("local reconnect rereads the endpoint and never attempts TCP", async () => {
    const { dir, connFile } = tempConnectionFile();
    const tcpStats = newStats();
    const tcp = await startFakeDaemon({ stats: tcpStats });
    const firstStats = newStats();
    const oldAddress = localAddress(dir, "first");
    await startFakeDaemon({ stats: firstStats, listenPath: oldAddress, closeAfterDataResponses: 1 });
    publishLocal(connFile, tcp.port, oldAddress);
    const nextAddress = localAddress(dir, "next");
    const sleeps: number[] = [];
    const client = await SubcClient.connect({ connectionFile: connFile, transport: "local", identity: IDENTITY, reconnectBackoff: BACKOFF,
      sleep: async (ms) => {
        sleeps.push(ms);
        publishLocal(connFile, tcp.port, nextAddress);
      } });
    try {
      expect(await client.call<unknown>("local-test", "echo", { n: 1 })).toEqual({ method: "echo", params: { n: 1 } });
      await waitFor(() => clientClosedErr(client) !== null, "local connection to close");
      const nextStats = newStats();
      await startFakeDaemon({ stats: nextStats, listenPath: nextAddress });
      // ENOENT is transient in the TypeScript SDK. Rotate the file during the
      // backoff to prove every attempt reads it, not only the first reconnect.
      publishLocal(connFile, tcp.port, localAddress(dir, "unreachable"));
      expect(await client.call<unknown>("local-test", "echo", { n: 2 })).toEqual({ method: "echo", params: { n: 2 } });
      expect(sleeps).toEqual([BACKOFF.baseMs]);
      expect(firstStats.connections).toBe(1);
      expect(nextStats.connections).toBe(1);
      expect(tcpStats.connections).toBe(0);
    } finally { client.close(); }
  });

  for (const missing of [true, false]) {
    test(`local ${missing ? "absent key" : "connect error"} is preserved on initial open and reconnect`, async () => {
      const { dir, connFile } = tempConnectionFile();
      const tcpStats = newStats();
      const tcp = await startFakeDaemon({ stats: tcpStats });
      const unreachable = localAddress(dir, "unreachable");
      const checkError = (error: unknown) => {
        if (missing) {
          expect(error).toMatchObject({ code: "local_endpoint_absent" });
        } else {
          expect(error).toBeInstanceOf(DaemonUnavailableError);
          expect(error).toMatchObject({ code: "ENOENT", cause: { code: "ENOENT", address: unreachable } });
        }
      };
      publishLocal(connFile, tcp.port, missing ? undefined : unreachable);
      checkError(await rejectionOf(SubcClient.connect({ connectionFile: connFile, transport: "local" })));
      const address = localAddress(dir, "working");
      await startFakeDaemon({ stats: newStats(), listenPath: address, closeAfterDataResponses: 1 });
      publishLocal(connFile, tcp.port, address);
      const client = await SubcClient.connect({ connectionFile: connFile, transport: "local", identity: IDENTITY,
        reconnectBackoff: { ...BACKOFF, maxAttempts: 2 }, sleep: async () => {} });
      try {
        await client.call("local-test", "echo", {});
        await waitFor(() => clientClosedErr(client) !== null, "local connection to close");
        publishLocal(connFile, tcp.port, missing ? undefined : unreachable);
        checkError(await rejectionOf(client.call("local-test", "echo", {})));
        expect(tcpStats.connections).toBe(0);
      } finally { client.close(); }
    });
  }
});

describe("daemon unavailable", () => {
  test("missing connection file requires user action and preserves the cause", async () => {
    const { connFile } = tempConnectionFile();
    const error = await SubcClient.connect({ connectionFile: connFile }).catch((err: unknown) => err);
    expect(error).toBeInstanceOf(DaemonUnavailableError);
    expect(error).toMatchObject({
      kind: "not_sent",
      recovery: "user_action_required",
      code: "ENOENT",
      message: DAEMON_UNAVAILABLE_MESSAGE,
      cause: { code: "ENOENT", path: connFile },
    });
  });

  test("refused port requires user action and preserves the cause", async () => {
    const { connFile } = tempConnectionFile();
    writeConnectionFile(connFile, await closedPort());
    const error = await SubcClient.connect({ connectionFile: connFile }).catch((err: unknown) => err);
    expect(error).toBeInstanceOf(DaemonUnavailableError);
    expect(error).toMatchObject({
      kind: "not_sent",
      recovery: "user_action_required",
      code: "ECONNREFUSED",
      message: DAEMON_UNAVAILABLE_MESSAGE,
      cause: { code: "ECONNREFUSED" },
    });
  });
});

describe("managed calls across a service restart", () => {
  const target = { kind: "management_surface", module_id: "m" } as const;
  const unclaimed = { consumerIdentity: null };

  async function disconnected(options: Partial<ConnectOptions> = {}) {
    const { connFile } = tempConnectionFile();
    const first = await startFakeDaemon({ stats: newStats() });
    writeConnectionFile(connFile, first.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, ...options });
    await first.stop();
    await waitFor(() => clientClosedErr(client) !== null, "the first daemon to disconnect");
    rmSync(connFile);
    return { client, connFile };
  }

  function holdRetry() {
    let resume: (() => void) | undefined;
    return {
      sleep: () => new Promise<void>((resolve) => { resume = resolve; }),
      paused: () => waitFor(() => resume !== undefined, "reconnect to pause between attempts"),
      resume: () => resume?.(),
    };
  }

  test("a refused request does not reconnect after the replacement route opens but its resend cannot be queued", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const first = await startFakeDaemon({ stats, dataMode: "unknown-channel-once" });
    const nextStats = newStats();
    const next = await startFakeDaemon({ stats: nextStats });
    writeConnectionFile(connFile, first.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    const send = client["managedRequest"].bind(client);
    let attempts = 0;
    client["managedRequest"] = async (...args) => {
      // Drop after route.open succeeded but before the client can queue the resend.
      if (++attempts === 2) {
        writeConnectionFile(connFile, next.port);
        await first.stop();
        await waitFor(() => clientClosedErr(client) !== null, "the replacement route's connection to drop");
      }
      return send(...args);
    };
    try {
      const error = await rejectionOf(client.call("m", "change", {}));
      expect(error).toMatchObject({ kind: "not_sent" });
      expect(stats.routeOpens).toBe(2);
      expect(stats.dataRequests).toBe(1);
      expect(nextStats.connections).toBe(0);
    } finally { client.close(); }
  });

  test("a refused request does not reconnect if the connection drops while reopening its route", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const nextStats = newStats();
    const next = await startFakeDaemon({ stats: nextStats });
    const first = await startFakeDaemon({ stats, dataMode: "unknown-channel-once", onRouteOpen: (_moduleId, answer) => {
      if (stats.routeOpens === 1) void answer();
      else {
        writeConnectionFile(connFile, next.port);
        void first.stop();
      }
    } });
    writeConnectionFile(connFile, first.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      const error = await rejectionOf(client.call("m", "change", {}));
      expect(error).toMatchObject({ kind: "not_sent" });
      expect(stats.routeOpens).toBe(2);
      expect(stats.dataRequests).toBe(1);
      expect(nextStats.connections).toBe(0);
    } finally { client.close(); }
  });

  test("waits through the restart and rereads the new connection file for both callers", async () => {
    const clock = fakeClock();
    const stats = newStats();
    const next = await startFakeDaemon({ stats });
    const { client, connFile } = await disconnected({ now: clock.now, sleep: async (ms) => {
      await clock.sleep(ms);
      if (clock.now() >= 58_000) writeConnectionFile(connFile, next.port);
    } });
    try {
      expect(await Promise.all([client.call("m", "first", {}), client.call("m", "second", {})])).toEqual([
        { method: "first", params: {} }, { method: "second", params: {} },
      ]);
      expect(clock.now()).toBeGreaterThanOrEqual(58_000);
      expect(clock.now()).toBeLessThan(59_000);
      expect(Math.max(...clock.sleeps)).toBeLessThan(1_000);
      expect(stats.connections).toBe(1);
      expect(stats.routeOpens).toBe(1);
    } finally { client.close(); }
  });

  test("only the caller whose two-second deadline elapsed stops waiting", async () => {
    const clock = fakeClock();
    const stats = newStats();
    const next = await startFakeDaemon({ stats });
    const { client, connFile } = await disconnected({ now: clock.now, sleep: async (ms) => {
      await clock.sleep(ms);
      if (clock.now() >= 5_000) writeConnectionFile(connFile, next.port);
    } });
    try {
      const short = rejectionOf(client.call("m", "short", {}, { timeoutMs: 2_000 }));
      const patient = client.call("m", "patient", {});
      expect(await short).toMatchObject({ kind: "not_sent", code: "request_deadline", message: DAEMON_UNAVAILABLE_MESSAGE });
      expect(clock.now()).toBe(2_000);
      expect(await patient).toEqual({ method: "patient", params: {} });
      expect(stats.dataRequests).toBe(1);
    } finally { client.close(); }
  });

  test("reports a minute only after spending the default reconnect budget", async () => {
    const clock = fakeClock();
    const { client } = await disconnected({ now: clock.now, sleep: clock.sleep });
    try {
      const error = await rejectionOf(client.call("m", "echo", {}));
      expect(clock.now()).toBe(60_000);
      expect(error).toBeInstanceOf(DaemonUnavailableError);
      expect(error).toMatchObject({ kind: "not_sent", code: "ENOENT", recovery: "user_action_required" });
      expect((error as Error).message).toContain("hasn't answered on this computer for a minute");
      expect((error as Error).message).toContain("This tool call was not sent. Try again once later");
      expect((error as Error).message).toContain("`ck doctor`");
    } finally { client.close(); }
  });

  test("aborting one caller settles it before the next retry without stopping the others", async () => {
    let resume: (() => void) | undefined;
    const { client, connFile } = await disconnected({ sleep: () => new Promise<void>((resolve) => { resume = resolve; }) });
    const abort = new AbortController();
    const stats = newStats();
    const next = await startFakeDaemon({ stats });
    try {
      const stopped = rejectionOf(client.call("m", "aborted", {}, { signal: abort.signal }));
      const patient = client.call("m", "patient", {});
      await waitFor(() => resume !== undefined, "reconnect to pause between attempts");
      abort.abort();
      expect(await stopped).toMatchObject({ kind: "not_sent", message: expect.stringContaining("aborted") });
      writeConnectionFile(connFile, next.port);
      resume!();
      expect(await patient).toEqual({ method: "patient", params: {} });
      expect(stats.connections).toBe(1);
      expect(stats.dataRequests).toBe(1);
    } finally { client.close(); resume?.(); }
  });

  test("aborting the last caller stops reconnect attempts even if a daemon becomes available", async () => {
    const retry = holdRetry();
    const { client, connFile } = await disconnected({ sleep: retry.sleep });
    const stats = newStats();
    const next = await startFakeDaemon({ stats });
    const abort = new AbortController();
    try {
      const call = rejectionOf(client.call("m", "change", {}, { signal: abort.signal }));
      await retry.paused();
      abort.abort();
      const error = await call;
      expect(error).toMatchObject({ kind: "not_sent" });
      expect((error as Error).message).toContain("aborted");
      writeConnectionFile(connFile, next.port);
      retry.resume();
      await waitFor(() => client["reconnecting"] === null, "reconnect to finish");
      expect(stats.connections).toBe(0);
    } finally { client.close(); retry.resume(); }
  });

  test("closing a managed route during a reconnect pause prevents it from opening after restart", async () => {
    const retry = holdRetry();
    const { client, connFile } = await disconnected({ sleep: retry.sleep });
    const stats = newStats();
    const next = await startFakeDaemon({ stats });
    try {
      const call = rejectionOf(client.call("m", "change", {}, unclaimed));
      await retry.paused();
      await client.closeManagedRoute(target, IDENTITY, unclaimed);
      writeConnectionFile(connFile, next.port);
      retry.resume();
      expect(await call).toMatchObject({ kind: "not_sent", code: "route_closed" });
      expect(stats.connections).toBe(1);
      expect(stats.routeOpens).toBe(0);
      expect(stats.dataRequests).toBe(0);
    } finally { client.close(); retry.resume(); }
  });

  test("the request timer after reconnect uses only the unspent part of the call timeout", async () => {
    const clock = fakeClock();
    const stats = newStats();
    const next = await startFakeDaemon({ stats });
    const { client, connFile } = await disconnected({
      now: clock.now,
      reconnectBackoff: { baseMs: 2_000, capMs: 2_000, maxAttempts: 2 },
      sleep: async (ms) => {
        await clock.sleep(ms);
        writeConnectionFile(connFile, next.port);
      },
    });
    const arm = client["armRequestTimeout"].bind(client);
    const requestTimers: number[] = [];
    client["armRequestTimeout"] = (...args) => {
      const [, , channel, , ms] = args;
      if (channel !== 0) requestTimers.push(ms);
      arm(...args);
    };
    try {
      expect(await client.call<unknown>("m", "echo", {}, { timeoutMs: 5_000 })).toEqual({ method: "echo", params: {} });
      expect(clock.sleeps).toEqual([2_000]);
      expect(requestTimers).toEqual([3_000]);
    } finally { client.close(); }
  });

  test("a waiting managed route is still closable after the old connection is cleared a second time", async () => {
    const { client, connFile } = await disconnected();
    const stats = newStats();
    const next = await startFakeDaemon({ stats });
    writeConnectionFile(connFile, next.port);
    const replace = client["replaceConnection"].bind(client);
    let closing: Promise<void> | undefined;
    client["replaceConnection"] = (opened) => {
      replace(opened);
      // Replacement clears the old connection again. Close the route after that
      // cleanup but before its waiting caller resumes on the new connection.
      closing = client.closeManagedRoute(target, IDENTITY, unclaimed);
    };
    try {
      expect(await rejectionOf(client.call("m", "change", {}, unclaimed)))
        .toMatchObject({ kind: "not_sent", code: "route_closed" });
      expect(closing).toBeDefined();
      await closing;
      expect(stats.connections).toBe(1);
      expect(stats.routeOpens).toBe(0);
      expect(stats.dataRequests).toBe(0);
    } finally { client.close(); }
  });

  test("a call starts a full new wait after the background attempts give up", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const first = await startFakeDaemon({ stats, onHeldData: () => { rmSync(connFile); void first.stop(); } });
    writeConnectionFile(connFile, first.port);
    const clock = fakeClock();
    const nextStats = newStats();
    const next = await startFakeDaemon({ stats: nextStats });
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, now: clock.now,
      sleep: async (ms) => {
        await clock.sleep(ms);
        if (clock.now() >= 61_000) writeConnectionFile(connFile, next.port);
      } });
    try {
      expect(await rejectionOf(client.call("m", "hold", {}))).toMatchObject({ kind: "outcome_unknown" });
      await waitFor(() => (client as unknown as { reconnecting: unknown }).reconnecting === null, "background reconnect to give up");
      expect(clock.sleeps).toEqual([100, 200, 400, 800, 1_600]);
      expect(await client.call<unknown>("m", "fresh", {})).toEqual({ method: "fresh", params: {} });
      expect(clock.sleeps[5]).toBe(100);
      expect(stats.dataRequests).toBe(1);
      expect(nextStats.dataBodies).toEqual([{ method: "fresh", params: {} }]);
    } finally { client.close(); }
  });

  test("close clears the real retry pause and both callers' deadline timers", async () => {
    const pause = 42_123;
    const { client } = await disconnected({ reconnectBackoff: { baseMs: pause, capMs: pause, maxAttempts: 2 } });
    const set = spyOn(globalThis, "setTimeout");
    const clear = spyOn(globalThis, "clearTimeout");
    try {
      const first = rejectionOf(client.call("m", "first", {}, { timeoutMs: 50_000 }));
      const second = rejectionOf(client.call("m", "second", {}, { timeoutMs: 55_000 }));
      await waitFor(() => set.mock.calls.some(([, ms]) => ms === pause), "real reconnect pause to be scheduled");
      client.close();
      for (const result of await Promise.all([first, second])) {
        expect(result).toBeInstanceOf(SubcCallError);
        expect((result as Error).message).toContain("closed");
      }
      const timers = set.mock.calls.flatMap(([, ms], i) =>
        ms !== undefined && ms >= pause ? [{ ms, handle: set.mock.results[i]?.value }] : []);
      expect(timers.some(({ ms }) => ms === pause)).toBe(true);
      expect(timers.some(({ ms }) => ms > pause && ms <= 50_000)).toBe(true);
      expect(timers.some(({ ms }) => ms > 50_000 && ms <= 55_000)).toBe(true);
      const cleared = clear.mock.calls.map(([timer]) => timer);
      for (const { handle } of timers) expect(cleared).toContain(handle as ReturnType<typeof setTimeout>);
    } finally { client.close(); clear.mockRestore(); set.mockRestore(); }
  });

  test("a deadline doesn't wait for a silent handshake, and close ends that handshake", async () => {
    const stats = newStats();
    const next = await startFakeDaemon({ stats, silentHandshake: true });
    const { client, connFile } = await disconnected({ handshakeTimeoutMs: 30_000 });
    writeConnectionFile(connFile, next.port);
    try {
      const patient = rejectionOf(client.call("m", "patient", {}));
      await waitFor(() => stats.connections === 1, "the reconnect handshake to start");
      const short = rejectionOf(client.call("m", "short", {}, { timeoutMs: 40 }));
      expect(await short).toMatchObject({ kind: "not_sent", code: "request_deadline" });
      expect(stats.closedConnections).toBe(0);
      client.close();
      expect(await patient).toMatchObject({ kind: "not_sent", message: expect.stringContaining("closed") });
      await waitFor(() => stats.closedConnections === 1, "the reconnect socket to close");
    } finally { client.close(); }
  });
});

describe("daemon-originated control pushes", () => {
  test("route.closing reaches the observer parsed; a garbage push is ignored and the stream survives", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, controlPushesBeforeCatalogList: true });
    writeConnectionFile(connFile, daemon.port);

    const seen: { op: string; body: Record<string, unknown> }[] = [];
    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      onControlPush: (push) => seen.push(push),
    });
    try {
      // The fake daemon writes BOTH pushes (one well-formed, one unparseable)
      // ahead of the catalog.list response on the same stream, so the resolved
      // reply proves the read loop dispatched past both.
      const modules = await client.catalogList();
      expect(modules).toEqual([]);

      expect(seen.length).toBe(1);
      expect(seen[0]!.op).toBe("route.closing");
      expect(seen[0]!.body.module_id).toBe("fake-aft");
      expect(seen[0]!.body.reason).toBe("restart");

      // Aliveness after the garbage push: a further control roundtrip works on
      // the same connection (the MUST-ignore clause held, nothing failed).
      expect(await client.catalogList()).toEqual([]);
    } finally {
      client.close();
    }
  });

  test("an observer throw cannot fail the read loop or the in-flight control call", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, controlPushesBeforeCatalogList: true });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      onControlPush: () => {
        throw new Error("observer bug");
      },
    });
    try {
      // The push (and the observer throw) land before this response on the same
      // stream; a resolved reply means the throw was contained.
      expect(await client.catalogList()).toEqual([]);
    } finally {
      client.close();
    }
  });
});

describe("SubcClient capability resolution", () => {
  test("catalogList reads display_name and tolerates its absence", async () => {
    const { connFile } = tempConnectionFile();
    const entry: CatalogEntry = { ...catalogEntry("named-provider", undefined), display_name: "Routing" };
    const legacy = catalogEntry("legacy-provider", undefined);
    const daemon = await startFakeDaemon({ stats: newStats(), catalogModules: [entry, legacy] });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile });
    try {
      const modules = await client.catalogList();
      expect(modules.find((module) => module.module_id === "named-provider")?.display_name).toBe("Routing");
      expect(modules.find((module) => module.module_id === "legacy-provider")).not.toHaveProperty("display_name");
    } finally {
      client.close();
    }
  });

  test("catalogList preserves declared build provenance and omits undeclared provenance", async () => {
    const { connFile } = tempConnectionFile();
    const provenance: ManifestProvenance = {
      build_git_sha: "0123456789abcdef0123456789abcdef01234567",
      build_lock_digest: "ab".repeat(32),
      wire_crate_version: "0.34.0",
      store_schema_version: "7",
      launch_nonce_source: "fd",
    };
    const entry: CatalogEntry = { ...catalogEntry("built-provider", undefined), provenance };
    const legacy = catalogEntry("legacy-provider", undefined);
    const daemon = await startFakeDaemon({ stats: newStats(), catalogModules: [entry, legacy] });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile });
    try {
      const modules = await client.catalogList();
      expect(modules.find((module) => module.module_id === "built-provider")?.provenance).toEqual(provenance);
      expect(modules.find((module) => module.module_id === "legacy-provider")).not.toHaveProperty("provenance");
    } finally {
      client.close();
    }
  });

  test("catalogList preserves opaque role declarations and tolerates their absence", async () => {
    const { connFile } = tempConnectionFile();
    const role_declarations = {
      "routing/v1": { consumers: [{ name: "chat", default_demand: 2 }] },
      "future/v2": { unknown: [null, true, { nested: "λ" }] },
    };
    const entry = { ...catalogEntry("role-provider", undefined), role_declarations };
    const legacy = catalogEntry("legacy-provider", undefined);
    const daemon = await startFakeDaemon({ stats: newStats(), catalogModules: [entry, legacy] });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile });
    try {
      const modules = await client.catalogList();
      expect(modules.find((module) => module.module_id === "role-provider")?.role_declarations).toEqual(role_declarations);
      expect(modules.find((module) => module.module_id === "legacy-provider")).not.toHaveProperty("role_declarations");
    } finally {
      client.close();
    }
  });

  test("catalogList preserves operation_deferral and tolerates its absence", async () => {
    const { connFile } = tempConnectionFile();
    const operation_deferral = { "tool:read": true, "management:reset": true } as const;
    const entry = { ...catalogEntry("deferrable-provider", undefined), operation_deferral };
    const daemon = await startFakeDaemon({ stats: newStats(), catalogModules: [entry, catalogEntry("legacy-provider", undefined)] });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile });
    try {
      const modules = await client.catalogList();
      expect(modules[0]?.operation_deferral).toEqual(operation_deferral);
      expect(modules[1]?.operation_deferral).toBeUndefined();
    } finally {
      client.close();
    }
  });

  test("catalogList preserves open operation delivery and tolerates unknown entry fields", async () => {
    const { connFile } = tempConnectionFile();
    const operation_delivery = { status: "watch", future: "stream-v2" };
    const entry = { ...catalogEntry("watch-provider", undefined), operation_delivery, future_catalog_field: true };
    const legacy = catalogEntry("unary-provider", undefined);
    const daemon = await startFakeDaemon({ stats: newStats(), catalogModules: [entry, legacy] });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile });
    try {
      const modules = await client.catalogList();
      expect(modules.find((module) => module.module_id === "watch-provider")?.operation_delivery).toEqual(operation_delivery);
      expect(modules.find((module) => module.module_id === "unary-provider")?.operation_delivery).toBeUndefined();
    } finally {
      client.close();
    }
  });

  test("catalogList exposes the module name, icon and operation metadata when present", async () => {
    const { connFile } = tempConnectionFile();
    const operation_titles = { "records.list": "List records" };
    const operation_groups = { records: { title: "Manage records", operations: ["records.list"] } };
    const operation_requires = { "records.list": ["media-provider/upload.begin"] };
    const titled = { ...catalogEntry("titled-provider", undefined), module_name: "Records Toolkit", icon: "file-text", operation_titles, operation_groups, operation_requires };
    const legacy = catalogEntry("legacy-provider", undefined);
    const daemon = await startFakeDaemon({ stats: newStats(), catalogModules: [titled, legacy] });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile });
    try {
      const modules = await client.catalogList();
      const withMetadata = modules.find((module) => module.module_id === "titled-provider");
      expect(withMetadata?.module_name).toBe("Records Toolkit");
      expect(withMetadata?.icon).toBe("file-text");
      expect(withMetadata?.operation_titles).toEqual(operation_titles);
      expect(withMetadata?.operation_groups).toEqual(operation_groups);
      expect(withMetadata?.operation_requires).toEqual(operation_requires);
      const withoutMetadata = modules.find((module) => module.module_id === "legacy-provider");
      expect(withoutMetadata).toBeDefined();
      expect(withoutMetadata).not.toHaveProperty("module_name");
      expect(withoutMetadata).not.toHaveProperty("icon");
      expect(withoutMetadata?.operation_titles).toBeUndefined();
      expect(withoutMetadata?.operation_groups).toBeUndefined();
      expect(withoutMetadata?.operation_requires).toBeUndefined();
    } finally {
      client.close();
    }
  });

  test("catalogList preserves declared bus events", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const events: CatalogEventDeclaration[] = [
      {
        name: "task_completed",
        version: 2,
        headers: ["project_id"],
        summary: "A task completed",
        body_schema: { type: "object", properties: { task_id: { type: "string" } } },
      },
      { name: "task_failed", version: 1, headers: [] },
    ];
    const daemon = await startFakeDaemon({
      stats,
      catalogModules: [{ ...catalogEntry("publisher", undefined), events }],
    });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile });
    try {
      const module = (await client.catalogList()).find((entry) => entry.module_id === "publisher");
      expect(module?.events).toEqual(events);
    } finally {
      client.close();
    }
  });

  test("resolves only explicit capability claims across zero, one, and many claimant arms", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({
      stats,
      catalogModules: [
        catalogEntry("fallback-only", undefined),
        catalogEntry("single-provider", ["single-provider/v1"]),
        catalogEntry("z-provider", ["many-provider/v1"]),
        catalogEntry("a-provider", ["many-provider/v1"]),
      ],
    });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile });
    try {
      expect(await client.resolveProviders("missing-provider/v1")).toEqual([]);
      expect(await rejectionOf(client.resolveProvider("missing-provider/v1"))).toMatchObject({
        code: "capability_unprovided",
      });
      expect(await client.resolveProvider("single-provider/v1")).toBe("single-provider");
      // This daemon is an older one and answers with every module.
      expect(stats.catalogProvides.at(-1)).toBe("single-provider/v1");
      await client.catalogList();
      expect(stats.catalogProvides.at(-1)).toBeUndefined();
      expect(await client.resolveProviders("many-provider/v1")).toEqual(["a-provider", "z-provider"]);
      expect(await rejectionOf(client.resolveProvider("many-provider/v1"))).toMatchObject({
        code: "capability_ambiguous",
      });
    } finally {
      client.close();
    }
  });

  test("tells a provider that restarts from one that nobody has here", async () => {
    const claim = ["routing/v1"];
    const router = (state: string, configured_enabled = true) =>
      ({ ...catalogEntry("router", claim), state, configured_enabled });
    const other = { ...catalogEntry("other", ["other/v1"]), state: "running" };
    const undeclared = { ...catalogEntry("new", undefined), state: "starting", configured_enabled: true };
    for (const [modules, catalog_complete, expected] of [
      [[other, router("running")], true, { status: "running", moduleId: "router" }],
      [[other, router("restarting")], true, { status: "away", modules: [{ moduleId: "router", state: "restarting" }] }],
      [[other, router("disabled", false)], true, { status: "not_offered" }],
      [[other], true, { status: "not_offered" }],
      [[other], false, { status: "unknown" }],
      [[other], undefined, { status: "older_service" }],
      [[other, undeclared], true, { status: "unknown" }],
      [[other, { ...undeclared, state: "restarting" }], true, { status: "unknown" }],
      // Waiting for these would last for good.
      [[other, { ...undeclared, state: "failed" }, { ...undeclared, module_id: "resting", state: "stopped" }], true, { status: "not_offered" }],
    ] as const) {
      const { connFile } = tempConnectionFile();
      const daemon = await startFakeDaemon({
        stats: newStats(),
        catalogModules: [...modules] as CatalogEntry[],
        catalogReply: { generation: 3, ...(catalog_complete === undefined ? {} : { catalog_complete }) },
      });
      writeConnectionFile(connFile, daemon.port);
      const client = await SubcClient.connect({ connectionFile: connFile });
      try {
        expect(await client.findProvider("routing/v1")).toEqual(expected as never);
      } finally {
        client.close();
      }
    }
  });

  test("does not fall back to module_id equality when a module does not claim", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({
      stats,
      catalogModules: [catalogEntry("fallback-only", undefined)],
    });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile });
    try {
      expect(await client.resolveProviders("fallback-only/v1")).toEqual([]);
      expect(await rejectionOf(client.resolveProvider("fallback-only/v1"))).toMatchObject({
        code: "capability_unprovided",
      });
    } finally {
      client.close();
    }
  });

  test("rejects malformed capability identifiers before catalog I/O", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, catalogModules: [] });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile });
    try {
      expect(await rejectionOf(client.resolveProviders("Bad/v1"))).toMatchObject({
        code: "invalid_capability_identifier",
      });
      expect(stats.requestFrames).toEqual([]);
    } finally {
      client.close();
    }
  });
});

describe("subscription request flag", () => {
  // The daemon excludes marked held subscriptions from module-drain quiescence waits.
  test("marks held subscriptions but not ordinary calls", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      await client.call("flags-provider", "ordinary");
      const handle = await client.routeOpen(
        { kind: "tool_provider", module_id: "flags-provider" },
        IDENTITY,
      );
      const subscription = client.subscribe(handle, { method: "held" }, () => undefined);
      await subscription.closed;

      expect(stats.dataFlags).toHaveLength(2);
      expect(stats.dataFlags[0]! & SUBSCRIPTION_FLAG).toBe(0);
      expect(stats.dataFlags[1]! & SUBSCRIPTION_FLAG).toBe(SUBSCRIPTION_FLAG);
    } finally {
      client.close();
    }
  });
});

describe("reverse-request lane", () => {
  test("no handler returns reverse_request_unhandled instead of dropping the request", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const reverseBody = encodeJson({ jsonrpc: "2.0", id: 7, method: "elicitation/create", params: { prompt: "ok?" } });
    const daemon = await startFakeDaemon({
      stats,
      reverseRequest: { body: reverseBody, corr: 900n },
    });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      expect(await client.call<unknown>("reverse-provider", "echo")).toEqual({ method: "echo" });
      await waitFor(() => stats.reverseReplies.length === 1, "unhandled reverse reply");
      expect(stats.reverseReplies[0]!.header.ty).toBe(FrameType.Error);
      expect(parseJson(stats.reverseReplies[0]!.body)).toMatchObject({ code: "reverse_request_unhandled" });
    } finally {
      client.close();
    }
  });

  test("round trip preserves raw body and corr and returns raw handler bytes", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const reverseBody = encodeJson({ jsonrpc: "2.0", id: "raw", method: "elicitation/create", params: { z: 1, a: 2 } });
    const reverseResponse = encodeJson({ jsonrpc: "2.0", id: "raw", result: { action: "accept" } });
    const reverseRequests = new ReverseRequestRegistry();
    let seenBody: Uint8Array | undefined;
    let seenCorr: bigint | undefined;
    let seenMethod: string | undefined;
    reverseRequests.onRequest("elicitation", (body, ctx) => {
      seenBody = body;
      seenCorr = ctx.corr;
      seenMethod = ctx.method;
      return reverseResponse;
    });
    const daemon = await startFakeDaemon({
      stats,
      reverseRequest: { body: reverseBody, corr: 901n },
    });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      expect(await client.call<unknown>("reverse-provider", "echo", undefined, { reverseRequests })).toEqual({ method: "echo" });
      await waitFor(() => stats.reverseReplies.length === 1, "handled reverse reply");
      expect(Array.from(seenBody ?? [])).toEqual(Array.from(reverseBody));
      expect(seenCorr).toBe(901n);
      expect(seenMethod).toBe("elicitation/create");
      expect(stats.reverseReplies[0]!.header.ty).toBe(FrameType.Response);
      expect(stats.reverseReplies[0]!.header.corr).toBe(901n);
      expect(Array.from(stats.reverseReplies[0]!.body)).toEqual(Array.from(reverseResponse));
    } finally {
      client.close();
    }
  });

  test("a question goes to the handlers of the call it belongs to, not to an earlier call's", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({
      stats,
      reverseRequest: { body: encodeJson({ method: "elicitation/create" }), corr: 903n, atDataRequest: 2 },
    });
    writeConnectionFile(connFile, daemon.port);
    const answering = (name: string): ReverseRequestRegistry => {
      const registry = new ReverseRequestRegistry();
      registry.onRequest("elicitation", () => encodeJson({ answeredBy: name }));
      return registry;
    };
    const first = answering("first");
    const second = answering("second");
    const target = { kind: "management_surface", module_id: "m" } as const;

    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      await client.call("m", "echo", { n: 1 }, { reverseRequests: first });
      await client.call("m", "echo", { n: 2 }, { reverseRequests: second });
      await waitFor(() => stats.reverseReplies.length === 1, "the question's answer");
      expect(parseJson(stats.reverseReplies[0]!.body)).toEqual({ answeredBy: "second" });

      // The same registry shares its route, and so do calls without handlers.
      await client.call("m", "echo", { n: 3 }, { reverseRequests: first });
      expect(stats.routeOpens).toBe(2);
      await client.call("m", "echo", { n: 4 });
      await client.call("m", "echo", { n: 5 }, { reverseRequests: new ReverseRequestRegistry() });
      expect(stats.routeOpens).toBe(3);

      // A registry closes its own route only, however often it is asked.
      await client.closeManagedRoute(target, IDENTITY, { reverseRequests: second });
      await client.closeManagedRoute(target, IDENTITY, { reverseRequests: second });
      await waitFor(() => stats.goodbyes.length === 1, "the second registry's route to close");
      expect(stats.goodbyes).toEqual([42]);
      // One that no call has carried closes what declared the same families.
      await client.closeManagedRoute(target, IDENTITY, { reverseRequests: answering("closer") });
      await waitFor(() => stats.goodbyes.length === 2, "the first registry's route to close");
      expect(stats.goodbyes).toEqual([42, 41]);
      await client.closeManagedRoute(target, IDENTITY);
      await waitFor(() => stats.goodbyes.length === 3, "the route without handlers to close");
      expect(stats.goodbyes).toEqual([42, 41, 43]);
    } finally {
      client.close();
    }
  });

  test("throwing handler returns typed refusal while sibling in-flight requests still resolve", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const reverseRequests = new ReverseRequestRegistry();
    reverseRequests.onRequest("sampling", () => {
      throw new Error("person prompt exploded");
    });
    const daemon = await startFakeDaemon({
      stats,
      reverseRequest: {
        body: encodeJson({ jsonrpc: "2.0", id: 8, method: "sampling/createMessage", params: {} }),
        corr: 902n,
      },
    });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      const first = client.call("reverse-provider", "first", undefined, { reverseRequests });
      const sibling = client.call("reverse-provider", "sibling", undefined, { reverseRequests });
      expect(await Promise.all([first, sibling])).toEqual([{ method: "first" }, { method: "sibling" }]);
      await waitFor(() => stats.reverseReplies.length === 1, "throwing-handler reverse reply");
      expect(stats.reverseReplies[0]!.header.ty).toBe(FrameType.Error);
      expect(parseJson(stats.reverseReplies[0]!.body)).toEqual({
        code: "reverse_request_unhandled",
        message: "person prompt exploded",
      });
      expect(stats.connections).toBe(1);
    } finally {
      client.close();
    }
  });

  test("a question the module takes back ends its handler, and the call with the same number goes on", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const reverseRequests = new ReverseRequestRegistry();
    let seen: { signal: AbortSignal; corr: bigint } | undefined;
    // Answers only when it hears of the withdrawal, which is too late to count.
    reverseRequests.onRequest("elicitation", (_body, { signal, corr }) => {
      seen = { signal, corr };
      return new Promise<Uint8Array>((resolve) => {
        signal.addEventListener("abort", () => resolve(encodeJson({ action: "accept" })), { once: true });
      });
    });
    let withdraw: (() => Promise<void>) | undefined;
    let answerHeld: (() => Promise<void>) | undefined;
    const daemon = await startFakeDaemon({
      stats,
      reverseRequest: { body: encodeJson({ method: "elicitation/create" }) },
      onReverseRequest: (cancel) => { withdraw = cancel; },
      onHeldData: (reply) => { answerHeld = reply; },
    });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      const call = client.call<unknown>("m", "hold", undefined, { reverseRequests });
      call.catch(() => undefined);
      await waitFor(() => seen !== undefined && answerHeld !== undefined, "the call and its question");
      // The call and the question have the same number.
      expect([...client["pending"].keys()]).toEqual([`41:1:${seen!.corr}`]);
      expect(seen!.signal.aborted).toBe(false);

      await withdraw!();
      await waitFor(() => stats.reverseReplies.length === 1, "the answer to the withdrawn question");
      expect(seen!.signal.aborted).toBe(true);
      expect(stats.reverseReplies[0]!.header.ty).toBe(FrameType.Error);
      expect(parseJson(stats.reverseReplies[0]!.body)).toMatchObject({ code: "cancelled" });

      await answerHeld!();
      expect(await call).toEqual({ method: "hold" });
      // The service reads in order, so this call shows that no second answer came.
      await client.call("m", "echo", undefined, { reverseRequests });
      expect(stats.reverseReplies).toHaveLength(1);
    } finally {
      client.close();
    }
  });

  test("the end of the route ends a handler that is still answering", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const reverseRequests = new ReverseRequestRegistry();
    let seen: AbortSignal | undefined;
    reverseRequests.onRequest("elicitation", (_body, { signal }) => {
      seen = signal;
      return new Promise<Uint8Array>(() => undefined);
    });
    const daemon = await startFakeDaemon({
      stats, reverseRequest: { body: encodeJson({ method: "elicitation/create" }) }, onHeldData: () => undefined,
    });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      expect(await rejectionOf(client.call("m", "close", undefined, { reverseRequests }))).toMatchObject({ code: "route_closed" });
      expect(seen!.aborted).toBe(true);
      expect(stats.reverseReplies).toEqual([]);
    } finally {
      client.close();
    }
  });
});

describe("SubcClient managed call", () => {
  test("route.open sends rootless identities without a project_root member", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile });
    const target = { kind: "tool_provider", module_id: "managed-provider" } as const;
    const rootless: BindIdentity = { harness: "bun", session: "managed" };
    try {
      const first = await client.routeOpen(target, rootless);
      const second = await client.routeOpen(target, { ...rootless, project_root: undefined });
      const third = await client.routeOpen(target, IDENTITY);
      expect([first.channel, second.channel, third.channel]).toEqual([41, 42, 43]);
      const bodies = stats.routeOpenBodies.map((body) => JSON.parse(body.toString("utf8")));
      expect(bodies.map((body) => body.op)).toEqual(["route.open", "route.open", "route.open"]);
      expect(bodies[0].identity).toEqual(rootless);
      expect(Object.hasOwn(bodies[0].identity, "project_root")).toBe(false);
      expect(bodies[1].identity).toEqual(rootless);
      expect(Object.hasOwn(bodies[1].identity, "project_root")).toBe(false);
      expect(bodies[2].identity).toEqual(IDENTITY);
    } finally {
      client.close();
    }
  });

  test("managed route cache separates rootless and rooted identities", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile });
    const rootless: BindIdentity = { harness: IDENTITY.harness, session: IDENTITY.session };
    try {
      expect(await client.call<unknown>("managed-provider", "echo", { n: 1 }, { identity: rootless })).toEqual({ method: "echo", params: { n: 1 } });
      expect(await client.call<unknown>("managed-provider", "echo", { n: 2 }, { identity: IDENTITY })).toEqual({ method: "echo", params: { n: 2 } });
      expect(await client.call<unknown>("managed-provider", "echo", { n: 3 }, { identity: { ...rootless, project_root: undefined } })).toEqual({ method: "echo", params: { n: 3 } });
      expect(stats.routeOpens).toBe(2);
      expect(stats.dataRequests).toBe(3);
      expect(stats.requestFrames.filter((frame) => frame.channel !== 0).map((frame) => frame.channel)).toEqual([41, 42, 41]);
      expect(stats.routeOpenBodies.map((body) => JSON.parse(body.toString("utf8")).identity)).toEqual([rootless, IDENTITY]);
    } finally {
      client.close();
    }
  });

  test("reuses one route.open for repeated calls to the same module", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      expect(await client.call<unknown>("managed-provider", "echo", { n: 1 })).toEqual({
        method: "echo",
        params: { n: 1 },
      });
      expect(await client.call<unknown>("managed-provider", "echo", { n: 2 })).toEqual({
        method: "echo",
        params: { n: 2 },
      });
      expect(await client.call<unknown>("managed-provider", "echo", { n: 3 })).toEqual({
        method: "echo",
        params: { n: 3 },
      });

      expect(stats.routeOpens).toBe(1);
      expect(stats.dataRequests).toBe(3);
    } finally {
      client.close();
    }
  });

describe("tool provider calls", () => {
    test("callTool sends a tool-call body on a tool_provider route", async () => {
      const { connFile } = tempConnectionFile();
      const stats = newStats();
      const daemon = await startFakeDaemon({ stats });
      writeConnectionFile(connFile, daemon.port);
      const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
      try {
        expect(await client.callTool<unknown>("tool-provider", "grep", { q: "x" })).toEqual({
          name: "grep",
          arguments: { q: "x" },
        });
        expect(stats.routeOpens).toBe(1);
        expect(stats.dataRequests).toBe(1);
        // The encoded frame body is the ToolCallRequest shape, not a method envelope.
        expect(stats.dataBodies).toEqual([{ name: "grep", arguments: { q: "x" } }]);
        const open = JSON.parse(stats.routeOpenBodies[0]!.toString("utf8"));
        expect(open.target).toEqual({ kind: "tool_provider", module_id: "tool-provider" });
      } finally {
        client.close();
      }
    });

    test("callTool passes through only the optional members the caller supplies", async () => {
      const { connFile } = tempConnectionFile();
      const stats = newStats();
      const daemon = await startFakeDaemon({ stats });
      writeConnectionFile(connFile, daemon.port);
      const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
      try {
        expect(await client.callTool<unknown>("tool-provider", "grep", { q: "x" }, {
          tool_call_id: "wal-intent-42",
          progress_token: "token-1",
          call_key: "run-7:call-3",
          schema_pin: "sha256:0f1e2d",
          preset: "read_only",
          origin: { carrier: { kind: "direct" }, call_key: "relay-1" },
          output_refs: { snapshots: "set-1" },
        })).toEqual({
          name: "grep",
          arguments: { q: "x" },
          tool_call_id: "wal-intent-42",
          progress_token: "token-1",
          call_key: "run-7:call-3",
          schema_pin: "sha256:0f1e2d",
          preset: "read_only",
          origin: { carrier: { kind: "direct" }, call_key: "relay-1" },
          output_refs: { snapshots: "set-1" },
        });
        expect(stats.routeOpens).toBe(1);
        expect(stats.dataRequests).toBe(1);
        expect(stats.dataBodies).toEqual([{
          name: "grep",
          arguments: { q: "x" },
          tool_call_id: "wal-intent-42",
          progress_token: "token-1",
          call_key: "run-7:call-3",
          schema_pin: "sha256:0f1e2d",
          preset: "read_only",
          origin: { carrier: { kind: "direct" }, call_key: "relay-1" },
          output_refs: { snapshots: "set-1" },
        }]);
      } finally {
        client.close();
      }
    });

    test("call() with a tool_provider target refuses before opening a route", async () => {
      const { connFile } = tempConnectionFile();
      const stats = newStats();
      const daemon = await startFakeDaemon({ stats });
      writeConnectionFile(connFile, daemon.port);
      const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
      try {
        expect(await rejectionOf(client.call("tool-provider", "grep", { q: "x" }, { targetKind: "tool_provider" })))
          .toMatchObject({ code: "tool_provider_requires_call_tool" });
        expect(stats.routeOpens).toBe(0);
        expect(stats.dataRequests).toBe(0);
      } finally {
        client.close();
      }
    });

    test("call() refuses the client-level tool_provider default while callTool still serves it", async () => {
      const { connFile } = tempConnectionFile();
      const stats = newStats();
      const daemon = await startFakeDaemon({ stats });
      writeConnectionFile(connFile, daemon.port);
      const client = await SubcClient.connect({
        connectionFile: connFile,
        identity: IDENTITY,
        targetKind: "tool_provider",
      });
      try {
        expect(await rejectionOf(client.call("tool-provider", "grep", { q: "x" })))
          .toMatchObject({ code: "tool_provider_requires_call_tool" });
        expect(stats.routeOpens).toBe(0);
        // callTool forces the tool_provider route whatever the client default is.
        expect(await client.callTool<unknown>("tool-provider", "grep", { q: "x" })).toEqual({
          name: "grep",
          arguments: { q: "x" },
        });
        expect(stats.routeOpens).toBe(1);
        expect(stats.dataBodies).toEqual([{ name: "grep", arguments: { q: "x" } }]);
      } finally {
        client.close();
      }
    });

    test("callTool inherits the managed evict-and-retry once on unknown_channel", async () => {
      const { connFile } = tempConnectionFile();
      const stats = newStats();
      const daemon = await startFakeDaemon({ stats, dataMode: "unknown-channel-once" });
      writeConnectionFile(connFile, daemon.port);
      const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
      try {
        expect(await client.callTool<unknown>("tool-provider", "grep", { q: "x" })).toEqual({
          name: "grep",
          arguments: { q: "x" },
        });
        expect(stats.routeOpens).toBe(2);
        expect(stats.dataRequests).toBe(2);
        expect(stats.connections).toBe(1);
      } finally {
        client.close();
      }
    });
  });

  test("opens a fresh route for a managed call after reconnect", async () => {
    const { connFile } = tempConnectionFile();
    const sleeps: number[] = [];
    const firstStats = newStats();
    const first = await startFakeDaemon({ stats: firstStats, closeAfterDataResponses: 1 });
    writeConnectionFile(connFile, first.port);

    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      reconnectBackoff: BACKOFF,
      sleep: async (ms) => {
        sleeps.push(ms);
      },
    });

    try {
      expect(await client.call<unknown>("managed-provider", "echo", { n: 1 })).toEqual({
        method: "echo",
        params: { n: 1 },
      });
      await waitFor(() => clientClosedErr(client) !== null, "client to observe first daemon close");
      await first.stop();

      const secondStats = newStats();
      const second = await startFakeDaemon({ stats: secondStats });
      writeConnectionFile(connFile, second.port);

      expect(await client.call<unknown>("managed-provider", "echo", { n: 2 })).toEqual({
        method: "echo",
        params: { n: 2 },
      });

      expect(firstStats.routeOpens).toBe(1);
      expect(secondStats.routeOpens).toBe(1);
      expect(firstStats.dataRequests).toBe(1);
      expect(secondStats.dataRequests).toBe(1);
      expect(sleeps).toEqual([]);
    } finally {
      client.close();
    }
  });

  test("recovers across a daemon restart that rotates the key (stale-file auth race is transient)", async () => {
    // The daemon rotates its key on every restart but keeps its fixed port. A
    // client racing the restart reads the pre-rotation connection file, connects
    // successfully (port unchanged), and fails the HMAC handshake. That proof
    // mismatch must be retried-with-re-read (the next attempt picks up the
    // rotated file), not treated as a permanent impostor verdict — permanent
    // treatment turns every daemon restart into a fleet-wide wedge that only a
    // host-app restart clears.
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const first = await startFakeDaemon({ stats, closeAfterDataResponses: 1 });
    writeConnectionFile(connFile, first.port);

    let staleWindowRemaining = 0;
    const rotatedKey = Uint8Array.from(Array(32).fill(0x99));
    let rotatedPort = 0;
    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      reconnectBackoff: BACKOFF,
      sleep: async () => {
        // Each reconnect backoff sleep consumes one "stale window" tick; when the
        // window closes, the rotated file lands on disk — modelling the client
        // racing ahead of the daemon's file publish.
        if (staleWindowRemaining > 0) {
          staleWindowRemaining -= 1;
          if (staleWindowRemaining === 0) writeConnectionFile(connFile, rotatedPort, rotatedKey);
        }
      },
    });

    try {
      expect(await client.call<unknown>("managed-provider", "echo", { n: 1 })).toEqual({
        method: "echo",
        params: { n: 1 },
      });
      await waitFor(() => clientClosedErr(client) !== null, "client to observe first daemon close");
      await first.stop();

      // Restart: new daemon, ROTATED key. The old file (old key) stays on disk for
      // the first two reconnect attempts — both connect fine and fail auth.
      const restartStats = newStats();
      const second = await startFakeDaemon({ stats: restartStats, key: rotatedKey });
      rotatedPort = second.port;
      writeConnectionFile(connFile, second.port); // old KEY, new port: connects, proof mismatch
      staleWindowRemaining = 2;

      expect(await client.call<unknown>("managed-provider", "echo", { n: 2 })).toEqual({
        method: "echo",
        params: { n: 2 },
      });
      expect(restartStats.dataRequests).toBe(1);
      // The recovery consumed the stale window: at least one auth-failed attempt
      // happened before the rotated file landed (proving AuthError was retried).
      expect(staleWindowRemaining).toBe(0);
    } finally {
      client.close();
    }
  });

  test("re-attaches the same consumer_identity when a later call opens after reconnect", async () => {
    // A route opened with a consumer_identity (principal attestation) must send the
    // SAME consumer_identity when it is reopened on a fresh connection after a
    // reconnect. Dropping it there would let the daemon re-stamp the route with a
    // weaker principal than it was originally bound under — a silent post-reconnect
    // trust downgrade. Connection loss discards the old route, so the later call
    // must carry the original identity on its fresh route.open.
    const { connFile } = tempConnectionFile();
    const consumerIdentity = { module_id: "reserved-module", launch_nonce: "nonce-abc" };
    const firstStats = newStats();
    const first = await startFakeDaemon({ stats: firstStats, closeAfterDataResponses: 1 });
    writeConnectionFile(connFile, first.port);

    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      reconnectBackoff: BACKOFF,
      sleep: async () => {},
    });

    try {
      // First call installs the cached route on connection 1 (carrying the identity).
      expect(
        await client.call<unknown>("managed-provider", "echo", { n: 1 }, { consumerIdentity }),
      ).toEqual({ method: "echo", params: { n: 1 } });
      await waitFor(() => clientClosedErr(client) !== null, "client to observe first daemon close");
      await first.stop();

      const secondStats = newStats();
      const second = await startFakeDaemon({ stats: secondStats });
      writeConnectionFile(connFile, second.port);

      // The second call reconnects and opens a fresh route with the same identity.
      expect(
        await client.call<unknown>("managed-provider", "echo", { n: 2 }, { consumerIdentity }),
      ).toEqual({ method: "echo", params: { n: 2 } });

      // The new route on connection 2 must carry the identical consumer_identity.
      expect(firstStats.routeOpenConsumerIdentities).toEqual([consumerIdentity]);
      expect(secondStats.routeOpenConsumerIdentities).toEqual([consumerIdentity]);
    } finally {
      client.close();
    }
  });

  test("isolates a refused route while reconnecting healthy managed calls", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemonOptions: FakeDaemonOptions = {
      stats,
      routeOpenRefuseModule: {
        module_id: "beta",
        code: "project_origin_unclassifiable",
        message: "beta identity is no longer classifiable",
        refuseFromConnection: 2,
      },
    };
    const daemon = await startFakeDaemon(daemonOptions);
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      reconnectBackoff: BACKOFF,
    });
    try {
      expect(await client.call<unknown>("alpha", "echo", { phase: "cache" })).toMatchObject({
        params: { phase: "cache" },
      });
      expect(await client.call<unknown>("beta", "echo", { phase: "cache" })).toMatchObject({
        params: { phase: "cache" },
      });

      // Arm the existing response-count drop only after both routes are cached.
      // The successful trigger response then closes connection 1; on reconnect,
      // only the route used by the next call is opened.
      daemonOptions.closeAfterDataResponses = 1;
      expect(await client.call<unknown>("alpha", "echo", { phase: "drop" })).toMatchObject({
        params: { phase: "drop" },
      });
      daemonOptions.closeAfterDataResponses = undefined;
      await waitFor(() => clientClosedErr(client) !== null, "client to observe the route-isolation drop");

      expect(await client.call<unknown>("alpha", "echo", { phase: "reconnected" })).toMatchObject({
        params: { phase: "reconnected" },
      });
      expect(stats.connections).toBe(2);

      expect(await rejectionOf(client.call("beta", "echo", { phase: "caller-owned-refusal" }))).toMatchObject({
        kind: "terminal",
        code: "project_origin_unclassifiable",
      });
      expect(stats.connections).toBe(2);
      expect(stats.routeOpens).toBe(4);
    } finally {
      client.close();
    }
  });

  test("does not wait out retryable route patience while opening the next managed route", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemonOptions: FakeDaemonOptions = {
      stats,
      routeOpenRefuseModule: {
        module_id: "beta",
        code: "module_reloading",
        message: "beta is reloading",
        refuseFromConnection: 2,
      },
    };
    const daemon = await startFakeDaemon(daemonOptions);
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      reconnectBackoff: BACKOFF,
      routeOpenRetryDeadlineMs: 120,
    });
    try {
      await client.call("alpha", "echo", { phase: "cache" });
      await client.call("beta", "echo", { phase: "cache" });
      daemonOptions.closeAfterDataResponses = 1;
      await client.call("alpha", "echo", { phase: "drop" });
      daemonOptions.closeAfterDataResponses = undefined;
      await waitFor(() => clientClosedErr(client) !== null, "client to observe the retryable-refusal drop");

      expect(await client.call<unknown>("alpha", "echo", { phase: "reconnected" })).toMatchObject({
        params: { phase: "reconnected" },
      });
      expect(stats.connections).toBe(2);

      // Beta's old route was discarded with the connection. Its next call owns
      // the bounded module-reload patience and observes the daemon's refusal.
      expect(await rejectionOf(client.call("beta", "echo", { phase: "patient-open" }))).toMatchObject({
        kind: "not_sent",
        code: "module_reloading",
      });
    } finally {
      client.close();
    }
  });

  test("surfaces outcome_unknown and does not retry after bytes were written but no response arrived", async () => {
    const { connFile } = tempConnectionFile();
    const sleeps: number[] = [];
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, dataMode: "drop" });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      reconnectBackoff: { baseMs: 1, capMs: 1, maxAttempts: 1 },
      sleep: async (ms) => {
        sleeps.push(ms);
      },
    });

    try {
      expect(await rejectionOf(client.call("managed-provider", "mutate", { n: 1 }))).toMatchObject({
        kind: "outcome_unknown",
      });
      expect(stats.dataRequests).toBe(1);
      expect(stats.dataBodies).toEqual([{ method: "mutate", params: { n: 1 } }]);
      expect(sleeps).toEqual([]);
    } finally {
      client.close();
    }
  });

  test("wraps a module Error frame as a terminal managed call error", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, dataMode: "error" });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      expect(await rejectionOf(client.call("managed-provider", "explode", {}))).toMatchObject({
        kind: "terminal",
        code: "module_boom",
        // The wire ErrorBody.detail payload must survive the parse verbatim:
        // typed refusal reasons (e.g. synapse certification refusals) ride it,
        // and consumers classify on it. Dropping it strands those reasons at
        // the transport boundary.
        detail: { reason: "certification_refused", lane: "embed" },
      });
      expect(stats.dataRequests).toBe(1);
    } finally {
      client.close();
    }
  });

  for (const code of ["unknown_channel", "stale_route_epoch", "module_reloading"]) {
    test(`route GOODBYE followed by ${code} reopens and resends only once`, async () => {
      const { connFile } = tempConnectionFile();
      const stats = newStats();
      const clock = goodbyeClock();
      const daemon = await startFakeDaemon({ stats, onData: async (request, send) => {
        await send(goodbyeFrame(request));
        await send(daemonRefusal(request, code));
      } });
      writeConnectionFile(connFile, daemon.port);
      const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, now: clock.now, sleep: clock.sleep });
      try {
        expect(await rejectionOf(client.call("managed-provider", "write", {}))).toMatchObject({ kind: "terminal", code });
        expect(stats.routeOpens).toBe(2);
        expect(stats.dataRequests).toBe(2);
        expect(stats.dataBodies[0]).toEqual(stats.dataBodies[1]);
        expect(stats.connections).toBe(1);
      } finally { client.close(); clock.expire(); }
    });
  }

  test("route GOODBYE without a terminal preserves the old error at 250 ms", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const clock = goodbyeClock();
    const marker = deferred<void>();
    const daemon = await startFakeDaemon({ stats, onData: async (request, send) => {
      await send(goodbyeFrame(request));
      await send(errorFrame(request, { code: "unknown_channel", message: "unmarked" }));
      await send(controlPushFrame(encodeJson({ op: "test.barrier" })));
    } });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY,
      now: clock.now, sleep: clock.sleep, onControlPush: () => marker.resolve() });
    try {
      let done = false;
      const result = rejectionOf(client.call("managed-provider", "write", {})).then((error) => { done = true; return error; });
      await marker.promise;
      expect(done).toBe(false);
      expect(await Promise.race([clock.entered, result])).toBe(250);
      clock.expire();
      expect(await result).toMatchObject({ kind: "outcome_unknown", code: "route_closed",
        message: expect.stringContaining("route closed by subc (GOODBYE)") });
      expect(stats.dataRequests).toBe(1);
    } finally { client.close(); clock.expire(); }
  });

  test("route GOODBYE wait is fenced from a reopened epoch and another correlation", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const clock = goodbyeClock();
    let oldRequest: Frame;
    let sendOld: (frame: Frame) => Promise<void>;
    const daemon = await startFakeDaemon({ stats, reuseRouteChannel: true, onData: async (request, send) => {
      if (stats.dataRequests === 1) {
        oldRequest = request;
        sendOld = send;
        await send(goodbyeFrame(request));
      } else {
        expect(request.header.channel).toBe(oldRequest.header.channel);
        expect(request.header.epoch).toBe(oldRequest.header.epoch + 1);
        await send(responseFrame({ ...request, header: { ...request.header, corr: oldRequest.header.corr } }, { answer: "wrong epoch" }));
        await send(responseFrame({ ...oldRequest, header: { ...oldRequest.header, corr: request.header.corr } }, { answer: "wrong corr" }));
        await send(responseFrame(request, { answer: "new" }));
      }
    } });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, now: clock.now, sleep: clock.sleep });
    try {
      const old = client.call("managed-provider", "write", {});
      const oldResult = old.then((value) => ({ value }), (error: unknown) => ({ error }));
      expect(await Promise.race([clock.entered, oldResult])).toBe(250);
      expect(await client.call<unknown>("managed-provider", "write", {})).toEqual({ answer: "new" });
      await sendOld!(responseFrame(oldRequest!, { answer: "old" }));
      expect(await oldResult).toEqual({ value: { answer: "old" } });
      expect(stats.routeOpens).toBe(2);
    } finally { client.close(); clock.expire(); }
  });

  test("route GOODBYE after progress settles without waiting", async () => {
    const { connFile } = tempConnectionFile();
    const clock = fakeClock();
    const daemon = await startFakeDaemon({ stats: newStats(), onData: async (request, send) => {
      const { channel, epoch, corr } = request.header;
      await send(buildFrame(FrameType.StreamData, 0, channel, epoch, corr, encodeJson({ progress: 1 })));
      await send(goodbyeFrame(request));
    } });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, ...clock });
    try {
      const onProgress = spyOn({ receive: (_body: Uint8Array) => {} }, "receive");
      expect(await rejectionOf(client.call("managed-provider", "write", {}, { onProgress }))).toMatchObject({ kind: "outcome_unknown", code: "route_closed" });
      expect(onProgress).toHaveBeenCalledTimes(1);
      expect(clock.sleeps).toEqual([]);
    } finally { client.close(); }
  });

  test("route GOODBYE wait ends when the connection drops without expiring the timer", async () => {
    const { connFile } = tempConnectionFile();
    const clock = goodbyeClock();
    const daemon = await startFakeDaemon({ stats: newStats(), onData: async (request, send) => send(goodbyeFrame(request)) });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, now: clock.now, sleep: clock.sleep });
    try {
      const result = rejectionOf(client.call("managed-provider", "write", {}));
      expect(await Promise.race([clock.entered, result])).toBe(250);
      await daemon.stop();
      const error = await result as SubcCallError;
      expect(error).toMatchObject({ kind: "outcome_unknown", cause: { closeReason: "connection_lost" } });
      expect(clock.now()).toBe(0);
    } finally { client.close(); clock.expire(); }
  });

  test("route GOODBYE wait ends when the caller aborts without expiring the timer", async () => {
    const { connFile } = tempConnectionFile();
    const clock = goodbyeClock();
    const daemon = await startFakeDaemon({ stats: newStats(), onData: async (request, send) => send(goodbyeFrame(request)) });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, now: clock.now, sleep: clock.sleep });
    const controller = new AbortController();
    try {
      const result = rejectionOf(client.call("managed-provider", "write", {}, { signal: controller.signal }));
      expect(await Promise.race([clock.entered, result])).toBe(250);
      controller.abort();
      expect(await result).toMatchObject({ kind: "outcome_unknown", code: "route_closed" });
      expect(clock.now()).toBe(0);
    } finally { client.close(); clock.expire(); }
  });

  test("evicts the cached route and retries once in place on unknown_channel", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, dataMode: "unknown-channel-once" });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      // First call: the daemon router rejects the stale bind with unknown_channel;
      // the client must evict the cached route, re-open, and retry once in place —
      // the caller sees success, not the terminal error.
      expect(await client.call<unknown>("managed-provider", "echo", { n: 1 })).toEqual({
        method: "echo",
        params: { n: 1 },
      });
      // Two route.opens (initial + post-eviction reopen), two data requests
      // (rejected + retried), all on ONE connection (no reconnect).
      expect(stats.routeOpens).toBe(2);
      expect(stats.dataRequests).toBe(2);
      expect(stats.connections).toBe(1);
    } finally {
      client.close();
    }
  });

  test("evicts the cached route and retries once in place on stale_route_epoch", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    // Issue #39's code: the daemon dropped the request BEFORE delivery (the
    // route's epoch was released mid-flight), so it is provably not-forwarded
    // and joins unknown_channel's evict-reopen-retry-once class. Same remedy,
    // sharper cause.
    const daemon = await startFakeDaemon({ stats, dataMode: "stale-epoch-once" });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      expect(await client.call<unknown>("managed-provider", "echo", { n: 1 })).toEqual({
        method: "echo",
        params: { n: 1 },
      });
      // Two route.opens (initial + post-eviction reopen), two data requests
      // (rejected + retried), one connection (no reconnect).
      expect(stats.routeOpens).toBe(2);
      expect(stats.dataRequests).toBe(2);
      expect(stats.connections).toBe(1);
    } finally {
      client.close();
    }
  });

  test("evicts the retry route when a second unknown_channel surfaces terminal", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    // EVERY data request rejects with unknown_channel: the retry-once budget must
    // surface the terminal error on the second rejection instead of retrying
    // forever against a daemon that keeps refusing.
    const daemon = await startFakeDaemon({ stats, dataMode: "unknown-channel-always" });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      expect(await rejectionOf(client.call("managed-provider", "echo", { n: 1 }))).toMatchObject({
        kind: "terminal",
        code: "unknown_channel",
      });
      // Exactly two attempts: original + the single in-place retry.
      expect(stats.dataRequests).toBe(2);
      expect(stats.routeOpens).toBe(2);

      expect(await rejectionOf(client.call("managed-provider", "echo", { n: 2 }))).toMatchObject({
        kind: "terminal",
        code: "unknown_channel",
      });
      // The third data attempt begins a new managed call. It must open a route
      // before sending data, rather than reuse the retry's dead channel.
      expect(stats.requestFrames[5]).toEqual({ channel: 0, controlOp: "route.open" });
    } finally {
      client.close();
    }
  });

  test("resends once on module_reloading after reopening past the drain's route.open refusals", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    // The daemon answers a request on an established route with module_reloading
    // only before forwarding it, while the module drains for a restart. The
    // client must evict the route, wait out the reopen refusals until the
    // module is back, and resend the request once: the caller sees success.
    const daemon = await startFakeDaemon({ stats, dataMode: "module-reloading-once" });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, reconnectBackoff: BACKOFF });
    try {
      expect(await client.call<unknown>("managed-provider", "echo", { n: 1 }, { timeoutMs: 5_000 })).toEqual({
        method: "echo",
        params: { n: 1 },
      });
      // Four route.opens (initial, two refused during the drain, the reopen
      // that succeeds) and two data requests (refused + resent) on ONE connection.
      expect(stats.routeOpens).toBe(4);
      expect(stats.dataRequests).toBe(2);
      expect(stats.connections).toBe(1);
    } finally {
      client.close();
    }
  });

  for (const dataMode of ["unknown-channel-once", "module-reloading-once"] as const) {
    test(`each send after ${dataMode} gets only what is left of the call's time`, async () => {
      const { connFile } = tempConnectionFile();
      const stats = newStats();
      const clock = fakeClock();
      const openTimes = [100, 800];
      const daemon = await startFakeDaemon({
        stats,
        dataMode,
        onRouteOpen: (_moduleId, answer) => {
          void clock.sleep(openTimes.shift()!).then(() => answer());
        },
      });
      writeConnectionFile(connFile, daemon.port);
      const client = await SubcClient.connect({
        connectionFile: connFile, identity: IDENTITY, reconnectBackoff: BACKOFF, now: clock.now, sleep: clock.sleep,
      });
      const arm = client["armRequestTimeout"].bind(client);
      const budgets: number[] = [];
      client["armRequestTimeout"] = (...args) => {
        const [, , channel, , ms] = args;
        if (channel !== 0) {
          budgets.push(ms);
          expect(ms).toBe(1_000 - clock.now());
        }
        arm(...args);
      };
      try {
        expect(await client.call<unknown>("m", "echo", {}, { timeoutMs: 1_000 })).toEqual({ method: "echo", params: {} });
        expect(budgets).toHaveLength(2);
        expect(budgets[0]).toBe(900);
        expect(budgets[1]).toBeLessThanOrEqual(100);
      } finally {
        client.close();
      }
    });
  }

  test("a resend whose time ran out while its route opened is not sent", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const clock = fakeClock();
    const daemon = await startFakeDaemon({
      stats,
      dataMode: "unknown-channel-once",
      onRouteOpen: (_moduleId, answer) => {
        void clock.sleep(stats.routeOpens === 1 ? 100 : 900).then(() => answer());
      },
    });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, now: clock.now, sleep: clock.sleep });
    try {
      expect(await rejectionOf(client.call("m", "echo", {}, { timeoutMs: 1_000 }))).toMatchObject({
        kind: "not_sent",
        code: "request_deadline",
      });
      expect(stats.routeOpens).toBe(2);
      expect(stats.dataRequests).toBe(1);
    } finally {
      client.close();
    }
  });

  test("throws a second module_reloading instead of resending again", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, dataMode: "module-reloading-always" });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      expect(await rejectionOf(client.call("managed-provider", "echo", { n: 1 }))).toMatchObject({
        code: "module_reloading",
      });
      // Exactly two attempts: the original and the single resend, which shares
      // the same one-resend budget as unknown_channel.
      expect(stats.dataRequests).toBe(2);
      expect(stats.routeOpens).toBe(2);
    } finally {
      client.close();
    }
  });

  test("does not resend after module_reloading once the call's signal is aborted", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, dataMode: "module-reloading-once" });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, reconnectBackoff: BACKOFF });
    try {
      const controller = new AbortController();
      controller.abort();
      // The caller asked for the work to stop, so the refusal is returned as it is.
      expect(
        await rejectionOf(client.call("managed-provider", "echo", { n: 1 }, { signal: controller.signal })),
      ).toMatchObject({ code: "module_reloading" });
      expect(stats.dataRequests).toBe(1);
      expect(stats.routeOpens).toBe(1);
    } finally {
      client.close();
    }
  });

  test("uses capped reconnect backoff for transient reconnect failures", async () => {
    const { connFile } = tempConnectionFile();
    const firstStats = newStats();
    const first = await startFakeDaemon({ stats: firstStats, closeAfterDataResponses: 1 });
    writeConnectionFile(connFile, first.port);
    const sleeps: number[] = [];

    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      reconnectBackoff: BACKOFF,
      sleep: async (ms) => {
        sleeps.push(ms);
      },
    });

    try {
      await client.call("managed-provider", "echo", { n: 1 });
      await waitFor(() => clientClosedErr(client) !== null, "client to observe first daemon close");
      await first.stop();

      const refusedPort = await closedPort();
      writeConnectionFile(connFile, refusedPort);

      const error = await client.call("managed-provider", "echo", { n: 2 }).catch((err: unknown) => err);
      expect(error).toBeInstanceOf(DaemonUnavailableError);
      expect(error).toMatchObject({
        kind: "not_sent",
        recovery: "user_action_required",
        code: "ECONNREFUSED",
        message: DAEMON_UNAVAILABLE_MESSAGE,
        cause: { code: "ECONNREFUSED" },
      });
      expect(sleeps).toEqual([5, 10, 10]);
    } finally {
      client.close();
    }
  });

  test("surfaces a non-transient reconnect refusal from the caller's fresh route.open", async () => {
    const { connFile } = tempConnectionFile();
    const firstStats = newStats();
    const first = await startFakeDaemon({ stats: firstStats, closeAfterDataResponses: 1 });
    writeConnectionFile(connFile, first.port);
    const sleeps: number[] = [];

    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      reconnectBackoff: BACKOFF,
      sleep: async (ms) => {
        sleeps.push(ms);
      },
    });

    try {
      await client.call("managed-provider", "echo", { n: 1 });
      await waitFor(() => clientClosedErr(client) !== null, "client to observe first daemon close");
      await first.stop();

      const secondStats = newStats();
      const second = await startFakeDaemon({
        stats: secondStats,
        routeOpenError: { code: "route_rejected", message: "provider rejected route" },
      });
      writeConnectionFile(connFile, second.port);

      expect(await rejectionOf(client.call("managed-provider", "echo", { n: 2 }))).toMatchObject({
        kind: "terminal",
        code: "route_rejected",
      });
      // The caller owns the fresh route.open after reconnect, so a non-transient
      // refusal reaches that call directly without an eager background open.
      expect(secondStats.routeOpens).toBe(1);
      expect(sleeps).toEqual([]);
    } finally {
      client.close();
    }
  });

  test.each([undefined, true])("retries a route.open with expected_back %s and recovers in place", async (expectedBack) => {
    // A daemon-restart boot window: the target is supervised but not yet live, so
    // the first two route.open attempts are rejected target_unavailable, then it
    // comes up. The retry is IN-PLACE (same connection, no socket reconnect), so
    // the call recovers transparently instead of surfacing a misleading error.
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const sleeps: number[] = [];
    const daemon = await startFakeDaemon({
      stats,
      routeOpenFailFirst: {
        count: 2,
        code: "target_unavailable",
        message: "supervised but not available",
        detail: expectedBack === undefined ? undefined : { expected_back: expectedBack },
      },
    });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      reconnectBackoff: BACKOFF,
      sleep: async (ms) => {
        sleeps.push(ms);
      },
    });

    try {
      const reply = await client.call("managed-provider", "echo", { n: 1 });
      expect(reply).toEqual({ method: "echo", params: { n: 1 } });
      // Three route.opens: two rejected + the one that succeeded — all on the SAME
      // connection (no reconnect), proven by the two backoff sleeps between them.
      expect(stats.routeOpens).toBe(3);
      expect(sleeps.length).toBe(2);
    } finally {
      client.close();
    }
  });

  test.each([
    ["disabled", JSON.parse(readFileSync(new URL("../../../vectors/service-causes-v1/part_switched_off.json", import.meta.url), "utf8")) as {
      code: string;
      message: string;
      detail: unknown;
    }],
    ["health-only", JSON.parse(readFileSync(new URL("../../../crates/subc-protocol/tests/golden/error_body_role_not_provided.json", import.meta.url), "utf8")) as {
      code: string;
      message: string;
      detail: unknown;
    }],
    ["failing-recovery", JSON.parse(readFileSync(new URL("../../../vectors/service-causes-v1/part_not_working.json", import.meta.url), "utf8")) as {
      code: string;
      message: string;
      detail: unknown;
    }],
  ])("stops after one route.open refusal for %s when expected_back is false", async (moduleId, refusal) => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, routeOpenFailFirst: { count: 1, ...refusal } });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      reconnectBackoff: BACKOFF,
      sleep: async () => {},
    });
    try {
      const result = await rejectionOf(client.call(moduleId, "echo", { n: 1 }));
      expect(stats.routeOpens).toBe(1);
      expect(stats.dataRequests).toBe(0);
      expect(result).toMatchObject({ kind: "terminal", code: refusal.code, detail: refusal.detail });
      expect((result as SubcCallError).detail).toEqual(refusal.detail);
    } finally {
      client.close();
    }
  });

  test("module_removed fails fast while module_reloading retries at the same managed route.open call site", async () => {
    // Both branches run through client.call's cached-route opener. A removal is
    // intentional and permanent, while a reload can complete during the retry
    // window; their attempt counts prove the classifier does not conflate them.
    // The reloading arm must retry until the DEADLINE binds — an attempt cap
    // used to share the condition and strictly dominated it (capped backoff
    // sums to ~3.1s against a 30s deadline), so the advertised reload patience
    // was never delivered and every >3s module restart failed managed callers.
    // The `greaterThan(maxAttempts)` assertion reddens if that conjunction
    // ever returns.
    const reloadingConnection = tempConnectionFile();
    const reloadingStats = newStats();
    const reloadingDaemon = await startFakeDaemon({
      stats: reloadingStats,
      routeOpenError: { code: "module_reloading", message: "target is reloading" },
    });
    writeConnectionFile(reloadingConnection.connFile, reloadingDaemon.port);
    const reloadingClient = await SubcClient.connect({
      connectionFile: reloadingConnection.connFile,
      identity: IDENTITY,
      reconnectBackoff: BACKOFF,
      routeOpenRetryDeadlineMs: 200,
      sleep: async () => {},
    });

    try {
      expect(await rejectionOf(reloadingClient.call("managed-provider", "echo", { n: 1 }))).toMatchObject({
        kind: "not_sent",
        code: "module_reloading",
      });
      expect(reloadingStats.routeOpens).toBeGreaterThan(BACKOFF.maxAttempts);
    } finally {
      reloadingClient.close();
    }

    const removedConnection = tempConnectionFile();
    const removedStats = newStats();
    const removedDaemon = await startFakeDaemon({
      stats: removedStats,
      routeOpenError: { code: "module_removed", message: "target was removed" },
    });
    writeConnectionFile(removedConnection.connFile, removedDaemon.port);
    const removedClient = await SubcClient.connect({
      connectionFile: removedConnection.connFile,
      identity: IDENTITY,
      reconnectBackoff: BACKOFF,
      sleep: async () => {},
    });

    try {
      expect(await rejectionOf(removedClient.call("managed-provider", "echo", { n: 1 }))).toMatchObject({
        kind: "terminal",
        code: "module_removed",
      });
      expect(removedStats.routeOpens).toBe(1);
    } finally {
      removedClient.close();
    }
  });

  test("a route.open left unanswered at the retry deadline reports the earlier refusal as not_sent", async () => {
    // route.open's control call shares the retry deadline, so the last attempt
    // can time out locally. The caller's request was never sent either way, so
    // it must see the refusal that used up the deadline, not that local timeout.
    const { connFile } = tempConnectionFile();
    let opens = 0;
    const daemon = await startFakeDaemon({
      stats: newStats(),
      onRouteOpen: (_moduleId, answer) => {
        opens += 1;
        // Refuse the first attempt; leave every later one unanswered.
        if (opens === 1) void answer({ code: "module_reloading", message: "target is reloading" });
      },
    });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      reconnectBackoff: BACKOFF,
      routeOpenRetryDeadlineMs: 100,
      sleep: async () => {},
    });
    try {
      expect(await rejectionOf(client.call("managed-provider", "echo", { n: 1 }))).toMatchObject({
        kind: "not_sent",
        code: "module_reloading",
      });
      expect(opens).toBe(2);
    } finally {
      client.close();
    }
  });

  test("timeout arbitration recovers a reply that raced the deadline (no lost success, no reconnect)", async () => {
    // The demux-drop bug: under event-loop starvation a reply already in the socket
    // buffer is dispatched only after the request-timeout timer fires, so the naive
    // path deletes the waiter and drops the arriving reply. We reproduce the shape
    // deterministically: the daemon writes the reply HEADER promptly (the client
    // parks mid-frame on the body read → readerActive) then the BODY after the
    // deadline. With arbitration, the raced reply wins and the call RESOLVES.
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, dataMode: "delay-body", delayBodyMs: 200 });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      // Large grace so the mid-arrival body is deterministically inside the window;
      // the body arrives ~200ms after a header that lands sub-ms, past the 80ms
      // deadline but far inside the 2s grace.
      timeoutArbitrationGraceMs: 2_000,
    });

    try {
      const reply = await client.call("managed-provider", "echo", { n: 7 }, { timeoutMs: 80 });
      expect(reply).toEqual({ method: "echo", params: { n: 7 } });
      // The reply won on the SAME connection — arbitration did not trigger a reconnect.
      expect(stats.connections).toBe(1);
    } finally {
      client.close();
    }
  });

  test("a route GOODBYE preserves the shared socket and a sibling route's pending reply", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    let signalHeld!: (reply: () => Promise<void>) => void;
    const heldReady = new Promise<() => Promise<void>>((resolve) => { signalHeld = resolve; });
    const daemon = await startFakeDaemon({ stats, onHeldData: signalHeld });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, reconnectBackoff: BACKOFF });
    try {
      const sibling = client.call("sibling-provider", "hold", { n: 1 }, { timeoutMs: 2_000 });
      const siblingOutcome = sibling.then(() => "reply", () => "rejected");
      const replyHeld = await heldReady;
      expect(await rejectionOf(client.call("closing-provider", "close", {}, { timeoutMs: 2_000 }))).toMatchObject({
        kind: "outcome_unknown", code: "route_closed",
      });
      // Give the asynchronous reconnect a chance to replace the connection before
      // the sibling response is released; the route closure must not cause one.
      await new Promise((resolve) => setTimeout(resolve, 100));
      await replyHeld().catch(() => undefined);
      const settled = await Promise.race([
        siblingOutcome,
        new Promise<string>((resolve) => setTimeout(() => resolve("still pending"), 200)),
      ]);
      expect(settled).toBe("reply");
      expect(await sibling).toEqual({ method: "hold", params: { n: 1 } });
      expect(stats.closedConnections).toBe(0);
      expect(stats.connections).toBe(1);
    } finally {
      client.close();
    }
  });

  test("a genuine deadline on a healthy socket is outcome_unknown + deadline code and does NOT reconnect", async () => {
    // The target accepts the request and never replies while the socket stays
    // healthy. The call must settle as outcome_unknown with the deadline-not-drop
    // code, and must NOT tear down the healthy connection (no reconnect) — only an
    // actual connection drop should trigger a reconnect, not a slow reply.
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, dataMode: "silent-hold" });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      reconnectBackoff: { baseMs: 1, capMs: 1, maxAttempts: 1 },
      timeoutArbitrationGraceMs: 10,
      // Short enough that the post-deadline liveness probe RUNS inside this
      // test: the fake answers its Ping, so the probe must EXONERATE the
      // socket — the connections===1 assertion below fences the keep arm.
      livenessProbeWindowMs: 30,
    });

    try {
      expect(await rejectionOf(client.call("managed-provider", "mutate", { n: 1 }, { timeoutMs: 60 }))).toMatchObject({
        kind: "outcome_unknown",
        code: "deadline_exceeded_no_drop_observed",
      });
      // Give the probe time to complete and any (erroneous) teardown/reconnect
      // a chance to open a second connection.
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(stats.connections).toBe(1);
      // The exonerated socket must still CARRY calls: a probe that convicts
      // despite the answered Ping closes it, and this second call would then
      // reconnect — the connection count fences the keep arm only through a
      // call that exercises the kept socket.
      expect(await rejectionOf(client.call("managed-provider", "mutate", { n: 2 }, { timeoutMs: 60 }))).toMatchObject({
        code: "deadline_exceeded_no_drop_observed",
      });
      expect(stats.connections).toBe(1);
    } finally {
      client.close();
    }
  });

  test("a clock that is set back between Ping and Pong doesn't cost the connection", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, dataMode: "silent-hold" });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({
      connectionFile: connFile, identity: IDENTITY, reconnectBackoff: BACKOFF,
      timeoutArbitrationGraceMs: 10, livenessProbeWindowMs: 40,
    });
    const realNow = Date.now.bind(Date);
    // The service has the Ping, so its Pong comes after the change.
    const clock = spyOn(Date, "now").mockImplementation(() => realNow() - (stats.pings > 0 ? 3_600_000 : 0));
    try {
      expect(await rejectionOf(client.call("m", "mutate", {}, { timeoutMs: 60 }))).toMatchObject({
        code: "deadline_exceeded_no_drop_observed",
      });
      await waitFor(() => stats.pings === 1, "the check of the connection");
      // Outlast the 40 ms the check takes, so a wrong verdict would have closed the connection.
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(clientClosedErr(client)).toBeNull();
      expect(stats.closedConnections).toBe(0);
    } finally {
      clock.mockRestore();
      client.close();
    }
  });

  for (const requestWindow of [undefined, 1]) {
    const route = requestWindow === undefined ? "a route" : "a route with a request window";
    test(`on ${route}, a call whose body takes the rest of its time to encode isn't sent`, async () => {
      const { connFile } = tempConnectionFile();
      const stats = newStats();
      const daemon = await startFakeDaemon({ stats, requestWindow });
      writeConnectionFile(connFile, daemon.port);
      const clock = { now: 0 };
      const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, now: () => clock.now });
      try {
        const params = { toJSON: () => { clock.now += 1_000; return { n: 1 }; } };
        expect(await rejectionOf(client.call("m", "mutate", params, { timeoutMs: 1_000 }))).toMatchObject({
          kind: "not_sent", code: "request_deadline",
        });
        expect(stats.routeOpens).toBe(1);
        expect(stats.dataRequests).toBe(0);
      } finally {
        client.close();
      }
    });

    for (const managed of [true, false]) {
      const what = managed ? "a managed call" : "a request";
      test(`on ${route}, ${what} whose frame takes the rest of its time to copy isn't sent`, async () => {
        const { connFile } = tempConnectionFile();
        const stats = newStats();
        const daemon = await startFakeDaemon({ stats, requestWindow });
        writeConnectionFile(connFile, daemon.port);
        const clock = { now: 0 };
        const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, now: () => clock.now });
        const body = encodeJson({ n: 1 });
        const realSet = Uint8Array.prototype.set;
        let copies = 0;
        const copy = spyOn(Uint8Array.prototype, "set").mockImplementation(function (this: Uint8Array, source, offset) {
          if (source === body) {
            copies += 1;
            clock.now += 1_000;
          }
          realSet.call(this, source, offset);
        });
        try {
          const opts = { binary: true, timeoutMs: 1_000 };
          const failure = await rejectionOf(managed
            ? client.callBinary("m", body, opts)
            : client.request(await client.routeOpen({ kind: "management_surface", module_id: "m" }, IDENTITY), body, opts));
          expect(failure).toMatchObject(managed ? { kind: "not_sent", code: "request_deadline" } : { code: "request_deadline" });
          expect(copies).toBe(1);
          // This one follows on the same socket, and on a route with a window it needs the only slot.
          await client.call("m", "mutate", { n: 2 });
          expect(stats.dataBodies).toEqual([{ method: "mutate", params: { n: 2 } }]);
        } finally {
          copy.mockRestore();
          client.close();
        }
      });
    }

    test(`on ${route}, a resend uses the bytes of the first send`, async () => {
      const { connFile } = tempConnectionFile();
      const stats = newStats();
      const daemon = await startFakeDaemon({ stats, requestWindow, dataMode: "unknown-channel-once" });
      writeConnectionFile(connFile, daemon.port);
      const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
      try {
        let encoded = 0;
        const params = { toJSON: () => { encoded += 1; return { n: encoded }; } };
        expect(await client.call<unknown>("m", "mutate", params)).toEqual({ method: "mutate", params: { n: 1 } });
        expect(stats.dataBodies).toEqual([{ method: "mutate", params: { n: 1 } }, { method: "mutate", params: { n: 1 } }]);
        expect(encoded).toBe(1);
      } finally {
        client.close();
      }
    });
  }

  test("an in-flight channel-0 request suspends conviction: silence is self-explained", async () => {
    // The daemon works on catalog.list inside its connection loop. A probe Ping
    // sent behind it sits unread — silence explained by OUR OWN control op, not by a dead
    // socket — so the probe must not convict while one is in flight. The fake
    // parks catalog.list forever and goes deaf on data (worst case: even the
    // Ping is unanswered); the gate must still withhold conviction, keeping
    // the ORIGINAL connection: both later deadline errors ride it (accepts
    // stays 1) rather than reconnecting onto a fresh one.
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, dataMode: "half-open", holdCatalogList: true });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      reconnectBackoff: { baseMs: 1, capMs: 5, maxAttempts: 4 },
      timeoutArbitrationGraceMs: 10,
      livenessProbeWindowMs: 40,
    });

    try {
      // Parked forever server-side: this channel-0 pending is the explanation
      // the gate consults. Settled locally by client.close() in finally.
      const held = client.catalogList().catch(() => {});
      await new Promise((resolve) => setTimeout(resolve, 20));

      // The first call also opens the route, which a loaded CI runner can take
      // longer than 60 ms to answer. Give it room so its deadline lands on the
      // deaf data request this test is about, not on route.open.
      expect(await rejectionOf(client.call("managed-provider", "mutate", { n: 1 }, { timeoutMs: 400 }))).toMatchObject({
        code: "deadline_exceeded_no_drop_observed",
      });
      // Probe window elapses; WITHOUT the gate this convicts and the next call
      // would open a second connection.
      await new Promise((resolve) => setTimeout(resolve, 150));
      expect(await rejectionOf(client.call("managed-provider", "mutate", { n: 2 }, { timeoutMs: 60 }))).toMatchObject({
        code: "deadline_exceeded_no_drop_observed",
      });
      expect(stats.connections).toBe(1);
      void held;
    } finally {
      client.close();
    }
  });

  test("a half-open socket is convicted by the liveness probe and the next call reconnects", async () => {
    // The peer accepts one request then vanishes WITHOUT a FIN/RST (host
    // sleep/wake shape): the deadline settles as deadline-no-drop, which
    // deliberately keeps the socket — so without the probe this client would
    // pin every future call to the corpse forever (the 2026-08-22 session
    // outage). The probe's Ping goes unanswered, the socket is convicted and
    // closed, and the NEXT call must reconnect and succeed.
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, dataMode: "half-open" });
    writeConnectionFile(connFile, daemon.port);

    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      reconnectBackoff: { baseMs: 1, capMs: 5, maxAttempts: 4 },
      timeoutArbitrationGraceMs: 10,
      livenessProbeWindowMs: 40,
    });

    try {
      expect(await rejectionOf(client.call("managed-provider", "mutate", { n: 1 }, { timeoutMs: 60 }))).toMatchObject({
        kind: "outcome_unknown",
        code: "deadline_exceeded_no_drop_observed",
      });
      // Let the probe window elapse and the conviction land.
      await new Promise((resolve) => setTimeout(resolve, 150));
      // The corpse is closed: this call reconnects (second daemon connection,
      // fresh route) and completes against the now-normal serving arm.
      const reply = await client.call("managed-provider", "mutate", { n: 2 }, { timeoutMs: 1_000 });
      expect(reply).toMatchObject({ params: { n: 2 } });
      expect(stats.connections).toBe(2);
    } finally {
      client.close();
    }
  });
});

describe("managed route.open across a module restart", () => {
  // A stand-in for a module that restarts: every route.open is refused with
  // module_reloading until the fake clock reaches `backAtMs`.
  async function restartingDaemon(clock: { now: () => number }, backAtMs: number): Promise<string> {
    const { connFile } = tempConnectionFile();
    const daemon = await startFakeDaemon({
      stats: newStats(),
      onRouteOpen: (_moduleId, answer) => {
        void answer(clock.now() < backAtMs ? { code: "module_reloading", message: "module is reloading" } : undefined);
      },
    });
    writeConnectionFile(connFile, daemon.port);
    return connFile;
  }

  // mulberry32: a small seeded generator, so jittered delays are reproducible.
  function seededRandom(seed: number): () => number {
    let state = seed >>> 0;
    return () => {
      state = (state + 0x6d2b79f5) >>> 0;
      let x = state;
      x = Math.imul(x ^ (x >>> 15), x | 1);
      x ^= x + Math.imul(x ^ (x >>> 7), x | 61);
      return ((x ^ (x >>> 14)) >>> 0) / 4294967296;
    };
  }

  test("the default retry deadline outlasts a 60s restart and the call succeeds", async () => {
    const clock = fakeClock();
    const connFile = await restartingDaemon(clock, 60_000);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, now: clock.now, sleep: clock.sleep });
    try {
      expect(await client.call<unknown>("restarting", "echo", { n: 1 })).toEqual({ method: "echo", params: { n: 1 } });
      expect(clock.now()).toBeGreaterThanOrEqual(60_000);
    } finally {
      client.close();
    }
  });

  test("a call timeout shorter than the retry deadline ends the retries at the call timeout", async () => {
    const clock = fakeClock();
    const connFile = await restartingDaemon(clock, 60_000);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, now: clock.now, sleep: clock.sleep });
    try {
      expect(await rejectionOf(client.call("restarting", "echo", { n: 1 }, { timeoutMs: 10_000 }))).toMatchObject({
        kind: "not_sent",
        code: "module_reloading",
      });
      // Retry sleeps are cut to the time left, so the loop stops at 10s exactly.
      expect(clock.now()).toBeGreaterThanOrEqual(9_999);
      expect(clock.now()).toBeLessThanOrEqual(10_001);
    } finally {
      client.close();
    }
  });

  test("two routes refused together retry after different jittered delays", async () => {
    const { connFile } = tempConnectionFile();
    const refusedOnce = new Set<string | undefined>();
    const daemon = await startFakeDaemon({
      stats: newStats(),
      onRouteOpen: (moduleId, answer) => {
        if (refusedOnce.has(moduleId)) {
          void answer();
          return;
        }
        refusedOnce.add(moduleId);
        void answer({ code: "module_reloading", message: "module is reloading" });
      },
    });
    writeConnectionFile(connFile, daemon.port);
    const sleeps: number[] = [];
    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      random: seededRandom(42),
      sleep: async (ms) => {
        sleeps.push(ms);
      },
    });
    try {
      await Promise.all([client.call("alpha", "echo", {}), client.call("beta", "echo", {})]);
      expect(sleeps.length).toBe(2);
      // Equal jitter keeps half of the 100ms base delay and randomizes the rest.
      for (const ms of sleeps) {
        expect(ms).toBeGreaterThanOrEqual(50);
        expect(ms).toBeLessThan(100);
      }
      expect(sleeps[0]).not.toBe(sleeps[1]);
    } finally {
      client.close();
    }
  });

  test("twenty concurrent opens never have more than eight outstanding at the daemon", async () => {
    const { connFile } = tempConnectionFile();
    let outstanding = 0;
    let maxOutstanding = 0;
    const held: (() => Promise<void>)[] = [];
    let flushTimer: ReturnType<typeof setTimeout> | undefined;
    // Answer the held opens only once no new open has arrived for a while, so
    // every open the client can send at once is outstanding together first.
    const scheduleFlush = (): void => {
      if (flushTimer !== undefined) clearTimeout(flushTimer);
      flushTimer = setTimeout(() => {
        for (const answer of held.splice(0)) {
          outstanding -= 1;
          void answer();
        }
      }, 25);
    };
    const daemon = await startFakeDaemon({
      stats: newStats(),
      onRouteOpen: (_moduleId, answer) => {
        outstanding += 1;
        maxOutstanding = Math.max(maxOutstanding, outstanding);
        held.push(() => answer());
        scheduleFlush();
      },
    });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      const calls = Array.from({ length: 20 }, (_, i) => client.call(`module-${i}`, "echo", { i }));
      const replies = await Promise.all(calls);
      expect(replies).toHaveLength(20);
      expect(maxOutstanding).toBe(8);
    } finally {
      client.close();
    }
  });

  test("an exhausted deadline names the module_reloading refusal, not the later admission pressure", async () => {
    const clock = fakeClock();
    const { connFile } = tempConnectionFile();
    let opens = 0;
    const daemon = await startFakeDaemon({
      stats: newStats(),
      onRouteOpen: (_moduleId, answer) => {
        opens += 1;
        void answer(
          opens <= 2
            ? { code: "module_reloading", message: "module is reloading", detail: { reason: "restart" } }
            : {
                code: "target_unavailable",
                message: "connection already has 8 route.open binds in flight (limit 8); retry after one settles",
              },
        );
      },
    });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({
      connectionFile: connFile,
      identity: IDENTITY,
      now: clock.now,
      sleep: clock.sleep,
      routeOpenRetryDeadlineMs: 5_000,
    });
    try {
      const error = await client.call("restarting", "echo", {}).catch((err: unknown) => err);
      expect(opens).toBeGreaterThan(2);
      // The error's kind and code still come from the most recent refusal;
      // only the description changes.
      expect(error).toMatchObject({ kind: "not_sent", code: "target_unavailable" });
      expect((error as Error).message).toStartWith(
        "route.open failed for module restarting: module_reloading (reason restart): module is reloading",
      );
    } finally {
      client.close();
    }
  });
});

describe("two calls that share one route.open", () => {
  const RELOADING = { code: "module_reloading", message: "module is reloading" };

  async function connectTo(options: Omit<FakeDaemonOptions, "stats">): Promise<{ client: SubcClient; stats: FakeStats }> {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ ...options, stats });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, reconnectBackoff: BACKOFF });
    return { client, stats };
  }

  test("a patient call opens the route itself when the other call's time ends in refusals", async () => {
    let back = false;
    const { client, stats } = await connectTo({ onRouteOpen: (_moduleId, answer) => void answer(back ? undefined : RELOADING) });
    try {
      const short = rejectionOf(client.call("restarting", "status", {}, { timeoutMs: 150 }));
      const patient = client.call<unknown>("restarting", "work", {});
      expect(await short).toMatchObject({ kind: "not_sent", code: "module_reloading" });
      back = true;
      expect(await patient).toEqual({ method: "work", params: {} });
      expect(stats.dataRequests).toBe(1);
    } finally {
      client.close();
    }
  });

  test("a patient call opens the route itself when the other call's open got no answer", async () => {
    let late: (() => Promise<void>) | undefined;
    const { client, stats } = await connectTo({
      onRouteOpen: (_moduleId, answer) => {
        if (late) void answer();
        else late = () => answer();
      },
    });
    try {
      const short = rejectionOf(client.call("slow", "status", {}, { timeoutMs: 150 }));
      const patient = client.call<unknown>("slow", "work", {}, { timeoutMs: 5_000 });
      expect(await short).toMatchObject({ kind: "not_sent", code: "request_deadline" });
      expect(await patient).toEqual({ method: "work", params: {} });
      expect(stats.routeOpens).toBe(2);
      // The first open is answered after all: that route is closed, not kept beside the other.
      await late!();
      await waitFor(() => stats.goodbyes.length === 1, "the late route to be closed");
      expect(stats.goodbyes).toEqual([42]);
      expect(stats.connections).toBe(1);
    } finally {
      client.close();
    }
  });

  test("a final refusal counts for both calls", async () => {
    const { client, stats } = await connectTo({ routeOpenError: { code: "unknown_module", message: "no such module" } });
    try {
      const outcomes = await Promise.all([
        rejectionOf(client.call("absent", "status", {}, { timeoutMs: 5_000 })),
        rejectionOf(client.call("absent", "work", {})),
      ]);
      for (const outcome of outcomes) expect(outcome).toMatchObject({ kind: "terminal", code: "unknown_module" });
      expect(stats.routeOpens).toBe(1);
    } finally {
      client.close();
    }
  });

  test("a call that was aborted while it waited ends with the other call", async () => {
    const { client, stats } = await connectTo({ onRouteOpen: () => {} });
    const abort = new AbortController();
    try {
      const short = rejectionOf(client.call("slow", "status", {}, { timeoutMs: 150 }));
      const aborted = rejectionOf(client.call("slow", "work", {}, { signal: abort.signal }));
      await waitFor(() => stats.routeOpens === 1, "the shared route.open");
      abort.abort();
      expect(await short).toMatchObject({ kind: "not_sent" });
      expect(await aborted).toMatchObject({ kind: "not_sent" });
      await client.catalogList();
      expect(stats.routeOpens).toBe(1);
      expect(stats.dataRequests).toBe(0);
    } finally {
      client.close();
    }
  });

  test("a session closed while its route opens is not opened again by the waiting call", async () => {
    let late: (() => Promise<void>) | undefined;
    const { client, stats } = await connectTo({ onRouteOpen: (_moduleId, answer) => { late = () => answer(); } });
    try {
      const short = rejectionOf(client.call("slow", "status", {}, { timeoutMs: 150 }));
      const patient = rejectionOf(client.call("slow", "work", {}));
      await waitFor(() => stats.routeOpens === 1, "the shared route.open");
      await client.closeManagedRoute({ kind: "management_surface", module_id: "slow" }, IDENTITY);
      expect(await short).toMatchObject({ kind: "not_sent" });
      expect(await patient).toMatchObject({ kind: "not_sent" });
      await late!();
      await waitFor(() => stats.goodbyes.length === 1, "the late route to be closed");
      expect(stats.routeOpens).toBe(1);
      expect(stats.dataRequests).toBe(0);
    } finally {
      client.close();
    }
  });
});

describe("managed routes after a service restart", () => {
  const TARGET = { kind: "management_surface", module_id: "m" } as const;

  // A client whose first service stopped, and whose second one answers each
  // route.open as `answer` says. The client hasn't connected to it yet.
  async function restarted(
    onRouteOpen: (open: number, answer: Parameters<NonNullable<FakeDaemonOptions["onRouteOpen"]>>[1]) => void,
  ): Promise<{ client: SubcClient; stats: FakeStats }> {
    const { connFile } = tempConnectionFile();
    const first = await startFakeDaemon({ stats: newStats() });
    writeConnectionFile(connFile, first.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, reconnectBackoff: BACKOFF });
    await client.call("m", "echo", { n: 1 });
    await first.stop();
    await waitFor(() => clientClosedErr(client) !== null, "client to observe the restart");
    const stats = newStats();
    const second = await startFakeDaemon({ stats, onRouteOpen: (_moduleId, answer) => onRouteOpen(stats.routeOpens, answer) });
    writeConnectionFile(connFile, second.port);
    return { client, stats };
  }

  for (const refusedFirst of [true, false]) {
    test(`the session has one route, and closing it leaves none (${refusedFirst ? "module still starting" : "module ready"})`, async () => {
      const { client, stats } = await restarted((open, answer) => {
        void answer(refusedFirst && open === 1 ? { code: "module_reloading", message: "module is starting" } : undefined);
      });
      try {
        for (const n of [2, 3, 4]) await client.call("m", "echo", { n });
        expect(stats.dataRequests).toBe(3);
        expect(stats.routeOpens).toBe(refusedFirst ? 2 : 1);
        await client.closeManagedRoute(TARGET, IDENTITY);
        await waitFor(() => stats.goodbyes.length === 1, "the route to be closed");
        expect(stats.goodbyes).toEqual([41]);
      } finally {
        client.close();
      }
    });
  }

  test("a session closed while its route opens after the restart keeps no route", async () => {
    let accept: (() => Promise<void>) | undefined;
    const { client, stats } = await restarted((_open, answer) => { accept = () => answer(); });
    try {
      const call = rejectionOf(client.call("m", "echo", { n: 2 }));
      await waitFor(() => accept !== undefined, "the route.open after the restart");
      await client.closeManagedRoute(TARGET, IDENTITY);
      await accept!();
      expect(await call).toMatchObject({ kind: "not_sent", code: "route_closed" });
      await waitFor(() => stats.goodbyes.length === 1, "the route to be closed");
      expect(stats.dataRequests).toBe(0);
    } finally {
      client.close();
    }
  });
});

describe("a route.open without an answer", () => {
  const FAST = { reconnectBackoff: BACKOFF, timeoutArbitrationGraceMs: 10, livenessProbeWindowMs: 40 };

  test("on a dead connection, the next call gets a new connection", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, deafAtRouteOpenOnConnection: 1 });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, ...FAST });
    try {
      expect(await rejectionOf(client.call("m", "echo", { n: 1 }, { timeoutMs: 150 }))).toMatchObject({
        kind: "not_sent", code: "request_deadline",
      });
      // Called at once, so its own route.open waits on the dead connection when the check ends.
      expect(await client.call<unknown>("m", "echo", { n: 2 }, { timeoutMs: 3_000 })).toEqual({ method: "echo", params: { n: 2 } });
      expect(stats.connections).toBe(2);
      expect(stats.dataRequests).toBe(1);
    } finally {
      client.close();
    }
  });

  for (const otherWaits of [false, true]) {
    test(`on a dead connection with an open watch${otherWaits ? " and another session's waiting route.open" : ""}, the next call gets a new connection`, async () => {
      const { connFile } = tempConnectionFile();
      const stats = newStats();
      const daemon = await startFakeDaemon({ stats, deafAtRouteOpenOnConnection: 1 });
      writeConnectionFile(connFile, daemon.port);
      const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, ...FAST });
      try {
        let events = 0;
        const watch = client.catalogWatch(() => { events += 1; });
        watch.closed.catch(() => undefined);
        await waitFor(() => events === 1, "the watch's first answer");
        const other = otherWaits
          ? client.call<unknown>("m", "echo", { n: 0 }, { identity: { ...IDENTITY, session: "other" }, timeoutMs: 3_000 })
          : undefined;
        // Handled where it's awaited below; a failure before that must not end the test run.
        other?.catch(() => undefined);
        if (other) await waitFor(() => stats.routeOpens === 1, "the other session's route.open");
        expect(await rejectionOf(client.call("m", "echo", { n: 1 }, { timeoutMs: 150 }))).toMatchObject({
          kind: "not_sent", code: "request_deadline",
        });
        expect(await client.call<unknown>("m", "echo", { n: 2 }, { timeoutMs: 2_000 })).toEqual({ method: "echo", params: { n: 2 } });
        if (other) expect(await other).toEqual({ method: "echo", params: { n: 0 } });
        expect(await watch.ended).toEqual({ kind: "connection_lost" });
        expect(stats.connections).toBe(2);
      } finally {
        client.close();
      }
    });
  }

  test("a watch without a first answer delays the check only as long as a request may take", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, deafAtWatchOnConnection: 1 });
    writeConnectionFile(connFile, daemon.port);
    let ahead = 0;
    let clockAhead = 0;
    const client = await SubcClient.connect({
      connectionFile: connFile, identity: IDENTITY, ...FAST, now: () => Date.now() + clockAhead,
    });
    const realNow = performance.now.bind(performance);
    const elapsed = spyOn(performance, "now").mockImplementation(() => realNow() + ahead);
    try {
      // One call while the service still answers, so that the calls below ask only for a route.
      await client.call("earlier", "echo", {});
      const watch = client.catalogWatch(() => {});
      watch.closed.catch(() => undefined);
      // A clock that is set forward doesn't make the watch any older.
      clockAhead = DEFAULT_REQUEST_TIMEOUT_MS;
      expect(await rejectionOf(client.call("m", "echo", { n: 1 }, { timeoutMs: 150 }))).toMatchObject({ code: "request_deadline" });
      // Outlast the 40 ms a check would take: the watch may still be answered.
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(clientClosedErr(client)).toBeNull();

      ahead = DEFAULT_REQUEST_TIMEOUT_MS;
      expect(await rejectionOf(client.call("m", "echo", { n: 2 }, { timeoutMs: 150 }))).toMatchObject({ code: "request_deadline" });
      expect(await client.call<unknown>("m", "echo", { n: 3 }, { timeoutMs: 2_000 })).toEqual({ method: "echo", params: { n: 3 } });
      expect(await watch.ended).toEqual({ kind: "connection_lost" });
      expect(stats.connections).toBe(2);
    } finally {
      elapsed.mockRestore();
      client.close();
    }
  });

  test("behind a control request the service works on in its loop, the connection isn't checked", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, holdCatalogList: true, deafAtRouteOpenOnConnection: 1 });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, ...FAST });
    try {
      const held = client.catalogList().catch(() => undefined);
      expect(await rejectionOf(client.call("m", "echo", { n: 1 }, { timeoutMs: 150 }))).toMatchObject({ code: "request_deadline" });
      // Outlast the 40 ms a check would take, so a wrong start would have closed the connection.
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(stats.connections).toBe(1);
      expect(stats.closedConnections).toBe(0);
      expect(clientClosedErr(client)).toBeNull();
      void held;
    } finally {
      client.close();
    }
  });

  test("from a module that is only slow, the connection stays, also while the next open waits", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    let answerSecond: (() => Promise<void>) | undefined;
    const daemon = await startFakeDaemon({
      stats,
      onRouteOpen: (_moduleId, answer) => { if (stats.routeOpens === 2) answerSecond = () => answer(); },
    });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, ...FAST });
    try {
      expect(await rejectionOf(client.call("m", "echo", { n: 1 }, { timeoutMs: 150 }))).toMatchObject({
        kind: "not_sent", code: "request_deadline",
      });
      const second = client.call<unknown>("m", "echo", { n: 2 });
      await waitFor(() => stats.pings === 1 && answerSecond !== undefined, "the check of the connection and the next route.open");
      // Outlast the check's 40 ms, so a wrong verdict would have closed the connection.
      await new Promise((resolve) => setTimeout(resolve, 100));
      await answerSecond!();
      expect(await second).toEqual({ method: "echo", params: { n: 2 } });
      expect(stats.connections).toBe(1);
      expect(stats.closedConnections).toBe(0);
    } finally {
      client.close();
    }
  });
});

describe("a call whose time runs out before its route.open", () => {
  const FAST = { reconnectBackoff: BACKOFF, timeoutArbitrationGraceMs: 10, livenessProbeWindowMs: 40 };

  test("while a living service is slow with server.describe, the connection and another session's call stay", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    let answerDescribe: (() => Promise<void>) | undefined;
    let answerHeld: (() => Promise<void>) | undefined;
    const daemon = await startFakeDaemon({
      stats,
      onDescribe: (answer) => { answerDescribe = answer; },
      onHeldData: (reply) => { answerHeld = reply; },
    });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, ...FAST });
    try {
      const short = rejectionOf(client.call("m", "echo", { n: 1 }, { timeoutMs: 150 }));
      const other = client.call<unknown>("m", "hold", { n: 2 }, { identity: { ...IDENTITY, session: "other" } });
      // Handled where it's awaited below; a failure before that must not end the test run.
      other.catch(() => undefined);
      const error = await short;
      expect(error).toMatchObject({ kind: "not_sent", code: "request_deadline" });
      expect((error as Error).message).toContain("server.describe");
      expect((error as Error).message).not.toContain("slot");
      await answerDescribe!();
      await waitFor(() => stats.pings === 1, "the check of the connection");
      await waitFor(() => answerHeld !== undefined, "the other session's call to run");
      // Outlast the 40 ms a check takes, so a wrong verdict would have closed the connection.
      await new Promise((resolve) => setTimeout(resolve, 100));
      await answerHeld!();
      expect(await other).toEqual({ method: "hold", params: { n: 2 } });
      expect(stats.dataRequests).toBe(1);
      expect(stats.routeOpens).toBe(1);
      expect(stats.connections).toBe(1);
      expect(stats.closedConnections).toBe(0);
    } finally {
      client.close();
    }
  });

  test("on a dead connection, the check closes it and the next call gets a new one", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, deafAtDescribeOnConnection: 1 });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, ...FAST });
    try {
      expect(await rejectionOf(client.call("m", "echo", { n: 1 }, { timeoutMs: 150 }))).toMatchObject({
        kind: "not_sent", code: "request_deadline",
      });
      expect(clientClosedErr(client)).toBeNull();
      await waitFor(() => clientClosedErr(client) !== null, "the check of the connection");
      expect(clientClosedErr(client)!.message).toContain("liveness probe");
      expect(stats.connections).toBe(1);
      expect(await client.call<unknown>("m", "echo", { n: 2 }, { timeoutMs: 3_000 })).toEqual({ method: "echo", params: { n: 2 } });
      expect(stats.connections).toBe(2);
      expect(stats.dataRequests).toBe(1);
    } finally {
      client.close();
    }
  });

  test("a route.open whose write isn't finished in time ends as a deadline and keeps the connection", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    let late: (() => Promise<void>) | undefined;
    const daemon = await startFakeDaemon({
      stats,
      onRouteOpen: (moduleId, answer) => {
        if (moduleId === "slow") late = () => answer();
        else void answer();
      },
    });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, ...FAST });
    try {
      // One call first, so that the next one sends only its route.open.
      await client.call("earlier", "echo", {});
      const socket = (client as unknown as { sock: { sock: Socket } }).sock.sock;
      const write = socket.write;
      const writeNow = write.bind(socket) as (bytes: Uint8Array, done: (error?: Error | null) => void) => boolean;
      // The bytes go out, but the socket reports it only after the call's time.
      socket.write = ((bytes: Uint8Array, done: (error?: Error | null) => void) =>
        writeNow(bytes, (error) => setTimeout(() => done(error), 300))) as typeof socket.write;
      expect(await rejectionOf(client.call("slow", "echo", {}, { timeoutMs: 100 }))).toMatchObject({
        kind: "not_sent", code: "request_deadline",
      });
      socket.write = write;
      await late!();
      await waitFor(() => stats.goodbyes.length === 1, "the late route to be closed");
      expect(stats.goodbyes).toEqual([42]);
      expect(await client.call<unknown>("earlier", "echo", { n: 2 })).toEqual({ method: "echo", params: { n: 2 } });
      expect(stats.connections).toBe(1);
    } finally {
      client.close();
    }
  });

  test("during a reconnect, the error names the deadline, not route slots", async () => {
    const { connFile } = tempConnectionFile();
    const first = await startFakeDaemon({ stats: newStats() });
    writeConnectionFile(connFile, first.port);
    let ahead = 0;
    const stats = newStats();
    const client = await SubcClient.connect({
      connectionFile: connFile, identity: IDENTITY, ...FAST,
      now: () => Date.now() + ahead,
      // The service is back only after the call's time.
      sleep: async () => {
        ahead = 60_000;
        writeConnectionFile(connFile, (await startFakeDaemon({ stats })).port);
      },
    });
    try {
      await first.stop();
      await waitFor(() => clientClosedErr(client) !== null, "client to observe the stop");
      const error = await rejectionOf(client.call("m", "echo", {}, { timeoutMs: 5_000 }));
      expect(error).toMatchObject({ kind: "not_sent", code: "request_deadline" });
      expect((error as Error).message).not.toContain("slot");
      expect(stats.routeOpens).toBe(0);
    } finally {
      client.close();
    }
  });
});

describe("scoped route opens", () => {
  const scope: RouteScope = { owner: { kind: "reserved", module_id: "session-owner" }, ref: "session-α", scopeEpoch: 7 };

  test("bind proof selector matches the Rust golden on direct and managed opens", async () => {
    const golden = JSON.parse(readFileSync(new URL("../../../crates/subc-protocol/tests/golden/scope_selector_with_bind_proof.json", import.meta.url), "utf8")) as {
      owner: RouteScope["owner"]; ref: string; scope_epoch: number; bind_proof: string;
    };
    const selector: RouteScope = { owner: golden.owner, ref: golden.ref, scopeEpoch: golden.scope_epoch, bindProof: golden.bind_proof };
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      const target = { kind: "management_surface", module_id: "proof-provider" } as const;
      await client.routeOpen(target, IDENTITY, { scope: selector, consumerIdentity: null });
      await client.call(target.module_id, "echo", {}, { scope: selector, consumerIdentity: null });
      expect(stats.routeOpenBodies).toHaveLength(2);
      for (const body of stats.routeOpenBodies) expect(JSON.parse(body.toString()).scope).toEqual(golden);
      await client.call(target.module_id, "echo", {}, { scope: { ...selector, bindProof: "different" }, consumerIdentity: null });
      await client.call(target.module_id, "echo", {}, { scope: { ...selector, bindProof: undefined }, consumerIdentity: null });
      expect(stats.routeOpens).toBe(4);
    } finally { client.close(); }
  });

  for (const code of ["scope_bind_proof_required", "scope_bind_proof_mismatch"]) {
    test(`${code} never retries or sends data`, async () => {
      const { connFile } = tempConnectionFile();
      const stats = newStats();
      const daemon = await startFakeDaemon({ stats, routeOpenError: { code, message: "scope proof refused" } });
      writeConnectionFile(connFile, daemon.port);
      const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
      try {
        expect(await rejectionOf(client.call("proof-provider", "echo", {}, { scope, consumerIdentity: null }))).toMatchObject({ code, kind: "terminal" });
        expect(stats.routeOpens).toBe(1);
        expect(stats.dataRequests).toBe(0);
      } finally { client.close(); }
    });
  }

  test("scope selector is sent byte-for-byte on direct and managed opens", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      const target = { kind: "management_surface", module_id: "scoped-provider" } as const;
      await client.routeOpen(target, IDENTITY, { scope, consumerIdentity: null });
      await client.call(target.module_id, "echo", {}, { scope, consumerIdentity: null });
      const expected = Buffer.from('{"op":"route.open","busy_refusals":true,"target":{"kind":"management_surface","module_id":"scoped-provider"},"identity":{"project_root":"/tmp/subc-client-test","harness":"bun","session":"managed"},"scope":{"owner":{"kind":"reserved","module_id":"session-owner"},"ref":"session-α","scope_epoch":7}}', "utf8");
      expect(stats.routeOpenBodies).toEqual([expected, expected]);
    } finally { client.close(); }
  });

  test("unscoped direct and managed opens omit the scope key", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      await client.routeOpen({ kind: "management_surface", module_id: "plain" }, IDENTITY, { consumerIdentity: null });
      await client.call("plain", "echo", {}, { consumerIdentity: null });
      expect(stats.routeOpenBodies).toHaveLength(2);
      for (const body of stats.routeOpenBodies) expect(Object.hasOwn(JSON.parse(body.toString()), "scope")).toBe(false);
    } finally { client.close(); }
  });

  test("cached routes isolate owner ref and epoch from each other and from unscoped", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      const selectors = [
        scope,
        { ...scope, owner: { kind: "reserved", module_id: "other-owner" } as const },
        { ...scope, ref: "other-session" },
        { ...scope, scopeEpoch: 8 },
        undefined,
      ];
      for (const selector of selectors) {
        // Overlapping calls for the same tuple must still share one pending open.
        await Promise.all([1, 2].map(() => client.call("pooled", "echo", {}, { scope: selector, consumerIdentity: null })));
      }
      expect(stats.routeOpens).toBe(5);
      const channels = stats.requestFrames.filter((frame) => frame.channel !== 0).map((frame) => frame.channel);
      expect(channels).toHaveLength(10);
      expect(new Set(channels).size).toBe(5);
      for (let i = 0; i < channels.length; i += 2) expect(channels[i]).toBe(channels[i + 1]);
      // A fresh object with the same selector must find its existing route.
      await client.call("pooled", "echo", {}, { scope: { ...scope, owner: { ...scope.owner } }, consumerIdentity: null });
      expect(stats.routeOpens).toBe(5);
    } finally { client.close(); }
  });

  test("invalid scope selectors and missing epochs are refused locally", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      const invalid: unknown[] = [
        { owner: scope.owner, ref: scope.ref },
        ...[-1, 0.5, NaN, Infinity, Number.MAX_SAFE_INTEGER + 1, null, "7"].map((scopeEpoch) => ({ ...scope, scopeEpoch })),
        { ...scope, owner: { kind: "reserved", module_id: "" } },
        { ...scope, owner: "" },
        { ...scope, owner: null },
        { ...scope, ref: "" },
        { ...scope, ref: 123 },
      ];
      for (const selector of invalid) {
        const code = (selector as { scopeEpoch?: unknown }).scopeEpoch === undefined ? "scope_epoch_required" : "invalid_scope";
        const opts = { scope: selector as RouteScope, consumerIdentity: null };
        expect(await rejectionOf(client.routeOpen({ kind: "management_surface", module_id: "invalid" }, IDENTITY, opts))).toMatchObject({ code });
        expect(await rejectionOf(client.call("invalid", "echo", {}, opts))).toMatchObject({ code });
        expect(await rejectionOf(client.callBinary("invalid", new Uint8Array(), opts))).toMatchObject({ code });
      }
      expect(stats.routeOpens).toBe(0);
      expect(stats.dataRequests).toBe(0);
      expect(stats.requestFrames).toHaveLength(0);
      for (const scopeEpoch of [0, Number.MAX_SAFE_INTEGER]) {
        await client.routeOpen({ kind: "management_surface", module_id: "valid" }, IDENTITY, { scope: { ...scope, scopeEpoch }, consumerIdentity: null });
      }
      expect(stats.routeOpens).toBe(2);
      expect(stats.routeOpenBodies.map((body) => JSON.parse(body.toString()).scope.scope_epoch)).toEqual([0, Number.MAX_SAFE_INTEGER]);
    } finally { client.close(); }
  });

  test("non-reserved owner principals reach the daemon unchanged for policy refusal", async () => {
    const { connFile } = tempConnectionFile();
    const stats = newStats();
    const daemon = await startFakeDaemon({ stats, routeOpenError: { code: "scope_not_live", message: "owner owns no scopes" } });
    writeConnectionFile(connFile, daemon.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY });
    try {
      for (const kind of ["direct", "unverified"] as const) {
        expect(await rejectionOf(client.call("policy", "echo", {}, { scope: { ...scope, owner: { kind } }, consumerIdentity: null }))).toMatchObject({ code: "scope_not_live", kind: "terminal" });
      }
      expect(stats.routeOpenBodies.map((body) => JSON.parse(body.toString()).scope.owner)).toEqual([{ kind: "direct" }, { kind: "unverified" }]);
    } finally { client.close(); }
  });

  test("cached scopes are snapshotted and reopened on a new daemon incarnation", async () => {
    const { connFile } = tempConnectionFile();
    const firstStats = newStats();
    const first = await startFakeDaemon({ stats: firstStats, closeAfterDataResponses: 1 });
    writeConnectionFile(connFile, first.port);
    const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, reconnectBackoff: BACKOFF, sleep: async () => {} });
    const original: RouteScope = { ...scope, owner: { ...scope.owner } };
    const mutable: RouteScope = { ...original, owner: { ...original.owner } };
    try {
      await client.call("reconnect", "echo", {}, { scope: mutable, consumerIdentity: null });
      await waitFor(() => clientClosedErr(client) !== null, "client observes daemon close");
      await first.stop();
      mutable.ref = "changed-by-caller";
      mutable.scopeEpoch = 99;
      if (mutable.owner.kind === "reserved") mutable.owner.module_id = "changed-owner";
      const secondStats = newStats();
      const daemonId = Uint8Array.from(Array(16).fill(0x55));
      const second = await startFakeDaemon({ stats: secondStats, daemonId });
      writeConnectionFile(connFile, second.port, KEY, daemonId);
      await client.call("reconnect", "echo", {}, { scope: original, consumerIdentity: null });
      expect(client.conn.daemonId).toEqual(daemonId);
      expect(firstStats.routeOpens).toBe(1);
      expect(secondStats.routeOpens).toBe(1);
      expect(secondStats.dataRequests).toBe(1);
      // The fake deliberately reuses the channel: a new route.open, not its number,
      // is the evidence that the earlier incarnation's handle was not shared.
      expect(secondStats.routeOpenBodies).toEqual(firstStats.routeOpenBodies);
    } finally { client.close(); }
  });

  for (const priorRefusal of [true, false]) {
    test(`local route.open timeout ${priorRefusal ? "preserves the last refusal" : "without a prior refusal"} is not_sent`, async () => {
      const { connFile } = tempConnectionFile();
      const stats = newStats();
      const refusals = priorRefusal ? ["module_reloading", "scope_not_synced"] : [];
      let delayedAnswer: (() => Promise<void>) | undefined;
      const daemon = await startFakeDaemon({
        stats,
        onRouteOpen: (_moduleId, answer) => {
          const code = refusals[stats.routeOpens - 1];
          if (code) void answer({ code, message: "retry scope" });
          // Hold the final reply until the local control timer has settled the
          // call, so a fast daemon cannot accidentally bypass the timeout path.
          else delayedAnswer = () => answer({ code: "scope_changed", message: "late refusal" });
        },
      });
      writeConnectionFile(connFile, daemon.port);
      const clock = { now: 0 };
      const client = await SubcClient.connect({
        connectionFile: connFile,
        identity: IDENTITY,
        reconnectBackoff: { ...BACKOFF, baseMs: 75, capMs: 150 },
        now: () => clock.now,
        random: () => 1,
        sleep: async (ms) => { clock.now += ms; },
      });
      try {
        const error = await rejectionOf(client.call("retry", "echo", {}, { scope, consumerIdentity: null, timeoutMs: 500 }));
        expect(error).toMatchObject({
          kind: "not_sent",
          code: priorRefusal ? "scope_not_synced" : "request_deadline",
        });
        // The injected retry clock stops before the deadline even though the
        // real control-RPC timer expires. Classification must trust that timer.
        expect(clock.now).toBe(priorRefusal ? 225 : 0);
        expect(stats.routeOpens).toBe(refusals.length + 1);
        expect(stats.dataRequests).toBe(0);
        expect(delayedAnswer).toBeDefined();
        await delayedAnswer!();
      } finally { client.close(); }
    });
  }

  for (const code of ["scope_not_synced", "scope_changed"]) {
    test(`${code} retries the same scoped selector within the caller deadline`, async () => {
      const { connFile } = tempConnectionFile();
      const stats = newStats();
      const daemon = await startFakeDaemon({ stats, routeOpenFailFirst: { count: 2, code, message: "retry scope" } });
      writeConnectionFile(connFile, daemon.port);
      const client = await SubcClient.connect({ connectionFile: connFile, identity: IDENTITY, reconnectBackoff: BACKOFF });
      try {
        expect(await client.call<unknown>("retry", "echo", {}, { scope, consumerIdentity: null, timeoutMs: 500 })).toEqual({ method: "echo", params: {} });
        expect(stats.routeOpens).toBe(3);
        expect(stats.routeOpenBodies[1]).toEqual(stats.routeOpenBodies[0]);
        expect(stats.routeOpenBodies[2]).toEqual(stats.routeOpenBodies[0]);
      } finally { client.close(); }
    });

    for (const finalReply of [true, false]) {
      test(`${code} stops scoped retries at the caller deadline${finalReply ? "" : " with no final reply"}`, async () => {
        const { connFile } = tempConnectionFile();
        const stats = newStats();
        const openBudgets: number[] = [];
        let controlTimer!: { ms: number; fire: () => void };
        const daemon = await startFakeDaemon({
          stats,
          onRouteOpen: (_moduleId, answer) => {
            openBudgets.push(controlTimer.ms);
            if (!finalReply && stats.routeOpens === 3) controlTimer.fire();
            else void answer({ code, message: "retry scope" });
          },
        });
        writeConnectionFile(connFile, daemon.port);
        const clock = { now: 0 };
        const client = await SubcClient.connect({
          connectionFile: connFile, identity: IDENTITY, reconnectBackoff: BACKOFF,
          now: () => clock.now, random: () => 1, sleep: async (ms) => { clock.now += ms; },
        });
        // Drive control deadlines independently of both TCP scheduling and the
        // retry clock. The fake daemon can respond or fire the pending timeout.
        client["armRequestTimeout"] = (key, pending, channel, corr, ms) => {
          controlTimer = { ms, fire: () => client["arbitrateTimeout"](key, pending, channel, corr, ms) };
        };
        try {
          const error = await rejectionOf(client.call("retry", "echo", {}, { scope, consumerIdentity: null, timeoutMs: 20 }));
          expect(error).toMatchObject({ code, kind: "not_sent" });
          expect(openBudgets).toEqual([20, 15, 5]);
          // A refusal spends the last 5 ms in backoff; an unanswered open
          // spends it in the control timer, which does not move the retry clock.
          expect(clock.now).toBe(finalReply ? 20 : 15);
          expect(stats.dataRequests).toBe(0);
        } finally { client.close(); }
      });
    }
  }
});

async function startFakeDaemon(options: FakeDaemonOptions): Promise<FakeDaemon> {
  const sockets = new Set<Socket>();
  const server = createServer((socket) => {
    options.stats.connections += 1;
    sockets.add(socket);
    socket.once("close", () => {
      sockets.delete(socket);
      options.stats.closedConnections += 1;
    });
    if (options.silentHandshake) { socket.resume(); return; }
    void handleFakeConnection(socket, options).catch(() => socket.destroy());
  });
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    if (options.listenPath) server.listen(options.listenPath, resolve);
    else server.listen(0, "127.0.0.1", resolve);
  });
  const port = options.listenPath ? 0 : (server.address() as AddressInfo).port;
  let stopped = false;
  const daemon: FakeDaemon = {
    port,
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

async function handleFakeConnection(socket: Socket, options: FakeDaemonOptions): Promise<void> {
  const connectionNumber = options.stats.connections;
  const reader = new SocketReader(socket);
  const deadline = Date.now() + 5_000;
  await authenticateFakeServer(reader, socket, deadline, options.key ?? KEY, options.daemonId ?? DAEMON_ID);
  let routeChannel = 41;
  let routeEpoch = 0;
  // half-open mode: once tripped, this connection reads forever and answers
  // NOTHING (Pings included) — TCP stays open, the peer is effectively gone.
  let deaf = false;
  let reverseRequestSent = false;
  let reverseCorr = options.reverseRequest?.corr;
  // Set by "module-reloading-once": how many more route.opens to refuse with
  // module_reloading, as the daemon does while a module drains and restarts.
  let drainRouteOpenRefusals = 0;

  for (;;) {
    const frame = await readFrame(reader, deadline);
    if (deaf) continue;
    if (frame.header.ty === FrameType.Goodbye) options.stats.goodbyes.push(frame.header.channel);
    if (frame.header.ty === FrameType.Ping && frame.header.channel === 0) {
      options.stats.pings += 1;
      // The real daemon always answers channel-0 Pings (subc-core control.rs);
      // the liveness probe's exonerate arm depends on it.
      await writeFrame(socket, pongFrame(frame), deadline);
      continue;
    }
    if (
      frame.header.corr === reverseCorr &&
      (frame.header.ty === FrameType.Response || frame.header.ty === FrameType.Error)
    ) {
      options.stats.reverseReplies.push(frame);
      continue;
    }
    if (frame.header.ty !== FrameType.Request) continue;

    const requestFrame: { channel: number; controlOp?: string } = { channel: frame.header.channel };
    options.stats.requestFrames.push(requestFrame);
    if (frame.header.channel === 0) {
      const request = parseJson(frame.body) as { op?: string; target?: { module_id?: string } };
      requestFrame.controlOp = request.op;
      const describe = serverDescribeReply(frame);
      if (describe) {
        if (connectionNumber === options.deafAtDescribeOnConnection) deaf = true;
        else if (options.onDescribe) options.onDescribe(() => writeFrame(socket, describe, Date.now() + 5_000));
        else await writeFrame(socket, describe, deadline);
        continue;
      }
      if (request.op === "catalog.list") {
        if (options.holdCatalogList) {
          continue; // parked forever: the pending stays in flight client-side
        }
        if (options.controlPushesBeforeCatalogList) {
          await writeFrame(
            socket,
            controlPushFrame(
              encodeJson({ op: "route.closing", module_id: "fake-aft", reason: "restart" }),
            ),
            deadline,
          );
          await writeFrame(
            socket,
            controlPushFrame(new TextEncoder().encode("not json {")),
            deadline,
          );
        }
        options.stats.catalogProvides.push((request as { provides?: unknown }).provides);
        await writeFrame(
          socket,
          responseFrame(frame, {
            op: "catalog.list",
            ...options.catalogReply,
            modules: (options.catalogModules ?? []).filter((module) => {
              const wanted = (request as { provides?: string }).provides;
              return !options.catalogReply || !wanted || module.capabilities?.provides.includes(wanted);
            }),
          }),
          deadline,
        );
      } else if (request.op === "catalog.watch") {
        if (connectionNumber === options.deafAtWatchOnConnection) {
          deaf = true;
          continue;
        }
        // The daemon answers a watch at once with the current generation.
        const event = encodeJson({ op: "catalog.watch", generation: 1 });
        await writeFrame(
          socket,
          buildFrame(FrameType.StreamData, buildFlags(false, Priority.Interactive, false), 0, 0, frame.header.corr, event),
          deadline,
        );
      } else if (request.op === "route.open") {
        options.stats.routeOpens += 1;
        options.stats.routeOpenBodies.push(Buffer.from(frame.body));
        options.stats.routeOpenConsumerIdentities.push(
          (request as { consumer_identity?: unknown }).consumer_identity,
        );
        const moduleId = request.target?.module_id;
        if (connectionNumber === options.deafAtRouteOpenOnConnection) {
          deaf = true;
          continue;
        }
        if (drainRouteOpenRefusals > 0) {
          // The module is still draining: a reopen is refused until it is back.
          drainRouteOpenRefusals -= 1;
          await writeFrame(
            socket,
            errorFrame(frame, { code: "module_reloading", message: `module_id '${moduleId}' is reloading` }),
            deadline,
          );
          continue;
        }
        if (options.onRouteOpen) {
          options.onRouteOpen(moduleId, (error) =>
            writeFrame(
              socket,
              error
                ? errorFrame(frame, error)
                : responseFrame(frame, { op: "route.open", route_channel: routeChannel++, route_epoch: 1 }),
              Date.now() + 5_000,
            ),
          );
          continue;
        }
        const dropModule = options.routeOpenDropModule;
        if (
          dropModule &&
          moduleId === dropModule.module_id &&
          connectionNumber >= (dropModule.dropFromConnection ?? 1)
        ) {
          socket.destroy();
          return;
        }

        const refusedModule = options.routeOpenRefuseModule;
        if (
          refusedModule &&
          moduleId === refusedModule.module_id &&
          connectionNumber >= (refusedModule.refuseFromConnection ?? 1)
        ) {
          await writeFrame(
            socket,
            errorFrame(frame, { code: refusedModule.code, message: refusedModule.message }),
            deadline,
          );
        } else {
          const failFirst = options.routeOpenFailFirst;
          if (failFirst && options.stats.routeOpens <= failFirst.count) {
            await writeFrame(
              socket,
              errorFrame(frame, { code: failFirst.code, message: failFirst.message, detail: failFirst.detail }),
              deadline,
            );
          } else if (options.routeOpenError) {
            await writeFrame(socket, errorFrame(frame, options.routeOpenError), deadline);
          } else {
            await writeFrame(
              socket,
              responseFrame(frame, {
                op: "route.open", route_channel: options.reuseRouteChannel ? routeChannel : routeChannel++,
                route_epoch: options.reuseRouteChannel ? ++routeEpoch : 1,
                ...(options.requestWindow === undefined ? {} : { request_window: options.requestWindow }),
              }),
              deadline,
            );
          }
        }
      }
      continue;
    }

    options.stats.dataRequests += 1;
    options.stats.dataFlags.push(frame.header.flags);
    const body = parseJson(frame.body);
    options.stats.dataBodies.push(body);

    if (options.onData) {
      await options.onData(frame, (reply) => writeFrame(socket, reply, deadline));
      continue;
    }

    if (options.reverseRequest && !reverseRequestSent && options.stats.dataRequests >= (options.reverseRequest.atDataRequest ?? 1)) {
      reverseRequestSent = true;
      const corr = reverseCorr ??= frame.header.corr;
      const { channel, epoch } = frame.header;
      const flags = buildFlags(false, Priority.Interactive, false);
      await writeFrame(socket, buildFrame(FrameType.Request, flags, channel, epoch, corr, options.reverseRequest.body), deadline);
      options.onReverseRequest?.(() =>
        writeFrame(socket, buildFrame(FrameType.Cancel, flags, channel, epoch, corr, new Uint8Array()), Date.now() + 5_000));
    }

    if (options.onHeldData && (body as { method?: string }).method === "hold") {
      options.onHeldData(() => writeFrame(socket, responseFrame(frame, body), Date.now() + 5_000));
      continue;
    }
    if (options.onHeldData && (body as { method?: string }).method === "close") {
      await writeFrame(socket, buildFrame(FrameType.Goodbye, buildFlags(false, Priority.Interactive, false), frame.header.channel, frame.header.epoch, 0n, new Uint8Array()), deadline);
      continue;
    }

    if (options.dataMode === "drop") {
      socket.destroy();
      return;
    }
    if (options.dataMode === "silent-hold") {
      // Accept the request, never reply, keep the socket healthy — a genuine
      // deadline with no drop. Loop back to keep reading (and stay alive).
      continue;
    }
    if (options.dataMode === "half-open" && options.stats.dataRequests === 1) {
      // First data request only: later connections serve normally (echo), so a
      // test can prove recovery-after-conviction end to end.
      deaf = true;
      continue;
    }
    if (options.dataMode === "delay-body") {
      // Write the reply HEADER now, then the BODY after a delay, so the client's
      // read loop is parked mid-frame (bytes buffered) when a short deadline fires.
      const reply = responseFrame(frame, body);
      const full = encodeFrame(reply);
      await writeAll(socket, full.subarray(0, HEADER_LEN), deadline);
      await new Promise((resolve) => setTimeout(resolve, options.delayBodyMs ?? 30));
      await writeAll(socket, full.subarray(HEADER_LEN), deadline);
    } else if (options.dataMode === "error") {
      await writeFrame(socket, errorFrame(frame, { code: "module_boom", message: "boom", detail: { reason: "certification_refused", lane: "embed" } }), deadline);
    } else if (
      options.dataMode === "unknown-channel-always" ||
      (options.dataMode === "unknown-channel-once" && options.stats.dataRequests === 1)
    ) {
      await writeFrame(
        socket,
        errorFrame(frame, { code: "unknown_channel", message: `unknown channel ${frame.header.channel}` }),
        deadline,
      );
    } else if (options.dataMode === "stale-epoch-once" && options.stats.dataRequests === 1) {
      await writeFrame(
        socket,
        errorFrame(frame, {
          code: "stale_route_epoch",
          message: `stale epoch ${frame.header.epoch} on channel ${frame.header.channel}`,
        }),
        deadline,
      );
    } else if (
      options.dataMode === "module-reloading-always" ||
      (options.dataMode === "module-reloading-once" && options.stats.dataRequests === 1)
    ) {
      // The daemon's drain refusal on an established route, answered before
      // forwarding. The module stays down for the next two reopen attempts.
      if (options.dataMode === "module-reloading-once") drainRouteOpenRefusals = 2;
      await writeFrame(
        socket,
        errorFrame(frame, {
          code: "module_reloading",
          message: `module endpoint for route channel ${frame.header.channel} is reloading`,
        }),
        deadline,
      );
    } else {
      await writeFrame(socket, responseFrame(frame, body), deadline);
    }

    if (options.closeAfterDataResponses !== undefined && options.stats.dataRequests >= options.closeAfterDataResponses) {
      socket.destroy();
      return;
    }
  }
}

function catalogEntry(module_id: string, provides: string[] | undefined): CatalogEntry {
  return {
    module_id,
    roles: [],
    control_ops: [],
    ...(provides === undefined
      ? {}
      : {
          capabilities: {
            provides,
            requires: [],
            must_never_reach: [],
          },
        }),
  };
}

function responseFrame(request: Frame, body: unknown): Frame {
  return buildFrame(FrameType.Response, buildFlags(false, Priority.Interactive, false), request.header.channel, request.header.epoch, request.header.corr, encodeJson(body));
}

function goodbyeFrame(request: Frame): Frame {
  return buildFrame(FrameType.Goodbye, 0, request.header.channel, request.header.epoch, 0n, new Uint8Array());
}

function daemonRefusal(request: Frame, code: string): Frame {
  const { channel, epoch, corr } = request.header;
  return buildFrame(FrameType.Error, DAEMON_ORIGIN_FLAG, channel, epoch, corr, encodeJson({ code, message: "never forwarded" }));
}

function errorFrame(request: Frame, body: { code: string; message: string; detail?: unknown }): Frame {
  return buildFrame(FrameType.Error, buildFlags(false, Priority.Interactive, false), request.header.channel, request.header.epoch, request.header.corr, encodeJson(body));
}

function pongFrame(ping: Frame): Frame {
  return buildFrame(FrameType.Pong, buildFlags(false, Priority.Interactive, false), 0, 0, ping.header.corr, new Uint8Array());
}

function controlPushFrame(body: Uint8Array): Frame {
  // Channel 0, epoch 0, daemon-chosen corr 0 -- the exact shape
  // send_route_control_pushes emits.
  return buildFrame(FrameType.Push, buildFlags(false, Priority.Interactive, false), 0, 0, 0n, body);
}

async function authenticateFakeServer(
  reader: SocketReader,
  socket: Socket,
  deadline: number,
  key: Uint8Array = KEY,
  daemonId: Uint8Array = DAEMON_ID,
): Promise<void> {
  const hello = await readAuthMessage<{ client_nonce: number[]; role: string }>(reader, deadline);
  expect(hello.role).toBe("client");
  const clientNonce = Uint8Array.from(hello.client_nonce);
  const serverProof = computeProof(key, SERVER_PROOF_DOMAIN, clientNonce, SERVER_NONCE, daemonId);
  await writeAuthMessage(
    socket,
    {
      daemon_id: Array.from(daemonId),
      server_nonce: Array.from(SERVER_NONCE),
      daemon_ver: "fake-subc",
      server_proof: Array.from(serverProof),
    },
    deadline,
  );

  const auth = await readAuthMessage<{ client_auth: number[] }>(reader, deadline);
  const expected = computeProof(key, CLIENT_AUTH_DOMAIN, clientNonce, SERVER_NONCE, daemonId);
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

function tempConnectionFile(): { dir: string; connFile: string } {
  const dir = mkdtempSync(join(tmpdir(), "subc-managed-client-"));
  tempDirs.push(dir);
  return { dir, connFile: join(dir, "subc-connection.json") };
}

function writeConnectionFile(path: string, port: number, key: Uint8Array = KEY, daemonId: Uint8Array = DAEMON_ID): void {
  writeFileSync(
    path,
    JSON.stringify({
      schema: 1,
      endpoints: [{ host: "127.0.0.1", port }],
      key: Array.from(key),
      daemon_id: Array.from(daemonId),
      pid: process.pid,
      daemon_ver: "fake-subc",
    }),
    { mode: 0o600 },
  );
  chmodSync(path, 0o600);
}

async function closedPort(): Promise<number> {
  const server = createServer();
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const port = (server.address() as AddressInfo).port;
  await new Promise<void>((resolve) => server.close(() => resolve()));
  return port;
}

async function waitFor(predicate: () => boolean, label: string): Promise<void> {
  const deadline = Date.now() + 2_000;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  throw new Error(`timed out waiting for ${label}`);
}

function clientClosedErr(client: SubcClient): Error | null {
  return (client as unknown as { closedErr: Error | null }).closedErr;
}
import { serverDescribeReply } from "./control-fixture.js";
