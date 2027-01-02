import { rebuildHealth, rebuildStatus, requestRebuild } from "./coordinator";
import type { Env } from "./env";
import { timingSafeEqualString } from "./hex";
import { verifyGitHubSignature } from "./hmac";
import { indexResponse } from "./index-response";
import { DOWNLOAD_PATH, FILES_PATH, serveDownload, serveFile } from "./files";
import { serveKeyList } from "./key-list";
import { isListHeld, KV_BUNDLE, KV_NEXT_BUNDLE, KV_REFUSALS, loadIndexBundle } from "./rebuild";
import add from "./pages/add.html";
import extensionDemo from "./pages/extension-demo.html";
import privacy from "./pages/privacy.html";
import support from "./pages/support.html";
import terms from "./pages/terms.html";
import installSh from "../../../scripts/install/install.sh";
import installPs1 from "../../../scripts/install/install.ps1";

export { RebuildCoordinator } from "./coordinator";

// Serves the canonical CortexKit install scripts at cortexkit.io/install.
// The scripts stay repo-canonical in cortexkit/subconscious; this worker
// proxies raw GitHub content so a script change needs no redeploy here.
const REPO_RAW = "https://raw.githubusercontent.com/cortexkit/subconscious/master/scripts/install";

// `copy` is the script as it was when this worker was deployed. An install must
// not fail because GitHub has a bad minute.
const WINDOWS = { file: "install.ps1", type: "text/plain; charset=utf-8", copy: installPs1 };
const PATHS: Record<string, { file: string; type: string; copy: string }> = {
  "/install": { file: "install.sh", type: "text/x-shellscript; charset=utf-8", copy: installSh },
  "/install/win": WINDOWS,
  "/install.ps1": WINDOWS,
};

// Apple, Google and our own apps link to these addresses, so they stay as they are.
const PAGES: Record<string, string> = {
  "/privacy": privacy,
  "/terms": terms,
  "/support": support,
  // The address in the code that a new computer shows. What stands behind its `#` is a secret for the apps. A browser
  // comes here only without the app, and the page has no script that could read it.
  "/add": add,
};

// The demo of the Chrome extension works on this page. The extension accepts it only at
// exactly this address and unchanged. The hash stands for the page's one script.
const EXTENSION_DEMO = "/extension-demo";
export const EXTENSION_DEMO_SCRIPT = "sha256-RVun1ppr9MXyQ73VNHkISwNPMvo72XSFwicolqZRVJw=";

// A button on the Catalog's website leads to this address, because a phone opens the app only for a link to another site
// than the one that it shows. Without the app, the browser goes back to the package's page there.
const CATALOG_PACKAGE = /^\/catalog\/(@[a-z0-9-]+\/[a-z0-9-]+)$/;
const CATALOG_SITE = "https://catalog.cortexkit.io/";

const RELEASE_ACTIONS = new Set(["published", "edited", "deleted"]);

// Apple reads this file to let the Alfonso phone app use passkeys for
// cortexkit.io accounts, and open the address in a new computer's code and the Catalog's package addresses. It must be
// served directly (no redirect) as JSON.
// The first entry that matches counts, and a star stands for slashes, too. So the longer address is excluded first.
// The bytes are pinned: a change here changes which apps may sign in.
export const APPLE_APP_SITE_ASSOCIATION =
  '{"applinks":{"details":[{"appIDs":["5R5846NBPW.io.cortexkit.alfonso"],"components":[{"/":"/add"},{"/":"/catalog/@*/*/*","exclude":true},{"/":"/catalog/@*/*"}]}]},"webcredentials":{"apps":["5R5846NBPW.io.cortexkit.alfonso"]}}';
