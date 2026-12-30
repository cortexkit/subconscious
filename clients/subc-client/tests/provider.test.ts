import { createServer, type AddressInfo, type Server, type Socket } from "node:net";
import { execFileSync } from "node:child_process";
import { chmodSync, closeSync, constants, fstatSync, mkdtempSync, openSync, readFileSync, rmSync, writeFileSync, writeSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, test } from "bun:test";

import {
  CLIENT_AUTH_DOMAIN,
  computeProof,
  SERVER_PROOF_DOMAIN,
} from "../src/auth.js";
import {
  buildFlags,
  buildFrame,
  buildFrameWithVersion,
  decodeHeader,
  encodeFrame,
  FrameType,
  HEADER_LEN,
  HELLO_CORR,
  managementSurfaceManifest,
  Priority,
  PROTOCOL_VERSION,
  SubcProvider,
  SubcProviderError,
  type CapabilityDeclarations,
  type Frame,
  type HealthReport,
  type ManagementOperationInput,
  type ManifestInput,
  type ManifestProvenance,
  type ProviderConnectionState,
  type RouteBindRequest,
  type SubcProviderConnectOptions,
  type ConfigView,
  type ModuleConfigOptions,
} from "../src/index.js";
import { LaunchNonceError, resetLaunchNonceForTests } from "../src/launch-nonce.js";
import { normalizeManifest } from "../src/provider.js";
import { createRouteHandle, newConnectionToken, type RouteHandle } from "../src/route-handle.js";
import { SocketReader, writeAll } from "./fake-daemon-socket.js";
import { rejectionOf, throwerOf } from "./settle.js";

const KEY = Uint8Array.from(Array(32).fill(0x4b));
const DAEMON_ID = Uint8Array.from(Array(16).fill(0x6d));
const SERVER_NONCE = Uint8Array.from(Array.from({ length: 32 }, (_, i) => i + 1));
const CONTROL_FLAGS = buildFlags(false, Priority.Passive, false);
const RECONNECT_BACKOFF = { baseMs: 5, capMs: 5, maxAttempts: 1 };

type ProviderReconnectInternals = {
  sock: unknown;
  generation: number;
  handleUnexpectedDrop(sock: unknown, generation: number, cause: Error): void;
};

function reconnectInternals(provider: SubcProvider): ProviderReconnectInternals {
  return provider as unknown as ProviderReconnectInternals;
}

const tempDirs: string[] = [];
const scriptedDaemons: ScriptedProviderDaemon[] = [];

// The launch nonce is read once per process and cached; these tests change the
// environment between cases, so each starts from an unread accessor.
beforeEach(() => {
  resetLaunchNonceForTests();
});

afterEach(async () => {
  for (const daemon of scriptedDaemons.splice(0)) await daemon.stop();
  for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
  resetLaunchNonceForTests();
});

describe("managementSurfaceManifest", () => {
  test("builds the minimal ManagementSurface manifest shape", () => {
    expect(
      managementSurfaceManifest({
        moduleId: "test-effect-provider",
        operations: ["echo", { name: "wake", kind: "mutate" }],
        moduleVersion: "1.2.3",
      }),
    ).toEqual({
      module_id: "test-effect-provider",
      module_version: "1.2.3",
      protocol_ver: PROTOCOL_VERSION,
      trust_tier: "first_party",
      provides: [
        {
          role: "management_surface",
          operations: [
            { name: "echo", kind: "query" },
            { name: "wake", kind: "mutate" },
          ],
          config_schema: { type: "object" },
          observability: [],
          identity_scope: [],
          concurrency: "module_managed",
        },
      ],
      consumes: [],
      bindings: {
        storage: { kind: "sqlite", scope: "project", owns_schema: false },
        vault_grants: [],
        identity: { requires: [], optional: [] },
      },
    });
  });
});

describe("SubcProvider draining", () => {
  test("calls draining with reason and deadline before same-write GOODBYE", async () => {
    const seen: Array<[string, number]> = [];
    const deadline = Date.now() + 30_000;
    await withDrainPeer((reason, date) => { seen.push([reason, date.getTime()]); }, async (provider, socket) => {
      await writeAll(socket, Buffer.concat([
        encodeFrame(drainPush("reload", deadline)),
        encodeFrame(buildFrame(FrameType.Goodbye, CONTROL_FLAGS, 0, 0, 0n, new Uint8Array(0))),
      ]), Date.now() + 1_000);
      await provider.closed;
      expect(seen).toEqual([["reload", deadline]]);
    });
  });

  test("a never-settling draining hook does not stop PING being answered", async () => {
    let calls = 0;
    await withDrainPeer(() => { calls += 1; return new Promise<void>(() => undefined); }, async (provider, socket, reader) => {
      await writeFrame(socket, drainPush("restart", Date.now() + 30_000), Date.now() + 1_000);
      await expectDrainPong(socket, reader);
      expect(calls).toBe(1);
      await writeFrame(socket, buildFrame(FrameType.Goodbye, CONTROL_FLAGS, 0, 0, 0n, new Uint8Array(0)), Date.now() + 1_000);
      await provider.closed;
    });
  });

  test("undecodable Push is ignored once per connection and leaves it up", async () => {
    const warnings: unknown[][] = [];
    const originalWarn = console.warn;
    console.warn = (...args) => { warnings.push(args); };
    const seen: string[] = [];
    try {
      await withDrainPeer((reason) => { seen.push(reason); }, async (_provider, socket, reader) => {
        for (const body of ["{", JSON.stringify({ op: "module.draining", reason: "reload" }), JSON.stringify({ op: "future.command" })]) {
          await writeFrame(socket, buildFrame(FrameType.Push, CONTROL_FLAGS, 0, 0, 0n, Buffer.from(body)), Date.now() + 1_000);
        }
        await writeFrame(socket, buildFrame(FrameType.Push, CONTROL_FLAGS, 9, 1, 0n, encodeJson({ op: "module.draining", reason: "reload", deadline_ms: 123 })), Date.now() + 1_000);
        await expectDrainPong(socket, reader);
        expect(seen).toEqual([]);
        expect(warnings.length).toBe(1);
        await writeFrame(socket, drainPush("future_reason", 123), Date.now() + 1_000);
        await expectDrainPong(socket, reader);
        expect(seen).toEqual(["unknown"]);
      });
    } finally { console.warn = originalWarn; }
  });

  test("throwing or rejecting draining hooks do not end the connection", async () => {
    const warnings: unknown[][] = [];
    const originalWarn = console.warn;
    console.warn = (...args) => { warnings.push(args); };
    let calls = 0;
    try {
      await withDrainPeer(() => {
        calls += 1;
        if (calls === 1) throw new Error("sync drain failure");
        return Promise.reject(new Error("async drain failure"));
      }, async (_provider, socket, reader) => {
        await writeFrame(socket, drainPush("disable", 123), Date.now() + 1_000);
        await expectDrainPong(socket, reader);
        await writeFrame(socket, drainPush("disable", 123), Date.now() + 1_000);
        await expectDrainPong(socket, reader);
        expect(calls).toBe(2);
        expect(warnings.length).toBe(2);
      });
    } finally { console.warn = originalWarn; }
  });
});

