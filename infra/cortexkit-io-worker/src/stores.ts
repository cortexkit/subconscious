export type StoreFormats = Record<string, number>;

export function validStores(value: unknown, manifestJson: string): value is StoreFormats {
  return value !== null && typeof value === "object" && !Array.isArray(value) &&
    Object.entries(value).every(([path, format]) =>
      !/[\\:]/.test(path) && path.split("/").every((part) => part !== "" && part !== "." && part !== "..") &&
      Number.isInteger(format) && format >= 1 && format <= 2_147_483_647
    ) && !hasDuplicateStoreKeys(manifestJson);
}

// JSON.parse already checked the syntax, but collapses duplicate object keys.
// Scan the original tokens for direct keys of the top-level stores object,
// decoding escapes so two spellings of the same path count as a duplicate.
function hasDuplicateStoreKeys(json: string): boolean {
  const tokens = /("(?:[^"\\]|\\.)*")\s*(:)?|[{}\[\]]/g;
  let depth = 0;
  let storeKeys: Set<string> | undefined;
  for (const token of json.matchAll(tokens)) {
    switch (token[0]) {
      case "{": case "[":
        depth++;
        break;
      case "}": case "]":
        if (depth === 2) storeKeys = undefined;
        depth--;
        break;
      default:
        if (!token[2]) break;
        if (depth === 1 && JSON.parse(token[1]) === "stores" &&
            json.slice(token.index! + token[0].length).trimStart().startsWith("{")) {
          storeKeys = new Set();
        } else if (depth === 2 && storeKeys) {
          const path = JSON.parse(token[1]) as string;
          if (storeKeys.has(path)) return true;
          storeKeys.add(path);
        }
    }
  }
  return false;
}
