import type { IndexBundle } from "./rebuild";

/**
 * The signed list, or its signature alone. The candidate list is served through
 * this function too, so a computer under test gets the headers it will get from
 * the public address.
 */
export function indexResponse(bundle: IndexBundle, view: "json" | "sig"): Response {
  if (view === "sig") {
    return new Response(bundle.sig, {
      status: 200,
      headers: {
        "content-type": "text/plain",
        "cache-control": "public, max-age=60",
      },
    });
  }
  return new Response(bundle.body, {
    status: 200,
    headers: {
      "content-type": "application/json",
      "cache-control": "public, max-age=60",
      "X-CortexKit-Signature-Ed25519": bundle.sig,
    },
  });
}
