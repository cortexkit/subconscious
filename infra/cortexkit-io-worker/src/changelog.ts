import { sha256Hex } from "./assets";
import type { ChangelogAsset } from "./components";
import type { Env, FetchFn } from "./env";
import type { FileCopies } from "./files";
import { githubDownload, type GitHubAsset } from "./github";
import { compareSemVer, parseSemVer } from "./semver";

export const CHANGELOG_NAME = "CHANGELOG.md";
const MAX_BYTES = 32 * 1024;
const MAX_CORE = "18446744073709551615";
const NON_PLAIN = /[\u0000-\u001f\u007f-\u009f\u061c\u200e\u200f\u2028-\u202e\u2066-\u2069]|\]\(|!\[|<[a-zA-Z/!]|https?:\/\//i;

export class ChangelogError extends Error {
  constructor(reason: string, line?: number) {
    super(`changelog_${reason}${line === undefined ? "" : `:${line}`}`);
  }
}

export function parseChangelog(bytes: Uint8Array, expected: string | null) {
  if (bytes.length > MAX_BYTES) throw new ChangelogError("too_large");
  let text: string;
  try {
    text = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes);
  } catch {
    throw new ChangelogError("encoding");
  }
  if (!text || text.startsWith("\ufeff") || text.includes("\r")) throw new ChangelogError("encoding");
  const lines = (text.endsWith("\n") ? text.slice(0, -1) : text).split("\n");
  const sections: { version: string; changes: string[] }[] = [];
  let previous: ReturnType<typeof parseSemVer> = null;
  let heading = 0;
  for (const [i, line] of lines.entries()) {
    const fail = (reason: string): never => { throw new ChangelogError(reason, i + 1); };
    const section = sections.at(-1);
    if (line.startsWith("## ")) {
      if (section?.changes.length === 0) fail("entry");
      const version = line.slice(3);
      const parsed = parseSemVer(version) ?? fail("heading");
      if (version.includes("+") || parsed.core.some((n) => n.length > MAX_CORE.length ||
          (n.length === MAX_CORE.length && n > MAX_CORE))) fail("heading");
      if (!previous && version !== expected) fail("version_mismatch");
      if (previous && compareSemVer(parsed, previous) >= 0) fail("order");
      sections.push({ version, changes: [] });
      previous = parsed;
      heading = i + 1;
    } else {
      const { changes } = section ?? fail("preamble");
      if (!line && changes.length > 0 && lines[i + 1]?.startsWith("## ")) continue;
      if (!line.startsWith("- ")) fail("entry");
      if (changes.length === 10) fail("too_many_entries");
      const entry = line.slice(2);
      if (!entry || entry.startsWith(" ") || entry.endsWith(" ") || [...entry].length > 200) fail("entry");
      if (NON_PLAIN.test(entry)) fail("text_not_plain");
      changes.push(entry);
    }
  }
  if (sections.at(-1)?.changes.length === 0) throw new ChangelogError("entry", heading);
  return sections;
}

async function readNotes(response: Response): Promise<Uint8Array<ArrayBuffer>> {
  if (!response.ok || !response.body) {
    void response.body?.cancel().catch(() => {});
    throw new ChangelogError(`download_${response.status}`);
  }
  const reader = response.body.getReader();
  const bytes = new Uint8Array(MAX_BYTES);
  let size = 0;
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) return bytes.subarray(0, size);
      if (size + value.length > MAX_BYTES) throw new ChangelogError("too_large");
      bytes.set(value, size);
      size += value.length;
    }
  } finally {
    void reader.cancel().catch(() => {});
  }
}

/** Use a separate deadline: an optional file must not spend the release's retry budget. */
export async function fetchChangelog(
  env: Env, fetchFn: FetchFn, asset: GitHubAsset, version: string | null,
  copies: FileCopies | null, deadline: number,
): Promise<ChangelogAsset> {
  if (asset.size > MAX_BYTES) throw new ChangelogError("too_large");
  const remaining = deadline - Date.now();
  if (remaining <= 0) throw new ChangelogError("timeout");
  const controller = new AbortController();
  let timer: ReturnType<typeof setTimeout> | null = null;
  const expired = new Promise<never>((_, reject) => {
    timer = setTimeout(() => {
      reject(new ChangelogError("timeout"));
      controller.abort();
    }, remaining);
  });
  const download = async () => {
    const response = await githubDownload(env, (input, init) =>
      fetchFn(input, { ...init, signal: controller.signal }), asset.browser_download_url);
    const bytes = await readNotes(response);
    parseChangelog(bytes, version);
    const entry = { url: asset.browser_download_url, sha256: await sha256Hex(bytes), bytes: bytes.length };
    return await copies?.keepChangelog(entry, bytes) ?? entry;
  };
  try {
    return await Promise.race([download(), expired]);
  } finally {
    clearTimeout(timer);
  }
}
