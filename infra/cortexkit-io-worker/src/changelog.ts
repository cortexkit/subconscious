import { canonicalize } from "./canonicalize";
import { parseTag, type ComponentSpec } from "./components";
import type { GitHubRelease } from "./github";
import { compareSemVer, parseSemVer } from "./semver";

const MAX_FILE_BYTES = 256 * 1024;
const MAX_NOTES_BYTES = 16 * 1024;
const MAX_CORE = "18446744073709551615";
const NON_PLAIN = /[\u0000-\u0008\u000b-\u001f\u007f-\u009f\u061c\u200e\u200f\u2028-\u202e\u2066-\u2069]/g;
const WHAT_IS_NEW = /^what['’]s new$/i;
const TAIL = /^(the files|files|download|install|upgrading|if you go back|before you go back|going back|checksums|full changelog)/i;
const encoder = new TextEncoder();

interface Heading { at: number; end: number; level: number; text: string }
interface Notes { notes: string; truncated?: true }

function fenceAfter(line: string, open: string | undefined): string | undefined {
  const match = /^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line);
  if (!match) return open;
  const [, marker, tail] = match;
  if (open) return marker.startsWith(open) && /^[ \t]*$/.test(tail) ? undefined : open;
  return marker.startsWith("`") && tail.includes("`") ? undefined : marker;
}

function headings(lines: string[]): Heading[] {
  const found: Heading[] = [];
  let open: string | undefined;
  let paragraph: number | undefined;
  for (const [at, line] of lines.entries()) {
    const wasOpen = open;
    open = fenceAfter(line, open);
    if (wasOpen || open) {
      paragraph = undefined;
      continue;
    }
    const atx = /^ {0,3}(#{1,6})(?=[ \t]|$)(.*)$/.exec(line);
    const setext = /^ {0,3}(=+|-+)[ \t]*$/.exec(line);
    if (atx) {
      found.push({ at, end: at + 1, level: atx[1].length, text: atx[2].replace(/[ \t]+#+[ \t]*$/, "").trim() });
      paragraph = undefined;
    } else if (setext && paragraph !== undefined) {
      const text = lines.slice(paragraph, at).map((part) => part.trim()).join(" ");
      found.push({ at: paragraph, end: at + 1, level: setext[1][0] === "=" ? 1 : 2, text });
      paragraph = undefined;
    } else if (!line.trim() || /^(?: {4}| {0,3}(?:\t|>|[*+-][ \t]|\d+[.)][ \t]|<))/.test(line)) {
      paragraph = undefined;
    } else {
      paragraph ??= at;
    }
  }
  return found;
}

function outsideBlankLines(lines: string[]): string[] {
  let start = 0;
  let end = lines.length;
  while (start < end && !lines[start].trim()) start++;
  while (end > start && !lines[end - 1].trim()) end--;
  return lines.slice(start, end);
}

function clean(lines: string[]): string {
  const trimmed = outsideBlankLines(lines);
  if (/^\s*\*\*Full Changelog\*\*:/i.test(trimmed.at(-1) ?? "")) trimmed.pop();
  return outsideBlankLines(trimmed.map((line) => line.replace(NON_PLAIN, ""))).join("\n");
}

/** Preserve release prose and Markdown; omit instructions and download lists. */
export function extractNotes(body: string): Notes {
  const lines = body.replace(/\r\n?/g, "\n").split("\n");
  const titles = headings(lines);
  let start = titles[0]?.at === 0 && titles[0].level === 1 ? titles[0].end : 0;
  const first = titles.findIndex((heading) => heading.at >= start && WHAT_IS_NEW.test(heading.text));
  if (first !== -1) {
    start = titles[first].end;
    for (const heading of titles.slice(first + 1)) {
      if (!WHAT_IS_NEW.test(heading.text) || lines.slice(start, heading.at).some((line) => line.trim())) break;
      start = heading.end;
    }
  }
  const remaining = titles.filter((heading) => heading.at >= start);
  const tail = remaining.find((heading) => TAIL.test(heading.text));
  let notes = clean(lines.slice(start, tail?.at));
  if (!notes && tail) {
    // Some releases start with upgrade instructions and put the changes after them.
    const kept: string[] = [];
    let cursor = start;
    for (const [index, heading] of remaining.entries()) {
      if (heading.at < cursor || !TAIL.test(heading.text)) continue;
      kept.push(...lines.slice(cursor, heading.at));
      cursor = remaining.slice(index + 1).find((next) => next.level <= heading.level)?.at ?? lines.length;
    }
    kept.push(...lines.slice(cursor));
    notes = clean(kept);
  }
  const bytes = encoder.encode(notes);
  if (bytes.length <= MAX_NOTES_BYTES) return { notes };
  const end = bytes.lastIndexOf(10, MAX_NOTES_BYTES);
  const prefix = end < 0 ? "" : new TextDecoder().decode(bytes.subarray(0, end));
  const open = prefix.split("\n").reduce<string | undefined>((marker, line) => fenceAfter(line, marker), undefined);
  return { notes: open ? `${prefix}\n${open}` : prefix, truncated: true };
}

function versionOf(spec: ComponentSpec, release: GitHubRelease) {
  const version = parseTag(spec.id, release.tag_name)?.version;
  if (!version) return null;
  const parsed = parseSemVer(version);
  if (!parsed || parsed.core.some((n) => n.length > MAX_CORE.length ||
    (n.length === MAX_CORE.length && n > MAX_CORE))) return null;
  return { version: version.split("+", 1)[0], parsed };
}

export function makeNotes(spec: ComponentSpec, current: GitHubRelease, releases: GitHubRelease[]) {
  const newest = versionOf(spec, current);
  if (!newest) return;
  const candidates = [];
  for (const release of releases) {
    // A part that is listed as an alpha has alphas as its history. For any other part they were never listed.
    if (release.draft || (release.prerelease && !current.prerelease) || !release.published_at ||
      (spec.withheldReleases && Object.hasOwn(spec.withheldReleases, release.tag_name))) continue;
    const tag = versionOf(spec, release);
    if (!tag || (release !== current && compareSemVer(tag.parsed, newest.parsed) >= 0)) continue;
    candidates.push({ ...tag, release, published_at: release.published_at });
  }
  candidates.sort((a, b) => compareSemVer(b.parsed, a.parsed) ||
    (a.release.tag_name < b.release.tag_name ? -1 : a.release.tag_name === b.release.tag_name ? 0 : 1));
  const versions = [];
  const seen = new Set<string>();
  for (const { version, release, published_at } of candidates) {
    if (seen.has(version)) continue;
    seen.add(version);
    const extracted = extractNotes(typeof release.body === "string" ? release.body : "");
    if (extracted.notes) versions.push({ version, published_at, ...extracted });
    if (seen.size === 10) break;
  }

  while (versions.length) {
    const bytes = encoder.encode(canonicalize({ schema: 1, component: spec.id, versions }));
    if (bytes.length <= MAX_FILE_BYTES) return new Uint8Array(bytes);
    versions.pop();
  }
}
