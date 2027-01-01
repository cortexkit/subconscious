// The tool runs in plain Node, not in the Workers runtime of the tests in
// ../test, so these tests start it as a person would.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { createHash, generateKeyPairSync, verify } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, truncateSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { after, test } from "node:test";
import { zipFixture } from "../test/zip-fixture.ts";

const TOOL = join(import.meta.dirname, "candidate-list.ts");
const BASE = "http://192.0.2.7:8765";
const ROOT = mkdtempSync(join(tmpdir(), "candidate-list-"));
after(() => rmSync(ROOT, { recursive: true, force: true }));

const key = generateKeyPairSync("ed25519");
const KEY_PEM = key.privateKey.export({ type: "pkcs8", format: "pem" }).toString();
const PUBLIC_KEY = Buffer.from(String(key.publicKey.export({ format: "jwk" }).x), "base64url").toString("base64");

const sha256 = (data: string | Uint8Array) => createHash("sha256").update(data).digest("hex");

/** A package folder: archives by name, each with its checksum file, and other files as they are. */
function folder(name: string, archives: Record<string, Uint8Array>, others: Record<string, string> = {}): string {
  const root = join(ROOT, name);
  const write = (path: string, data: string | Uint8Array) => {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), data);
  };
  for (const [path, data] of Object.entries(archives)) {
    write(path, data);
    write(`${path}.sha256`, `${sha256(data)}  ${path}\n`);
  }
  for (const [path, data] of Object.entries(others)) write(path, data);
  return root;
}

function build(name: string, config: Record<string, unknown>) {
  const path = join(ROOT, `${name}.json`);
  const output = join(ROOT, `${name}-out`);
  writeFileSync(path, JSON.stringify({ base_url: BASE, ...config }));
  const run = spawnSync(process.execPath, [TOOL, "build", path, output], { input: KEY_PEM, encoding: "utf8" });
  return { ...run, output };
}

function assertRefused(run: ReturnType<typeof build>, ...reasons: (string | RegExp)[]): void {
  assert.equal(run.status, 1, run.stdout);
  for (const reason of reasons) {
    if (typeof reason === "string") assert.ok(run.stderr.includes(reason), `${reason} not in:\n${run.stderr}`);
    else assert.match(run.stderr, reason);
  }
  assert.equal(existsSync(run.output), false, "a refused build wrote its output");
}

const program = (name: string, contents: "abc" | "xyz" = "abc") => zipFixture([{ name, contents }]);

const core = {
  folder: folder("core", {
    "subc-core-candidate-linux-x64/ck-linux-x64.zip": program("ck"),
    "subc-core-candidate-windows-x64/ck-windows-x64.zip": program("ck.exe", "xyz"),
  }, { "subc-core-candidate-sums/SHA256SUMS": "not read\n" }),
  tag: "subc-core-v0.3.0",
};
const aftZip = program("ck-aft", "xyz");
const aft = {
  folder: folder("aft", { "ck-aft-linux-x64.zip": aftZip }, {
    "release-manifest.json": '{"requires_core":"0.3.0"}', "module-aft.md": "# AFT\n",
  }),
  tag: "v0.1.0",
};

test("a complete list is signed, and names every archive at our address", () => {
  const run = build("complete", {
    public_key: PUBLIC_KEY, core, aft,
    "alfonso-desktop": {
      folder: folder("alfonso", { "alfonso-desktop-windows-x64.zip": program("Alfonso.exe") }), tag: "v0.2.0",
    },
  });
  assert.equal(run.status, 0, run.stderr);
  assert.ok(run.stdout.includes(`public key: ${PUBLIC_KEY}\n`));
  assert.ok(!(run.stdout + run.stderr).includes(KEY_PEM.split("\n")[1]), "the private key was printed");
  assert.match(run.stdout, /^aft: version 0\.1\.0, requires_core 0\.3\.0, archives: linux-x64 1, /m);

  const read = (path: string) => readFileSync(join(run.output, path));
  const signedIndex = (path: string) => {
    const body = read(path);
    const signature = Buffer.from(read(`${path}.sig`).toString(), "base64");
    assert.ok(verify(null, body, key.publicKey, signature), `${path}: bad signature`);
    return JSON.parse(body.toString());
  };
  const index = signedIndex("index.json");
  assert.deepEqual(Object.keys(index.components), ["aft", "alfonso-desktop", "core"]);
  assert.deepEqual(index.components.aft.assets, {
    "linux-x64": {
      "ck-aft": {
        url: `${BASE}/aft/ck-aft-linux-x64.zip`,
        sha256: sha256(aftZip),
        executable_sha256: sha256("xyz"),
        bytes: aftZip.length,
        reports: "0.1.0",
      },
    },
  });
  assert.equal(index.components.core.version, "0.3.0");
  assert.equal(index.components.core.assets["windows-x64"].ck.url, `${BASE}/core/ck-windows-x64.zip`);

  const files = JSON.parse(read("files.json").toString());
  assert.deepEqual(Object.keys(files).sort(), [
    "/aft/ck-aft-linux-x64.zip", "/alfonso-desktop/alfonso-desktop-windows-x64.zip",
    "/core/ck-linux-x64.zip", "/core/ck-windows-x64.zip",
  ]);
  assert.deepEqual(files["/aft/ck-aft-linux-x64.zip"], {
    file: join(aft.folder, "ck-aft-linux-x64.zip"), sha256: sha256(aftZip),
  });

  const moved = JSON.stringify(index).replaceAll(BASE, "http://127.0.0.1:8765");
  assert.deepEqual(signedIndex("loopback/index.json"), JSON.parse(moved));
});