describe("SubcProvider serve loop", () => {
  for (const ending of ["close", "GOODBYE", "fatal drop"] as const) {
    test(`${ending} rejects reverse requests and aborts running handlers`, async () => {
      let handle: RouteHandle | undefined;
      let signal: AbortSignal | undefined;
      let startHandler!: () => void;
      const started = new Promise<void>((resolve) => { startHandler = resolve; });
      let releaseHandler!: () => void;
      const release = new Promise<void>((resolve) => { releaseHandler = resolve; });
      try {
        await withDrainPeer(() => undefined, async (provider, socket, reader) => {
          await writeFrame(socket, buildFrame(FrameType.Request, CONTROL_FLAGS, 0, 0, 20n, encodeJson({
            op: "route.bind", route_channel: 8, epoch: 1,
            target: { kind: "management_surface", module_id: "drain-provider" },
            identity: { project_root: "/tmp", harness: "test", session: "test" },
          })), Date.now() + 1_000);
          expect((await readFrame(reader, Date.now() + 1_000)).header.ty).toBe(FrameType.Response);
          await waitForCondition(() => handle !== undefined, "installed provider route");
          await writeFrame(socket, buildFrame(FrameType.Request, CONTROL_FLAGS, 8, 1, 21n, encodeJson({ method: "echo" })), Date.now() + 1_000);
          await started;
          const reverse = provider.request(handle!, encodeJson({ method: "reverse" }), { timeoutMs: 1_000 })
            .then(() => null, (error: Error) => error);
          expect((await readFrame(reader, Date.now() + 1_000)).header.ty).toBe(FrameType.Request);
          if (ending === "close") await provider.close();
          else if (ending === "GOODBYE") {
            await writeFrame(socket, buildFrame(FrameType.Goodbye, CONTROL_FLAGS, 0, 0, 0n, new Uint8Array(0)), Date.now() + 1_000);
          } else socket.destroy();
          await provider.closed;
          const error = await reverse;
          expect(error).toBeInstanceOf(Error);
          expect(error!.message).not.toBe("reverse request timed out");
          if (ending !== "fatal drop") expect(error).toMatchObject({ code: ending === "close" ? "provider_closed" : "connection_closed" });
          expect(signal!.aborted).toBe(true);
          expect(await throwerOf(provider.request(handle!, new Uint8Array(0)))).toThrow();
        }, {
          onBound: (bound) => { handle = bound; },
          handler: async (_handle, body, context) => {
            signal = context.signal;
            startHandler();
            await release;
            return body;
          },
        });
      } finally { releaseHandler(); }
    });
  }

  test("replies to channel-0 Ping with Pong preserving version, flags, and corr", async () => {
    const manifest = managementSurfaceManifest({ moduleId: "ping-provider", operations: ["echo"] });
    const server = await listenFakeServer();
    const dir = mkdtempSync(join(tmpdir(), "subc-provider-ping-"));
    const connFile = writeConnectionFile(dir, server.port);

    let sawPong!: () => void;
    const pongSeen = new Promise<void>((resolve) => {
      sawPong = resolve;
    });
    const serverDone = new Promise<void>((resolve, reject) => {
      server.server.once("connection", (socket) => {
        void runPingPeer(socket, manifest, sawPong).then(resolve, reject);
      });
    });

    let provider: SubcProvider | undefined;
    try {
      provider = await SubcProvider.connect({
        connectionFile: connFile,
        manifest,
        handler: async (_routeChannel, body) => body,
        launchNonce: "",
      });
      await pongSeen;
      await provider.close();
      await serverDone;
    } finally {
      await provider?.close().catch(() => undefined);
      server.server.close();
      rmSync(dir, { recursive: true, force: true });
    }
  });
  test("answers health.check with default ok report", async () => {
    const writes: Frame[] = [];
    const sock = fakeWritableSocket(writes);
    const provider = Object.create(SubcProvider.prototype) as {
      sock: unknown;
      generation: number;
      closeStarted: boolean;
      closedErr: Error | null;
      inflight: Map<string, AbortController>;
      opts: { handler: () => Uint8Array; health: () => { status: "ok" } };
      handleControlRequest(frame: Frame, sock: unknown, generation: number): Promise<void>;
    };
    provider.sock = sock;
    provider.generation = 1;
    provider.closeStarted = false;
    provider.closedErr = null;
    provider.inflight = new Map();
    provider.opts = {
      handler: () => new Uint8Array(0),
      health: () => ({ status: "ok" }),
    };

    await provider.handleControlRequest(
      buildFrameWithVersion(PROTOCOL_VERSION, FrameType.Request, CONTROL_FLAGS, 0, 0, 88n, encodeJson({ op: "health.check" })),
      sock,
      1,
    );

    await waitForCondition(() => writes.length === 1, "health response");
    const response = writes[0]!;
    expect(response.header.ty).toBe(FrameType.Response);
    expect(response.header.channel).toBe(0);
    expect(response.header.corr).toBe(88n);
    expect(parseJson(response.body)).toEqual({ op: "health.check", status: "ok" });
  });

  const cause = { code: "queue_growing", group: "wait", values: { queued: 3 }, future: true };
  const oldHealth = '{"op":"health.check","status":"degraded","detail":"queue 3","summary":"Replies are slow right now."}';
  for (const [label, causes, expected] of [
    ["without causes keeps legacy bytes", undefined, oldHealth],
    ["adds causes beside summary without interpreting entries", [cause],
      '{"op":"health.check","status":"degraded","detail":"queue 3","summary":"Replies are slow right now.","causes":[{"code":"queue_growing","group":"wait","values":{"queued":3},"future":true}]}'],
    ["does not send an empty causes array", [], oldHealth],
    ["does not send nine causes", Array(9).fill(cause), oldHealth],
    ["does not send an entry that is not an object", [cause, null], oldHealth],
    ["does not send a non-array causes field", cause, oldHealth],
  ] as const) test(`health.check ${label}`, async () => {
    const writes: Frame[] = [];
    const sock = fakeWritableSocket(writes);
    const provider = Object.create(SubcProvider.prototype) as {
      sock: unknown;
      generation: number;
      closeStarted: boolean;
      closedErr: Error | null;
      inflight: Map<string, AbortController>;
      opts: { handler: () => Uint8Array; health: () => HealthReport };
      handleControlRequest(frame: Frame, sock: unknown, generation: number): Promise<void>;
    };
    provider.sock = sock;
    provider.generation = 1;
    provider.closeStarted = false;
    provider.closedErr = null;
    provider.inflight = new Map();
    provider.opts = {
      handler: () => new Uint8Array(0),
      health: () => ({
        status: "degraded",
        detail: "queue 3",
        summary: "Replies are slow right now.",
        ...(causes === undefined ? {} : { causes: causes as unknown as NonNullable<HealthReport["causes"]> }),
      }),
    };

    await provider.handleControlRequest(
      buildFrameWithVersion(PROTOCOL_VERSION, FrameType.Request, CONTROL_FLAGS, 0, 0, 89n, encodeJson({ op: "health.check" })),
      sock,
      1,
    );

    await waitForCondition(() => writes.length === 1, "health response");
    expect(new TextDecoder().decode(writes[0]!.body)).toBe(expected);
  });

  test("health.check is answered while every request slot is taken", async () => {
    let entered = 0;
    let release!: () => void;
    const held = new Promise<void>((resolve) => { release = resolve; });
    await withDrainPeer(() => undefined, async (_provider, socket, reader) => {
      const deadline = Date.now() + 1_000;
      await writeFrame(socket, bindRequest(8, 1, 20n), deadline);
      expect((await readFrame(reader, deadline)).header.corr).toBe(20n);
      // One more than there are slots, so the last one is waiting for a slot.
      for (let n = 0n; n < 65n; n++) {
        await writeFrame(socket, buildFrame(FrameType.Request, CONTROL_FLAGS, 8, 1, 100n + n, encodeJson({})), deadline);
      }
      await waitForCondition(() => entered === 64, "all request slots to be taken");
      await writeFrame(socket, buildFrame(FrameType.Request, CONTROL_FLAGS, 0, 0, 89n, encodeJson({ op: "health.check" })), Date.now() + 1_000);
      const answer = await readFrame(reader, Date.now() + 1_000);
      expect(answer.header).toMatchObject({ ty: FrameType.Response, channel: 0, corr: 89n });
      expect(parseJson(answer.body)).toEqual({ op: "health.check", status: "ok" });
      expect(entered).toBe(64);
    }, { handler: async (_handle, body) => { entered += 1; await held; return body; } }).finally(release);
  });

  test("does not invoke a capacity-queued handler after its request is cancelled", async () => {
    const writes: Frame[] = [];
    const sock = fakeWritableSocket(writes);
    const gate = createPermitGate(1);
    const token = newConnectionToken();
    const handle = createRouteHandle(7, 1, token);
    const handled: number[] = [];
    let releaseFirst!: () => void;
    const firstBlocked = new Promise<void>((resolve) => {
      releaseFirst = resolve;
    });
    const provider = Object.create(SubcProvider.prototype) as {
      sock: unknown;
      generation: number;
      closeStarted: boolean;
      closedErr: Error | null;
      inflight: Map<string, AbortController>;
      pending: Map<string, unknown>;
      liveRoutes: Map<number, RouteHandle>;
      connectionToken: object;
      requestGate: { acquire(): Promise<() => void> };
      opts: { handler: (_handle: RouteHandle, body: Uint8Array) => Promise<Uint8Array> };
      handleDataRequest(frame: Frame, handle: RouteHandle, sock: unknown, generation: number): Promise<void>;
      dispatch(frame: Frame, sock: unknown, generation: number): Promise<boolean>;
    };
    provider.sock = sock;
    provider.generation = 1;
    provider.closeStarted = false;
    provider.closedErr = null;
    provider.inflight = new Map();
    provider.pending = new Map();
    provider.liveRoutes = new Map([[handle.channel, handle]]);
    provider.connectionToken = token;
    provider.requestGate = gate;
    provider.opts = {
      handler: async (_handle, body) => {
        const request = parseJson(body) as { n: number };
        handled.push(request.n);
        if (request.n === 1) await firstBlocked;
        return encodeJson({ n: request.n });
      },
    };

    const first = provider.handleDataRequest(
      buildFrameWithVersion(PROTOCOL_VERSION, FrameType.Request, buildFlags(false, Priority.Interactive, false), 7, 1, 1n, encodeJson({ n: 1 })),
      handle,
      sock,
      1,
    );
    await waitForCondition(() => handled.length === 1, "first handler to hold provider capacity");

    const cancelled = provider.handleDataRequest(
      buildFrameWithVersion(PROTOCOL_VERSION, FrameType.Request, buildFlags(false, Priority.Interactive, false), 7, 1, 2n, encodeJson({ n: 2 })),
      handle,
      sock,
      1,
    );
    await waitForCondition(() => provider.inflight.has("7:1:2"), "queued request registration");
    await provider.dispatch(
      buildFrameWithVersion(PROTOCOL_VERSION, FrameType.Cancel, buildFlags(false, Priority.Interactive, false), 7, 1, 2n, new Uint8Array(0)),
      sock,
      1,
    );

    releaseFirst();
    await Promise.all([first, cancelled]);

    expect(handled).toEqual([1]);
    expect(writes).toHaveLength(2);
    expect(writes[0]?.header).toMatchObject({ ty: FrameType.Response, channel: 7, epoch: 1, corr: 1n });
    expect(parseJson(writes[0]!.body)).toEqual({ n: 1 });
    expect(writes[1]?.header).toMatchObject({ ty: FrameType.Error, channel: 7, epoch: 1, corr: 2n });
    expect(parseJson(writes[1]!.body)).toEqual({ code: "cancelled", message: "request cancelled" });
    expect(provider.inflight.size).toBe(0);
  });

  test("emits a cancelled terminal when the request is aborted during its handler", async () => {
    const writes: Frame[] = [];
    const sock = fakeWritableSocket(writes);
    const token = newConnectionToken();
    const handle = createRouteHandle(7, 1, token);
    const provider = Object.create(SubcProvider.prototype) as {
      sock: unknown;
      generation: number;
      closeStarted: boolean;
      closedErr: Error | null;
      inflight: Map<string, AbortController>;
      liveRoutes: Map<number, RouteHandle>;
      connectionToken: object;
      opts: { handler: () => Promise<Uint8Array> };
      handleDataRequest(frame: Frame, handle: RouteHandle, sock: unknown, generation: number): Promise<void>;
    };
    provider.sock = sock;
    provider.generation = 1;
    provider.closeStarted = false;
    provider.closedErr = null;
    provider.inflight = new Map();
    provider.liveRoutes = new Map([[handle.channel, handle]]);
    provider.connectionToken = token;
    provider.opts = {
      handler: async () => {
        provider.inflight.get("7:1:3")!.abort();
        return encodeJson({ ignored: true });
      },
    };

    await provider.handleDataRequest(
      buildFrameWithVersion(PROTOCOL_VERSION, FrameType.Request, buildFlags(false, Priority.Interactive, false), 7, 1, 3n, encodeJson({ n: 3 })),
      handle,
      sock,
      1,
    );

    expect(writes).toHaveLength(1);
    expect(writes[0]?.header).toMatchObject({ ty: FrameType.Error, channel: 7, epoch: 1, corr: 3n });
    expect(parseJson(writes[0]!.body)).toEqual({ code: "cancelled", message: "request cancelled" });
  });

  test("emits a cancelled terminal when an aborted handler rejects", async () => {
    const writes: Frame[] = [];
    const sock = fakeWritableSocket(writes);
    const token = newConnectionToken();
    const handle = createRouteHandle(7, 1, token);
    const provider = Object.create(SubcProvider.prototype) as {
      sock: unknown;
      generation: number;
      closeStarted: boolean;
      closedErr: Error | null;
      inflight: Map<string, AbortController>;
      liveRoutes: Map<number, RouteHandle>;
      connectionToken: object;
      opts: { handler: () => Promise<Uint8Array> };
      handleDataRequest(frame: Frame, handle: RouteHandle, sock: unknown, generation: number): Promise<void>;
    };
    provider.sock = sock;
    provider.generation = 1;
    provider.closeStarted = false;
    provider.closedErr = null;
    provider.inflight = new Map();
    provider.liveRoutes = new Map([[handle.channel, handle]]);
    provider.connectionToken = token;
    provider.opts = {
      handler: async () => {
        provider.inflight.get("7:1:4")!.abort();
        throw new Error("handler stopped after abort");
      },
    };

    await provider.handleDataRequest(
      buildFrameWithVersion(PROTOCOL_VERSION, FrameType.Request, buildFlags(false, Priority.Interactive, false), 7, 1, 4n, encodeJson({ n: 4 })),
      handle,
      sock,
      1,
    );

    expect(writes).toHaveLength(1);
    expect(writes[0]?.header).toMatchObject({ ty: FrameType.Error, channel: 7, epoch: 1, corr: 4n });
    expect(parseJson(writes[0]!.body)).toEqual({ code: "cancelled", message: "request cancelled" });
  });

  test("does not write a cancelled terminal after route teardown bumps the generation", async () => {
    const writes: Frame[] = [];
    const sock = fakeWritableSocket(writes);
    const token = newConnectionToken();
    const handle = createRouteHandle(7, 1, token);
    const provider = Object.create(SubcProvider.prototype) as {
      sock: unknown;
      generation: number;
      closeStarted: boolean;
      closedErr: Error | null;
      inflight: Map<string, AbortController>;
      liveRoutes: Map<number, RouteHandle>;
      connectionToken: object;
      opts: { handler: () => Promise<Uint8Array> };
      handleDataRequest(frame: Frame, handle: RouteHandle, sock: unknown, generation: number): Promise<void>;
    };
    provider.sock = sock;
    provider.generation = 1;
    provider.closeStarted = false;
    provider.closedErr = null;
    provider.inflight = new Map();
    provider.liveRoutes = new Map([[handle.channel, handle]]);
    provider.connectionToken = token;
    provider.opts = {
      handler: async () => {
        provider.liveRoutes.delete(handle.channel);
        provider.generation = 2;
        provider.inflight.get("7:1:5")!.abort();
        return encodeJson({ ignored: true });
      },
    };

    await provider.handleDataRequest(
      buildFrameWithVersion(PROTOCOL_VERSION, FrameType.Request, buildFlags(false, Priority.Interactive, false), 7, 1, 5n, encodeJson({ n: 5 })),
      handle,
      sock,
      1,
    );

    expect(writes).toEqual([]);
  });

  // Wire spec 3.3.0: a route.bind on an installed channel with a strictly higher
  // epoch replaces the stale install (the daemon freed that binding; its route-gone
  // GOODBYE is best-effort and can be dropped), firing the replaced install's
  // onRouteGone. Equal-or-lower epoch is a protocol violation: rejected loud, the
  // installed route untouched.
  test("route.bind on an installed channel replaces on higher epoch only", async () => {
    const writes: Frame[] = [];
    const sock = fakeWritableSocket(writes);
    const gone: { channel: number; epoch: number }[] = [];
    const bound: { channel: number; epoch: number }[] = [];
    const token = newConnectionToken();
    const provider = Object.create(SubcProvider.prototype) as {
      sock: unknown;
      generation: number;
      closeStarted: boolean;
      closedErr: Error | null;
      inflight: Map<string, AbortController>;
      pending: Map<string, unknown>;
      liveRoutes: Map<number, RouteHandle>;
      connectionToken: object;
      opts: {
        handler: () => Uint8Array;
        onBound: (handle: RouteHandle) => void;
        onRouteGone: (handle: RouteHandle) => void;
      };
      handleControlRequest(frame: Frame, sock: unknown, generation: number): Promise<void>;
    };
    provider.sock = sock;
    provider.generation = 1;
    provider.closeStarted = false;
    provider.closedErr = null;
    provider.inflight = new Map();
    provider.pending = new Map();
    provider.liveRoutes = new Map();
    provider.connectionToken = token;
    provider.opts = {
      handler: () => new Uint8Array(0),
      onBound: (handle) => bound.push({ channel: handle.channel, epoch: handle.epoch }),
      onRouteGone: (handle) => gone.push({ channel: handle.channel, epoch: handle.epoch }),
    };

    const bindFrame = (epoch: number, corr: bigint) =>
      buildFrameWithVersion(
        PROTOCOL_VERSION,
        FrameType.Request,
        CONTROL_FLAGS,
        0,
        0,
        corr,
        encodeJson({ op: "route.bind", route_channel: 8, epoch, target: { kind: "tool_provider", module_id: "m" }, identity: { project_root: "/tmp/p", harness: "test", session: "s" } }),
      );

    // Install epoch 4.
    await provider.handleControlRequest(bindFrame(4, 90n), sock, 1);
    expect(writes.at(-1)?.header.ty).toBe(FrameType.Response);
    expect(bound).toEqual([{ channel: 8, epoch: 4 }]);
    expect(gone).toEqual([]);

    // Same epoch: rejected, install untouched.
    await provider.handleControlRequest(bindFrame(4, 91n), sock, 1);
    expect(writes.at(-1)?.header.ty).toBe(FrameType.Error);
    expect(parseJson(writes.at(-1)!.body)).toMatchObject({ code: "route_rejected" });
    expect(provider.liveRoutes.get(8)?.epoch).toBe(4);
    expect(gone).toEqual([]);

    // Lower epoch: same rejection.
    await provider.handleControlRequest(bindFrame(3, 92n), sock, 1);
    expect(writes.at(-1)?.header.ty).toBe(FrameType.Error);
    expect(provider.liveRoutes.get(8)?.epoch).toBe(4);
    expect(gone).toEqual([]);

    // Strictly higher epoch: implicit replace — stale install torn down, new bound.
    await provider.handleControlRequest(bindFrame(5, 93n), sock, 1);
    expect(writes.at(-1)?.header.ty).toBe(FrameType.Response);
    expect(gone).toEqual([{ channel: 8, epoch: 4 }]);
    expect(bound).toEqual([
      { channel: 8, epoch: 4 },
      { channel: 8, epoch: 5 },
    ]);
    expect(provider.liveRoutes.get(8)?.epoch).toBe(5);
  });

  // A module that has no `onBind` ignores the scope of a route, so a stamped
  // bind must not need one to be accepted. The body is the Rust golden vector,
  // so a change to the stamped shape is checked here too.
  test("accepts a route.bind stamped with a scope when the module has no onBind", async () => {
    const stamped = JSON.parse(
      readFileSync(
        join(
          import.meta.dir,
          "../../../crates/subc-protocol/tests/golden/module_control_request_route_bind_with_scope.json",
        ),
        "utf8",
      ),
    ) as Record<string, unknown>;
    expect(stamped.scope).toBeDefined();

    const writes: Frame[] = [];
    const sock = fakeWritableSocket(writes);
    const bound: { channel: number; epoch: number }[] = [];
    const provider = Object.create(SubcProvider.prototype) as {
      sock: unknown;
      generation: number;
      closeStarted: boolean;
      closedErr: Error | null;
      inflight: Map<string, AbortController>;
      pending: Map<string, unknown>;
      liveRoutes: Map<number, RouteHandle>;
      connectionToken: object;
      opts: { handler: () => Uint8Array; onBound: (handle: RouteHandle) => void };
      handleControlRequest(frame: Frame, sock: unknown, generation: number): Promise<void>;
    };
    provider.sock = sock;
    provider.generation = 1;
    provider.closeStarted = false;
    provider.closedErr = null;
    provider.inflight = new Map();
    provider.pending = new Map();
    provider.liveRoutes = new Map();
    provider.connectionToken = newConnectionToken();
    provider.opts = {
      handler: () => new Uint8Array(0),
      onBound: (handle) => bound.push({ channel: handle.channel, epoch: handle.epoch }),
    };

    const frame = buildFrameWithVersion(
      PROTOCOL_VERSION,
      FrameType.Request,
      CONTROL_FLAGS,
      0,
      0,
      44n,
      encodeJson(stamped),
    );
    await provider.handleControlRequest(frame, sock, 1);
    expect(writes.at(-1)?.header.ty).toBe(FrameType.Response);
    expect(bound).toEqual([
      { channel: stamped.route_channel as number, epoch: stamped.epoch as number },
    ]);
  });

  test("hands over call_mode and a scope with expires_at_ms from the route.bind goldens", async () => {
    // Exercise the provider's real projection: parsing a fixture by itself would
    // not detect a serve-loop regression that rejects new bind fields.
    for (const mode of ["classic", "codemode", "flow"] as const) {
      const stamped = JSON.parse(
        readFileSync(
          join(
            import.meta.dir,
            `../../../crates/subc-protocol/tests/golden/module_control_request_route_bind_with_call_mode_${mode}.json`,
          ),
          "utf8",
        ),
      ) as Record<string, unknown>;
      expect(stamped.call_mode).toBe(mode);
      if (mode === "classic") {
        expect(stamped.scope).toBeUndefined();
      } else {
        expect((stamped.scope as Record<string, unknown>).expires_at_ms).toBe(1725000030000);
      }

      const writes: Frame[] = [];
      const sock = fakeWritableSocket(writes);
      const bound: { channel: number; epoch: number }[] = [];
      const bindRequests: RouteBindRequest[] = [];
      const provider = Object.create(SubcProvider.prototype) as {
        sock: unknown;
        generation: number;
        closeStarted: boolean;
        closedErr: Error | null;
        liveRoutes: Map<number, RouteHandle>;
        connectionToken: object;
        opts: {
          onBind: (request: RouteBindRequest) => void;
          onBound: (handle: RouteHandle) => void;
        };
        handleControlRequest(frame: Frame, sock: unknown, generation: number): Promise<void>;
      };
      provider.sock = sock;
      provider.generation = 1;
      provider.closeStarted = false;
      provider.closedErr = null;
      provider.liveRoutes = new Map();
      provider.connectionToken = newConnectionToken();
      provider.opts = {
        onBind: (request) => { bindRequests.push(request); },
        onBound: (handle) => { bound.push({ channel: handle.channel, epoch: handle.epoch }); },
      };

      await provider.handleControlRequest(
        buildFrame(FrameType.Request, CONTROL_FLAGS, 0, 0, 44n, encodeJson(stamped)),
        sock,
        1,
      );
      expect(writes).toHaveLength(1);
      expect(writes[0]!.header.ty).toBe(FrameType.Response);
      expect(writes[0]!.header.corr).toBe(44n);
      expect(parseJson(writes[0]!.body)).toEqual({ op: "route.bind" });
      expect(bound).toEqual([{ channel: 42, epoch: 7 }]);
      expect(provider.liveRoutes.get(42)?.epoch).toBe(7);
      expect(bindRequests).toHaveLength(1);
      const request = bindRequests[0]!;
      expect(request.handle).toBe(provider.liveRoutes.get(42)!);
      expect(request.target).toEqual({ kind: "tool_provider", module_id: "aft-tools" });
      // The goldens are protocol 0.34 binds, which carry no project fields.
      // The provider passes the identity through as received.
      expect(request.identity as unknown).toEqual({
        harness: "opencode",
        session: "session-0001",
      });
      expect(request.principal).toEqual(
        mode === "classic" ? { kind: "direct" } : { kind: "reserved", module_id: "broca" },
      );
      expect(request.call_mode).toBe(mode);
      if (mode === "classic") expect("scope" in request).toBe(false);
      else expect(request.scope as unknown).toEqual(stamped.scope);
    }
  });

  // onRouteGone is consumer code. A throw from it must be reported and absorbed:
  // it must not end the connection, which carries every other route too.
  test("a throwing onRouteGone is reported and the connection keeps serving other routes", async () => {
    const writes: Frame[] = [];
    const sock = fakeWritableSocket(writes);
    const token = newConnectionToken();
    const provider = Object.create(SubcProvider.prototype) as {
      ingressEpochDropCount: number;
      inflight: Map<string, AbortController>;
      pending: Map<string, unknown>;
      liveRoutes: Map<number, RouteHandle>;
      connectionToken: object;
      opts: { onRouteGone: (handle: RouteHandle) => void };
      dispatch(frame: Frame, sock: unknown, generation: number): Promise<boolean>;
    };
    provider.ingressEpochDropCount = 0;
    provider.inflight = new Map();
    provider.pending = new Map();
    provider.liveRoutes = new Map();
    provider.connectionToken = token;

    const first = createRouteHandle(7, 1, token);
    const second = createRouteHandle(8, 1, token);
    provider.liveRoutes.set(first.channel, first);
    provider.liveRoutes.set(second.channel, second);

    const warnings: unknown[][] = [];
    const originalWarn = console.warn;
    console.warn = (...args: unknown[]) => {
      warnings.push(args);
    };

    const gone: number[] = [];
    let brokenCalls = 0;
    provider.opts = {
      onRouteGone: (handle) => {
        gone.push(handle.channel);
        if (brokenCalls === 0) {
          brokenCalls += 1;
          throw new Error("consumer callback broke");
        }
      },
    };

    const goodbye = (handle: RouteHandle) =>
      buildFrameWithVersion(
        PROTOCOL_VERSION,
        FrameType.Goodbye,
        CONTROL_FLAGS,
        handle.channel,
        handle.epoch,
        0n,
        new Uint8Array(0),
      );

    try {
      expect(await provider.dispatch(goodbye(first), sock, 1)).toBe(true);
      expect(provider.liveRoutes.has(second.channel)).toBe(true);
      // The loop kept reading: the other route's GOODBYE still dispatches.
      expect(await provider.dispatch(goodbye(second), sock, 1)).toBe(true);
      expect(gone).toEqual([first.channel, second.channel]);
      expect(warnings).toHaveLength(1);
    } finally {
      console.warn = originalWarn;
    }
  });

  test("cancel handles write rejection and still sends on a healthy socket", async () => {
    const failed = providerControlHarness(rejectingWritableSocket());
    const unhandled = await recordUnhandledRejections(() => {
      expect(failed.provider.cancel(failed.handle, 42n)).toBeUndefined();
    });
    expect(unhandled).toEqual([]);

    const writes: Frame[] = [];
    const healthy = providerControlHarness(fakeWritableSocket(writes));
    expect(healthy.provider.cancel(healthy.handle, 43n)).toBeUndefined();
    await Promise.resolve();

    expect(writes).toHaveLength(1);
    expect(writes[0]?.header).toMatchObject({
      ty: FrameType.Cancel,
      channel: healthy.handle.channel,
      epoch: healthy.handle.epoch,
      corr: 43n,
    });
  });

  test("closeRoute handles write rejection and still sends on a healthy socket", async () => {
    const failed = providerControlHarness(rejectingWritableSocket());
    const unhandled = await recordUnhandledRejections(() => {
      expect(failed.provider.closeRoute(failed.handle)).toBeUndefined();
    });
    expect(unhandled).toEqual([]);

    const writes: Frame[] = [];
    const healthy = providerControlHarness(fakeWritableSocket(writes));
    expect(healthy.provider.closeRoute(healthy.handle)).toBeUndefined();
    await Promise.resolve();

    expect(writes).toHaveLength(1);
    expect(writes[0]?.header).toMatchObject({
      ty: FrameType.Goodbye,
      channel: healthy.handle.channel,
      epoch: healthy.handle.epoch,
      corr: 0n,
    });
  });

  test("settles stale_route_epoch reverse requests as provably not forwarded", async () => {
    const { request, provider, sock, handle } = await reverseRequestHarness();

    await provider.dispatch(routeErrorFrame(handle, "stale_route_epoch"), sock, 1);

    expect(await rejectionOf(request)).toMatchObject({
      kind: "not_sent",
      code: "stale_route_epoch",
    });
  });

  test("settles unknown_channel reverse requests as provably not forwarded", async () => {
    const { request, provider, sock, handle } = await reverseRequestHarness();

    await provider.dispatch(routeErrorFrame(handle, "unknown_channel"), sock, 1);

    expect(await rejectionOf(request)).toMatchObject({
      kind: "not_sent",
      code: "unknown_channel",
    });
  });

  for (const code of ["stale_route_epoch", "unknown_channel"] as const) {
    test(`does not resend or reopen after ${code} refuses a reverse request`, async () => {
      const { request, provider, sock, handle, writes, internals } = await reverseRequestHarness();

      await provider.dispatch(routeErrorFrame(handle, code), sock, 1);
      expect(await rejectionOf(request)).toMatchObject({ kind: "not_sent", code });
      await Promise.resolve();

      expect(writes).toHaveLength(1);
      expect(writes[0]?.header).toMatchObject({
        ty: FrameType.Request,
        channel: handle.channel,
        epoch: handle.epoch,
      });
      expect(internals.generation).toBe(1);
      expect(internals.connectionEpoch).toBe(1);
      expect(internals.reconnecting).toBeNull();
      expect(internals.liveRoutes.get(handle.channel)).toBe(handle);
      expect(internals.pending).toHaveLength(0);
    });
  }
});

