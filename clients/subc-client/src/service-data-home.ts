import { lstat, readFile } from "node:fs/promises";
import { posix } from "node:path";
import { TextDecoder } from "node:util";

const DATA_HOME = "XDG_DATA_HOME";

/** Read the first regular, readable service definition, as the Rust client does. */
export async function installedDataHome(
  platform: NodeJS.Platform, home: string, config: string | undefined,
): Promise<string | undefined> {
  const places = platform === "darwin"
    ? [`${home}/Library/LaunchAgents/cortexkit.subc.plist`]
    : platform === "linux"
      ? [...(config && posix.isAbsolute(config) ? [config] : []), `${home}/.config`]
        .map((dir) => `${dir}/systemd/user/cortexkit-subc.service`)
      : [];
  for (const path of places) {
    let definition: string;
    try {
      if (!(await lstat(path)).isFile()) continue;
      definition = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(await readFile(path));
    } catch {
      continue;
    }
    const data = definition.trimStart().startsWith("<") ? launchdData(definition) : systemdData(definition);
    return data !== undefined && posix.isAbsolute(data) ? data : undefined;
  }
  return undefined;
}

function launchdData(definition: string): string | undefined {
  const xml = definition.replace(/<!--[\s\S]*?-->/g, "");
  const open: { tag: string; key: string }[] = [];
  let environmentSeen = false;
  let found: string | undefined;
  for (const part of xml.split("<").slice(1)) {
    if (part.startsWith("!--") || part.startsWith("![CDATA[")) return undefined;
    if (part.startsWith("?") || part.startsWith("!")) continue;
    const end = part.indexOf(">");
    if (end === -1) return undefined;
    const tag = part.slice(0, end);
    const text = part.slice(end + 1);
    if (tag.startsWith("/")) {
      if (open.pop()?.tag !== tag.slice(1).trimEnd()) return undefined;
      continue;
    }
    const element = tag.replace(/\/+$/, "").trimStart().split(/\s+/, 1)[0];
    if (!element) return undefined;
    const parent = open.at(-1);
    if (element === "key" && parent) {
      parent.key = text;
    } else if (open[0]?.tag === "plist" && open[1]?.tag === "dict" && open[1].key === "EnvironmentVariables") {
      if (open.length === 2) {
        if (environmentSeen) return undefined;
        environmentSeen = true;
      } else if (open.length === 3 && parent?.tag === "dict" && parent.key === DATA_HOME) {
        if (element !== "string" || found !== undefined || text.includes("&#")) return undefined;
        found = text;
      }
    }
    if (!tag.endsWith("/")) open.push({ tag: element, key: "" });
  }
  return found?.replaceAll("&lt;", "<").replaceAll("&gt;", ">").replaceAll("&quot;", '"')
    .replaceAll("&apos;", "'").replaceAll("&amp;", "&");
}

function systemdData(definition: string): string | undefined {
  let inService = false;
  let continuation = false;
  let found: string | undefined;
  for (const raw of definition.split(/\r?\n/)) {
    const line = raw.trimStart();
    if (line.startsWith("#") || line.startsWith(";")) continue;
    const continued = continuation;
    continuation = line.endsWith("\\");
    if (continued) {
      if (line.includes(DATA_HOME)) found = undefined;
      continue;
    }
    if (line.startsWith("[")) {
      inService = line.trimEnd() === "[Service]";
      continue;
    }
    const equals = line.indexOf("=");
    if (!inService || equals === -1 || line.slice(0, equals).trimEnd() !== "Environment") continue;
    const set = line.slice(equals + 1).trim();
    if (set === "") found = undefined;
    else if (set.includes(DATA_HOME)) found = systemdPath(set);
  }
  return found;
}

function systemdPath(set: string): string | undefined {
  const prefix = `"${DATA_HOME}=`;
  if (!set.startsWith(prefix) || !set.endsWith('"')) return undefined;
  const text = set.slice(prefix.length, -1);
  const escapes: Record<string, string> = { n: "\n", r: "\r", t: "\t", s: " ", "\\": "\\", '"': '"', "'": "'" };
  let result = "";
  for (let i = 0; i < text.length; i++) {
    const ch = text[i]!;
    if (ch === '"') return undefined;
    if (ch === "%") {
      if (text[++i] !== "%") return undefined;
      result += "%";
    } else if (ch === "\\") {
      const escaped = escapes[text[++i] ?? ""];
      if (escaped === undefined) return undefined;
      result += escaped;
    } else {
      result += ch;
    }
  }
  return result;
}
