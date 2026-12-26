import { afterEach, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { throwerOf } from "./settle.js";
import { ModuleConfig, configLayerBytes, type ConfigView, type ModuleConfigOptions, type ModuleConfigState } from "../src/index.js";
import { decodeConfigView } from "../src/config.js";

const sessions: ModuleConfig[] = [];
afterEach(() => { for (const session of sessions.splice(0)) session.close(); });
const sampleView = (generation: number, status = "pending"): ConfigView => ({
  generation, attempt: generation + 10, effective: { limit: generation }, sources: { "/limit": "user" }, layers: [], status,
});
const refusal = (code: string) => Object.assign(new Error(`daemon refused: ${code}`), { code });

function rig(options: Partial<ModuleConfigOptions> = {}) {
  let epoch = 1;
  let capabilities = ["config.gate"];
  let response: { active: ConfigView | null; pending?: ConfigView; declaration_pending?: { plan_digest?: string } } = { active: null, pending: sampleView(1) };
  let fail: { op: string; code: string } | undefined;
  let declarationReply: Record<string, unknown> = {};
  let beforeGet: (() => Promise<void>) | undefined;
  const calls: Array<Record<string, unknown>> = [], applied: ConfigView[] = [], errors: unknown[] = [], states: ModuleConfigState[] = [];
  let filesRead = 0;
  const config = new ModuleConfig({
    capabilities: () => capabilities, epoch: () => epoch,
    request: async (body) => {
      const request = body as Record<string, unknown>;
      calls.push(request);
      if (fail && fail.op === request.op) throw refusal(fail.code);
      if (request.op === "config.declare") return { op: request.op, ...declarationReply };
      if (request.op !== "config.get") return { op: request.op };
      await beforeGet?.();
      return { op: "config.get", ...response };
    },
  }, {
    declaration: { schema: {}, user_file: "/isolated/config.json", project_dirs: [] },
    review: () => ({ op: "config.review", fields: [], refusals: [] }),
    apply: (view) => { applied.push(view); return { result: "ack" }; },
    readFiles: () => { filesRead++; return sampleView(0, "unstamped"); },
    onState: (state) => states.push(state), onError: (error) => errors.push(error),
    ...options,
  });
  sessions.push(config);
  return { config, calls, applied, errors, states, filesRead: () => filesRead,
    declarationReply: (reply: Record<string, unknown>) => { declarationReply = reply; },
    beforeGet: (hook: () => Promise<void>) => { beforeGet = hook; },
    reply: (active: ConfigView | null, pending?: ConfigView, declaration_pending?: { plan_digest?: string }) => { response = { active, pending, declaration_pending }; },
    fail: (op: string, code: string) => { fail = { op, code }; }, recover: () => { fail = undefined; },
    reconnect: () => { epoch++; }, legacy: () => { capabilities = []; } };
}

test("declared settings problems remain visible after a refused get", async () => {
  const r = rig();
  const problem = { scope: "user", code: "value_invalid", pointer: "/old_key", rule: "undeclared" };
  r.declarationReply({ view_problems: [{ ...problem, future_field: 42 }], project_scan_incomplete: true });
  r.fail("config.get", "value_invalid");
  await r.config.refresh();
  expect(r.config.getDeclarationProblems()).toEqual({ view_problems: [problem], project_scan_incomplete: true });
  expect(r.errors).toHaveLength(1);
  expect(r.filesRead()).toBe(0);
  r.reconnect();
  expect(r.config.getDeclarationProblems()).toBeUndefined();
});

test("config declares once, applies pending N+1 rather than active N, and ACKs its exact attempt", async () => {
  const r = rig();
  await r.config.refresh();
  r.reply(sampleView(1, "active"), sampleView(2));
  await r.config.refresh();
  expect(r.calls.filter((c) => c.op === "config.declare")).toHaveLength(1);
  expect(r.applied.map((v) => v.generation)).toEqual([1, 2]);
  expect(r.calls.at(-1)).toEqual({ op: "config.applied", generation: 2, attempt: 12, result: "ack", reasons: [], project_id: undefined });
  expect(r.config.state?.state).toBe("active");
  expect(r.filesRead()).toBe(0);
});

test("declaration pending applies approved active bytes and leaves ACK and layer digests unchanged", async () => {
  for (const marker of [{}, { plan_digest: "sha256:new-plan", future_member: true }]) {
    const r = rig();
    const golden = JSON.parse(readFileSync(join(import.meta.dir, "../../../crates/subc-protocol/tests/golden/config_gate/config_get_reply_active.json"), "utf8"));
    const approved: ConfigView = { ...golden.active, attempt: 13 };
    r.reply(approved, undefined, marker);
    await r.config.refresh();
    expect(r.errors).toEqual([]);
    expect(r.applied[0]?.declaration_pending).toEqual("plan_digest" in marker ? { plan_digest: marker.plan_digest } : {});
    expect(r.applied[0]?.effective).toEqual(approved.effective);
    expect(r.applied[0]?.layers).toEqual(approved.layers);
    expect(configLayerBytes(r.applied[0]!.layers[0]!)).toEqual(configLayerBytes(approved.layers[0]!));
    expect(r.calls.at(-1)).toEqual({ op: "config.applied", generation: 3, attempt: 13, result: "ack", reasons: [], project_id: undefined });
    expect(r.config.state?.state).toBe("active");
    expect(r.filesRead()).toBe(0);
  }
});

for (const op of ["config.declare", "config.get", "config.applied"]) {
  test(`config_gated from ${op} yields typed availability without reading files or stopping`, async () => {
    const r = rig();
    // A first applied refusal retains the bytes already successfully applied locally.
    r.fail(op, "config_gated");
    await r.config.refresh();
    expect(r.config.state?.state).toBe("config_gated");
    if (r.config.state?.state === "config_gated") {
      expect(r.config.state.availability).toBe(op === "config.applied" ? "last_view" : "no_approved_config");
      expect(r.config.state.refusal.code).toBe("config_gated");
      if (op !== "config.applied") expect("view" in r.config.state).toBe(false);
    }
    expect(r.filesRead()).toBe(0);
    expect(r.errors).toEqual([]);
    r.recover();
    await r.config.refresh();
    expect(r.config.state?.state).toBe("active");
    expect(r.calls.filter((c) => c.op === "config.declare")).toHaveLength(1);
  });
}

test("config_gated after a successful view retains it for declare/get/applied", async () => {
  for (const op of ["config.declare", "config.get", "config.applied"]) {
    const r = rig();
    await r.config.refresh();
    if (op === "config.declare") r.reconnect();
    if (op === "config.applied") r.reply(sampleView(1, "active"), sampleView(2));
    r.fail(op, "config_gated");
    await r.config.refresh();
    expect(r.config.state?.state).toBe("config_gated");
    if (r.config.state?.state === "config_gated" && r.config.state.availability === "last_view") {
      expect(r.config.state.view.generation).toBe(op === "config.applied" ? 2 : 1);
    } else throw new Error("lost last view");
    expect(r.filesRead()).toBe(0);
  }
});

test("a successful get clears a gated refusal even when its bytes match the retained view", async () => {
  const r = rig();
  r.reply({ ...sampleView(1, "active"), attempt: undefined });
  await r.config.refresh();
  r.fail("config.get", "config_gated");
  await r.config.refresh();
  expect(r.config.state?.state).toBe("config_gated");
  r.recover();
  await r.config.refresh();
  expect(r.config.state?.state).toBe("active");
  expect(r.applied).toHaveLength(1);
});

test("immutable views prevent an apply callback from altering the ACK binding", async () => {
  const errors: unknown[] = [];
  const r = rig({ apply: (value) => { value.generation = 999; return { result: "ack" }; }, onError: (error) => errors.push(error) });
  await r.config.refresh();
  expect(errors).toHaveLength(1);
  expect(r.calls.some((c) => c.op === "config.applied")).toBe(false);
});

test("a pending view without an assigned attempt cannot be applied", async () => {
  const r = rig();
  r.reply(null, { ...sampleView(1), attempt: undefined });
  await r.config.refresh();
  expect(r.applied).toEqual([]);
  expect(r.errors).toHaveLength(1);
});

test("a bare config.get rejects a project delivery before apply or ACK", async () => {
  const r = rig();
  r.reply(null, { ...sampleView(1), project_id: "A" });
  await r.config.refresh();
  expect(r.applied).toEqual([]);
  expect(r.calls.some((call) => call.op === "config.applied")).toBe(false);
  expect(r.config.state).toBeUndefined();
  expect(r.errors).toEqual([new Error("config.get returned another project")]);
});

test("a named config.get rejects a mismatched active or pending view before recovery", async () => {
  for (const [activeId, pendingId] of [["B", "A"], ["A", "B"], ["A", undefined]]) {
    const r = rig();
    r.reply({ ...sampleView(1, "active"), project_id: activeId }, { ...sampleView(2), project_id: pendingId });
    await r.config.refresh("A");
    expect(r.calls.at(-1)).toEqual({ op: "config.get", project_id: "A" });
    expect(r.applied).toEqual([]);
    expect(r.config.getState("A")).toBeUndefined();
    expect(r.errors).toEqual([new Error("config.get returned another project")]);
  }
});

test("interleaved user, A and B deliveries replay only their own reports and B's NACK keeps B's last view", async () => {
  const published: { projectId?: string; state: ModuleConfigState }[] = [];
  const r = rig({
    apply: (view) => ({ result: view.project_id === "B" && view.generation === 3 ? "nack" : "ack",
      reasons: view.project_id === "B" && view.generation === 3 ? ["B not ready"] : [] }),
    onState: (state, projectId) => published.push({ state, projectId }),
  });
  r.fail("config.applied", "not_delivery_target");
  await r.config.refresh();
  const userRefusal = r.config.state;
  const bLast = { ...sampleView(1, "active"), attempt: undefined, project_id: "B" };
  r.reply(bLast);
  await r.config.refresh("B");
  const aPending = { ...sampleView(3), project_id: "A" };
  r.reply(null, aPending);
  await r.config.refresh("A");
  const aRefusal = r.config.getState("A");
  r.reply(bLast, { ...sampleView(3), project_id: "B" });
  await r.config.refresh("B");
  expect(published.find(({ state }) => state.state === "failed")).toEqual({
    projectId: "B", state: { state: "failed", view: bLast, reasons: ["B not ready"] },
  });
  expect(r.config.getState("B")).toMatchObject({ state: "not_delivery_target", view: bLast });
  expect(r.config.getState("A")).toBe(aRefusal);
  expect(r.config.state).toBe(userRefusal);

  r.recover();
  r.reply(bLast);
  await r.config.refresh("B");
  r.reply(null, aPending);
  await r.config.refresh("A");
  r.reply(null, sampleView(1));
  await r.config.refresh();
  const userAck = { op: "config.applied", generation: 1, attempt: 11, result: "ack", reasons: [] };
  const aAck = { op: "config.applied", generation: 3, attempt: 13, project_id: "A", result: "ack", reasons: [] };
  const bNack = { op: "config.applied", generation: 3, attempt: 13, project_id: "B", result: "nack", reasons: ["B not ready"] };
  expect(r.calls.filter((call) => call.op === "config.applied")).toEqual([userAck, aAck, bNack, bNack, aAck, userAck]);
  expect(r.calls.filter((call) => call.op === "config.get").map((call) => call.project_id)).toEqual([undefined, "B", "A", "B", "B", "A", undefined]);
  expect(r.calls.filter((call) => call.op === "config.declare")).toHaveLength(1);
  expect(r.config.getState("A")).toEqual({ state: "active", view: aPending });
  expect(r.config.state).toEqual({ state: "active", view: sampleView(1) });
});

test("named refreshes coalesce while queued and allow one follow-up during get", async () => {
  const r = rig();
  r.reply({ ...sampleView(1, "active"), attempt: undefined, project_id: "A" });
  let started!: () => void;
  let finish!: () => void;
  const getStarted = new Promise<void>((resolve) => { started = resolve; });
  const getBlocked = new Promise<void>((resolve) => { finish = resolve; });
  r.beforeGet(() => { started(); return getBlocked; });
  const first = r.config.refresh("A");
  expect(r.config.refresh("A")).toBe(first);
  await getStarted;
  const followup = r.config.refresh("A");
  expect(followup).not.toBe(first);
  expect(r.config.refresh("A")).toBe(followup);
  finish();
  await Promise.all([first, followup]);
  expect(r.calls.filter((call) => call.op === "config.get")).toEqual([
    { op: "config.get", project_id: "A" }, { op: "config.get", project_id: "A" },
  ]);
  expect(r.applied).toHaveLength(1);
});

test("a daemon with config.gate can refuse a project without changing user state", async () => {
  const r = rig();
  await r.config.refresh();
  const userState = r.config.state;
  r.fail("config.get", "unsupported_control_op");
  await r.config.refresh("A");
  expect(r.calls.at(-1)).toEqual({ op: "config.get", project_id: "A" });
  expect(r.config.getState("A")).toEqual({ state: "unknown", rawState: "unsupported_control_op", view: undefined });
  expect(r.errors).toEqual([refusal("unsupported_control_op")]);
  expect(r.config.state).toBe(userState);
  expect(r.filesRead()).toBe(0);
});

test("a project refresh refusal names the project on onProjectError, not onError", async () => {
  const projectErrors: Array<{ projectId: string; error: unknown }> = [];
  const r = rig({ onProjectError: (projectId, error) => projectErrors.push({ projectId, error }) });
  await r.config.refresh();
  r.fail("config.get", "layer_root_ambiguous");
  await r.config.refresh("A");
  expect(projectErrors).toEqual([{ projectId: "A", error: refusal("layer_root_ambiguous") }]);
  expect(r.errors).toEqual([]);

  r.fail("config.get", "value_invalid");
  await r.config.refresh();
  expect(r.errors).toEqual([refusal("value_invalid")]);
  expect(projectErrors).toHaveLength(1);
});

test("review refuses unknown layers rather than passing them to a merger", async () => {
  let reviews = 0;
  const r = rig({ review: () => { reviews++; return { op: "config.review", fields: [], refusals: [] }; } });
  expect(await throwerOf(r.config.review({ op: "config.review", base_generation: 0, base: null,
    layers: [{ module_id: "sample", layer: "future_layer", path: "/isolated/config.json" }] }))).toThrow("unknown");
  expect(reviews).toBe(0);
  expect(r.config.state).toEqual({ state: "unknown", rawState: "future_layer", view: undefined });
});

test("fleet snapshots and sources are known to review and delivery", async () => {
  const views: ConfigView[] = [];
  const r = rig({ review: (request) => {
    if (request.base) views.push(request.base);
    expect(request.layers[0]?.layer).toBe("fleet");
    return { op: "config.review", fields: [], refusals: [] };
  } });
  const { active }: { active: ConfigView } = JSON.parse(readFileSync(join(import.meta.dir,
    "../../../vectors/config-settings-v1/fleet-layer.get.reply.json"), "utf8"));
  await r.config.review({ op: "config.review", base_generation: 3, base: active, layers: active.layers });
  expect(views).toEqual([active]);
  r.reply(active);
  await r.config.refresh();
  expect(r.applied).toEqual([active]);
  expect(r.config.state?.state).toBe("active");
});

test("a fleet layer carries no location and every other layer exactly one", async () => {
  const { active }: { active: ConfigView } = JSON.parse(readFileSync(join(import.meta.dir,
    "../../../vectors/config-settings-v1/fleet-layer.get.reply.json"), "utf8"));
  const [fleet, user] = active.layers;
  const refused = async (layers: ConfigView["layers"]) => {
    const r = rig({ review: () => ({ op: "config.review", fields: [], refusals: [] }) });
    expect(await throwerOf(r.config.review({ op: "config.review", base_generation: active.generation,
      base: { ...active, layers }, layers }))).toThrow("invalid config layer");
  };
  await refused([{ ...fleet!, path: "/home/example/cortexkit/demo.jsonc" }, user!]);
  await refused([{ ...fleet!, proposal_id: "p1" }, user!]);
  const { path: _path, ...unlocated } = user!;
  await refused([fleet!, unlocated as ConfigView["layers"][number]]);
});

test("not_delivery_target keeps the view without gating or retrying until config.changed refresh", async () => {
  const r = rig();
  r.fail("config.applied", "not_delivery_target");
  await r.config.refresh();
  expect(r.config.state?.state).toBe("not_delivery_target");
  expect(r.states.some((state) => state.state === "config_gated")).toBe(false);
  expect(r.calls.filter((c) => c.op === "config.applied")).toHaveLength(1);
  r.recover();
  await r.config.refresh();
  expect(r.config.state?.state).toBe("active");
  expect(r.applied).toHaveLength(1);
});

test("anchor_pending retains applied bytes and retries the identical outcome after bounded backoff", async () => {
  const r = rig({ anchorRetryMs: 10 });
  r.fail("config.applied", "anchor_pending");
  await r.config.refresh();
  expect(r.config.state?.state).toBe("anchor_pending");
  r.recover();
  const deadline = Date.now() + 1000;
  while (r.config.state?.state !== "active" && Date.now() < deadline) await Bun.sleep(5);
  expect(r.config.state?.state).toBe("active");
  const reports = r.calls.filter((c) => c.op === "config.applied");
  expect(reports).toHaveLength(2);
  expect(reports[1]).toEqual(reports[0]);
  expect(r.applied).toHaveLength(1);
});

test("NACK keeps N and reports N+1, including anchor_pending retry on a hint", async () => {
  let bad = false;
  const r = rig({ apply: () => ({ result: bad ? "nack" : "ack", reasons: bad ? ["not ready"] : [] }) });
  await r.config.refresh();
  bad = true;
  r.reply(sampleView(1, "active"), sampleView(2));
  r.fail("config.applied", "anchor_pending");
  await r.config.refresh();
  expect(r.config.state?.state).toBe("anchor_pending");
  if (r.config.state?.state === "anchor_pending") expect(r.config.state.view?.generation).toBe(1);
  r.recover();
  r.reply(sampleView(1));
  await r.config.refresh();
  expect(r.calls.filter((c) => c.op === "config.applied").at(-1)?.result).toBe("nack");
});

test("fresh config establishes active recovery before a NACKed pending delivery", async () => {
  const applied: number[] = [];
  const r = rig({ apply: value => {
    applied.push(value.generation);
    return { result: value.generation === 1 ? "ack" : "nack", reasons: ["not ready"] };
  } });
  r.reply(sampleView(1, "active"), sampleView(2));
  await r.config.refresh();
  expect(applied).toEqual([1, 2]);
  expect(r.config.state).toEqual({ state: "failed", view: sampleView(1, "active"), reasons: ["not ready"] });
  expect(r.calls.filter(c => c.op === "config.applied")).toEqual([
    { op: "config.applied", generation: 2, attempt: 12, project_id: undefined, result: "nack", reasons: ["not ready"] },
  ]);
});

test("only missing config.gate enables legacy files; reconnect declares on the new connection", async () => {
  const r = rig();
  r.legacy();
  await r.config.refresh();
  expect(r.filesRead()).toBe(1);
  expect(r.calls).toEqual([]);
  expect(r.config.state?.state).toBe("unstamped");
  const gated = rig();
  await gated.config.refresh();
  gated.reconnect();
  await gated.config.refresh();
  expect(gated.calls.filter((c) => c.op === "config.declare")).toHaveLength(2);
});

test("unknown status and layer retain raw strings and cannot activate", async () => {
  for (const target of [sampleView(2, "future_status"), { ...sampleView(2), sources: { "/limit": "future_layer" } }]) {
    const r = rig();
    await r.config.refresh();
    r.reply(sampleView(1, "active"), target);
    await r.config.refresh();
    expect(r.config.state?.state).toBe("unknown");
    if (r.config.state?.state === "unknown") expect(r.config.state.rawState).toBe(target.status === "future_status" ? "future_status" : "future_layer");
    expect(r.applied).toHaveLength(1);
  }
});

test("Rust golden config.get snapshots decode exact bytes and reject corruption", () => {
  const golden = JSON.parse(readFileSync(join(import.meta.dir, "../../../crates/subc-protocol/tests/golden/config_gate/config_get_reply_pending.json"), "utf8"));
  const layer = golden.pending.layers[0];
  expect(Buffer.from(configLayerBytes(layer)!).toString()).toBe('{"limit":20}\r\n');
  expect(() => configLayerBytes({ ...layer, bytes: "e30=" })).toThrow("bytes/digest");
  expect(configLayerBytes({ ...layer, bytes: undefined, digest: undefined })).toBeUndefined();
});

test("unknown layer and source names round-trip in a config view", () => {
  const wire = readFileSync(join(import.meta.dir, "../../../crates/subc-protocol/tests/golden/config_gate/config_view_unknown_source.json"), "utf8").trimEnd();
  const view = decodeConfigView(JSON.parse(wire));
  expect(view.effective).toEqual({ limit: 10, mode: "shared" });
  expect(view.layers[0]?.layer).toBe("future_site");
  expect(view.sources).toEqual({ "/limit": "user", "/mode": "future_site" });
  expect(JSON.stringify(view)).toBe(wire);
});

test("a view names what of a project's file isn't used, and its bytes are the rest", () => {
  const sample = JSON.parse(readFileSync(join(import.meta.dir, "../../../vectors/config-settings-v1/project-get-left-out.json"), "utf8"));
  const view = decodeConfigView(sample.reply.active);
  expect(view.left_out?.map(({ path, code, warning }) => ({ path, code, warning }))).toEqual([
    { path: "/later", code: "unknown", warning: undefined },
    { path: "/limit", code: "invalid", warning: true },
  ]);
  expect(Buffer.from(configLayerBytes(view.layers.at(-1)!)!).toString()).toBe("{}");
});

/** Runs the timers of a session at once and notes how long they would have waited. */
async function withRecordedWaits(run: (waits: number[]) => Promise<void>): Promise<void> {
  const real = globalThis.setTimeout;
  const waits: number[] = [];
  globalThis.setTimeout = ((callback: () => void, ms = 0) => {
    waits.push(ms);
    return real(callback, 0);
  }) as typeof setTimeout;
  try { await run(waits); } finally { globalThis.setTimeout = real; }
}
const until = async (done: () => boolean) => { for (let i = 0; i < 400 && !done(); i++) await Bun.sleep(1); };

test("settings without an answer are asked for again, less and less often, until they come", async () => {
  await withRecordedWaits(async (waits) => {
    const r = rig();
    const gets = () => r.calls.filter((call) => call.op === "config.get").length;
    r.fail("config.get", "request_timeout");
    await r.config.refresh();
    await until(() => gets() >= 7);
    r.recover();
    await until(() => r.applied.length > 0);
    expect(waits.slice(0, 6)).toEqual([5_000, 10_000, 20_000, 40_000, 60_000, 60_000]);
    expect(r.applied.map((view) => view.generation)).toEqual([1]);
    expect(r.calls.filter((call) => call.op === "config.declare")).toHaveLength(1);
    // The next one that stays without an answer starts with the short wait again.
    waits.length = 0;
    r.fail("config.get", "request_timeout");
    await r.config.refresh();
    expect(waits[0]).toBe(5_000);
  });
});

test("a declaration without an answer still gets its settings, without declaring again", async () => {
  await withRecordedWaits(async (waits) => {
    const r = rig();
    r.fail("config.declare", "request_timeout");
    await r.config.refresh();
    await until(() => r.applied.length > 0);
    expect(waits[0]).toBe(5_000);
    expect(r.applied.map((view) => view.generation)).toEqual([1]);
    expect(r.calls.filter((call) => call.op === "config.declare")).toHaveLength(1);
  });
});

test("neither a refusal nor a report whose reply is late is repeated", async () => {
  for (const [op, code] of [["config.get", "config_gated"], ["config.get", "value_invalid"], ["config.applied", "request_timeout"]] as const) {
    await withRecordedWaits(async (waits) => {
      const r = rig();
      r.fail(op, code);
      await r.config.refresh();
      expect(waits).toEqual([]);
    });
  }
});
