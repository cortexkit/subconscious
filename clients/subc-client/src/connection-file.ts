// Port of subc-transport's connection_file.rs reader. The connection file is
// the daemon's published rendezvous record; its `key` is the shared transport
// secret. We refuse to trust a key from a file another local user owns or can
// read, exactly as the Rust reader does, so a substituted or leaked
// (group/world-readable) key is a loud failure rather than a silent downgrade.

import { constants, promises as fs } from "node:fs";
import { userInfo } from "node:os";
import { win32 } from "node:path";
import { TextDecoder } from "node:util";

import { PROTOCOL_VERSION } from "./envelope.js";

export const SCHEMA_VERSION = 1;
export const MIN_KEY_LEN = 32;
export const DAEMON_ID_LEN = 16;

export interface Endpoint {
  host: string;
  port: number;
}

export interface ConnectionInfo {
  schema: number;
  endpoints: Endpoint[];
  /** Transport key bytes. Serialized on disk as a JSON array of numbers. */
  key: Uint8Array;
  /** 16-byte daemon identity. Serialized on disk as a JSON array of numbers. */
  daemonId: Uint8Array;
  pid: number;
  daemonVer: string;
}

export type LocalEndpoint = { kind: "unix"; path: string } | { kind: "pipe"; name: string };

export interface ConnectionInfoWithLocalEndpoint extends ConnectionInfo {
  localEndpoint?: LocalEndpoint;
}

export class ConnectionFileError extends Error {}

function toBytes(value: unknown, field: string): Uint8Array {
  if (!Array.isArray(value)) {
    throw new ConnectionFileError(`connection file field '${field}' must be a JSON array of bytes`);
  }
  for (const byte of value) {
    if (typeof byte !== "number" || !Number.isInteger(byte) || byte < 0 || byte > 255) {
      throw new ConnectionFileError(`connection file field '${field}' has invalid byte ${String(byte)}`);
    }
  }
  return Uint8Array.from(value as number[]);
}

function validate(info: ConnectionInfo): void {
  if (info.schema !== SCHEMA_VERSION) {
    throw new ConnectionFileError(
      `unsupported connection file schema ${info.schema}; expected ${SCHEMA_VERSION}`,
    );
  }
  if (info.endpoints.length === 0) {
    throw new ConnectionFileError("connection file must include at least one endpoint");
  }
  if (info.key.length < MIN_KEY_LEN) {
    throw new ConnectionFileError(
      `connection file key is too short: ${info.key.length} bytes, need at least ${MIN_KEY_LEN}`,
    );
  }
  if (info.daemonId.length !== DAEMON_ID_LEN) {
    throw new ConnectionFileError(
      `connection file daemon_id must be ${DAEMON_ID_LEN} bytes, got ${info.daemonId.length}`,
    );
  }
}

/**
 * On unix, refuse a file owned by anyone but `expectedUid`, then any
 * group/other permission bit. A file another user owns is untrusted even at
 * 0600: its owner could have written their own endpoint and key, and this
 * client would then authenticate to them. A wider mode on our own file means the
 * secret has leaked. `expectedUid` is undefined where the platform has no
 * effective uid (Windows). The explicit reader has no Windows ACL check.
 */
function verifyOwnerOnly(path: string, stat: { uid: number; mode: number }, expectedUid: number | undefined): void {
  if (process.platform === "win32") return;
  if (expectedUid !== undefined && stat.uid !== expectedUid) {
    throw new ConnectionFileError(
      `connection file ${path} is owned by uid ${stat.uid}, expected effective uid ${expectedUid}`,
    );
  }
  const mode = stat.mode & 0o777;
  if ((mode & 0o077) !== 0) {
    throw new ConnectionFileError(
      `connection file ${path} has insecure permissions 0o${mode.toString(8)}; expected owner-only 0600`,
    );
  }
}

/** Read, ownership- and permission-check, and validate a connection file. */
export async function readConnectionFile(path: string): Promise<ConnectionInfo> {
  return readConnectionFileForUid(path, process.geteuid?.());
}

/** Read local endpoint metadata and the transport key from one owner-checked file. */
export async function readConnectionFileWithLocalEndpoint(path: string): Promise<ConnectionInfoWithLocalEndpoint> {
  return readConnectionFileForUid(path, process.geteuid?.(), true);
}

/**
 * @internal `readConnectionFile` with the expected owner uid supplied by the
 * caller, so tests can present a foreign owner without changing the process uid.
 */
export async function readConnectionFileForUid(
  path: string,
  expectedUid: number | undefined,
  includeLocalEndpoint = false,
): Promise<ConnectionInfoWithLocalEndpoint> {
  return readChecked(path, expectedUid, false).then((file) => file.infoForTransport(includeLocalEndpoint));
}

/** @internal Discovery always applies the stricter reader, including on reconnect. */
export function readDiscoveryConnectionFile(path: string): Promise<CheckedConnectionFile> {
  return readChecked(path, process.geteuid?.(), true);
}

interface CheckedConnectionFile {
  info: ConnectionInfo;
  infoForTransport(includeLocalEndpoint: boolean): ConnectionInfoWithLocalEndpoint;
}