// Android's counterpart: the signed Alfonso app may use passkeys of cortexkit.io and open its addresses. Which of them
// it takes stands in the app.
// The fingerprint is that of the app's signing certificate, which is public.
const ANDROID_ASSET_LINKS =
  '[{"relation":["delegate_permission/common.get_login_creds","delegate_permission/common.handle_all_urls"],"target":{"namespace":"android_app","package_name":"io.cortexkit.alfonso","sha256_cert_fingerprints":["34:2C:61:27:5F:6B:FA:E5:3C:85:72:01:4B:22:59:BE:EB:FF:B1:35:00:3C:EC:E9:F2:74:AC:6A:1C:67:3C:0D"]}}]';

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    if (url.hostname === "www.cortexkit.io") {
      url.hostname = "cortexkit.io";
      return Response.redirect(url.href, 301);
    }
    const path = url.pathname.replace(/\/$/, "");

    if (path === "/releases/v1/index.json" && request.method === "GET") {
      return serveIndex(env, "json");
    }
    if (path === "/releases/v1/index.json.sig" && request.method === "GET") {
      return serveIndex(env, "sig");
    }
    // Only while the public list is held, so that an old next list isn't offered later.
    if (isListHeld(env) && request.method === "GET") {
      if (path === "/releases/v1/next/index.json") return serveIndex(env, "json", KV_NEXT_BUNDLE);
      if (path === "/releases/v1/next/index.json.sig") return serveIndex(env, "sig", KV_NEXT_BUNDLE);
    }
    if (path.startsWith(FILES_PATH)) return serveFile(request, env, path);
    if (url.pathname.startsWith(DOWNLOAD_PATH)) return serveDownload(request, env, url.pathname);
    if (path === "/releases/v1/health") {
      return serveHealth(request.method, env);
    }
    if (path === "/releases/v1/refusals.json" && request.method === "GET") {
      return serveRefusals(request, env);
    }
    if (path === "/releases/v1/reingest" && request.method === "POST") {
      return handleReingest(request, env);
    }
    if (path === "/releases/v1/status" && request.method === "GET") {
      return handleStatus(request, env);
    }
    if (path === "/webhooks/github" && request.method === "POST") {
      return handleWebhook(request, env);
    }
    if (path === "/.well-known/apple-app-site-association" && request.method === "GET") {
      return new Response(APPLE_APP_SITE_ASSOCIATION, {
        headers: { "content-type": "application/json", "cache-control": "public, max-age=300" },
      });
    }
    if (path === "/.well-known/assetlinks.json" && request.method === "GET") {
      return new Response(ANDROID_ASSET_LINKS, {
        headers: { "content-type": "application/json", "cache-control": "public, max-age=300" },
      });
    }

    if (path === "/.well-known/cortexkit-keys.json" && request.method === "GET") {
      return serveKeyList(request);
    }
    if (path === EXTENSION_DEMO) {
      return servePage(request.method, extensionDemo, {
        "content-security-policy": `default-src 'none'; style-src 'unsafe-inline'; script-src '${EXTENSION_DEMO_SCRIPT}'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'`,
        "x-robots-tag": "noindex",
      });
    }
    const catalogPackage = CATALOG_PACKAGE.exec(path)?.[1];
    if (catalogPackage && (request.method === "GET" || request.method === "HEAD")) {
      return new Response(null, {
        status: 302,
        headers: { location: CATALOG_SITE + catalogPackage, "cache-control": "public, max-age=300" },
      });
    }
    const page = PAGES[path];
    if (page) return servePage(request.method, page);

    return handleInstall(path);
  },

  async scheduled(_controller: ScheduledController, env: Env): Promise<void> {
    await requestRebuild(env, "cron");
  },
} satisfies ExportedHandler<Env>;

function servePage(method: string, html: string, more: Record<string, string> = {}): Response {
  if (method !== "GET" && method !== "HEAD") {
    return new Response("method not allowed\n", { status: 405, headers: { allow: "GET, HEAD" } });
  }
  return new Response(method === "HEAD" ? null : html, {
    headers: {
      "content-type": "text/html; charset=utf-8",
      "cache-control": "public, max-age=300",
      // The pages load nothing and run nothing.
      "content-security-policy": "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'",
      "x-content-type-options": "nosniff",
      ...more,
    },
  });
}

async function handleInstall(path: string): Promise<Response> {
  if (path === "") {
    return new Response(
      "CortexKit installer\n\n  macOS/Linux:  curl -fsSL https://cortexkit.io/install | bash\n  Windows:      irm https://cortexkit.io/install/win | iex\n",
      { headers: { "content-type": "text/plain; charset=utf-8" } },
    );
  }
  const entry = PATHS[path];
  if (!entry) {
    return new Response("not found; use /install (sh) or /install/win (PowerShell)\n", { status: 404 });
  }
  const current = await currentScript(entry.file);
  return new Response(current ?? entry.copy, {
    headers: {
      "content-type": entry.type,
      // The copy may be older, so it isn't kept once GitHub answers again.
      "cache-control": current === null ? "no-store" : "public, max-age=300",
    },
  });
}

/** The script on master, or null if GitHub doesn't give it out in time. */
async function currentScript(file: string): Promise<string | null> {
  try {
    const upstream = await fetch(`${REPO_RAW}/${file}`, {
      cf: { cacheTtlByStatus: { "200-299": 300, "300-599": 0 }, cacheEverything: true },
      signal: AbortSignal.timeout(5_000),
    });
    const script = upstream.ok ? await upstream.text() : "";
    return script.trim() === "" ? null : script;
  } catch {
    return null;
  }
}

