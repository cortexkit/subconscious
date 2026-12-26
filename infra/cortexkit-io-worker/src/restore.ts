/** How a module is brought back from a backup: `restore` in its release manifest. */
export type RestoreDeclaration = Record<string, unknown> & { how: string };

const MODES = ["copy", "command", "running", "nothing"];
const MAX_BYTES = 32 * 1024;

const isObject = (value: unknown): value is Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value);

function isList(value: unknown, most: number, valid: (item: string) => boolean): boolean {
  return Array.isArray(value) && value.length <= most &&
    value.every((item) => typeof item === "string" && valid(item)) && new Set(value).size === value.length;
}

const matches = (pattern: RegExp) => (value: string) => pattern.exec(value)?.[0] === value;
const moduleId = matches(/^[a-z0-9][a-z0-9_-]{0,63}$/);
// The dot or hyphen at the end keeps `slack.` from reaching the names of `slackbot.`.
const secretPrefix = matches(/^[a-z0-9_.-]{1,127}[.-]$/);
const relativePath = (path: string) => path.length <= 512 && !/[\\:\0]/.test(path) &&
  path.split("/").every((part) => part !== "" && part !== "." && part !== "..");
const jsonPointer = matches(/^(?:\/(?:[^~/]|~[01])*){1,32}$/);

/**
 * Check the members that this list service knows. Unknown ones are allowed and
 * stay in the list, so that a newer `ck` can read what an older service didn't know.
 */
export function validRestore(value: unknown, module: string): value is RestoreDeclaration {
  if (!isObject(value) || new TextEncoder().encode(JSON.stringify(value)).length > MAX_BYTES) return false;
  const optional = (name: string, valid: (member: unknown) => boolean) =>
    !Object.hasOwn(value, name) || valid(value[name]);
  const mode = (member: unknown) => typeof member === "string" && MODES.includes(member);
  return mode(value.how) &&
    optional("how_joined", mode) &&
    optional("after", (after) => isList(after, 32, (id) => moduleId(id) && id !== module)) &&
    optional("replaces", (replaces) => replaces === "folder" || replaces === "entries") &&
    optional("copies", (copies) => typeof copies === "boolean") &&
    optional("aside", (aside) => isList(aside, 16, relativePath) &&
      ((aside as string[]).length === 0 || value.replaces === "entries")) &&
    optional("entries", (entries) => isObject(entries) && Object.keys(entries).length <= 256 &&
      Object.entries(entries).every(([id, where]) => id !== "" && where === "this_computer")) &&
    optional("secrets", (secrets) => isList(secrets, 16, secretPrefix)) &&
    optional("keep_settings", (pointers) => isList(pointers, 64, jsonPointer));
}