async function checkWindowsProfilePath(path: string) {
  const local = /^[a-z]:[\\/]/i;
  const profile = userInfo().homedir;
  const outside = () => new ConnectionFileError(`connection file ${path} is not inside the user profile`);
  if (!local.test(path) || !local.test(profile)
      || path.slice(3).split(/[\\/]/).some((part) => /[.: ]$|:/.test(part))) throw outside();
  const given = win32.normalize(path);
  const file = await fs.lstat(given, { bigint: true });
  if (!file.isFile()) {
    throw new ConnectionFileError(`connection file ${path} is not a regular file`);
  }
  for (let component = win32.dirname(given); ; component = win32.dirname(component)) {
    if (!(await fs.lstat(component)).isDirectory()) {
      throw new ConnectionFileError(`connection file ${path} is not reached through ordinary files and directories`);
    }
    if (component === win32.dirname(component)) break;
  }
  const real = win32.normalize(await fs.realpath(given));
  if (!(await sameFolders(given, real))) {
    throw new ConnectionFileError(`connection file ${path} resolves through a link or reparse point`);
  }
  const relative = win32.relative(await fs.realpath(profile), real);
  if (!relative || relative === ".." || relative.startsWith("..\\") || win32.isAbsolute(relative)) throw outside();
  return file;
}

/**
 * Whether the real path is the given one, apart from upper and lower case and short
 * names. If the profile folder's name is longer than eight characters or has a space,
 * Windows itself sets %TEMP% with its short name, such as C:\Users\JANESM~1.
 */
async function sameFolders(given: string, real: string): Promise<boolean> {
  const names = given.split("\\");
  const realNames = real.split("\\");
  if (names.length !== realNames.length) return false;
  for (const [index, name] of names.entries()) {
    if (name.toLowerCase() === realNames[index]!.toLowerCase()) continue;
    if (!name.includes("~")) return false;
    const [here, there] = await Promise.all([names, realNames].map((parts) =>
      fs.lstat(parts.slice(0, index + 1).join("\\"), { bigint: true })));
    if (here!.dev !== there!.dev || here!.ino !== there!.ino) return false;
  }
  return true;
}

async function readChecked(
  path: string, expectedUid: number | undefined, discovery: boolean,
): Promise<CheckedConnectionFile> {
  // Check the opened file, not a second lookup of the path: if the path were
  // replaced between a stat and the read, an unchecked key would get through.
  const unix = process.platform !== "win32";
  const profileFile = discovery && !unix ? await checkWindowsProfilePath(path) : undefined;
  const handle = await fs.open(path, discovery && unix
    ? constants.O_RDONLY | constants.O_NONBLOCK | constants.O_NOCTTY
    : "r");
  let raw: string;
  try {
    const stat = await handle.stat();
    if (discovery && !stat.isFile()) {
      throw new ConnectionFileError(`connection file ${path} is not a regular file`);
    }
    if (discovery && unix && expectedUid === undefined) {
      throw new ConnectionFileError(`cannot verify the effective uid for connection file ${path}`);
    }
    if (profileFile) {
      const opened = await handle.stat({ bigint: true });
      if (opened.ino !== profileFile.ino || opened.dev !== profileFile.dev) {
        throw new ConnectionFileError(`connection file ${path} changed while opening it`);
      }
    }
    verifyOwnerOnly(path, stat, expectedUid);
    if (discovery) {
      const bytes = await handle.readFile();
      try {
        raw = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes);
      } catch {
        throw new ConnectionFileError(`connection file ${path} is not UTF-8`);
      }
    } else {
      raw = await handle.readFile({ encoding: "utf8" });
    }
  } finally {
    await handle.close();
  }
  let parsed: Record<string, unknown>;
  try {
    parsed = JSON.parse(raw) as Record<string, unknown>;
  } catch (err) {
    throw new ConnectionFileError(`connection file JSON read failed for ${path}${discovery ? "" : `: ${String(err)}`}`);
  }

  if (discovery && (!parsed || typeof parsed !== "object" || Array.isArray(parsed)
      || !uint(parsed.pid, 0xffff_ffff) || typeof parsed.daemon_ver !== "string")) {
    throw new ConnectionFileError(`connection file ${path} must include a numeric pid and a daemon_ver string`);
  }
  const wireVersion = parsed.wire_version;
  if (wireVersion !== undefined && !(discovery && wireVersion === null) && wireVersion !== PROTOCOL_VERSION) {
    throw new ConnectionFileError(
      `connection file wire_version ${String(wireVersion)} but this client speaks ${PROTOCOL_VERSION}; the client library must be upgraded`,
    );
  }

  const endpointsRaw = parsed.endpoints;
  if (!Array.isArray(endpointsRaw)) {
    throw new ConnectionFileError("connection file 'endpoints' must be an array");
  }
  const endpoints: Endpoint[] = endpointsRaw.map((e) => {
    const ep = e as Record<string, unknown>;
    if (!ep || typeof ep.host !== "string" || typeof ep.port !== "number"
        || (discovery && !uint(ep.port, 0xffff))) {
      throw new ConnectionFileError("connection file endpoint must be { host: string, port: number }");
    }
    return { host: ep.host, port: ep.port };
  });

  const info: ConnectionInfoWithLocalEndpoint = {
    schema: parsed.schema as number,
    endpoints,
    key: toBytes(parsed.key, "key"),
    daemonId: toBytes(parsed.daemon_id, "daemon_id"),
    pid: parsed.pid as number,
    daemonVer: (parsed.daemon_ver as string) ?? "",
  };
  validate(info);
  return {
    info,
    infoForTransport(includeLocalEndpoint) {
      if (!includeLocalEndpoint || parsed.local_endpoint == null) return info;
      const endpoint = parsed.local_endpoint as Record<string, unknown>;
      if (endpoint.kind === "unix" && typeof endpoint.path === "string" && endpoint.path.length > 0) {
        return { ...info, localEndpoint: { kind: "unix", path: endpoint.path } };
      }
      if (endpoint.kind === "pipe" && typeof endpoint.name === "string" && endpoint.name.length > 0) {
        return { ...info, localEndpoint: { kind: "pipe", name: endpoint.name } };
      }
      throw new ConnectionFileError("connection file local_endpoint must name a unix path or pipe name");
    },
  };
}

function uint(value: unknown, max: number): value is number {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= max;
}