test("a refresh that needs several runs reports only what the last run refuses", () => {
  // Together the core's archives are above one run's byte budget. In the first
  // run the list has no core yet, so aft is refused there for its core version.
  const root = folder("large-core", { "ck-linux-x64.zip": program("ck") });
  for (const name of ["ck-bus-linux-x64.zip", "ck-menu-linux-x64.zip"]) {
    const path = join(root, name);
    writeFileSync(path, "");
    truncateSync(path, 140 * 1024 * 1024);
    writeFileSync(`${path}.sha256`, sha256(readFileSync(path)));
  }
  const run = build("large", { core: { ...core, folder: root }, aft });
  assert.equal(run.status, 0, run.stderr);
  assert.match(run.stdout, /^run 2: /m);
  assert.match(run.stdout, /^core: .*linux-x64 3, /m);
});

test("every refused component is named with the Worker's reason, and nothing is written", () => {
  const run = build("refused", {
    core, aft,
    broca: {
      folder: folder("broca", { "ck-broca-linux-x64.zip": program("ck-broca") }, {
        "ck-broca-linux-x64.zip.sha256": "0".repeat(64),
      }),
      tag: "v0.1.0",
    },
    engram: {
      folder: folder("engram", { "ck-engram-linux-x64.zip": program("ck-engram") }, {
        "release-manifest.json": '{"requires_core":"0.4.0"}',
      }),
      tag: "v0.1.0",
    },
  });
  assertRefused(run,
    "component=broca code=sha256_mismatch detail=ck-broca-linux-x64.zip\n",
    "component=engram code=requires_core_above_index_core " +
      "detail=release-manifest.json: requires_core 0.4.0, index core 0.3.0\n");
  assert.ok(!run.stderr.includes("component=aft"), run.stderr);
});

test("prints a satisfied part floor and keeps it out of the signed list", () => {
  const entorhinal = {
    folder: folder("needed-entorhinal", { "ck-entorhinal-linux-x64.zip": program("ck-entorhinal") }), tag: "v0.1.189",
  };
  const cerebellum = {
    folder: folder("needs-entorhinal", { "ck-cerebellum-linux-x64.zip": program("ck-cerebellum") }, {
      "release-manifest.json": '{"requires_parts":{"entorhinal":"0.1.189"}}',
    }), tag: "v0.5.0",
  };
  const run = build("part-floor", { entorhinal, cerebellum });
  assert.equal(run.status, 0, run.stderr);
  assert.match(run.stdout, /^cerebellum: .*requires_parts entorhinal 0\.1\.189$/m);
  assert.doesNotMatch(readFileSync(join(run.output, "index.json"), "utf8"), /requires_parts/);
  assertRefused(build("part-too-old", { entorhinal: { ...entorhinal, tag: "v0.1.188" }, cerebellum }),
    "component=cerebellum code=requires_parts_above_index " +
    "detail=release-manifest.json: needs entorhinal 0.1.189, index has 0.1.188");
  assertRefused(build("part-missing", { cerebellum }),
    "component=cerebellum code=requires_parts_above_index " +
    "detail=release-manifest.json: needs entorhinal 0.1.189, index has missing");
});