describe("SubcProvider managed reconnect", () => {
  test("drops stale handler responses after a reconnect generation replaces the socket", async () => {
    const oldWrites: Frame[] = [];
    const newWrites: Frame[] = [];
    const oldSock = fakeWritableSocket(oldWrites);
    const newSock = fakeWritableSocket(newWrites);
    let releaseHandler!: (body: Uint8Array) => void;

    const provider = Object.create(SubcProvider.prototype) as {
      sock: unknown;
      generation: number;
      closeStarted: boolean;
      closedErr: Error | null;
      inflight: Map<string, AbortController>;
      opts: { handler: (routeChannel: number, body: Uint8Array) => Promise<Uint8Array> };
      handleDataRequest(frame: Frame, handle: RouteHandle, sock: unknown, generation: number): Promise<void>;
    };
    provider.sock = oldSock;
    provider.generation = 1;
    provider.closeStarted = false;
    provider.closedErr = null;
    provider.inflight = new Map();
    provider.opts = {
      handler: async () =>
        await new Promise<Uint8Array>((resolve) => {
          releaseHandler = resolve;
        }),
    };

    const request = buildFrameWithVersion(PROTOCOL_VERSION, FrameType.Request, buildFlags(false, Priority.Interactive, false), 7, 1, 99n, encodeJson({ method: "slow" }));
    const handle = createRouteHandle(7, 1, newConnectionToken());
    const handling = provider.handleDataRequest(request, handle, oldSock, 1);
    await waitForCondition(() => releaseHandler !== undefined, "handler entered");

    provider.sock = newSock;
    provider.generation = 2;
    releaseHandler(encodeJson({ ok: true }));
    await handling;

    expect(oldWrites).toEqual([]);
    expect(newWrites).toEqual([]);
  });

  test("supersedes a stalled reconnect after a later drop and re-registers", async () => {
    const daemon = await ScriptedProviderDaemon.start(["ack", "drop", "ack"]);
    const dir = trackedTempDir("subc-provider-stalled-reconnect-");
    const connFile = writeConnectionFile(dir, daemon.port);
    const sleep = createManualSleep();
    const provider = await SubcProvider.connect({
      connectionFile: connFile,
      manifest: managementSurfaceManifest({ moduleId: "stalled-reconnect-provider", operations: ["echo"] }),
      handler: async (_routeChannel, body) => body,
      reconnectBackoff: RECONNECT_BACKOFF,
      sleep: sleep.sleep,
    });

    try {
      daemon.dropLatest();
      await daemon.waitForHelloCount(2);
      await waitForCondition(
        () => sleep.calls.includes(RECONNECT_BACKOFF.baseMs),
        "stalled reconnect backoff",
      );

      const internals = reconnectInternals(provider);
      internals.handleUnexpectedDrop(
        internals.sock,
        internals.generation,
        new Error("second daemon restart"),
      );

      await daemon.waitForHelloCount(3);
      await waitForCondition(() => provider.currentEpoch() === 2, "provider epoch after superseding reconnect");
      expect(daemon.helloCount).toBe(3);
    } finally {
      sleep.resolveAll();
      await provider.close();
    }
  });

  test("single-flights duplicate drops for the same generation", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    const dir = trackedTempDir("subc-provider-single-flight-");
    const connFile = writeConnectionFile(dir, daemon.port);
    const provider = await SubcProvider.connect({
      connectionFile: connFile,
      manifest: managementSurfaceManifest({ moduleId: "single-flight-provider", operations: ["echo"] }),
      handler: async (_routeChannel, body) => body,
      reconnectBackoff: RECONNECT_BACKOFF,
    });

    try {
      const internals = reconnectInternals(provider);
      const { sock, generation } = internals;
      internals.handleUnexpectedDrop(sock, generation, new Error("first drop"));
      internals.handleUnexpectedDrop(sock, generation, new Error("duplicate drop"));

      await daemon.waitForHelloCount(2);
      await waitForCondition(() => provider.currentEpoch() === 2, "provider epoch after one re-registration");
      expect(daemon.helloCount).toBe(2);
    } finally {
      await provider.close();
    }
  });

  test("orders a superseding reconnect after down and ignores stale reconnect events", async () => {
    const daemon = await ScriptedProviderDaemon.start(["ack", "drop", "ack"]);
    const dir = trackedTempDir("subc-provider-reconnect-events-");
    const connFile = writeConnectionFile(dir, daemon.port);
    const sleep = createManualSleep();
    const events: ProviderConnectionState[] = [];
    const provider = await SubcProvider.connect({
      connectionFile: connFile,
      manifest: managementSurfaceManifest({ moduleId: "reconnect-events-provider", operations: ["echo"] }),
      handler: async (_routeChannel, body) => body,
      reconnectBackoff: RECONNECT_BACKOFF,
      sleep: sleep.sleep,
      onConnectionState: (event) => {
        events.push(event);
      },
    });

    try {
      await waitForCondition(() => events.some((event) => event.state === "connected"), "connected event");
      daemon.dropLatest();
      await daemon.waitForHelloCount(2);
      await waitForCondition(
        () => sleep.calls.includes(RECONNECT_BACKOFF.baseMs),
        "stalled reconnect backoff",
      );

      const internals = reconnectInternals(provider);
      internals.handleUnexpectedDrop(
        internals.sock,
        internals.generation,
        new Error("second daemon restart"),
      );

      await daemon.waitForHelloCount(3);
      await waitForCondition(() => provider.currentEpoch() === 2, "provider epoch after superseding reconnect");
      await waitForCondition(
        () => events.filter((event) => event.state === "reconnecting").length === 2,
        "reconnecting events",
      );
      expect(events.map((event) => event.state)).toEqual([
        "connected",
        "down",
        "reconnecting",
        "down",
        "reconnecting",
      ]);

      const down = events.filter(
        (event): event is Extract<ProviderConnectionState, { state: "down" }> => event.state === "down",
      );
      expect(down[1]?.cause.message).toBe("second daemon restart");

      sleep.resolveAll();
      await new Promise((resolve) => setTimeout(resolve, 20));
      expect(events.filter((event) => event.state === "reconnecting")).toEqual([
        { state: "reconnecting", attempt: 1 },
        { state: "reconnecting", attempt: 1 },
      ]);
      expect(daemon.helloCount).toBe(3);
    } finally {
      sleep.resolveAll();
      await provider.close();
    }
  });

  test("coalesces restored events while currentEpoch advances for each completed re-registration", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    const dir = trackedTempDir("subc-provider-debounce-");
    const connFile = writeConnectionFile(dir, daemon.port);
    const sleep = createManualSleep();
    const events: ProviderConnectionState[] = [];

    const provider = await SubcProvider.connect({
      connectionFile: connFile,
      manifest: managementSurfaceManifest({ moduleId: "debounce-provider", operations: ["echo"] }),
      handler: async (_routeChannel, body) => body,
      reconnectBackoff: RECONNECT_BACKOFF,
      restoredDebounceMs: 50,
      sleep: sleep.sleep,
      onConnectionState: (event) => {
        events.push(event);
      },
    });

    try {
      expect(provider.currentEpoch()).toBe(1);
      daemon.dropLatest();
      await daemon.waitForHelloCount(2);
      await waitForCondition(() => provider.currentEpoch() === 2, "provider epoch 2");
      daemon.dropLatest();
      await daemon.waitForHelloCount(3);
      await waitForCondition(() => provider.currentEpoch() === 3, "provider epoch 3");

      expect(sleep.calls).toEqual([50, 50]);
      sleep.resolveAll();
      await waitForCondition(
        () => events.some((event) => event.state === "restored" && event.epoch === 3),
        "coalesced restored event",
      );

      const restored = events.filter((event): event is Extract<ProviderConnectionState, { state: "restored" }> => event.state === "restored");
      expect(restored).toEqual([{ state: "restored", epoch: 3 }]);
    } finally {
      await provider.close();
    }
  });

  test("retries duplicate_module_id on re-HELLO but treats it as fatal on initial connect", async () => {
    const initialDuplicate = await ScriptedProviderDaemon.start([
      { code: "duplicate_module_id", message: "already registered" },
    ]);
    const initialDir = trackedTempDir("subc-provider-initial-dup-");
    const initialConnFile = writeConnectionFile(initialDir, initialDuplicate.port);

    expect(
      await rejectionOf(SubcProvider.connect({
        connectionFile: initialConnFile,
        manifest: managementSurfaceManifest({ moduleId: "initial-dup-provider", operations: ["echo"] }),
        handler: async (_routeChannel, body) => body,
      })),
    ).toMatchObject({ code: "duplicate_module_id" });
    await initialDuplicate.stop();

    const daemon = await ScriptedProviderDaemon.start([
      "ack",
      { code: "duplicate_module_id", message: "stale registration" },
      "ack",
    ]);
    const dir = trackedTempDir("subc-provider-rehello-dup-");
    const connFile = writeConnectionFile(dir, daemon.port);
    const sleeps: number[] = [];

    const provider = await SubcProvider.connect({
      connectionFile: connFile,
      manifest: managementSurfaceManifest({ moduleId: "rehello-dup-provider", operations: ["echo"] }),
      handler: async (_routeChannel, body) => body,
      reconnectBackoff: RECONNECT_BACKOFF,
      sleep: async (ms) => {
        sleeps.push(ms);
      },
    });

    try {
      daemon.dropLatest();
      await daemon.waitForHelloCount(3);
      await waitForCondition(() => provider.currentEpoch() === 2, "provider epoch after duplicate retry");
      expect(sleeps).toEqual([5]);
    } finally {
      await provider.close();
    }
  });

  test("close after a drop stops reconnect attempts", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    const dir = trackedTempDir("subc-provider-close-drop-");
    const connFile = writeConnectionFile(dir, daemon.port);
    const sleep = createManualSleep();
    const events: ProviderConnectionState[] = [];

    const provider = await SubcProvider.connect({
      connectionFile: connFile,
      manifest: managementSurfaceManifest({ moduleId: "close-drop-provider", operations: ["echo"] }),
      handler: async (_routeChannel, body) => body,
      reconnectBackoff: RECONNECT_BACKOFF,
      restoredDebounceMs: 1,
      sleep: sleep.sleep,
      onConnectionState: (event) => {
        events.push(event);
      },
    });

    await daemon.stop();
    await waitForCondition(() => events.some((event) => event.state === "down"), "provider down event");
    await waitForCondition(() => sleep.calls.includes(5), "provider reconnect backoff sleep");
    await provider.close();
    sleep.resolveAll();
    await waitForCondition(() => provider.currentEpoch() === 1, "provider remains at initial epoch");
    expect(daemon.helloCount).toBe(1);
  });
});

