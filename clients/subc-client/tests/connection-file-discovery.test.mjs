import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { once } from "node:events";
import { chmod, mkdir, mkdtemp, readFile, rm, symlink, writeFile } from "node:fs/promises";
import { createServer } from "node:net";
import { homedir, tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";

const modulePath = (name) => process.versions.bun ? `../src/${name}.ts` : `../dist/${name}.js`;
const { SubcClient, DaemonUnavailableError, discoverConnectionFile, ConnectionFileDiscoveryError } = await import(modulePath("index"));
const { connectionFileCandidates } = await import(modulePath("connection-file-discovery"));
const windows = process.platform === "win32";
const fileName = "subc-connection.json";

const cases = JSON.parse(await readFile(new URL("../../../vectors/connection-file-discovery-v1/cases.json", import.meta.url), "utf8"));
for (const sample of cases) {
  test(sample.name, async () => {
    const candidates = await connectionFileCandidates(sample, sample.account, undefined, async () => sample.installedDataHome);
    const paths = candidates.map(({ path }) => sample.platform === "win32" ? path.replaceAll("\\", "/") : path);
    assert.deepEqual(paths, sample.paths);
  });
}

async function scratch(t) {
  const root = await mkdtemp(join(windows ? homedir() : tmpdir(), "subc-discovery-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const env = { HOME: root, XDG_RUNTIME_DIR: join(root, "run"), TMPDIR: root, TMP: root };
  return {
    root, env, runtime: join(env.XDG_RUNTIME_DIR, fileName),
    installed: join(root, ".local", "share", "cortexkit", "run", fileName),
  };
}

async function publish(path, port, extra = {}) {
  await mkdir(dirname(path), { recursive: true });
  await writeFile(path, JSON.stringify({
    schema: 1, wire_version: null, pid: process.pid, daemon_ver: "test",
    endpoints: [{ host: "127.0.0.1", port }], key: Array(32).fill(0), daemon_id: Array(16).fill(0),
    ...extra,
  }), { mode: 0o600 });
}

async function listen() {
  const server = createServer((socket) => socket.destroy());
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return { port: server.address().port, close: () => new Promise((resolve) => server.close(resolve)) };
}

test("an explicit missing candidate does not fall through to a readable default or named file", async (t) => {
  const { root, env, runtime } = await scratch(t);
  await publish(runtime, 42);
  assert.equal(await discoverConnectionFile({ env }), runtime);
  const missing = join(root, "missing.json");
  const named = { ...env, SUBC_CONNECTION_FILE: missing };
  for (const options of [{ explicitPath: missing, env: { ...env, SUBC_CONNECTION_FILE: runtime } }, { env: named }]) {
    await assert.rejects(discoverConnectionFile(options), (error) => {
      assert.ok(error instanceof ConnectionFileDiscoveryError);
      assert.equal(error.code, "CONNECTION_FILE_NOT_FOUND");
      assert.deepEqual(error.tried, [{ path: missing, reason: "not found" }]);
      return true;
    });
  }
});

test("a runtime endpoint that refuses connections yields to an installed file", async (t) => {
  const { env, runtime, installed } = await scratch(t);
  const closed = await listen();
  const alive = await listen();
  t.after(alive.close);
  await closed.close();
  await publish(runtime, closed.port);
  await publish(installed, alive.port);
  assert.equal(await discoverConnectionFile({ env }), installed);
  // A named candidate is authoritative, and a refused default remains a last
  // resort when its only alternative isn't actually readable.
  assert.equal(await discoverConnectionFile({ env, explicitPath: runtime }), runtime);
  await writeFile(installed, "{broken");
  assert.equal(await discoverConnectionFile({ env }), runtime);
});

test("an inferred XDG data home only yields to a readable installed file", { skip: windows }, async (t) => {
  const { root, env, installed } = await scratch(t);
  const caller = join(root, "caller");
  const inferred = join(caller, "cortexkit", "run", fileName);
  const closed = await listen();
  await closed.close();
  await publish(inferred, closed.port);
  const temp = join(root, `subc-${process.getuid()}.connection.json`);
  await publish(temp, 42);
  assert.equal(await discoverConnectionFile({ env: { ...env, XDG_DATA_HOME: caller } }), inferred);
  await publish(installed, closed.port);
  assert.equal(await discoverConnectionFile({ env: { ...env, XDG_DATA_HOME: caller } }), installed);
});

test("owner-only permissions and the effective uid are verified by discovery", { skip: windows }, async (t) => {
  const { runtime } = await scratch(t);
  await publish(runtime, 42);
  const options = { explicitPath: runtime };
  assert.equal(await discoverConnectionFile(options), runtime);
  const actualUid = process.geteuid;
  // Change the expected uid, not the file, so this test does not require root.
  process.geteuid = () => actualUid() + 1;
  try {
    await assert.rejects(discoverConnectionFile(options), { code: "CONNECTION_FILE_UNUSABLE", message: /owned by uid/ });
  } finally {
    process.geteuid = actualUid;
  }
  await chmod(runtime, 0o620);
  await assert.rejects(discoverConnectionFile(options), { code: "CONNECTION_FILE_UNUSABLE", message: /insecure permissions/ });
});

test("malformed and non-regular candidates are reported as unusable, not absent", async (t) => {
  const { root, runtime } = await scratch(t);
  await publish(runtime, 65536);
  await assert.rejects(discoverConnectionFile({ explicitPath: runtime }), { code: "CONNECTION_FILE_UNUSABLE" });
  await publish(runtime, 42, { pid: "untyped" });
  await assert.rejects(discoverConnectionFile({ explicitPath: runtime }), { code: "CONNECTION_FILE_UNUSABLE" });
  await assert.rejects(discoverConnectionFile({ explicitPath: root }), { code: "CONNECTION_FILE_UNUSABLE" });
});

test("installed homes are read from systemd and launchd definitions", { skip: windows }, async (t) => {
  const { root, env } = await scratch(t);
  const config = join(root, "config");
  const systemd = join(config, "systemd", "user", "cortexkit-subc.service");
  const launchd = join(root, "Library", "LaunchAgents", "cortexkit.subc.plist");
  const data = join(root, "data & folder");
  const path = join(data, "cortexkit", "run", fileName);
  await publish(path, 42);
  await mkdir(dirname(systemd), { recursive: true });
  await writeFile(systemd, `[Service]\nEnvironment="XDG_DATA_HOME=/first"\nEnvironment = "XDG_DATA_HOME=${data}"\n`);
  await mkdir(dirname(launchd), { recursive: true });
  await writeFile(launchd, `<?xml version="1.0"?><plist><dict><key>EnvironmentVariables</key><dict>
    <key>XDG_DATA_HOME</key><string>${data.replace("&", "&amp;")}</string>
  </dict></dict></plist>`);
  assert.equal(await discoverConnectionFile({ platform: "linux", env: { ...env, XDG_CONFIG_HOME: config } }), path);
  assert.equal(await discoverConnectionFile({ platform: "darwin", env }), path);
});

test("Windows discovery rejects a junction under the profile", { skip: !windows }, async (t) => {
  const { root, runtime } = await scratch(t);
  await publish(runtime, 42);
  const link = join(root, "junction");
  await symlink(dirname(runtime), link, "junction");
  await assert.rejects(discoverConnectionFile({ explicitPath: join(link, fileName) }), {
    code: "CONNECTION_FILE_UNUSABLE", message: /ordinary files and directories|reparse point/,
  });
});

test("Windows discovery follows short names, but no link behind one", { skip: !windows }, async (t) => {
  const { root } = await scratch(t);
  const folder = join(root, "a folder with a long name");
  const path = join(folder, "run", fileName);
  await publish(path, 42);
  const short = shortName(folder);
  if (short === undefined) return t.skip("this drive makes no short names");
  const viaShort = join(short, "run", fileName);
  assert.notEqual(viaShort.toLowerCase(), path.toLowerCase());
  assert.equal(await discoverConnectionFile({ explicitPath: viaShort }), viaShort);

  await symlink(join(folder, "run"), join(folder, "other"), "junction");
  await assert.rejects(discoverConnectionFile({ explicitPath: join(short, "other", fileName) }), {
    code: "CONNECTION_FILE_UNUSABLE", message: /ordinary files and directories|reparse point/,
  });
});

function shortName(folder) {
  const script = "(New-Object -ComObject Scripting.FileSystemObject).GetFolder($env:LONG_FOLDER).ShortPath";
  const short = execFileSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", script], {
    env: { ...process.env, LONG_FOLDER: folder }, encoding: "utf8",
  }).trim();
  return short.includes("~") ? short : undefined;
}

test("SubcClient.connect({}) discovers a file before opening the transport", async (t) => {
  const { runtime } = await scratch(t);
  const closed = await listen();
  await closed.close();
  await publish(runtime, closed.port);
  const original = process.env.SUBC_CONNECTION_FILE;
  process.env.SUBC_CONNECTION_FILE = runtime;
  try {
    await assert.rejects(SubcClient.connect({}), DaemonUnavailableError);
  } finally {
    if (original === undefined) delete process.env.SUBC_CONNECTION_FILE;
    else process.env.SUBC_CONNECTION_FILE = original;
  }
});
