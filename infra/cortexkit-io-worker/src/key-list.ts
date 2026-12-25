import keyList from "./keys/cortexkit-keys.bin";

/**
 * SHA-256 of the file, which is also its ETag. The file is signed with CortexKit's
 * offline root key, and programs verify its exact bytes, so an edit or a newline at
 * its end would make every one of them refuse it.
 */
const ETAG = '"d6cf82d31191cde31e969f7f35c1c349fcb7834647a27d589f9dc7a7085690d6"';

/** CortexKit's signed list of signing keys. The same bytes stand on `models.cortexkit.io` and `rdv.cortexkit.io`. */
export function serveKeyList(request: Request): Response {
  const headers = {
    "content-type": "application/json",
    "cache-control": "public, max-age=60, must-revalidate",
    etag: ETAG,
  };
  if (request.headers.get("if-none-match") === ETAG) {
    return new Response(null, { status: 304, headers });
  }
  return new Response(keyList, { headers });
}