describe("SubcProvider config negotiation", () => {
  const golden = (name: string) => JSON.parse(readFileSync(join(import.meta.dir,
    "../../../crates/subc-protocol/tests/golden/config_gate", `${name}.json`), "utf8"));
  const options = (extra: Partial<ModuleConfigOptions> = {}): ModuleConfigOptions => ({
    declaration: golden("config_declare_request"),
    review: () => golden("config_review_reply"),
    readFiles: () => { throw new Error("must never read live files on config.gate"); },
    apply: () => ({ result: "ack" }),
    onError: (error) => { throw error; },
    ...extra,
  });
  async function connectConfig(daemon: ScriptedProviderDaemon, config: ModuleConfigOptions, capabilities = ["config.gate"]) {
    daemon.capabilities = capabilities;
    return SubcProvider.connect({
      connectionFile: writeConnectionFile(trackedTempDir("subc-config-wire-"), daemon.port),
      manifest: managementSurfaceManifest({ moduleId: "sample", operations: ["echo"] }),
      handler: async (_handle, body) => body, reconnectOnDrop: false, config,
    });
  }

  test("golden wire: review, config.changed and N+1 ACK while N is active", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    let get = golden("config_get_reply_active");
    const applied: ConfigView[] = [];
    daemon.control = (body) => body.op === "config.get" ? get : { op: body.op };
    const provider = await connectConfig(daemon, options({ apply: (view) => { applied.push(view); return { result: "ack" }; } }));
    try {
      expect(provider.config?.state?.state).toBe("active");
      expect(daemon.requests[0]).toEqual(golden("config_declare_request"));
      expect(daemon.requests[1]).toEqual(golden("config_get_request"));
      await daemon.sendLatest(FrameType.Request, golden("config_review_request"), 901n);
      await waitForCondition(() => daemon.responses.length === 1, "review response");
      expect(daemon.responses[0]).toEqual(golden("config_review_reply"));
      get = golden("config_get_reply_pending");
      await daemon.sendLatest(FrameType.Push, { ...golden("config_changed"), project_id: undefined });
      await waitForCondition(() => daemon.requests.some((r) => r.op === "config.applied"), "ACK after changed");
      expect(daemon.requests.at(-1)).toEqual(golden("config_applied_request_ack"));
      expect(applied.map((v) => v.generation)).toEqual([3, 4]);
      expect(applied[1]?.effective).toEqual({ limit: 20 });
    } finally { await provider.close(); }
  });

  test("golden wire: first delivery NACK keeps the connection serving", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    const get = golden("config_get_reply_first_delivery");
    get.pending.project_id = "project-a";
    daemon.control = (body) => body.op === "config.get"
      ? body.project_id === "project-a" ? get : golden("config_get_reply_active") : { op: body.op };
    const provider = await connectConfig(daemon, options({ apply: () => ({ result: "nack", reasons: ["Cannot activate this generation"] }) }));
    try {
      await provider.config!.refresh("project-a");
      expect(daemon.requests.at(-1)).toEqual(golden("config_applied_request_nack"));
      expect(provider.config?.getState("project-a")?.state).toBe("failed");
      expect(await settlesWithin(provider.closed, 10)).toBe(false);
    } finally { await provider.close(); }
  });

  for (const op of ["config.declare", "config.get", "config.applied"]) {
    test(`golden wire: ${op} config_gated never falls back or ends serving`, async () => {
      const daemon = await ScriptedProviderDaemon.start();
      daemon.control = (body) => body.op === op ? { error: golden("config_get_error_gated") }
        : body.op === "config.get" ? golden("config_get_reply_first_delivery") : { op: body.op };
      const provider = await connectConfig(daemon, options());
      try {
        const state = provider.config?.state;
        expect(state?.state).toBe("config_gated");
        if (state?.state === "config_gated") {
          expect(state.availability).toBe(op === "config.applied" ? "last_view" : "no_approved_config");
          expect(state.refusal.code).toBe("config_gated");
          if (op !== "config.applied") expect("view" in state).toBe(false);
        }
        expect(await settlesWithin(provider.closed, 10)).toBe(false);
      } finally { await provider.close(); }
    });
  }

  for (const code of ["not_delivery_target", "anchor_pending"] as const) {
    test(`golden wire: ${code} keeps bytes and retries on config.changed`, async () => {
      const daemon = await ScriptedProviderDaemon.start();
      let blocked = true;
      daemon.control = (body) => body.op === "config.applied" && blocked ? { error: { ...golden("config_get_error_gated"), code } }
        : body.op === "config.get" ? golden("config_get_reply_first_delivery") : { op: body.op };
      const applied: number[] = [];
      const provider = await connectConfig(daemon, options({ apply: (view) => { applied.push(view.generation); return { result: "ack" }; } }));
      try {
        expect(provider.config?.state?.state).toBe(code);
        expect(await settlesWithin(provider.closed, 10)).toBe(false);
        blocked = false;
        await daemon.sendLatest(FrameType.Push, { ...golden("config_changed"), project_id: undefined });
        await waitForCondition(() => provider.config?.state?.state === "active", "outcome retry after hint");
        const reports = daemon.requests.filter((r) => r.op === "config.applied");
        expect(reports).toHaveLength(2);
        expect(reports[0]).toEqual(golden("config_applied_request_ack"));
        expect(reports[1]).toEqual(reports[0]);
        expect(applied).toEqual([4]);
      } finally { await provider.close(); }
    });
  }

  test("golden wire: unknown status remains raw and cannot apply", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    daemon.control = (body) => body.op === "config.get" ? golden("config_get_reply_unknown_status") : { op: body.op };
    let applies = 0;
    const provider = await connectConfig(daemon, options({ apply: () => { applies++; return { result: "ack" }; } }));
    try {
      expect(provider.config?.state).toEqual({ state: "unknown", rawState: "future_status", view: undefined });
      expect(applies).toBe(0);
    } finally { await provider.close(); }
  });

  test("project wire vectors: a hint fetches and ACKs only its project, no-attempt views send no ACK", async () => {
    const projectVector = (name: string) => JSON.parse(readFileSync(join(import.meta.dir,
      "../../../vectors/config-settings-v1", `project-${name}.json`), "utf8"));
    const pending = projectVector("get-pending");
    const applied = projectVector("applied");
    const fallback = projectVector("get-fallback");
    const unstamped = projectVector("get-unstamped");
    const daemon = await ScriptedProviderDaemon.start();
    let projectA = pending;
    daemon.control = (body) => {
      if (body.op === "config.get") {
        if (body.project_id === "A") return projectA.reply;
        if (body.project_id === "C") return fallback.reply;
        return golden("config_get_reply_active");
      }
      return body.op === "config.applied" ? applied.reply : { op: body.op };
    };
    const views: ConfigView[] = [];
    const provider = await connectConfig(daemon, options({ apply: (view) => { views.push(view); return { result: "ack" }; } }));
    try {
      const config = provider.config!;
      const userState = config.state;
      await daemon.sendLatest(FrameType.Push, projectVector("changed"));
      await waitForCondition(() => config.getState("A")?.state === "active" &&
        daemon.requests.some((req) => req.op === "config.applied"), "project A ACK");
      await config.refresh("C");
      projectA = unstamped;
      await config.refresh("A");
      expect(daemon.requests.slice(2)).toEqual([pending.request, applied.request, fallback.request, unstamped.request]);
      expect(views.slice(1)).toEqual([pending.reply.active, pending.reply.pending, fallback.reply.active, unstamped.reply.active]);
      expect(config.getState("A")?.state).toBe("unstamped");
      expect(config.getState("C")?.state).toBe("active");
      expect(config.state).toBe(userState);
    } finally { await provider.close(); }
  });

  test("retains HELLO_ACK capabilities across reconnect", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    daemon.capabilities = ["config.gate", "future.capability"];
    const provider = await SubcProvider.connect({
      connectionFile: writeConnectionFile(trackedTempDir("subc-config-ack-"), daemon.port),
      manifest: managementSurfaceManifest({ moduleId: "config-ack", operations: ["echo"] }),
      handler: async (_handle, body) => body,
      reconnectOnDrop: true, reconnectBackoff: RECONNECT_BACKOFF,
    });
    try {
      expect(provider.subcCapabilities).toEqual(["config.gate", "future.capability"]);
      daemon.capabilities = ["manifest_registration_v1"];
      daemon.dropLatest();
      await waitForCondition(() => provider.currentEpoch() === 2, "reconnected capabilities");
      expect(provider.subcCapabilities).toEqual(["manifest_registration_v1"]);
    } finally { await provider.close(); }
  });

  test("opts in with control_ops and reads files only when the daemon lacks config.gate", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    let reads = 0;
    const provider = await SubcProvider.connect({
      connectionFile: writeConnectionFile(trackedTempDir("subc-config-legacy-"), daemon.port),
      manifest: managementSurfaceManifest({ moduleId: "config-legacy", operations: ["echo"] }),
      handler: async (_handle, body) => body,
      config: {
        declaration: { schema: {}, user_file: "/isolated/file", project_dirs: [] },
        review: () => ({ op: "config.review", fields: [], refusals: [] }),
        readFiles: () => { reads++; return { generation: 0, status: "unstamped", layers: [], sources: {}, effective: {} }; },
        apply: () => ({ result: "ack" }),
      },
    });
    try {
      expect(reads).toBe(1);
      expect(daemon.hellos[0]?.control_ops).toContain("config.review");
      expect(provider.config?.state?.state).toBe("unstamped");
    } finally { await provider.close(); }
  });

  test("a named refresh without config.gate sends no config frame", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    daemon.control = () => ({ error: { code: "unsupported_control_op", message: "config.get is unsupported" } });
    const errors: unknown[] = [];
    const stateProjects: (string | undefined)[] = [];
    let reads = 0;
    const provider = await connectConfig(daemon, options({
      readFiles: () => { reads++; return { generation: 0, status: "unstamped", layers: [], sources: {}, effective: {} }; },
      onState: (_, projectId) => stateProjects.push(projectId),
      onError: (error) => errors.push(error),
    }), []);
    try {
      const config = provider.config!;
      const userState = config.state;
      await config.refresh("A");
      expect(daemon.requests).toEqual([]);
      expect(config.getState("A")).toBeUndefined();
      expect(config.state).toBe(userState);
      expect(stateProjects).toEqual([undefined]);
      expect(errors).toEqual([]);
      expect(reads).toBe(1);
    } finally { await provider.close(); }
  });
});

