import { describe, expect, it } from "vitest";
import { COMPONENTS, parseTag, type ComponentId } from "../src/components";
import { pickCurrentRelease, type GitHubRelease } from "../src/github";

const ACCEPTED: Array<{ component: ComponentId; tag: string; version: string | null; train: string | null }> = [
  { component: "core", tag: "subc-core-v0.14.1", version: "0.14.1", train: null },
  { component: "aft", tag: "v1.2.3", version: "1.2.3", train: null },
  { component: "insula", tag: "v2.0.0", version: "2.0.0", train: null },
  { component: "claustrum", tag: "v0.1.0", version: "0.1.0", train: null },
  { component: "synapse", tag: "v3.1.4", version: "3.1.4", train: null },
  { component: "mc", tag: "ck-mc-v1.0.0-alpha0", version: "1.0.0-alpha0", train: null },
  { component: "mc", tag: "ck-mc-alpha.deadbeef", version: null, train: "deadbeef" },
  { component: "fusiform", tag: "v1.2.3", version: "1.2.3", train: null },
  { component: "astrocyte", tag: "v1.2.3", version: "1.2.3", train: null },
  { component: "striatum", tag: "v1.2.3", version: "1.2.3", train: null },
  { component: "broca", tag: "v1.2.3", version: "1.2.3", train: null },
  { component: "cingulate", tag: "v1.2.3", version: "1.2.3", train: null },
  { component: "entorhinal", tag: "v1.2.3", version: "1.2.3", train: null },
  { component: "cerebellum", tag: "v1.2.3", version: "1.2.3", train: null },
  { component: "alfonso-desktop", tag: "v1.2.3", version: "1.2.3", train: null },
  { component: "alfonso-desktop", tag: "v1.2.3-rc.1+build.2", version: "1.2.3-rc.1+build.2", train: null },
];

const REJECTED: Array<{ component: ComponentId; tag: string }> = [
  { component: "core", tag: "v0.14.1" },
  { component: "aft", tag: "aft-v1.2.3" },
  { component: "insula", tag: "insula-v2.0.0" },
  { component: "claustrum", tag: "claustrum-v0.1.0" },
  { component: "synapse", tag: "synapse-v3.1.4" },
  { component: "mc", tag: "ck-mc-beta.deadbeef" },
  // A release of the plugin in the same repository.
  { component: "mc", tag: "v0.49.171" },
  { component: "fusiform", tag: "fusiform-v1.2.3" },
  { component: "astrocyte", tag: "astrocyte-v1.2.3" },
  { component: "striatum", tag: "striatum-v1.2.3" },
  { component: "broca", tag: "broca-v1.2.3" },
  { component: "cingulate", tag: "cingulate-v1.2.3" },
  { component: "entorhinal", tag: "entorhinal-v1.2.3" },
  { component: "cerebellum", tag: "cerebellum-v1.2.3" },
  { component: "alfonso-desktop", tag: "alfonso-desktop-v1.2.3" },
  { component: "alfonso-desktop", tag: "vnext" },
  { component: "alfonso-desktop", tag: "v1.2.3-rc.01" },
];

describe("parseTag", () => {
  for (const row of ACCEPTED) {
    it(`accepts ${row.component} ${row.tag}`, () => {
      expect(parseTag(row.component, row.tag)).toEqual({ version: row.version, train: row.train });
    });
  }

  for (const row of REJECTED) {
    it(`rejects ${row.component} ${row.tag}`, () => {
      expect(parseTag(row.component, row.tag)).toBeNull();
    });
  }

  it("takes the train id after the last dot of a ck-mc-alpha tag", () => {
    expect(parseTag("mc", "ck-mc-alpha.abc.def")).toEqual({ version: null, train: "def" });
  });
});

describe("pickCurrentRelease", () => {
  const releases = (...tags: string[]) => tags.map((tag_name) => ({ tag_name, draft: tag_name.startsWith("candidate-") }) as GitHubRelease);
  const synapse = COMPONENTS.find((spec) => spec.id === "synapse")!;
  const pick = (...tags: string[]) => pickCurrentRelease(synapse, releases(...tags))?.tag_name ?? null;

  // GitHub gives the releases of one day in this order.
  it("takes the highest version, in whatever order GitHub gives them", () => {
    expect(pick("v0.1.0-alpha.9", "v0.1.0-alpha.8", "v0.1.0-alpha.11", "v0.1.0-alpha.10")).toBe("v0.1.0-alpha.11");
    expect(pick("v0.1.9", "v0.1.10", "v0.1.8")).toBe("v0.1.10");
    expect(pick("v0.1.0", "v0.2.0-alpha.1", "v0.1.0-alpha.9")).toBe("v0.2.0-alpha.1");
  });

  it("never takes a draft, and a tag without a version only when there is nothing else", () => {
    expect(pick("candidate-9f", "nightly", "v0.1.8")).toBe("v0.1.8");
    expect(pick("candidate-9f", "nightly")).toBe("nightly");
    expect(pick("candidate-9f")).toBeNull();
  });
});
