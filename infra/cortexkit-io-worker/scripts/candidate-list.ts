/**
 * Makes and serves a candidate release list: the signed list that cortexkit.io
 * would serve if the packages in some local folders were already released.
 *
 *   node scripts/candidate-list.ts build <config.json> <output folder> < key.pem
 *   node scripts/candidate-list.ts serve <output folder> --host <address> --port <port>
 *
 * `build` runs the Worker's own `rebuild` and only answers its GitHub requests
 * from the folders. A package that the list service would refuse after the
 * release is therefore refused here, before it. See the README, "Candidate list".
 */
import "./worker-in-node.ts";
import { createHash, createPrivateKey, createPublicKey, generateKeyPairSync } from "node:crypto";
import { createReadStream } from "node:fs";
import { mkdir, readdir, readFile, stat, writeFile } from "node:fs/promises";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import { homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { Readable } from "node:stream";
import { pipeline } from "node:stream/promises";
import { parseArgs } from "node:util";
import type { ComponentEntry, ComponentSpec } from "../src/components.ts";
import type { Env, FetchFn } from "../src/env.ts";
import type { GitHubAsset, GitHubRelease } from "../src/github.ts";
import type { IndexBundle, ReleaseIndex } from "../src/rebuild.ts";

const { canonicalize } = await import("../src/canonicalize.ts");
const { ALFONSO_DESKTOP_RELEASE, COMPONENTS } = await import("../src/components.ts");
const { indexResponse } = await import("../src/index-response.ts");
const { KV_REFUSALS, loadIndexBundle, readRefusals, rebuild } = await import("../src/rebuild.ts");
const { signIndex } = await import("../src/sign.ts");

const USAGE = `usage:
  candidate-list.ts build <config.json> <output folder>    (the signing key's PEM on standard input)
  candidate-list.ts serve <output folder> --host <address> --port <port>`;

// The app is part of a candidate before the public list is opened for it.
const SPECS: readonly ComponentSpec[] = COMPONENTS.some(({ id }) => id === ALFONSO_DESKTOP_RELEASE.id)
  ? COMPONENTS
  : [...COMPONENTS, ALFONSO_DESKTOP_RELEASE];

const CHUNK_BYTES = 1024 * 1024;

/** A failure that the person at the terminal can act on; printed without a stack. */
class Failure extends Error {}

interface Config {
  baseUrl: string;
  loopbackUrl: string;
  publicKey: string | undefined;
  components: { spec: ComponentSpec; folder: string; tag: string }[];
}

interface LocalFile {
  path: string;
  size: number;
  modifiedMs: number;
}

interface LocalRelease {
  spec: ComponentSpec;
  release: GitHubRelease;
}

type ServedFiles = Record<string, { file: string; sha256: string }>;

async function readConfig(path: string): Promise<Config> {
  let raw: unknown;
  try {
    raw = JSON.parse(await readFile(path, "utf8"));
  } catch (error) {
    throw new Failure(`can't read ${path}: ${message(error)}`);
  }
  if (!isObject(raw)) throw new Failure(`${path}: must be a JSON object`);
  const { base_url: base, public_key: publicKey, ...named } = raw;

  const url = typeof base === "string" ? URL.parse(base) : null;
  // `serve` speaks plain HTTP and serves at the root.
  if (!url || url.protocol !== "http:" || url.href !== `${url.origin}/`) {
    throw new Failure(`${path}: base_url must be http://<address>:<port>, without a path`);
  }
  if (publicKey !== undefined && typeof publicKey !== "string") throw new Failure(`${path}: public_key must be a string`);

  const unknown = Object.keys(named).filter((id) => !SPECS.some((spec) => spec.id === id));
  if (unknown.length > 0) {
    throw new Failure(`${path}: the list service has no component ${unknown.join(", ")} (see src/components.ts)`);
  }
  const components = SPECS.filter(({ id }) => Object.hasOwn(named, id)).map((spec) => {
    const value = named[spec.id];
    if (!isObject(value) || typeof value.folder !== "string" || typeof value.tag !== "string") {
      throw new Failure(`${path}: ${spec.id} needs a "folder" and a "tag"`);
    }
    const folder = resolve(dirname(path), value.folder.replace(/^~(?=\/|$)/, homedir()));
    return { spec, folder, tag: value.tag };
  });
  if (components.length === 0) throw new Failure(`${path}: names no component`);
  return { baseUrl: url.origin, loopbackUrl: `http://127.0.0.1:${url.port || 80}`, publicKey, components };
}

/** All files under a folder by name alone, because a GitHub release has no folders. */
async function releaseFiles(folder: string): Promise<Map<string, LocalFile>> {
  const files = new Map<string, LocalFile>();
  const visit = async (directory: string): Promise<void> => {
    for (const entry of await readdir(directory, { withFileTypes: true })) {
      const path = join(directory, entry.name);
      if (entry.isDirectory()) {
        await visit(path);
        continue;
      }
      if (entry.name === ".DS_Store") continue; // Finder leaves one in every folder it shows.
      const info = await stat(path);
      if (!info.isFile()) throw new Failure(`${path} is not a file`);
      const other = files.get(entry.name);
      if (other) throw new Failure(`two files have one name: ${other.path} and ${path}`);
      files.set(entry.name, { path, size: info.size, modifiedMs: info.mtimeMs });
    }
  };
  try {
    await visit(folder);
  } catch (error) {
    throw error instanceof Failure ? error : new Failure(`can't read ${folder}: ${message(error)}`);
  }
  return files;
}

/** One public release per component, and the local file behind each asset's address. */
async function localReleases(config: Config): Promise<{ releases: LocalRelease[]; files: Map<string, LocalFile> }> {
  const now = new Date().toISOString();
  const releases: LocalRelease[] = [];
  const files = new Map<string, LocalFile>();
  const problems: string[] = [];
  let id = 0;
  for (const { spec, folder, tag } of config.components) {
    const assets: GitHubAsset[] = [];
    try {
      for (const [name, file] of await releaseFiles(folder)) {
        const address = `${config.baseUrl}/${spec.id}/${encodeURIComponent(name)}`;
        files.set(address, file);
        assets.push({
          name, browser_download_url: address, size: file.size,
          // The Worker remembers a checked archive only under a full asset identity.
          id: ++id, updated_at: new Date(file.modifiedMs).toISOString(), digest: null,
        });
      }
    } catch (error) {
      problems.push(`${spec.id}: ${message(error)}`);
    }
    releases.push({
      spec,
      release: { tag_name: tag, draft: false, prerelease: false, created_at: now, published_at: now, assets },
    });
  }
  if (problems.length > 0) throw new Failure(problems.join("\n"));
  return { releases, files };
}

/** The parts of GitHub that the Worker uses, answered from local files. */
function localGitHub(releases: readonly LocalRelease[], files: ReadonlyMap<string, LocalFile>): FetchFn {
  const token = "candidate-list";
  return async (input, init) => {
    const request = new Request(input, init);
    const url = new URL(request.url);
    const api = url.origin === "https://api.github.com";
    if (api && request.method === "POST" && /^\/app\/installations\/\d+\/access_tokens$/.test(url.pathname)) {
      return Response.json({ token, expires_at: new Date(Date.now() + 3_600_000).toISOString() }, { status: 201 });
    }
    if (request.headers.get("authorization") !== `Bearer ${token}`) return new Response(null, { status: 401 });
    const repository = api && /^\/repos\/([^/]+\/[^/]+)\/releases$/.exec(url.pathname)?.[1];
    if (repository) {
      // A component that the config doesn't name has a repository without releases.
      return Response.json(releases.filter(({ spec }) => spec.repository === repository).map(({ release }) => release));
    }
    const file = files.get(url.href);
    if (!file) return new Response(null, { status: 404 });
    const range = parseRange(request.headers.get("range"), file.size);
    if (range === "unsatisfiable") return new Response(null, { status: 416 });
    return new Response(Readable.toWeb(readFileRange(file.path, range)) as unknown as ReadableStream, {
      status: range ? 206 : 200,
      headers: rangeHeaders(range, file.size),
    });
  };
}

interface ByteRange {
  start: number;
  /** Inclusive, as in HTTP. */
  end: number;
}

function parseRange(header: string | null | undefined, size: number): ByteRange | "unsatisfiable" | undefined {
  const match = /^bytes=(\d*)-(\d*)$/.exec(header ?? "");
  // HTTP lets a server ignore a range it doesn't support and send everything.
  if (!match || (match[1] === "" && match[2] === "")) return;
  const start = match[1] === "" ? Math.max(0, size - Number(match[2])) : Number(match[1]);
  const end = match[1] === "" || match[2] === "" ? size - 1 : Math.min(Number(match[2]), size - 1);
  if (match[1] !== "" && match[2] !== "" && Number(match[2]) < start) return;
  return start > end ? "unsatisfiable" : { start, end };
}

function rangeHeaders(range: ByteRange | undefined, size: number): Record<string, string> {
  if (!range) return { "content-length": String(size) };
  return {
    "content-length": String(range.end - range.start + 1),
    "content-range": `bytes ${range.start}-${range.end}/${size}`,
  };
}

function readFileRange(path: string, range: ByteRange | undefined): Readable {
  return createReadStream(path, { ...range, highWaterMark: CHUNK_BYTES });
}

/** Reads the key only from a pipe, so that it's in no command line, environment or file of ours. */
async function readSigningKey(): Promise<{ pem: string; publicKey: string }> {
  if (process.stdin.isTTY) throw new Failure("pipe the signing key's PEM into standard input");
  const chunks: Buffer[] = [];
  for await (const chunk of process.stdin) chunks.push(chunk);
  const pem = Buffer.concat(chunks).toString("utf8");
  try {
    const key = createPrivateKey({ key: pem, format: "pem", type: "pkcs8" });
    if (key.asymmetricKeyType !== "ed25519" || !pem.includes("BEGIN PRIVATE KEY")) throw new Error();
    const { x } = createPublicKey(key).export({ format: "jwk" });
    return { pem, publicKey: Buffer.from(String(x), "base64url").toString("base64") };
  } catch {
    // The original error is left out: nothing derived from the input may be printed.
    throw new Failure("standard input isn't an Ed25519 private key in PKCS#8 PEM");
  }
}

function workerEnv(signingKey: string): Env {
  const values = new Map<string, string>();
  const kv = {
    get: async (key: string) => values.get(key) ?? null,
    put: async (key: string, value: string) => { values.set(key, value); },
    delete: async (key: string) => { values.delete(key); },
  };
  // The Worker signs its request for a GitHub token. Nobody checks that
  // signature here, so any RSA key does.
  const app = generateKeyPairSync("rsa", {
    modulusLength: 2048,
    publicKeyEncoding: { type: "spki", format: "pem" },
    privateKeyEncoding: { type: "pkcs8", format: "pem" },
  });
  return {
    RELEASE_INDEX: kv as unknown as KVNamespace,
    RELEASE_INDEX_SIGNING_KEY: signingKey,
    GITHUB_APP_ID: "1",
    GITHUB_APP_INSTALLATION_ID: "1",
    GITHUB_APP_PRIVATE_KEY: app.privateKey,
  } as Env;
}

/** Runs the Worker's rebuild to its end and returns what it would serve. */
async function runWorker(env: Env, github: FetchFn): Promise<IndexBundle> {
  const remembered = new Map<string, unknown>();
  const storage = {
    get: async (key: string) => remembered.get(key),
    put: async (key: string, value: unknown) => { remembered.set(key, value); },
  };
  for (let run = 1; ; run++) {
    // Only the last run's refusals count. A dependency may still be waiting
    // for a later run to verify its archives.
    await env.RELEASE_INDEX.delete(KV_REFUSALS);
    const log: string[] = [];
    const result = await withConsole((line) => log.push(line), () =>
      rebuild(env, github, undefined, { components: SPECS, storage }));
    if (!result.ok) throw new Failure([`the Worker's rebuild failed: ${result.error}`, ...log].join("\n"));
    console.log(`run ${run}: ${remembered.size} archives checked`);
    if (!result.continuation) break;
  }
  const bundle = await loadIndexBundle(env);
  if (!bundle.ok) throw new Failure(`the Worker's published list is ${bundle.reason}`);
  return bundle;
}

/** The Worker logs every refusal of every run; only the last run's are of interest here. */
async function withConsole<T>(write: (line: string) => void, action: () => Promise<T>): Promise<T> {
  const { error, warn, info } = console;
  console.error = console.warn = console.info = (...parts: unknown[]) => write(parts.join(" "));
  try {
    return await action();
  } finally {
    Object.assign(console, { error, warn, info });
  }
}

/** Every reason why the list isn't the complete list of the configured packages. */
async function findProblems(env: Env, index: ReleaseIndex, releases: readonly LocalRelease[]): Promise<string[]> {
  const problems: string[] = [];
  const report = (component: string, code: string, detail: string) => {
    problems.push(`refused: component=${component} code=${code} detail=${detail}`);
  };
  const refusals = await readRefusals(env.RELEASE_INDEX);
  for (const { component, tag, asset, reason } of refusals.reverse()) {
    const [, code, detail] = /^([^:]*)(?::\s*)?(.*)$/s.exec(reason)!;
    report(component, code, [asset ?? tag, detail].filter(Boolean).join(": "));
  }
  for (const { spec, release } of releases) {
    if (refusals.some(({ component }) => component === spec.id)) continue;
    const entry = index.components[spec.id];
    if (!entry) {
      const withheld = Object.entries(spec.withheldReleases ?? {}).find(([tag]) => tag === release.tag_name)?.[1];
      report(spec.id, "missing_in_list", withheld
        ? `${release.tag_name} is withheld: ${withheld}`
        : `the list service doesn't look for a release with the tag ${release.tag_name}`);
      continue;
    }
    // The Worker passes over a file whose name it doesn't recognise as an archive.
    const listed = new Set(assetsOf(entry).map(({ url }) => url));
    const archives = release.assets.filter(({ name }) => name.endsWith(".zip"));
    if (archives.length === 0) report(spec.id, "no_archives", "its folder holds no .zip file");
    for (const { name, browser_download_url: url } of archives) {
      if (!listed.has(url)) report(spec.id, "archive_not_in_list", `${name} isn't named <program>-<system>-<arch>.zip`);
    }
  }
  return problems;
}

function assetsOf(entry: ComponentEntry) {
  return Object.values(entry.assets).flatMap((programs) => Object.values(programs));
}

function printComponent(id: string, entry: ComponentEntry, floors?: Readonly<Record<string, string>>): void {
  const systems = Object.entries(entry.assets).map(([system, programs]) => `${system} ${Object.keys(programs).length}`);
  const bytes = assetsOf(entry).reduce((sum, asset) => sum + asset.bytes, 0);
  const version = entry.version === null ? `train ${entry.train}` : `version ${entry.version}`;
  const needs = Object.entries(floors ?? {}).map(([part, floor]) => `${part} ${floor}`).join(", ");
  console.log(`${id}: ${version}, requires_core ${entry.requires_core ?? "none"}, ` +
    `archives: ${systems.join(", ")}, ${(bytes / 1e6).toFixed(1)} MB, requires_parts ${needs || "none"}`);
  // Not a refusal, but the service recognises a program only by this checksum.
  const unknown = Object.entries(entry.assets).flatMap(([system, programs]) =>
    Object.entries(programs).filter(([, asset]) => !asset.executable_sha256).map(([name]) => `${name}-${system}`));
  if (unknown.length > 0) console.log(`  without a program checksum: ${unknown.join(", ")}`);
}

/** The same list for a computer that reaches us through a forwarder on its own loopback address. */
async function loopbackBundle(index: ReleaseIndex, config: Config, signingKey: string): Promise<IndexBundle> {
  const copy = structuredClone(index);
  for (const asset of Object.values(copy.components).flatMap(assetsOf)) {
    asset.url = config.loopbackUrl + asset.url.slice(config.baseUrl.length);
  }
  const body = canonicalize(copy);
  return { body, sig: await signIndex(signingKey, new TextEncoder().encode(body)) };
}

async function build(configPath: string, output: string): Promise<void> {
  const config = await readConfig(configPath);
  const { pem, publicKey } = await readSigningKey();
  console.log(`public key: ${publicKey}`);
  if (config.publicKey !== undefined && config.publicKey !== publicKey) {
    throw new Failure(`the signing key doesn't belong to the config's public_key ${config.publicKey}`);
  }

  const { releases, files } = await localReleases(config);
  const env = workerEnv(pem);
  const bundle = await runWorker(env, localGitHub(releases, files));
  const index = JSON.parse(bundle.body) as ReleaseIndex;
  for (const [id, entry] of Object.entries(index.components)) printComponent(id, entry, bundle.partRequirements?.[id]?.floors);
  const problems = await findProblems(env, index, releases);
  if (problems.length > 0) throw new Failure(problems.join("\n"));

  const served: ServedFiles = {};
  for (const { url, sha256 } of Object.values(index.components).flatMap(assetsOf)) {
    served[new URL(url).pathname] = { file: files.get(url)!.path, sha256 };
  }
  const loopback = await loopbackBundle(index, config, pem);
  await mkdir(join(output, "loopback"), { recursive: true });
  for (const [folder, { body, sig }] of [[output, bundle], [join(output, "loopback"), loopback]] as const) {
    await writeFile(join(folder, "index.json"), body);
    await writeFile(join(folder, "index.json.sig"), sig);
  }
  await writeFile(join(output, "files.json"), `${JSON.stringify(served, null, 2)}\n`);
  console.log(`wrote the list of ${Object.keys(index.components).length} components to ${output}`);
}

async function serve(output: string, host: string, port: number): Promise<void> {
  const readBundle = async (folder: string): Promise<IndexBundle> => ({
    body: await readFile(join(folder, "index.json"), "utf8"),
    sig: await readFile(join(folder, "index.json.sig"), "utf8"),
  });
  const bundles = new Map([
    ["/index.json", await readBundle(output)],
    ["/loopback/index.json", await readBundle(join(output, "loopback"))],
  ]);
  const listed = JSON.parse(await readFile(join(output, "files.json"), "utf8")) as ServedFiles;

  console.log(`comparing ${Object.keys(listed).length} archives with their checksums`);
  const archives = new Map<string, LocalFile>();
  const changed: string[] = [];
  for (const [path, { file, sha256 }] of Object.entries(listed)) {
    try {
      const info = await stat(file);
      const hash = createHash("sha256");
      await pipeline(readFileRange(file, undefined), hash);
      if (hash.digest("hex") !== sha256) throw new Error("its SHA-256 isn't the one in the list");
      archives.set(path, { path: file, size: info.size, modifiedMs: info.mtimeMs });
    } catch (error) {
      changed.push(`changed since the list was built: ${file}: ${message(error)}`);
    }
  }
  if (changed.length > 0) throw new Failure(changed.join("\n"));

  const answer = async (request: IncomingMessage, response: ServerResponse): Promise<void> => {
    const { pathname } = new URL(request.url ?? "/", "http://localhost");
    const send = async (status: number, headers: Record<string, string>, body?: string | Readable) => {
      console.log(`${request.method} ${pathname} ${request.headers.range ?? ""} ${status}`);
      response.writeHead(status, headers);
      if (request.method === "HEAD" || body === undefined) response.end();
      else if (typeof body === "string") response.end(body);
      else await pipeline(body, response);
    };
    if (request.method !== "GET" && request.method !== "HEAD") return send(405, { allow: "GET, HEAD" });

    const bundle = bundles.get(pathname.replace(/\.sig$/, ""));
    if (bundle) {
      const reply = indexResponse(bundle, pathname.endsWith(".sig") ? "sig" : "json");
      const body = await reply.text();
      return send(reply.status, {
        ...Object.fromEntries(reply.headers), "content-length": String(Buffer.byteLength(body)),
      }, body);
    }
    const archive = archives.get(pathname);
    if (!archive) return send(404, {});
    const now = await stat(archive.path);
    if (now.size !== archive.size || now.mtimeMs !== archive.modifiedMs) {
      console.error(`changed since it was checked: ${archive.path}`);
      return send(500, {});
    }
    // We send no validator that an If-Range could match, so it asks for the whole file.
    const range = request.headers["if-range"] ? undefined : parseRange(request.headers.range, archive.size);
    if (range === "unsatisfiable") return send(416, { "content-range": `bytes */${archive.size}` });
    return send(range ? 206 : 200, {
      "content-type": "application/zip", "accept-ranges": "bytes", ...rangeHeaders(range, archive.size),
    }, request.method === "HEAD" ? undefined : readFileRange(archive.path, range));
  };
  const server = createServer((request, response) => {
    answer(request, response).catch((error: unknown) => {
      // A client that goes away in the middle of a download ends up here, too.
      console.error(`${request.url}: ${message(error)}`);
      if (response.headersSent) response.destroy();
      else response.writeHead(500).end();
    });
  });
  await new Promise<void>((listening, failed) => {
    server.once("error", failed);
    server.listen(port, host, listening);
  });
  const address = server.address();
  console.log(`serving http://${host}:${typeof address === "object" ? address?.port : port}/index.json`);
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

async function main(): Promise<void> {
  let parsed;
  try {
    parsed = parseArgs({ allowPositionals: true, options: { host: { type: "string" }, port: { type: "string" } } });
  } catch (error) {
    throw new Failure(`${message(error)}\n${USAGE}`);
  }
  const { positionals: [command, ...paths], values: { host, port } } = parsed;
  if (command === "build" && paths.length === 2 && host === undefined && port === undefined) {
    return build(resolve(paths[0]), resolve(paths[1]));
  }
  if (command === "serve" && paths.length === 1 && host && /^\d+$/.test(port ?? "")) {
    return serve(resolve(paths[0]), host, Number(port));
  }
  throw new Failure(USAGE);
}

try {
  await main();
} catch (error) {
  console.error(error instanceof Failure ? error.message : error);
  if (process.argv[2] === "build") console.error("No list was written.");
  process.exitCode = 1;
}