describe("SubcProvider closed", () => {
  const SUPERVISED_ENV = { SUBC_MODULE_ID: "closed-provider", SUBC_LAUNCH_NONCE: "nonce-for-closed-test" };
  const UNSUPERVISED_ENV = { SUBC_MODULE_ID: undefined, SUBC_LAUNCH_NONCE: undefined };
  // Long enough for a reconnect (first attempt is immediate, backoff is 5 ms) to
  // reach the fake daemon, so "still one HELLO" really means "no reconnect".
  const NO_RECONNECT_WINDOW_MS = 150;

  async function connectWith(
    daemon: ScriptedProviderDaemon,
    env: Record<string, string | undefined>,
    reconnectOnDrop?: boolean,
  ): Promise<SubcProvider> {
    const dir = trackedTempDir("subc-provider-closed-");
    const connFile = writeConnectionFile(dir, daemon.port);
    return await withEnv(env, () =>
      SubcProvider.connect({
        connectionFile: connFile,
        manifest: managementSurfaceManifest({ moduleId: "closed-provider", operations: ["echo"] }),
        handler: async (_routeChannel, body) => body,
        reconnectBackoff: RECONNECT_BACKOFF,
        ...(reconnectOnDrop === undefined ? {} : { reconnectOnDrop }),
      }),
    );
  }

  test("resolves after a channel-0 GOODBYE from the daemon and does not reconnect", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    const provider = await connectWith(daemon, UNSUPERVISED_ENV);
    try {
      await daemon.waitForHelloCount(1);
      await daemon.goodbyeLatest();
      expect(await settlesWithin(provider.closed, 1_000)).toBe(true);
      await sleepMs(NO_RECONNECT_WINDOW_MS);
      expect(daemon.helloCount).toBe(1);
    } finally {
      await provider.close();
    }
  });

  test("resolves after close()", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    const provider = await connectWith(daemon, UNSUPERVISED_ENV);
    expect(await settlesWithin(provider.closed, 50)).toBe(false);
    await provider.close();
    expect(await settlesWithin(provider.closed, 1_000)).toBe(true);
  });

  test("supervised: a socket drop resolves closed and makes no reconnect attempt", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    const provider = await connectWith(daemon, SUPERVISED_ENV);
    try {
      await daemon.waitForHelloCount(1);
      daemon.dropLatest();
      expect(await settlesWithin(provider.closed, 1_000)).toBe(true);
      await sleepMs(NO_RECONNECT_WINDOW_MS);
      expect(daemon.helloCount).toBe(1);
    } finally {
      await provider.close();
    }
  });

  for (const launchNonce of [undefined, "extra-provider-legacy-nonce"]) {
    test(`extra provider in a launched process defaults to no reconnect (${launchNonce === undefined ? "module id only" : "legacy nonce"})`, async () => {
      const daemon = await ScriptedProviderDaemon.start();
      const provider = await connectWith(daemon, { SUBC_MODULE_ID: "launched-provider", SUBC_LAUNCH_NONCE: launchNonce });
      try {
        await daemon.waitForHelloCount(1);
        daemon.dropLatest();
        expect(await settlesWithin(provider.closed, 1_000)).toBe(true);
        await sleepMs(NO_RECONNECT_WINDOW_MS);
        expect(daemon.helloCount).toBe(1);
      } finally {
        await provider.close();
      }
    });
  }

  test("reconnectOnDrop: true keeps an extra provider in a launched process reconnecting", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    const provider = await connectWith(daemon, { SUBC_MODULE_ID: "launched-provider", SUBC_LAUNCH_NONCE: undefined }, true);
    try {
      daemon.dropLatest();
      await daemon.waitForHelloCount(2);
      await waitForCondition(() => provider.currentEpoch() === 2, "extra provider epoch after re-registration");
      expect(await settlesWithin(provider.closed, 50)).toBe(false);
    } finally {
      await provider.close();
    }
  });

  test("unsupervised: a socket drop reconnects and closed stays pending", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    const provider = await connectWith(daemon, UNSUPERVISED_ENV);
    try {
      daemon.dropLatest();
      await daemon.waitForHelloCount(2);
      await waitForCondition(() => provider.currentEpoch() === 2, "provider epoch after re-registration");
      expect(await settlesWithin(provider.closed, 50)).toBe(false);
    } finally {
      await provider.close();
    }
  });

  test("reconnectOnDrop: true keeps a supervised provider reconnecting", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    const provider = await connectWith(daemon, SUPERVISED_ENV, true);
    try {
      daemon.dropLatest();
      await daemon.waitForHelloCount(2);
      await waitForCondition(() => provider.currentEpoch() === 2, "provider epoch after re-registration");
      expect(await settlesWithin(provider.closed, 50)).toBe(false);
    } finally {
      await provider.close();
    }
  });

  test("reconnectOnDrop: false ends an unsupervised provider on a drop", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    const provider = await connectWith(daemon, UNSUPERVISED_ENV, false);
    try {
      await daemon.waitForHelloCount(1);
      daemon.dropLatest();
      expect(await settlesWithin(provider.closed, 1_000)).toBe(true);
      await sleepMs(NO_RECONNECT_WINDOW_MS);
      expect(daemon.helloCount).toBe(1);
    } finally {
      await provider.close();
    }
  });

  test("only one of the two supervision variables leaves the provider reconnecting", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    const provider = await connectWith(daemon, { SUBC_MODULE_ID: undefined, SUBC_LAUNCH_NONCE: "nonce-only" });
    try {
      daemon.dropLatest();
      await daemon.waitForHelloCount(2);
      expect(await settlesWithin(provider.closed, 50)).toBe(false);
    } finally {
      await provider.close();
    }
  });
});

describe("SubcProvider capability declarations", () => {
  const manifest = managementSurfaceManifest({ moduleId: "tools", operations: ["echo"] });

  async function connectRefusal(capabilities: unknown): Promise<SubcProviderError> {
    // The connection file doesn't exist, so an error about the manifest shows
    // that the declarations were checked before anything was opened.
    const error = await rejectionOf(SubcProvider.connect({
      connectionFile: join(tmpdir(), "subc-provider-no-such-connection-file"),
      manifest: { ...manifest, capabilities: capabilities as CapabilityDeclarations },
      handler: (_route, body) => body,
      launchNonce: "",
    }));
    expect(error).toBeInstanceOf(SubcProviderError);
    expect(error).toMatchObject({ code: "invalid_manifest" });
    return error as SubcProviderError;
  }

  async function helloManifest(sent: ManifestInput): Promise<Record<string, unknown>> {
    const daemon = await ScriptedProviderDaemon.start();
    const provider = await SubcProvider.connect({
      connectionFile: writeConnectionFile(trackedTempDir("subc-provider-capabilities-"), daemon.port),
      manifest: sent,
      handler: (_route, body) => body,
    });
    await provider.close();
    return daemon.hellos[0]!.manifest as Record<string, unknown>;
  }

  test("declared capabilities reach HELLO in the Rust wire form", async () => {
    const { capabilities } = protocolGolden<{ capabilities: CapabilityDeclarations }>("module_manifest_builder_full");
    expect(capabilities.provides).toEqual(["embedding/v2"]);
    expect((await helloManifest({ ...manifest, capabilities })).capabilities).toEqual(capabilities);
    // Lists left out are sent empty, as Rust sends them.
    expect((await helloManifest({ ...manifest, capabilities: { provides: ["embedding/v2"] } })).capabilities).toEqual(capabilities);

    const all: CapabilityDeclarations = {
      provides: ["tool-provider/v1"],
      requires: [{ capability: "credentials-provider/v1", need: "required" }, { capability: "search/v2", need: "optional" }],
      must_never_reach: ["payments/v1"],
    };
    expect((await helloManifest({ ...manifest, capabilities: all })).capabilities).toEqual(all);
  });

  test("HELLO has no capabilities member when none are declared", async () => {
    expect(await helloManifest(manifest)).not.toHaveProperty("capabilities");
  });

  test("the Rust grammar vectors accept and refuse the same declarations before connecting", async () => {
    const golden = protocolGolden<{
      identifier_accepts: string[];
      identifier_rejects: string[];
      refusals: Array<{ field: string; capabilities?: unknown }>;
    }>("capability_grammar_validation");
    expect(normalizeManifest({ ...manifest, capabilities: { provides: golden.identifier_accepts } }, undefined).capabilities?.provides)
      .toEqual(golden.identifier_accepts);
    for (const identifier of golden.identifier_rejects) {
      expect((await connectRefusal({ provides: [identifier] })).detail).toEqual({ field: "capabilities.provides[0]" });
      expect((await connectRefusal({ must_never_reach: [identifier] })).detail).toEqual({ field: "capabilities.must_never_reach[0]" });
      expect((await connectRefusal({ requires: [{ capability: identifier, need: "required" }] })).detail)
        .toEqual({ field: "capabilities.requires[0].capability" });
    }
    const refusals = golden.refusals.filter((refusal) => refusal.capabilities !== undefined);
    expect(refusals.length).toBeGreaterThan(0);
    for (const { field, capabilities } of refusals) {
      const error = await connectRefusal(capabilities);
      expect(error.detail).toEqual({ field });
      expect(error.message).toContain(field);
    }
  });

  test("an unknown or wrongly typed capabilities member is refused by name before connecting", async () => {
    for (const [capabilities, field] of [
      [{ provides: ["tool-provider/v1"], offers: [] }, "capabilities.offers"],
      [{ requires: [{ capability: "search/v1", need: "optional", reason: "x" }] }, "capabilities.requires[0].reason"],
      [{ requires: [{ capability: "search/v1" }] }, "capabilities.requires[0].need"],
      [{ requires: ["search/v1"] }, "capabilities.requires[0]"],
      [{ provides: "tool-provider/v1" }, "capabilities.provides"],
      [{ provides: null }, "capabilities.provides"],
      [{ provides: [7] }, "capabilities.provides[0]"],
      [["tool-provider/v1"], "capabilities"],
      [null, "capabilities"],
    ] as const) {
      const error = await connectRefusal(capabilities);
      expect(error.detail).toEqual({ field });
      expect(error.message).toContain(field);
    }
  });

  test("the other declarations reach HELLO unchanged and stay out when absent", async () => {
    const declared = {
      display_name: protocolGolden("module_manifest_builder_full").display_name,
      events: protocolGolden("module_manifest_with_events").events,
      self_signals: protocolGolden("module_manifest_with_self_signals").self_signals,
      confirm_operations: protocolGolden("management_surface_manifest_with_confirm_operations").confirm_operations,
      routine_operations: [],
      flow_operations: ["echo"],
      operation_deferral: { "management:echo": true },
      provider_declarations: { provider: { phone_operations: ["read"] } },
    };
    const sent = await helloManifest({ ...manifest, ...declared } as ManifestInput);
    const without = await helloManifest(manifest);
    for (const [field, value] of Object.entries(declared)) {
      expect(value).toBeDefined();
      expect(sent[field]).toEqual(value);
      expect(without).not.toHaveProperty(field);
    }
    const { provides } = protocolGolden<{ provides: [{ operations: ManagementOperationInput[] }] }>("management_surface_manifest_with_description");
    const described = provides[0].operations;
    expect(described[0]?.description).toBeString();
    expect((await helloManifest(managementSurfaceManifest({ moduleId: "tools", operations: described }))).provides)
      .toMatchObject([{ operations: described }]);
  });
});

describe("SubcProvider bind stamps", () => {
  test("onBind sees the scope of every scoped Rust golden, member for member", async () => {
    for (const name of ["scope", "federated_scope", "federated_scope_agent_claim", "flow_id", "flow_identity", "run_id"]) {
      const body = protocolGolden(`module_control_request_route_bind_with_${name}`);
      expect(body.scope).toBeDefined();
      expect((await acceptedBind(body)).scope as unknown).toEqual(body.scope);
    }
    const { scope } = await acceptedBind(protocolGolden("module_control_request_route_bind_with_scope"));
    expect(scope).toMatchObject({ kind: "worker", owner_authorized: true, attributes: { agent_id: "agent-7", delegates: true } });
  });

  test("a stamp's optional members are handed over and a newer top-level member is ignored", async () => {
    const body = protocolGolden<Record<string, unknown> & { scope: object }>("module_control_request_route_bind_with_scope");
    const added = { workdir: "/work", project_id: "pj-1", root_key: { kind: "remote", key: "owner/repo" } };
    const { scope } = await acceptedBind({ ...body, scope: { ...body.scope, ...added, later: 1 } });
    expect(scope as unknown).toEqual({ ...body.scope, ...added });
  });

  test("a route without a stamp has no scope, whatever its identity says", async () => {
    const body = protocolGolden<Record<string, unknown> & { identity: object }>("module_control_request_route_bind");
    const identity = { ...body.identity, project_root: "/work", project_id: "pj-1", agent_id: "agent-7", kind: "head" };
    for (const absent of [{}, { scope: null }]) {
      const request = await acceptedBind({ ...body, ...absent, identity });
      expect("scope" in request).toBe(false);
      expect(request.call_mode).toBe("classic");
    }
  });

  test("a malformed stamp refuses only that bind, by member, without calling onBind", async () => {
    const body = protocolGolden<Record<string, unknown> & {
      scope: { attributes: object; parent: object };
    }>("module_control_request_route_bind_with_scope");
    const { scope } = body;
    for (const [bad, member] of [
      ["head-1", "scope"],
      [{ ...scope, kind: "future" }, "scope.kind"],
      [{ ...scope, owner: undefined }, "scope.owner"],
      [{ ...scope, owner: { kind: "future" } }, "scope.owner.kind"],
      [{ ...scope, ref: 7 }, "scope.ref"],
      // Rounded by JSON.parse, so it can no longer name one epoch.
      [{ ...scope, scope_epoch: 2 ** 53 }, "scope.scope_epoch"],
      [{ ...scope, owner_authorized: undefined }, "scope.owner_authorized"],
      [{ ...scope, parent_state: "future" }, "scope.parent_state"],
      [{ ...scope, parent: { ...scope.parent, limit: 1 } }, "scope.parent"],
      [{ ...scope, attributes: null }, "scope.attributes"],
      [{ ...scope, attributes: { ...scope.attributes, read_only: true } }, "scope.attributes"],
      [{ ...scope, attributes: { ...scope.attributes, delegates: "yes" } }, "scope.attributes.delegates"],
    ] as const) {
      const { requests, reply, routes } = await bindOnce({ ...body, scope: bad });
      expect(reply.header.ty).toBe(FrameType.Error);
      expect(reply.header.corr).toBe(44n);
      const error = parseJson(reply.body) as { code: string; message: string };
      expect(error.code).toBe("invalid_request");
      expect(error.message).toContain(`malformed ${member}:`);
      expect(requests).toEqual([]);
      expect(routes).toBe(0);
    }
  });

  test("role_versions is handed over, stays absent when undeclared, and refuses the bind when malformed", async () => {
    const body = protocolGolden("module_control_request_route_bind_with_role_versions");
    expect((await acceptedBind(body)).role_versions).toEqual({ "tool-provider": "v1" });
    expect("role_versions" in await acceptedBind(protocolGolden("module_control_request_route_bind_without_role_versions"))).toBe(false);
    for (const role_versions of ["v1", { "tool-provider": 1 }]) {
      const { requests, reply } = await bindOnce({ ...body, role_versions });
      expect(parseJson(reply.body)).toMatchObject({ code: "invalid_request" });
      expect(requests).toEqual([]);
    }
  });

  test("call_mode is derived from the scope when the daemon sends none, and an unknown mode keeps its name", async () => {
    for (const [name, mode] of [["run_id", "codemode"], ["flow_id", "flow"], ["scope", "classic"]] as const) {
      const body = protocolGolden(`module_control_request_route_bind_with_${name}`);
      expect(body.call_mode).toBeUndefined();
      expect((await acceptedBind(body)).call_mode).toBe(mode);
    }
    const body = protocolGolden("module_control_request_route_bind_with_call_mode_flow");
    expect((await acceptedBind({ ...body, call_mode: "future" })).call_mode).toBe("future");
  });

  test("admission facts and peer facts are handed over, and one malformed peer fact drops them all", async () => {
    const body = protocolGolden("module_control_request_route_bind_with_observed_peer_and_operator_app");
    const request = await acceptedBind({ ...body, peer_build: "production" });
    expect(request.admission_facts).toEqual(body.admission_facts);
    expect(request.observed_peer as unknown).toEqual(body.observed_peer);
    expect(request.operator_app as unknown).toEqual(body.operator_app);
    expect(request.peer_build).toBe("production");

    const plain = await acceptedBind(protocolGolden("module_control_request_route_bind_with_scope"));
    const partial = await acceptedBind({ ...body, operator_app: { app: "alfonso-desktop", pid: -1 } });
    for (const field of ["observed_peer", "operator_app", "peer_build"]) {
      expect(field in plain).toBe(false);
      expect(field in partial).toBe(false);
    }
    expect("admission_facts" in plain).toBe(false);
  });

  test("direct bind confinement keeps future words readable and old binds unchanged", async () => {
    const body = protocolGolden("module_control_request_route_bind_with_confined");
    expect((await acceptedBind(body)).confined).toBe("yes");
    for (const confined of ["no", "unknown", "future-status"]) {
      expect((await acceptedBind({ ...body, confined })).confined).toBe(confined);
    }
    expect("confined" in await acceptedBind({ ...body, confined: true })).toBe(false);
    expect("confined" in await acceptedBind(protocolGolden("module_control_request_route_bind_without_consumer_capabilities"))).toBe(false);
  });
});

