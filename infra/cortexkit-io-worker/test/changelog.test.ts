import { describe, expect, it } from "vitest";
import recorded from "../../../vectors/updates-v1/notes-from-releases.json";
import { extractNotes, makeNotes } from "../src/changelog";
import type { ComponentSpec } from "../src/components";
import type { GitHubRelease } from "../src/github";

const MAX_NOTES_BYTES = 16 * 1024;
const PUBLISHED = "2026-12-30T12:15:00Z";
const release = (tag_name: string, extra?: Partial<GitHubRelease>): GitHubRelease => ({
  tag_name, draft: false, prerelease: false, created_at: PUBLISHED, published_at: PUBLISHED,
  body: `- Notes for ${tag_name}.`, assets: [], ...extra,
});

describe("extract notes from releases", () => {
  it.each(recorded)("$name", ({ body, notes, truncated }) => {
    expect(extractNotes(body)).toEqual(truncated ? { notes, truncated } : { notes });
  });

  it.each(["The files", "Files", "Download", "Install", "Upgrading", "If you go back",
    "Before you go back", "Going back", "Checksums", "Full changelog"])("stops at a heading beginning with %s", (prefix) => {
    expect(extractNotes(`## What's new\n- A fix.\n\n###### ${prefix.toUpperCase()} for this release\nDetails.`))
      .toEqual({ notes: "- A fix." });
  });

  it("keeps exactly 16 KiB, but cuts an overflowing UTF-8 line rather than splitting a character", () => {
    const exactly = "😀".repeat(MAX_NOTES_BYTES / 4);
    expect(extractNotes(exactly)).toEqual({ notes: exactly });
    const before = "é".repeat(8191);
    expect(extractNotes(`${before}\n日本語`)).toEqual({ notes: before, truncated: true });
    expect(extractNotes(`${exactly}a`)).toEqual({ notes: "", truncated: true });
  });

  it("closes the fence that is open at the cut, not an earlier or shorter marker", () => {
    const before = `~~~sh\nls\n~~~\n  \`\`\`\`text\n\`\`\`\n${"a".repeat(16_352)}`;
    const bytes = new TextEncoder().encode(before).length;
    const atLimit = before + "a".repeat(MAX_NOTES_BYTES - bytes);
    expect(extractNotes(`${atLimit}\nInterrupted example.\n\`\`\`\``))
      .toEqual({ notes: `${atLimit}\n\`\`\`\``, truncated: true });
    expect(extractNotes(`~~~\nshort\n~~~\n${"x".repeat(MAX_NOTES_BYTES)}`))
      .toEqual({ notes: "~~~\nshort\n~~~", truncated: true });
  });
});

describe("notes files from the release list", () => {
  it("uses only eligible releases in the listed tag family and orders older versions by SemVer", () => {
    const spec = { id: "mc", repository: "cortexkit/magic-context", resolve: "newest-ck-mc",
      withheldReleases: { "ck-mc-v1.9.9": "not listed" } } satisfies ComponentSpec;
    const current = release("ck-mc-v2.0.0");
    const list = [current, release("v1.99.0"), release("ck-mc-alpha.abcdef"), release("ck-mc-v2.0.1"),
      release("ck-mc-v1.9.9"), release("ck-mc-v1.9.8", { draft: true }),
      release("ck-mc-v1.9.7", { prerelease: true }), release("ck-mc-v1.9.6", { published_at: null }),
      release("ck-mc-v1.9.5", { body: "# Empty" }), release("ck-mc-v1.0.2"), release("ck-mc-v1.0.10"),
      release("ck-mc-v01.0.0"), release("ck-mc-v1.18446744073709551616.0"),
    ];
    const bytes = makeNotes(spec, current, list)!;
    expect(makeNotes(spec, current, list.toReversed())).toEqual(bytes);
    expect(JSON.parse(new TextDecoder().decode(bytes))).toEqual({ schema: 1, component: "mc", versions: [
      { version: "2.0.0", published_at: PUBLISHED, notes: "- Notes for ck-mc-v2.0.0." },
      { version: "1.0.10", published_at: PUBLISHED, notes: "- Notes for ck-mc-v1.0.10." },
      { version: "1.0.2", published_at: PUBLISHED, notes: "- Notes for ck-mc-v1.0.2." },
    ] });
  });

  it("tells the history of a part that is listed as an alpha", () => {
    const spec = { id: "synapse", repository: "cortexkit/synapse", resolve: "latest-non-draft" } satisfies ComponentSpec;
    const alpha = (n: number) => release(`v0.1.0-alpha.${n}`, { prerelease: true });
    const versions = (current: GitHubRelease, list: GitHubRelease[]) =>
      JSON.parse(new TextDecoder().decode(makeNotes(spec, current, list)!)).versions.map((v: { version: string }) => v.version);
    const list = [alpha(5), alpha(6), alpha(7), release("v0.0.9")];
    expect(versions(list[1], list)).toEqual(["0.1.0-alpha.6", "0.1.0-alpha.5", "0.0.9"]);
    expect(versions(list[3], list)).toEqual(["0.0.9"]);
  });

  it("caps the history at ten and drops oldest versions when escaped JSON would exceed 256 KiB", () => {
    const spec = { id: "core", repository: "cortexkit/subconscious", resolve: "latest-non-draft" } satisfies ComponentSpec;
    const list = (body: string) => Array.from({ length: 12 }, (_, i) => release(`subc-core-v1.0.${12 - i}`, { body }));
    const versions = (body: string) => {
      const releases = list(body);
      const bytes = makeNotes(spec, releases[0], releases)!;
      expect(bytes.length).toBeLessThanOrEqual(256 * 1024);
      return JSON.parse(new TextDecoder().decode(bytes)).versions.map(({ version }: { version: string }) => version);
    };
    expect(versions("- A fix.")).toEqual(Array.from({ length: 10 }, (_, n) => `1.0.${12 - n}`));
    expect(versions('"'.repeat(MAX_NOTES_BYTES))).toEqual(Array.from({ length: 7 }, (_, n) => `1.0.${12 - n}`));
  });
});
