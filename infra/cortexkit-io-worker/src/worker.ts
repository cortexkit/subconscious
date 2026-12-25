import { rebuildHealth, rebuildStatus, requestRebuild } from "./coordinator";
import type { Env } from "./env";
import { timingSafeEqualString } from "./hex";
import { verifyGitHubSignature } from "./hmac";
import { indexResponse } from "./index-response";
import { serveKeyList } from "./key-list";
import { isListHeld, KV_BUNDLE, KV_NEXT_BUNDLE, KV_REFUSALS, loadIndexBundle } from "./rebuild";
import privacy from "./pages/privacy.html";
import support from "./pages/support.html";
import terms from "./pages/terms.html";

export { RebuildCoordinator } from "./coordinator";

// Serves the canonical CortexKit install scripts at cortexkit.io/install.
// The scripts stay repo-canonical in cortexkit/subconscious; this worker
// proxies raw GitHub content so a script change needs no redeploy here.
const REPO_RAW = "https://raw.githubusercontent.com/cortexkit/subconscious/master/scripts/install";

const PATHS: Record<string, { file: string; type: string }> = {
  "/install": { file: "install.sh", type: "text/x-shellscript; charset=utf-8" },
  "/install/win": { file: "install.ps1", type: "text/plain; charset=utf-8" },
  "/install.ps1": { file: "install.ps1", type: "text/plain; charset=utf-8" },
};

// Apple, Google and our own apps link to these addresses, so they stay as they are.
const PAGES: Record<string, string> = { "/privacy": privacy, "/terms": terms, "/support": support };

const RELEASE_ACTIONS = new Set(["published", "edited", "deleted"]);

// Apple reads this file to let the Alfonso phone app use passkeys for
// cortexkit.io accounts. It must be served directly (no redirect) as JSON.
// The bytes are pinned: a change here changes which apps may sign in.
export const APPLE_APP_SITE_ASSOCIATION =
  '{"webcredentials":{"apps":["5R5846NBPW.io.cortexkit.alfonso"]}}';
// Android's counterpart: the signed Alfonso app may use passkeys of cortexkit.io.
// The fingerprint is that of the app's signing certificate, which is public.
const ANDROID_ASSET_LINKS =
  '[{"relation":["delegate_permission/common.get_login_creds"],"target":{"namespace":"android_app","package_name":"io.cortexkit.alfonso","sha256_cert_fingerprints":["34:2C:61:27:5F:6B:FA:E5:3C:85:72:01:4B:22:59:BE:EB:FF:B1:35:00:3C:EC:E9:F2:74:AC:6A:1C:67:3C:0D"]}}]';

export default {
  async fetch(request: Request, env: Env, ctx?: ExecutionContext): Promise<Response> {
    const url = new URL(request.url);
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
    if (path === "/releases/v1/health") {
      return serveHealth(request.method, env);
    }
    if (path === "/releases/v1/refusals.json" && request.method === "GET") {
      return serveRefusals(request, env);
    }
    if (path === "/releases/v1/reingest" && request.method === "POST") {
      return handleReingest(request, env, ctx);
    }
    if (path === "/releases/v1/status" && request.method === "GET") {
      return handleStatus(request, env);
    }
    if (path === "/webhooks/github" && request.method === "POST") {
      return handleWebhook(request, env, ctx);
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
    const page = PAGES[path];
    if (page) return servePage(request.method, page);

    return handleInstall(path);
  },

  async scheduled(_controller: ScheduledController, env: Env): Promise<void> {
    await requestRebuild(env, "cron");
  },
} satisfies ExportedHandler<Env>;

function servePage(method: string, html: string): Response {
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
  const upstream = await fetch(`${REPO_RAW}/${entry.file}`, {
    cf: { cacheTtl: 300, cacheEverything: true },
  });
  if (!upstream.ok) {
    // Fail loud rather than serving an empty script into a pipe-to-shell.
    return new Response(`install script temporarily unavailable (upstream ${upstream.status})\n`, { status: 503 });
  }
  return new Response(upstream.body, {
    status: 200,
    headers: { "content-type": entry.type, "cache-control": "public, max-age=300" },
  });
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

async function handleReingest(request: Request, env: Env, ctx?: ExecutionContext): Promise<Response> {
  if (!adminAuthorized(request, env)) {
    return new Response("unauthorized\n", { status: 401 });
  }
  await queueRebuild(ctx, env, "admin", true);
  return queuedResponse();
}

async function handleStatus(request: Request, env: Env): Promise<Response> {
  if (!adminAuthorized(request, env)) {
    return new Response("unauthorized\n", { status: 401 });
  }
  return Response.json(await rebuildStatus(env));
}

async function handleWebhook(request: Request, env: Env, ctx?: ExecutionContext): Promise<Response> {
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
  let payload: { action?: string };
  try {
    payload = JSON.parse(new TextDecoder().decode(raw)) as { action?: string };
  } catch {
    return new Response("invalid json\n", { status: 400 });
  }
  if (!RELEASE_ACTIONS.has(payload.action ?? "")) {
    return new Response(null, { status: 204 });
  }
  await queueRebuild(ctx, env, `release:${payload.action}`);
  return queuedResponse();
}

async function queueRebuild(
  ctx: ExecutionContext | undefined,
  env: Env,
  reason: string,
  immediate = false,
): Promise<void> {
  const queued = requestRebuild(env, reason, immediate).catch((error: unknown) => {
    const message = error instanceof Error ? error.message : "unknown error";
    console.error(`rebuild coordinator queue failed: ${message}`);
  });
  if (ctx) {
    ctx.waitUntil(queued);
    return;
  }
  await queued;
}

function queuedResponse(): Response {
  return new Response('{"queued":true}', {
    status: 202,
    headers: { "content-type": "application/json" },
  });
}

function adminAuthorized(request: Request, env: Env): boolean {
  if (!env.ADMIN_TOKEN) return false;
  const header = request.headers.get("Authorization");
  if (!header) return false;
  const match = /^Bearer\s+(\S+)$/i.exec(header);
  if (!match) return false;
  return timingSafeEqualString(match[1], env.ADMIN_TOKEN);
}