// The POSIX descriptor launch path (SUBC_LAUNCH_NONCE_FD). On Windows the
// accessor reads the named pipe in SUBC_LAUNCH_NONCE_PIPE instead, which
// tests/launch-nonce-pipe.test.ts covers, so this suite runs off Windows only.
describe.skipIf(process.platform === "win32")("SubcProvider launch nonce", () => {
  const PROVENANCE: ManifestProvenance = { build_git_sha: "0123456789abcdef0123456789abcdef01234567", wire_crate_version: "0.16.0" };
  const NO_NONCE_ENV = { SUBC_MODULE_ID: undefined, SUBC_LAUNCH_NONCE: undefined, SUBC_LAUNCH_NONCE_FD: undefined };

  async function helloFor(
    env: Record<string, string | undefined>,
    opts: { provenance?: ManifestProvenance; launchNonce?: string } = {},
  ): Promise<Record<string, unknown>> {
    const daemon = await ScriptedProviderDaemon.start();
    const connFile = writeConnectionFile(trackedTempDir("subc-provider-nonce-"), daemon.port);
    const manifest = managementSurfaceManifest({ moduleId: "nonce-provider", operations: ["echo"] });
    const provider = await withEnv({ ...NO_NONCE_ENV, ...env }, () =>
      SubcProvider.connect({
        connectionFile: connFile,
        manifest: opts.provenance === undefined ? manifest : { ...manifest, provenance: opts.provenance },
        handler: async (_routeChannel, body) => body,
        ...(opts.launchNonce === undefined ? {} : { launchNonce: opts.launchNonce }),
      }),
    );
    await provider.close();
    expect(daemon.hellos).toHaveLength(1);
    return daemon.hellos[0]!;
  }

  function provenanceOf(hello: Record<string, unknown>): unknown {
    return (hello.manifest as Record<string, unknown>).provenance;
  }

  /** A FIFO holding `nonce`, returned as the daemon's `<fd>:<inode>` value for it. */
  function daemonPipe(nonce: string): string {
    const path = join(trackedTempDir("subc-provider-fifo-"), "nonce");
    execFileSync("mkfifo", [path]);
    const fd = openSync(path, constants.O_RDONLY | constants.O_NONBLOCK);
    const writer = openSync(path, constants.O_WRONLY);
    writeSync(writer, nonce);
    closeSync(writer);
    return `${fd}:${BigInt.asUintN(64, fstatSync(fd, { bigint: true }).ino)}`;
  }

  test("HELLO carries the nonce read from the descriptor and provenance reports fd", async () => {
    const fdValue = daemonPipe("nonce-from-the-pipe");
    const hello = await helloFor(
      { SUBC_LAUNCH_NONCE_FD: fdValue, SUBC_LAUNCH_NONCE: "nonce-from-the-environment" },
      { provenance: PROVENANCE },
    );
    expect(hello.launch_nonce).toBe("nonce-from-the-pipe");
    expect(provenanceOf(hello)).toEqual({ ...PROVENANCE, launch_nonce_source: "fd" });
  });

  test("HELLO carries the environment copy when no descriptor is named and provenance reports env", async () => {
    const hello = await helloFor({ SUBC_LAUNCH_NONCE: "nonce-from-the-environment" }, { provenance: PROVENANCE });
    expect(hello.launch_nonce).toBe("nonce-from-the-environment");
    expect(provenanceOf(hello)).toEqual({ ...PROVENANCE, launch_nonce_source: "env" });
  });

  test("provenance is sent only when declared, and a declared source is kept", async () => {
    const undeclared = await helloFor({ SUBC_LAUNCH_NONCE: "n1" });
    expect("provenance" in (undeclared.manifest as Record<string, unknown>)).toBe(false);

    resetLaunchNonceForTests();
    const declared = await helloFor({ SUBC_LAUNCH_NONCE: "n2" }, { provenance: { launch_nonce_source: "fd" } });
    expect(provenanceOf(declared)).toEqual({ launch_nonce_source: "fd" });
  });

  test("no source is reported without a nonce, or for a nonce the caller supplied", async () => {
    const none = await helloFor({}, { provenance: PROVENANCE });
    expect("launch_nonce" in none).toBe(false);
    expect(provenanceOf(none)).toEqual(PROVENANCE);

    resetLaunchNonceForTests();
    const supplied = await helloFor(
      { SUBC_LAUNCH_NONCE: "nonce-from-the-environment" },
      { provenance: PROVENANCE, launchNonce: "handed-over-by-a-parent" },
    );
    expect(supplied.launch_nonce).toBe("handed-over-by-a-parent");
    expect(provenanceOf(supplied)).toEqual(PROVENANCE);
  });

  test("a refused descriptor fails connect with a typed error before HELLO, never the environment copy", async () => {
    const daemon = await ScriptedProviderDaemon.start();
    const connFile = writeConnectionFile(trackedTempDir("subc-provider-nonce-"), daemon.port);
    const attempt = withEnv(
      { SUBC_MODULE_ID: "nonce-provider", SUBC_LAUNCH_NONCE_FD: "not-a-descriptor", SUBC_LAUNCH_NONCE: "nonce-from-the-environment" },
      () =>
        SubcProvider.connect({
          connectionFile: connFile,
          manifest: managementSurfaceManifest({ moduleId: "nonce-provider", operations: ["echo"] }),
          handler: async (_routeChannel, body) => body,
        }),
    );

    const error = await attempt.then(
      () => {
        throw new Error("connect should have refused");
      },
      (caught: unknown) => caught,
    );
    expect(error).toBeInstanceOf(SubcProviderError);
    const providerError = error as SubcProviderError;
    expect(providerError.code).toBe("launch_nonce_unavailable");
    expect(providerError.detail).toEqual({ kind: "Malformed" });
    expect(providerError.cause).toBeInstanceOf(LaunchNonceError);
    expect(providerError.message).toBe(
      'launch nonce unavailable: SUBC_LAUNCH_NONCE_FD="not-a-descriptor" is not <fd>:<inode>',
    );
    expect(daemon.helloCount).toBe(0);
    expect(daemon.hellos).toHaveLength(0);
  });
});

/** Runs `fn` with the given variables set (or unset when undefined), then restores them. */
async function withEnv<T>(vars: Record<string, string | undefined>, fn: () => Promise<T>): Promise<T> {
  const saved = new Map<string, string | undefined>();
  for (const [name, value] of Object.entries(vars)) {
    saved.set(name, process.env[name]);
    if (value === undefined) delete process.env[name];
    else process.env[name] = value;
  }
  try {
    return await fn();
  } finally {
    for (const [name, value] of saved) {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    }
  }
}

async function settlesWithin(promise: Promise<unknown>, ms: number): Promise<boolean> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<boolean>((resolve) => {
    timer = setTimeout(() => resolve(false), ms);
  });
  try {
    return await Promise.race([promise.then(() => true), timeout]);
  } finally {
    clearTimeout(timer);
  }
}

