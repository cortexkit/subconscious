export type StoreFormats = Record<string, number>;
export type NamedFormats = Record<string, number>;

export function validStores(value: unknown, manifestJson: string): value is StoreFormats {
  return validFormatMap(value, manifestJson, "stores", (path) =>
    !/[\\:]/.test(path) && path.split("/").every((part) => part !== "" && part !== "." && part !== "..")
  );
}

export function validFormats(value: unknown, manifestJson: string): value is NamedFormats {
  return validFormatMap(value, manifestJson, "formats", (name) =>
    /^[a-z0-9][a-z0-9._-]{0,63}$/.exec(name)?.[0] === name
  );
}

function validFormatMap(
  value: unknown, manifestJson: string, field: "stores" | "formats", validKey: (key: string) => boolean,
): boolean {
  return value !== null && typeof value === "object" && !Array.isArray(value) &&
    Object.entries(value).every(([key, format]) => validKey(key) &&
      Number.isInteger(format) && format >= 1 && format <= 2_147_483_647
    ) && !hasDuplicateKeys(manifestJson, field);
}

// JSON.parse already checked the syntax, but collapses duplicate object keys.
// Scan the original tokens for direct keys of the declaration, decoding escapes
// so two spellings of the same key count as a duplicate.
function hasDuplicateKeys(json: string, field: string): boolean {
  const tokens = /("(?:[^"\\]|\\.)*")\s*(:)?|[{}\[\]]/g;
  let depth = 0;
  let keys: Set<string> | undefined;
  for (const token of json.matchAll(tokens)) {
    switch (token[0]) {
      case "{": case "[":
        depth++;
        break;
      case "}": case "]":
        if (depth === 2) keys = undefined;
        depth--;
        break;
      default:
        if (!token[2]) break;
        if (depth === 1 && JSON.parse(token[1]) === field &&
            json.slice(token.index! + token[0].length).trimStart().startsWith("{")) {
          keys = new Set();
        } else if (depth === 2 && keys) {
          const key = JSON.parse(token[1]) as string;
          if (keys.has(key)) return true;
          keys.add(key);
        }
    }
  }
  return false;
}
