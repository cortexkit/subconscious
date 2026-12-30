import { describe, expect, it } from "vitest";
import recorded from "../../../vectors/updates-v1/changelog-parse.json";
import { ChangelogError, parseChangelog } from "../src/changelog";

const utf8 = new TextEncoder();
type Text = string | { repeat: string; count: number };
const text = (value: Text) => typeof value === "string" ? value : value.repeat.repeat(value.count);

describe("release changelog parser", () => {
  for (const test of recorded.parse) {
    it(test.name, () => {
      const parts = typeof test.input === "string" ? [test.input] : test.input;
      const bytes = Uint8Array.from(parts.flatMap((part) =>
        typeof part === "object" && "hex" in part && part.hex
          ? (part.hex.match(/../g) ?? []).map((byte) => Number.parseInt(byte, 16))
          : [...utf8.encode(text(part as Text))]));
      if (test.input_bytes) expect(bytes.length).toBe(test.input_bytes);
      if (test.refusal) {
        const { reason, field } = test.refusal;
        expect(() => parseChangelog(bytes, "1.0.3")).toThrow(new ChangelogError(reason, field ? Number(field) : undefined));
      } else {
        expect(parseChangelog(bytes, "1.0.3")).toEqual(test.sections!.map(({ version, changes }) => ({
          version,
          changes: Array.isArray(changes) ? changes.map(text) : Array(changes.count).fill(changes.repeat_items),
        })));
      }
    });
  }
});