function sleepMs(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function listenFakeServer(): Promise<{ server: Server; port: number }> {
  const server = createServer();
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const address = server.address() as AddressInfo;
  return { server, port: address.port };
}

function writeConnectionFile(dir: string, port: number): string {
  const path = join(dir, "subc-connection.json");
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
  return path;
}

async function runPingPeer(socket: Socket, manifest: ManifestInput, sawPong: () => void): Promise<void> {
  const reader = new SocketReader(socket);
  const deadline = Date.now() + 10_000;
  await authenticateFakeServer(reader, socket, deadline);

  const hello = await readFrame(reader, deadline);
  expect(hello.header.ty).toBe(FrameType.Hello);
  expect(hello.header.channel).toBe(0);
  expect(hello.header.corr).toBe(HELLO_CORR);
  expect(hello.header.flags).toBe(CONTROL_FLAGS);
  expect(Buffer.from(hello.body).toString("utf8")).toBe(
    JSON.stringify({ manifest, protocol_ver: PROTOCOL_VERSION, control_ops: ["health.check"] }),
  );

  await writeFrame(
    socket,
    buildFrameWithVersion(PROTOCOL_VERSION, FrameType.HelloAck, CONTROL_FLAGS, 0, 0, hello.header.corr, encodeJson({
      negotiated_ver: PROTOCOL_VERSION,
      subc_ops: ["server.describe", "catalog.list", "route.open", "route.poll"],
      subc_capabilities: ["manifest_registration_v1"],
    })),
    deadline,
  );

  await writeFrame(
    socket,
    buildFrame(FrameType.Ping, buildFlags(false, Priority.Interactive, false), 0, 0, 77n, new Uint8Array(0)),
    deadline,
  );
  const pong = await readFrame(reader, deadline);
  expect(pong.header.ty).toBe(FrameType.Pong);
  expect(pong.header.ver).toBe(PROTOCOL_VERSION);
  expect(pong.header.channel).toBe(0);
  expect(pong.header.corr).toBe(77n);
  expect(pong.header.flags).toBe(buildFlags(false, Priority.Interactive, false));
  expect(pong.body.length).toBe(0);
  sawPong();

  const goodbye = await readFrame(reader, deadline);
  expect(goodbye.header.ty).toBe(FrameType.Goodbye);
  expect(goodbye.header.channel).toBe(0);
  socket.destroy();
}

async function authenticateFakeServer(reader: SocketReader, socket: Socket, deadline: number): Promise<void> {
  const hello = await readAuthMessage<{ client_nonce: number[]; role: string }>(reader, deadline);
  expect(hello.role).toBe("client");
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

// Decode the way the SHIPPED client does. This helper existed in two forms
// across the test files: `Buffer.from(...).toString("utf8")` here and in the
// other suites, and `new TextDecoder().decode(...)` in this one. They agree on
// every ordinary body -- including subarray views into a larger read buffer,
// which is what a frame body is -- so the drift was invisible.
//
// They diverge on exactly one input: a UTF-8 BOM. TextDecoder STRIPS it and
// parses; Buffer keeps it and JSON.parse throws. So the same wire bytes were
// accepted by this suite and rejected by the other two, and a test asserting
// how the client handles a BOM-prefixed body would have proved opposite things
// depending on which file it lived in.
//
// src/client.ts and src/provider.ts both use the Buffer form, so THAT is what a
// test helper must mirror: a helper that is more permissive than the code under
// test cannot observe the code being too strict.
function parseJson(bytes: Uint8Array): unknown {
  return JSON.parse(Buffer.from(bytes).toString("utf8"));
}

function createPermitGate(capacity: number): { acquire(): Promise<() => void> } {
  let available = capacity;
  const waiters: Array<() => void> = [];
  return {
    async acquire(): Promise<() => void> {
      if (available > 0) {
        available -= 1;
      } else {
        await new Promise<void>((resolve) => waiters.push(resolve));
      }
      let released = false;
      return () => {
        if (released) return;
        released = true;
        const next = waiters.shift();
        if (next) next();
        else available += 1;
      };
    },
  };
}

function protocolGolden<T = Record<string, unknown>>(name: string): T {
  return JSON.parse(readFileSync(
    join(import.meta.dir, "../../../crates/subc-protocol/tests/golden", `${name}.json`), "utf8")) as T;
}

/** Delivers one `route.bind` body as the daemon would and reports what the module saw and answered. */
async function bindOnce(body: Record<string, unknown>): Promise<{ requests: RouteBindRequest[]; reply: Frame; routes: number }> {
  const writes: Frame[] = [];
  const sock = fakeWritableSocket(writes);
  const { provider } = providerControlHarness(sock);
  const requests: RouteBindRequest[] = [];
  const internals = provider as unknown as {
    liveRoutes: Map<number, RouteHandle>;
    opts: { onBind: (request: RouteBindRequest) => void };
    handleControlRequest(frame: Frame, sock: unknown, generation: number): Promise<void>;
  };
  internals.liveRoutes.clear();
  internals.opts = { onBind: (request) => { requests.push(request); } };
  await internals.handleControlRequest(buildFrame(FrameType.Request, CONTROL_FLAGS, 0, 0, 44n, encodeJson(body)), sock, 1);
  expect(writes).toHaveLength(1);
  return { requests, reply: writes[0]!, routes: internals.liveRoutes.size };
}

async function acceptedBind(body: Record<string, unknown>): Promise<RouteBindRequest> {
  const { requests, reply } = await bindOnce(body);
  expect(reply.header.ty).toBe(FrameType.Response);
  expect(requests).toHaveLength(1);
  return requests[0]!;
}

type HelloResult = "ack" | "drop" | { code: string; message: string };

class ScriptedProviderDaemon {
  readonly sockets = new Set<Socket>();
  helloCount = 0;
  capabilities = ["manifest_registration_v1"];
  control?: (body: Record<string, unknown>) => Record<string, unknown>;
  readonly requests: Array<Record<string, unknown>> = [];
  readonly responses: unknown[] = [];

  async sendLatest(type: FrameType, body: object, corr = 0n): Promise<void> {
    const socket = Array.from(this.sockets).at(-1)!;
    await writeFrame(socket, buildFrame(type, CONTROL_FLAGS, 0, 0, corr, encodeJson(body)), Date.now() + 1000);
  }
  /** Every HELLO body received, parsed, in arrival order. */
  readonly hellos: Array<Record<string, unknown>> = [];
  private readonly waiters: Array<{ count: number; resolve: () => void }> = [];
  private stopped = false;

  private constructor(
    readonly server: Server,
    readonly port: number,
    private readonly helloResults: HelloResult[],
  ) {}

  static async start(helloResults: HelloResult[] = []): Promise<ScriptedProviderDaemon> {
    const server = createServer();
    await new Promise<void>((resolve, reject) => {
      server.once("error", reject);
      server.listen(0, "127.0.0.1", resolve);
    });
    const daemon = new ScriptedProviderDaemon(server, (server.address() as AddressInfo).port, [...helloResults]);
    server.on("connection", (socket) => {
      daemon.sockets.add(socket);
      socket.once("close", () => daemon.sockets.delete(socket));
      void daemon.handleConnection(socket).catch(() => socket.destroy());
    });
    scriptedDaemons.push(daemon);
    return daemon;
  }

  async waitForHelloCount(count: number): Promise<void> {
    if (this.helloCount >= count) return;
    await new Promise<void>((resolve) => {
      this.waiters.push({ count, resolve });
    });
  }

  /** Sends the channel-0 GOODBYE the daemon uses to end a module's serving, then hangs up. */
  async goodbyeLatest(): Promise<void> {
    const socket = Array.from(this.sockets).at(-1);
    if (!socket) throw new Error("no connected provider to send GOODBYE to");
    await writeFrame(
      socket,
      buildFrame(FrameType.Goodbye, CONTROL_FLAGS, 0, 0, 0n, new Uint8Array(0)),
      Date.now() + 1_000,
    );
    socket.end();
  }

  dropLatest(): void {
    const socket = Array.from(this.sockets).at(-1);
    socket?.destroy();
  }

  async stop(): Promise<void> {
    if (this.stopped) return;
    this.stopped = true;
    for (const socket of this.sockets) socket.destroy();
    await new Promise<void>((resolve) => this.server.close(() => resolve()));
  }

  private async handleConnection(socket: Socket): Promise<void> {
    const reader = new SocketReader(socket);
    const deadline = Date.now() + 10_000;
    await authenticateFakeServer(reader, socket, deadline);
    const hello = await readFrame(reader, deadline);
    expect(hello.header.ty).toBe(FrameType.Hello);
    expect(hello.header.channel).toBe(0);
    expect(hello.header.corr).toBe(HELLO_CORR);
    this.hellos.push(JSON.parse(Buffer.from(hello.body).toString("utf8")) as Record<string, unknown>);

    const result = this.helloResults.shift() ?? "ack";
    if (result === "ack") {
      await writeFrame(
        socket,
        buildFrameWithVersion(PROTOCOL_VERSION, FrameType.HelloAck, CONTROL_FLAGS, 0, 0, hello.header.corr, encodeJson({
          negotiated_ver: PROTOCOL_VERSION,
          subc_ops: ["server.describe", "catalog.list", "route.open", "route.poll"],
          subc_capabilities: this.capabilities,
        })),
        deadline,
      );
      this.recordHello();
      await this.drainUntilClose(reader, socket);
      return;
    }

    if (result === "drop") {
      this.recordHello();
      socket.destroy();
      return;
    }

    await writeFrame(
      socket,
      buildFrameWithVersion(PROTOCOL_VERSION, FrameType.Error, CONTROL_FLAGS, 0, 0, hello.header.corr, encodeJson(result)),
      deadline,
    );
    this.recordHello();
  }

  private async drainUntilClose(reader: SocketReader, socket: Socket): Promise<void> {
    for (;;) {
      const frame = await readFrame(reader, Date.now() + 60_000);
      if (frame.header.ty === FrameType.Response) this.responses.push(parseJson(frame.body));
      if (frame.header.ty !== FrameType.Request || !this.control) continue;
      const body = parseJson(frame.body) as Record<string, unknown>;
      this.requests.push(body);
      const reply = this.control(body);
      await writeFrame(socket, buildFrame(reply.error ? FrameType.Error : FrameType.Response, CONTROL_FLAGS,
        0, 0, frame.header.corr, encodeJson(reply.error ?? reply)), Date.now() + 1000);
    }
  }

  private recordHello(): void {
    this.helloCount += 1;
    for (let i = this.waiters.length - 1; i >= 0; i -= 1) {
      const waiter = this.waiters[i]!;
      if (this.helloCount >= waiter.count) {
        this.waiters.splice(i, 1);
        waiter.resolve();
      }
    }
  }
}

function trackedTempDir(prefix: string): string {
  const dir = mkdtempSync(join(tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

function fakeWritableSocket(writes: Frame[]): unknown {
  return {
    async write(bytes: Uint8Array): Promise<void> {
      const header = decodeHeader(bytes.subarray(0, HEADER_LEN));
      const body = header.len === 0 ? new Uint8Array(0) : bytes.subarray(HEADER_LEN, HEADER_LEN + header.len);
      writes.push({ header, body });
    },
    close(): void {
      // Unit tests use this fake only to observe writes; there is no OS socket to close.
    },
  };
}

function rejectingWritableSocket(): unknown {
  return {
    write(): Promise<void> {
      return Promise.reject(new Error("write failed"));
    },
  };
}

function providerControlHarness(
  sock: unknown,
  channel = 8,
  epoch = 3,
): { provider: SubcProvider; handle: RouteHandle } {
  const provider = Object.create(SubcProvider.prototype) as SubcProvider;
  const internals = provider as unknown as {
    sock: unknown;
    generation: number;
    connectionToken: object;
    closeStarted: boolean;
    closedErr: Error | null;
    inflight: Map<string, AbortController>;
    pending: Map<string, unknown>;
    liveRoutes: Map<number, RouteHandle>;
  };
  const token = newConnectionToken();
  const handle = createRouteHandle(channel, epoch, token);
  Object.assign(internals, {
    sock,
    generation: 1,
    connectionToken: token,
    closeStarted: false,
    closedErr: null,
    inflight: new Map(),
    pending: new Map(),
    liveRoutes: new Map([[channel, handle]]),
  });
  return { provider, handle };
}

type ProviderReverseRequestInternals = {
  sock: unknown;
  generation: number;
  connectionEpoch: number;
  reconnecting: unknown;
  nextCorr: bigint;
  pending: Map<string, unknown>;
  liveRoutes: Map<number, RouteHandle>;
  dispatch(frame: Frame, sock: unknown, generation: number): Promise<boolean>;
};

async function reverseRequestHarness(): Promise<{
  request: Promise<Uint8Array>;
  provider: ProviderReverseRequestInternals;
  sock: unknown;
  handle: RouteHandle;
  writes: Frame[];
  internals: ProviderReverseRequestInternals;
}> {
  const writes: Frame[] = [];
  const sock = fakeWritableSocket(writes);
  const { provider: rawProvider, handle } = providerControlHarness(sock);
  const provider = rawProvider as unknown as ProviderReverseRequestInternals;
  provider.connectionEpoch = 1;
  provider.reconnecting = null;
  provider.nextCorr = 1n;
  const request = (rawProvider as SubcProvider).request(handle, encodeJson({ method: "elicitation/create" }));
  await waitForCondition(() => writes.length === 1, "reverse request write");

  return { request, provider, sock, handle, writes, internals: provider };
}

function routeErrorFrame(handle: RouteHandle, code: "stale_route_epoch" | "unknown_channel"): Frame {
  return buildFrameWithVersion(
    PROTOCOL_VERSION,
    FrameType.Error,
    buildFlags(false, Priority.Interactive, false),
    handle.channel,
    handle.epoch,
    1n,
    encodeJson({ code, message: `${code} refused before relay` }),
  );
}

async function recordUnhandledRejections(run: () => void): Promise<unknown[]> {
  const reasons: unknown[] = [];
  const record = (reason: unknown): void => {
    reasons.push(reason);
  };
  process.on("unhandledRejection", record);
  try {
    run();
    await Promise.resolve();
    await new Promise((resolve) => setTimeout(resolve, 0));
    return reasons;
  } finally {
    process.off("unhandledRejection", record);
  }
}

function createManualSleep(): {
  calls: number[];
  sleep: (ms: number) => Promise<void>;
  resolveAll: () => void;
} {
  const calls: number[] = [];
  const waiters: Array<() => void> = [];
  return {
    calls,
    sleep(ms: number): Promise<void> {
      calls.push(ms);
      return new Promise((resolve) => {
        waiters.push(resolve);
      });
    },
    resolveAll(): void {
      for (const resolve of waiters.splice(0)) resolve();
    },
  };
}

async function waitForCondition(predicate: () => boolean, label: string, timeoutMs = 2_000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  throw new Error(`timed out waiting for ${label}`);
}

function drainPush(reason: string, deadline_ms: number): Frame {
  return buildFrame(FrameType.Push, CONTROL_FLAGS, 0, 0, 0n, encodeJson({ op: "module.draining", reason, deadline_ms }));
}

async function expectDrainPong(socket: Socket, reader: SocketReader): Promise<void> {
  const deadline = Date.now() + 1_000;
  await writeFrame(socket, buildFrame(FrameType.Ping, CONTROL_FLAGS, 0, 0, 77n, new Uint8Array(0)), deadline);
  const pong = await readFrame(reader, deadline);
  expect(pong.header.ty).toBe(FrameType.Pong);
  expect(pong.header.corr).toBe(77n);
}

function bindRequest(channel: number, epoch: number, corr: bigint): Frame {
  return buildFrame(FrameType.Request, CONTROL_FLAGS, 0, 0, corr, encodeJson({
    op: "route.bind", route_channel: channel, epoch,
    target: { kind: "management_surface", module_id: "drain-provider" },
    identity: { project_root: "/tmp", harness: "test", session: "test" },
  }));
}

function routeGoodbye(channel: number, epoch: number): Frame {
  return buildFrame(FrameType.Goodbye, CONTROL_FLAGS, channel, epoch, 0n, new Uint8Array(0));
}

async function withDrainPeer(
  onDraining: NonNullable<SubcProviderConnectOptions["onDraining"]>,
  run: (provider: SubcProvider, socket: Socket, reader: SocketReader) => Promise<void>,
  options: Partial<Pick<SubcProviderConnectOptions, "handler" | "onBind" | "onBound" | "onRouteGone">> = {},
  capabilities: readonly string[] = [],
  ops: readonly string[] = [],
): Promise<void> {
  const server = await listenFakeServer();
  const dir = trackedTempDir("subc-provider-drain-");
  let socket: Socket | undefined;
  const peer = new Promise<SocketReader>((resolve, reject) => {
    server.server.once("connection", (connected) => {
      socket = connected;
      const reader = new SocketReader(connected);
      void (async () => {
        const deadline = Date.now() + 1_000;
        await authenticateFakeServer(reader, connected, deadline);
        const hello = await readFrame(reader, deadline);
        await writeFrame(connected, buildFrame(FrameType.HelloAck, CONTROL_FLAGS, 0, 0, hello.header.corr, encodeJson({
          negotiated_ver: PROTOCOL_VERSION, subc_ops: ops, subc_capabilities: capabilities,
        })), deadline);
        resolve(reader);
      })().catch(reject);
    });
  });
  let provider: SubcProvider | undefined;
  try {
    const [connected, reader] = await Promise.all([
      SubcProvider.connect({
        connectionFile: writeConnectionFile(dir, server.port),
        manifest: managementSurfaceManifest({ moduleId: "drain-provider", operations: ["echo"] }),
        handler: (_handle, body) => body, onDraining, launchNonce: "", reconnectOnDrop: false,
        ...options,
      }),
      peer,
    ]);
    provider = connected;
    await run(provider, socket!, reader);
  } finally {
    await provider?.close();
    socket?.destroy();
    server.server.close();
  }
}

for (const [name, reason, answer, expected] of [
  ["true once the restart is scheduled", "declaration_changed", { op: "module.restart_self", state: "scheduled" }, true],
  ["true for a scheduled permission restart", "os_permission_granted", { op: "module.restart_self", state: "scheduled" }, true],
  ["true for a state from a newer service", "declaration_changed", { op: "module.restart_self", state: "later" }, true],
  ["the service's code when it refuses", "declaration_changed", { code: "restart_self_refused", message: "no" }, "restart_self_refused"],
] as const) {
  test(`restartSelf returns ${name}`, async () => {
    await withDrainPeer(() => undefined, async (provider, socket, reader) => {
      const deadline = Date.now() + 1_000;
      const asked = provider.restartSelf(reason).catch((error: SubcProviderError) => error.code);
      const request = await readFrame(reader, deadline);
      expect(request.header.channel).toBe(0);
      expect(parseJson(request.body)).toEqual({ op: "module.restart_self", reason });
      await writeFrame(socket, buildFrame(
        "code" in answer ? FrameType.Error : FrameType.Response, CONTROL_FLAGS, 0, 0, request.header.corr, encodeJson(answer),
      ), deadline);
      expect(await asked).toBe(expected);
    }, {}, [], ["module.restart_self"]);
  });
}

test("restartSelf is a plain false on an older service and sends nothing", async () => {
  await withDrainPeer(() => undefined, async (provider, socket, reader) => {
    expect(await provider.restartSelf("declaration_changed")).toBe(false);
    // The first frame after HELLO is the answer to this PING.
    await expectDrainPong(socket, reader);
  });
});

test("accepting drain is reported per notice and sends a channel-0 readiness request", async () => {
  const accepting: boolean[] = [];
  await withDrainPeer((_reason, _deadline, accepts) => { accepting.push(accepts); }, async (provider, socket, reader) => {
    const deadline = Date.now() + 1_000;
    await writeFrame(socket, buildFrame(FrameType.Push, CONTROL_FLAGS, 0, 0, 0n, encodeJson({
      op: "module.draining", reason: "restart", deadline_ms: deadline, accepting: true,
    })), deadline);
    await expectDrainPong(socket, reader);
    const ready = provider.drainReady();
    const request = await readFrame(reader, deadline);
    expect(request.header.ty).toBe(FrameType.Request);
    expect(request.header.channel).toBe(0);
    expect(parseJson(request.body)).toEqual({ op: "module.drain_ready" });
    await writeFrame(socket, buildFrame(FrameType.Response, CONTROL_FLAGS, 0, 0, request.header.corr, request.body), deadline);
    await ready;
    await writeFrame(socket, drainPush("restart", deadline), deadline);
    await expectDrainPong(socket, reader);
    expect(accepting).toEqual([true, false]);
  }, {}, ["accepting-drain/v1"]);
});

test("drainWaiting is silent without the capability and otherwise sends a channel-0 report", async () => {
  const waiting = [{ kind: "consultation", phase: "answer", since_ms: 540000 }];
  await withDrainPeer(() => undefined, async (provider, socket, reader) => {
    expect(await provider.drainWaiting(waiting)).toBe(false);
    await expectDrainPong(socket, reader);
  });
  await withDrainPeer(() => undefined, async (provider, socket, reader) => {
    const sent = provider.drainWaiting(waiting);
    const deadline = Date.now() + 1000;
    const request = await readFrame(reader, deadline);
    expect(request.header.ty).toBe(FrameType.Request);
    expect(request.header.channel).toBe(0);
    expect(parseJson(request.body)).toEqual({ op: "module.drain_waiting", waiting });
    await writeFrame(socket, buildFrame(FrameType.Response, CONTROL_FLAGS, 0, 0, request.header.corr, encodeJson({ op: "module.drain_waiting" })), deadline);
    expect(await sent).toBe(true);
  }, {}, ["drain-waiting/v1"]);
});

describe("route callbacks run beside the frame reader", () => {
  const names = ["onBind", "onBound", "onRouteGone"] as const;

  /** Records every callback as `name channel.epoch` and holds the one that `hold` names. */
  function recorder(hold?: string) {
    const events: string[] = [];
    const handles: RouteHandle[] = [];
    let release!: () => void;
    const held = new Promise<void>((resolve) => { release = resolve; });
    const run = async (name: string, handle: RouteHandle): Promise<void> => {
      const event = `${name} ${handle.channel}.${handle.epoch}`;
      events.push(event);
      handles.push(handle);
      if (event === hold) await held;
    };
    return {
      events, handles, release,
      options: {
        onBind: async ({ handle }: RouteBindRequest) => { await run("onBind", handle); return true; },
        onBound: (handle: RouteHandle) => run("onBound", handle),
        onRouteGone: (handle: RouteHandle) => run("onRouteGone", handle),
      },
    };
  }

  for (const waiting of names) {
    test(`${waiting} can wait for an answer on its own connection`, async () => {
      let provider: SubcProvider | undefined;
      let answered = 0;
      const ask = async (name: string): Promise<void> => {
        if (name !== waiting) return;
        await provider!.drainReady();
        answered += 1;
      };
      await withDrainPeer(() => undefined, async (connected, socket, reader) => {
        provider = connected;
        const deadline = Date.now() + 2_000;
        const expectBindAck = async (): Promise<void> => {
          expect((await readFrame(reader, deadline)).header).toMatchObject({ ty: FrameType.Response, channel: 0, corr: 20n });
        };
        await writeFrame(socket, bindRequest(8, 1, 20n), deadline);
        if (waiting !== "onBind") await expectBindAck();
        if (waiting === "onRouteGone") await writeFrame(socket, routeGoodbye(8, 1), deadline);
        const question = await readFrame(reader, deadline);
        expect(parseJson(question.body)).toEqual({ op: "module.drain_ready" });
        await expectDrainPong(socket, reader);
        await writeFrame(socket, buildFrame(FrameType.Response, CONTROL_FLAGS, 0, 0, question.header.corr, question.body), deadline);
        if (waiting === "onBind") await expectBindAck();
        await waitForCondition(() => answered === 1, `${waiting} to get its answer`);
      }, {
        onBind: async () => { await ask("onBind"); return true; },
        onBound: () => ask("onBound"),
        onRouteGone: () => ask("onRouteGone"),
      }, ["accepting-drain/v1"]);
    });
  }

  test("one channel's callbacks keep their order, and another channel doesn't wait for them", async () => {
    const { events, options, release } = recorder("onBound 8.1");
    let handled = 0;
    await withDrainPeer(() => undefined, async (_provider, socket, reader) => {
      const deadline = Date.now() + 2_000;
      await writeFrame(socket, bindRequest(8, 1, 20n), deadline);
      expect((await readFrame(reader, deadline)).header.corr).toBe(20n);
      await waitForCondition(() => events.length === 2, "the first onBound to start");
      await writeFrame(socket, buildFrame(FrameType.Request, CONTROL_FLAGS, 8, 1, 21n, encodeJson({})), deadline);
      await writeFrame(socket, bindRequest(9, 1, 22n), deadline);
      expect((await readFrame(reader, deadline)).header.corr).toBe(22n);
      await waitForCondition(() => events.length === 4, "both routes to be bound");
      await writeFrame(socket, routeGoodbye(8, 1), deadline);
      await writeFrame(socket, bindRequest(8, 2, 23n), deadline);
      await expectDrainPong(socket, reader);
      expect(events).toEqual(["onBind 8.1", "onBound 8.1", "onBind 9.1", "onBound 9.1"]);

      release();
      expect((await readFrame(reader, deadline)).header.corr).toBe(23n);
      await waitForCondition(() => events.length === 7, "the channel's next route to be bound");
      expect(events.slice(4)).toEqual(["onRouteGone 8.1", "onBind 8.2", "onBound 8.2"]);
      // The first route ended before its onBound had finished, so its request never ran.
      expect(handled).toBe(0);
    }, { ...options, handler: (_handle, body) => { handled += 1; return body; } }).finally(release);
  });

  test("a route's requests wait until its onBound has finished", async () => {
    const { options, release } = recorder("onBound 8.1");
    let handled = 0;
    await withDrainPeer(() => undefined, async (_provider, socket, reader) => {
      const deadline = Date.now() + 2_000;
      await writeFrame(socket, bindRequest(8, 1, 20n), deadline);
      expect((await readFrame(reader, deadline)).header.corr).toBe(20n);
      await writeFrame(socket, buildFrame(FrameType.Request, CONTROL_FLAGS, 8, 1, 21n, encodeJson({ n: 1 })), deadline);
      await expectDrainPong(socket, reader);
      expect(handled).toBe(0);
      release();
      const answer = await readFrame(reader, deadline);
      expect(answer.header).toMatchObject({ ty: FrameType.Response, channel: 8, epoch: 1, corr: 21n });
      expect(handled).toBe(1);
    }, { ...options, handler: (_handle, body) => { handled += 1; return body; } }).finally(release);
  });

  test("a GOODBYE that arrives before onBind has decided closes the route after its bind, once", async () => {
    const { events, handles, options, release } = recorder("onBind 8.1");
    await withDrainPeer(() => undefined, async (provider, socket, reader) => {
      const deadline = Date.now() + 2_000;
      await writeFrame(socket, bindRequest(8, 1, 20n), deadline);
      await writeFrame(socket, routeGoodbye(8, 1), deadline);
      await expectDrainPong(socket, reader);
      expect(events).toEqual(["onBind 8.1"]);
      release();
      expect((await readFrame(reader, deadline)).header.corr).toBe(20n);
      await waitForCondition(() => events.length === 3, "the route to end");
      await expectDrainPong(socket, reader);
      expect(events).toEqual(["onBind 8.1", "onBound 8.1", "onRouteGone 8.1"]);
      expect(await rejectionOf(provider.push(handles[0]!, new Uint8Array(0)))).toMatchObject({ code: "stale_route_handle" });
    }, options).finally(release);
  });

  test("closed waits for an onRouteGone that is still running, and the reader doesn't", async () => {
    let finished = false;
    let finish!: () => void;
    const held = new Promise<void>((resolve) => { finish = resolve; });
    await withDrainPeer(() => undefined, async (provider, socket, reader) => {
      const deadline = Date.now() + 2_000;
      await writeFrame(socket, bindRequest(8, 1, 20n), deadline);
      expect((await readFrame(reader, deadline)).header.corr).toBe(20n);
      await writeFrame(socket, routeGoodbye(8, 1), deadline);
      await expectDrainPong(socket, reader);
      await writeFrame(socket, buildFrame(FrameType.Goodbye, CONTROL_FLAGS, 0, 0, 0n, new Uint8Array(0)), deadline);
      expect(await settlesWithin(provider.closed, 50)).toBe(false);
      finish();
      await provider.closed;
      expect(finished).toBe(true);
    }, {
      onRouteGone: async () => {
        await held;
        finished = true;
      },
    }).finally(finish);
  });

  test("a lost connection ends its routes, each after its own onBound, and the provider reconnects", async () => {
    const { events, options, release } = recorder("onBound 8.1");
    const daemon = await ScriptedProviderDaemon.start();
    const provider = await SubcProvider.connect({
      connectionFile: writeConnectionFile(trackedTempDir("subc-provider-lost-"), daemon.port),
      manifest: managementSurfaceManifest({ moduleId: "lost-provider", operations: ["echo"] }),
      handler: (_handle, body) => body, launchNonce: "", reconnectOnDrop: true, reconnectBackoff: RECONNECT_BACKOFF,
      ...options,
    });
    try {
      const [socket] = daemon.sockets;
      await writeFrame(socket!, bindRequest(8, 1, 20n), Date.now() + 2_000);
      await writeFrame(socket!, bindRequest(9, 1, 21n), Date.now() + 2_000);
      await waitForCondition(() => events.length === 4, "both routes to be bound");
      daemon.dropLatest();
      await daemon.waitForHelloCount(2);
      await waitForCondition(() => events.length === 5, "the route with a finished onBound to end");
      expect(events[4]).toBe("onRouteGone 9.1");
      release();
      await waitForCondition(() => events.length === 6, "the other route to end");
      expect(events[5]).toBe("onRouteGone 8.1");
    } finally {
      release();
      await provider.close();
    }
  });

  test("binds that the service gave up before their turn never reach the module", async () => {
    const started: string[] = [];
    const gone: string[] = [];
    let release!: () => void;
    const held = new Promise<void>((resolve) => { release = resolve; });
    await withDrainPeer(() => undefined, async (_provider, socket, reader) => {
      const deadline = Date.now() + 2_000;
      for (let channel = 1; channel <= 16; channel++) {
        await writeFrame(socket, bindRequest(channel, 1, BigInt(1_000 + channel)), deadline);
      }
      await waitForCondition(() => started.length === 16, "every onBind slot to be taken");
      // Channel 1 waits behind its own onBind, the others for a slot.
      for (let epoch = 2; epoch <= 4; epoch++) {
        for (const channel of [1, 17, 18, 19, 20]) {
          await writeFrame(socket, bindRequest(channel, epoch, BigInt(epoch * 10_000 + channel)), deadline);
          await writeFrame(socket, routeGoodbye(channel, epoch), deadline);
        }
      }
      await expectDrainPong(socket, reader);
      await writeFrame(socket, bindRequest(17, 5, 50_017n), deadline);
      release();
      const answers: Frame[] = [];
      while (answers.length < 17) answers.push(await readFrame(reader, deadline));
      expect(answers.every((answer) => answer.header.ty === FrameType.Response)).toBe(true);
      expect(answers.map((answer) => Number(answer.header.corr)).sort((a, b) => a - b))
        .toEqual([...Array.from({ length: 16 }, (_, n) => 1_001 + n), 50_017]);
      // An answer to one of the others would arrive before this Pong.
      await expectDrainPong(socket, reader);
      expect(started.slice(16)).toEqual(["17.5"]);
      expect(gone).toEqual([]);
    }, {
      onBind: async ({ handle }) => { started.push(`${handle.channel}.${handle.epoch}`); await held; return true; },
      onRouteGone: (handle) => { gone.push(`${handle.channel}.${handle.epoch}`); },
    }).finally(release);
  });

  test("a bind that is given up still ends the older route on its channel", async () => {
    const { events, options, release } = recorder("onBound 8.1");
    await withDrainPeer(() => undefined, async (_provider, socket, reader) => {
      const deadline = Date.now() + 2_000;
      await writeFrame(socket, bindRequest(8, 1, 20n), deadline);
      expect((await readFrame(reader, deadline)).header.corr).toBe(20n);
      // The older route's own GOODBYE is missing, which the wire allows.
      await writeFrame(socket, bindRequest(8, 2, 21n), deadline);
      await writeFrame(socket, routeGoodbye(8, 2), deadline);
      await expectDrainPong(socket, reader);
      release();
      await waitForCondition(() => events.length === 3, "the older route to end");
      await expectDrainPong(socket, reader);
      expect(events).toEqual(["onBind 8.1", "onBound 8.1", "onRouteGone 8.1"]);
    }, options).finally(release);
  });

  /** How many requests the provider still holds. */
  function heldRequests(provider: SubcProvider): number {
    return (provider as unknown as { inflight: Map<string, AbortController> }).inflight.size;
  }

  test("a cancelled request doesn't wait for onBound, and a closed route keeps no requests", async () => {
    const { options, release } = recorder("onBound 8.1");
    let handled = 0;
    await withDrainPeer(() => undefined, async (provider, socket, reader) => {
      const deadline = Date.now() + 2_000;
      await writeFrame(socket, bindRequest(8, 1, 20n), deadline);
      expect((await readFrame(reader, deadline)).header.corr).toBe(20n);
      for (const corr of [21n, 22n, 23n]) {
        await writeFrame(socket, buildFrame(FrameType.Request, CONTROL_FLAGS, 8, 1, corr, encodeJson({})), deadline);
      }
      await writeFrame(socket, buildFrame(FrameType.Cancel, CONTROL_FLAGS, 8, 1, 22n, new Uint8Array(0)), deadline);
      const answer = await readFrame(reader, deadline);
      expect(answer.header).toMatchObject({ ty: FrameType.Error, channel: 8, epoch: 1, corr: 22n });
      expect(parseJson(answer.body)).toEqual({ code: "cancelled", message: "request cancelled" });
      await waitForCondition(() => heldRequests(provider) === 2, "the cancelled request to be dropped");

      await writeFrame(socket, routeGoodbye(8, 1), deadline);
      await expectDrainPong(socket, reader);
      expect(heldRequests(provider)).toBe(0);
      expect(handled).toBe(0);
    }, { ...options, handler: (_handle, body) => { handled += 1; return body; } }).finally(release);
  });

  test("a cancelled request doesn't wait for a slot and takes none", async () => {
    let entered = 0;
    let release!: () => void;
    const held = new Promise<void>((resolve) => { release = resolve; });
    await withDrainPeer(() => undefined, async (_provider, socket, reader) => {
      const deadline = Date.now() + 2_000;
      const send = (corr: bigint): Promise<void> =>
        writeFrame(socket, buildFrame(FrameType.Request, CONTROL_FLAGS, 8, 1, corr, encodeJson({})), deadline);
      await writeFrame(socket, bindRequest(8, 1, 20n), deadline);
      expect((await readFrame(reader, deadline)).header.corr).toBe(20n);
      for (let n = 0n; n < 66n; n++) await send(100n + n);
      await waitForCondition(() => entered === 64, "all request slots to be taken");
      await writeFrame(socket, buildFrame(FrameType.Cancel, CONTROL_FLAGS, 8, 1, 164n, new Uint8Array(0)), deadline);
      expect((await readFrame(reader, deadline)).header).toMatchObject({ ty: FrameType.Error, corr: 164n });
      release();
      const answered: bigint[] = [];
      while (answered.length < 65) {
        const answer = await readFrame(reader, deadline);
        expect(answer.header.ty).toBe(FrameType.Response);
        answered.push(answer.header.corr);
      }
      expect(answered).not.toContain(164n);
      expect(entered).toBe(65);
    }, { handler: async (_handle, body) => { entered += 1; await held; return body; } }).finally(release);
  });
});

test("a question that nobody answers in time is taken back with a Cancel of its number", async () => {
  let handle: RouteHandle | undefined;
  await withDrainPeer(() => undefined, async (provider, socket, reader) => {
    const deadline = Date.now() + 2_000;
    await writeFrame(socket, bindRequest(8, 1, 20n), deadline);
    expect((await readFrame(reader, deadline)).header.corr).toBe(20n);
    await waitForCondition(() => handle !== undefined, "installed provider route");
    const asked = rejectionOf(provider.request(handle!, encodeJson({ method: "elicitation/create" }), { timeoutMs: 30 }));
    const question = await readFrame(reader, deadline);
    expect(question.header).toMatchObject({ ty: FrameType.Request, channel: 8, epoch: 1 });
    expect(await asked).toMatchObject({ code: "request_timeout" });
    expect((await readFrame(reader, deadline)).header).toMatchObject({
      ty: FrameType.Cancel, channel: 8, epoch: 1, corr: question.header.corr,
    });

    // An answered question isn't taken back.
    const answered = provider.request(handle!, encodeJson({ method: "elicitation/create" }), { timeoutMs: 1_000 });
    const second = await readFrame(reader, deadline);
    await writeFrame(socket, buildFrame(FrameType.Response, CONTROL_FLAGS, 8, 1, second.header.corr, encodeJson({ ok: true })), deadline);
    expect(parseJson(await answered)).toEqual({ ok: true });
    await expectDrainPong(socket, reader);
  }, { onBound: (bound) => { handle = bound; } });
});