async function serveIndex(
  env: Env,
  view: "json" | "sig",
  key: typeof KV_BUNDLE | typeof KV_NEXT_BUNDLE = KV_BUNDLE,
): Promise<Response> {
  const loaded = await loadIndexBundle(env, key);
  if (!loaded.ok && loaded.reason === "missing") {
    return new Response(JSON.stringify({ error: "index_not_built" }), {
      status: 404,
      headers: { "content-type": "application/json" },
    });
  }
  if (!loaded.ok) {
    // Never serve an index body whose signature does not verify; a torn or
    // corrupted KV value must fail closed rather than look like a current release.
    return new Response(JSON.stringify({ error: "index_inconsistent" }), {
      status: 503,
      headers: { "content-type": "application/json" },
    });
  }
  return indexResponse(loaded, view);
}

async function serveHealth(method: string, env: Env): Promise<Response> {
  if (method !== "GET" && method !== "HEAD") {
    return Response.json({ error: "method_not_allowed" }, { status: 405, headers: { allow: "GET, HEAD" } });
  }

  try {
    const snapshot = await rebuildHealth(env);
    if (snapshot.ok) {
      return new Response(method === "HEAD" ? null : snapshot.body, {
        headers: { "content-type": "application/json", "cache-control": "public, max-age=60" },
      });
    }
  } catch {
    // Coordinator exceptions are not part of the public response.
  }
  return new Response(method === "HEAD" ? null : '{"error":"health_unavailable"}', {
    status: 503,
    headers: { "content-type": "application/json", "cache-control": "no-store" },
  });
}

async function serveRefusals(request: Request, env: Env): Promise<Response> {
  if (!adminAuthorized(request, env)) {
    return new Response("unauthorized\n", { status: 401 });
  }
  const body = (await env.RELEASE_INDEX.get(KV_REFUSALS)) ?? "[]";
  return new Response(body, {
    status: 200,
    headers: { "content-type": "application/json" },
  });
}

async function handleReingest(request: Request, env: Env): Promise<Response> {
  if (!adminAuthorized(request, env)) {
    return new Response("unauthorized\n", { status: 401 });
  }
  return queueRebuild(env, "admin", true);
}

async function handleStatus(request: Request, env: Env): Promise<Response> {
  if (!adminAuthorized(request, env)) {
    return new Response("unauthorized\n", { status: 401 });
  }
  return Response.json(await rebuildStatus(env));
}

async function handleWebhook(request: Request, env: Env): Promise<Response> {
  const raw = await request.arrayBuffer();
  const ok = await verifyGitHubSignature(
    env.GITHUB_WEBHOOK_SECRET,
    raw,
    request.headers.get("X-Hub-Signature-256"),
  );
  if (!ok) {
    return new Response("unauthorized\n", { status: 401 });
  }
  const event = request.headers.get("X-GitHub-Event") ?? "";
  if (event !== "release") {
    return new Response(null, { status: 204 });
  }
  let payload: { action?: string; release?: { draft?: boolean } };
  try {
    payload = JSON.parse(new TextDecoder().decode(raw)) as typeof payload;
  } catch {
    return new Response("invalid json\n", { status: 400 });
  }
  // The list never names a draft, and publishing one sends an event of its own.
  if (!RELEASE_ACTIONS.has(payload.action ?? "") || payload.release?.draft === true) {
    return new Response(null, { status: 204 });
  }
  return queueRebuild(env, `release:${payload.action}`);
}

/** Answers once the coordinator has stored the request; the rebuild itself runs later. */
async function queueRebuild(env: Env, reason: string, immediate = false): Promise<Response> {
  let queued = true;
  try {
    await requestRebuild(env, reason, immediate);
  } catch (error) {
    queued = false;
    const message = error instanceof Error ? error.message : "unknown error";
    console.error(`rebuild coordinator queue failed: ${message}`);
  }
  return Response.json({ queued }, { status: queued ? 202 : 503 });
}

function adminAuthorized(request: Request, env: Env): boolean {
  if (!env.ADMIN_TOKEN) return false;
  const header = request.headers.get("Authorization");
  if (!header) return false;
  const match = /^Bearer\s+(\S+)$/i.exec(header);
  if (!match) return false;
  return timingSafeEqualString(match[1], env.ADMIN_TOKEN);
}