test("reports a malformed part floor as the Worker does", () => {
  const cerebellum = {
    folder: folder("bad-part-floor", { "ck-cerebellum-linux-x64.zip": program("ck-cerebellum") }, {
      "release-manifest.json": '{"requires_parts":["entorhinal"]}',
    }), tag: "v0.5.0",
  };
  assertRefused(build("malformed-part-floor", { cerebellum }),
    "component=cerebellum code=requires_parts_malformed detail=release-manifest.json");
});

test("what the Worker passes over without a refusal is an error too", () => {
  const run = build("passed-over", {
    core,
    mc: { folder: folder("mc", { "ck-mc-linux-x64.zip": program("ck-mc") }), tag: "v0.1.0" },
    synapse: {
      folder: folder("synapse", {
        "ck-synapse-linux-x64.zip": program("ck-synapse"), "ck-synapse-linux-x86.zip": program("ck-synapse"),
      }),
      tag: "v0.1.0",
    },
  });
  assertRefused(run,
    /component=mc code=missing_in_list detail=.*v0\.1\.0/,
    /component=synapse code=archive_not_in_list detail=ck-synapse-linux-x86\.zip/);
});

test("a component that the list service doesn't know is an error", () => {
  assertRefused(build("unknown", { core, nonesuch: aft }), "no component nonesuch");
});

test("a key other than the expected one is refused", () => {
  const other = Buffer.alloc(32, 7).toString("base64");
  assertRefused(build("wrong-key", { public_key: other, core }), "public_key");
});

test("two files with one name in a component's folder are refused", () => {
  const twice = folder("twice", { "one/ck-linux-x64.zip": program("ck"), "two/ck-linux-x64.zip": program("ck") });
  assertRefused(build("twice", { core: { ...core, folder: twice } }),
    "two files have one name", join(twice, "one/ck-linux-x64.zip"), join(twice, "two/ck-linux-x64.zip"));
});

test("serve sends the signed list and archive ranges, and refuses a changed archive", async () => {
  const archive = join(folder("served", { "ck-linux-x64.zip": program("ck") }), "ck-linux-x64.zip");
  const { output, status, stderr } = build("serve", { core: { ...core, folder: dirname(archive) } });
  assert.equal(status, 0, stderr);
  const args = [TOOL, "serve", output, "--host", "127.0.0.1", "--port", "0"];
  const server = spawn(process.execPath, args, { stdio: ["ignore", "pipe", "inherit"] });
  try {
    const address = await new Promise<string>((resolve, reject) => {
      let log = "";
      server.stdout.on("data", (chunk) => {
        log += chunk;
        const found = /serving (http:\/\/[\d.:]+)/.exec(log);
        if (found) resolve(found[1]);
      });
      server.on("exit", () => reject(new Error(log)));
    });

    for (const path of ["/index.json", "/loopback/index.json"]) {
      const response = await fetch(address + path);
      assert.equal(await response.text(), readFileSync(join(output, path), "utf8"));
      const signature = readFileSync(join(output, `${path}.sig`), "utf8");
      assert.equal(response.headers.get("x-cortexkit-signature-ed25519"), signature);
      assert.equal(await (await fetch(`${address}${path}.sig`)).text(), signature);
    }

    const bytes = readFileSync(archive);
    const get = (range?: string) => fetch(`${address}/core/ck-linux-x64.zip`, { headers: range ? { range } : {} });
    const whole = await get();
    assert.equal(whole.headers.get("content-length"), String(bytes.length));
    assert.deepEqual(Buffer.from(await whole.arrayBuffer()), bytes);
    for (const [range, start, end] of [["bytes=4-9", 4, 10], ["bytes=100-", 100, bytes.length],
      ["bytes=-5", bytes.length - 5, bytes.length]] as const) {
      const part = await get(range);
      assert.equal(part.status, 206);
      assert.equal(part.headers.get("content-range"), `bytes ${start}-${end - 1}/${bytes.length}`);
      assert.equal(part.headers.get("content-length"), String(end - start));
      assert.deepEqual(Buffer.from(await part.arrayBuffer()), bytes.subarray(start, end));
    }
    assert.equal((await get(`bytes=${bytes.length}-`)).status, 416);
    assert.equal((await fetch(`${address}/files.json`)).status, 404);

    // One flipped byte keeps the size, so only the time or the checksum shows it.
    writeFileSync(archive, bytes.with(40, bytes[40] ^ 1));
    assert.equal((await get()).status, 500);
  } finally {
    server.kill();
  }

  const again = spawnSync(process.execPath, args, { encoding: "utf8", timeout: 30_000 });
  assert.equal(again.status, 1, again.stdout);
  assert.ok(again.stderr.includes(archive), again.stderr);
});
