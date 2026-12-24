import { bytesToHex } from "./hex";
import type { MainProgram } from "./programs";

const END_SIGNATURE = 0x06054b50;
const CENTRAL_SIGNATURE = 0x02014b50;
const LOCAL_SIGNATURE = 0x04034b50;
const DESCRIPTOR_SIGNATURE = 0x08074b50;
const END_BYTES = 22;
const CENTRAL_BYTES = 46;
const LOCAL_BYTES = 30;
const MAX_COMMENT_BYTES = 0xffff;
const HAS_DESCRIPTOR = 1 << 3;
const SUPPORTED_FLAGS = 0x080e; // Deflate options, data descriptor and UTF-8 names.
const STORED = 0;
const DEFLATED = 8;
const CHUNK_BYTES = 16 * 1024;

function nameMatches(bytes: Uint8Array, offset: number, length: number, name: Uint8Array): boolean {
  return length === name.length && name.every((byte, i) => bytes[offset + i] === byte);
}

// The names that setup accepts: letters, and single spaces between the words.
const APP_FOLDER = /^[A-Za-z]+(?: [A-Za-z]+)*\.app\//;

/** The app folder that a program's path starts with, or null for another path. */
function appFolder(path: string, binary: string): string | null {
  const folder = APP_FOLDER.exec(path)?.[0];
  return folder && path === `${folder}Contents/MacOS/${binary}` ? folder : null;
}

const MAX_CENTRAL_BYTES = 1024 * 1024;

/** Random access to a ZIP. Ranges are end-exclusive and member payloads stream. */
export interface ZipMemberSource {
  size: number;
  read(start: number, end: number): Promise<Uint8Array>;
  stream(start: number, end: number): Promise<ReadableStream<Uint8Array>>;
}

interface LocatedMember {
  source: ZipMemberSource;
  start: number;
  stop: number;
  method: number;
  size: number;
}

function dataView(bytes: Uint8Array): DataView {
  return new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
}

async function readExact(source: ZipMemberSource, start: number, end: number): Promise<Uint8Array> {
  const bytes = await source.read(start, end);
  if (bytes.byteLength !== end - start) throw new Error("short ZIP range");
  return bytes;
}

/**
 * The one member that is the program: at the root, or in the only app of the
 * archive if that is allowed. An app must be everything that the archive holds,
 * and its program the only one in it.
 */
async function uniqueProgram(
  source: ZipMemberSource,
  binary: string,
  apps: MainProgram["app"],
  seen: { app: boolean },
): Promise<LocatedMember | undefined> {
  if (!Number.isSafeInteger(source.size) || source.size < END_BYTES) return;
  const tailStart = Math.max(0, source.size - END_BYTES - MAX_COMMENT_BYTES);
  const tail = await readExact(source, tailStart, source.size);
  const view = dataView(tail);
  const u16 = (at: number) => view.getUint16(at, true);
  const u32 = (at: number) => view.getUint32(at, true);
  let name = new TextEncoder().encode(binary);

  // The end record follows the central directory and may have a ZIP comment.
  let end = tail.length - END_BYTES;
  const earliest = Math.max(0, end - MAX_COMMENT_BYTES);
  while (end >= earliest &&
      (u32(end) !== END_SIGNATURE || tailStart + end + END_BYTES + u16(end + 20) !== source.size)) {
    end--;
  }
  if (end < earliest || u16(end + 4) !== 0 || u16(end + 6) !== 0) return;
  const count = u16(end + 10);
  if (count === 0 || count === 0xffff || u16(end + 8) !== count) return;

  const central = u32(end + 16);
  const centralSize = u32(end + 12);
  const absoluteEnd = tailStart + end;
  // The cap bounds memory even for an adversarial directory. Such a ZIP still
  // gets its archive digest; only the optional executable digest is omitted.
  if (central < LOCAL_BYTES || centralSize > MAX_CENTRAL_BYTES || central + centralSize !== absoluteEnd) return;
  const directory = await readExact(source, central, absoluteEnd);
  const directoryView = dataView(directory);
  const d16 = (at: number) => directoryView.getUint16(at, true);
  const d32 = (at: number) => directoryView.getUint32(at, true);
  let match: number | undefined;
  let app: string | null = null;
  const names: string[] = [];
  const localOffsets: number[] = [];
  let at = 0;
  // Use the raw directory records so readers that coalesce duplicate names
  // cannot make an ambiguous ZIP look like it has a single match.
  for (let i = 0; i < count; i++) {
    if (at + CENTRAL_BYTES > directory.length || d32(at) !== CENTRAL_SIGNATURE || d16(at + 34) !== 0) return;
    const nameSize = d16(at + 28);
    const next = at + CENTRAL_BYTES + nameSize + d16(at + 30) + d16(at + 32);
    const local = d32(at + 42);
    if (next > directory.length || local + LOCAL_BYTES > central) return;
    localOffsets.push(local);
    const isRootProgram = nameMatches(directory, at + CENTRAL_BYTES, nameSize, name);
    let folder: string | null = null;
    if (apps !== "ignored") {
      const path = new TextDecoder().decode(directory.subarray(at + CENTRAL_BYTES, at + CENTRAL_BYTES + nameSize));
      names.push(path);
      seen.app ||= /^[^/]*\.app\//i.test(path);
      if (apps === "allowed") folder = appFolder(path, binary);
    }
    if (isRootProgram || folder !== null) {
      if (match !== undefined) return;
      match = at;
      app = folder;
    }
    at = next;
  }
  if (at !== directory.length || match === undefined) return;
  if (app !== null) {
    const folder = app;
    const programs = `${folder}Contents/MacOS/`;
    if (names.some((path) => !path.startsWith(folder))) return;
    if (names.some((path) => path.startsWith(programs) && path !== programs && path !== programs + binary)) return;
    name = new TextEncoder().encode(programs + binary);
  } else if (seen.app) {
    return;
  }

  const flags = d16(match + 8);
  const method = d16(match + 10);
  const crc = d32(match + 16);
  const compressedSize = d32(match + 20);
  const size = d32(match + 24);
  const local = d32(match + 42);
  if ((flags & ~SUPPORTED_FLAGS) !== 0 ||
      (method !== STORED && method !== DEFLATED) || (method === STORED && size !== compressedSize)) return;

  // Check that the local record agrees with the directory and cannot overlap
  // another member. Streaming ZIP writers can put sizes in a data descriptor.
  let limit = central;
  let offsetsAtMatch = 0;
  for (const offset of localOffsets) {
    if (offset > local) limit = Math.min(limit, offset);
    if (offset === local) offsetsAtMatch++;
  }
  const localBytes = await readExact(source, local, local + LOCAL_BYTES);
  const localView = dataView(localBytes);
  const l16 = (offset: number) => localView.getUint16(offset, true);
  const l32 = (offset: number) => localView.getUint32(offset, true);
  if (offsetsAtMatch !== 1 || l32(0) !== LOCAL_SIGNATURE || l16(6) !== flags ||
      l16(8) !== method || l16(26) !== name.length) return;
  const localName = await readExact(source, local + LOCAL_BYTES, local + LOCAL_BYTES + name.length);
  if (!nameMatches(localName, 0, localName.length, name)) return;
  const start = local + LOCAL_BYTES + name.length + l16(28);
  const stop = start + compressedSize;
  if (stop > limit) return;
  if ((flags & HAS_DESCRIPTOR) !== 0) {
    const available = limit - stop;
    if (available < 12) return;
    const descriptorBytes = await readExact(source, stop, stop + Math.min(16, available));
    const descriptorView = dataView(descriptorBytes);
    let descriptor = 0;
    if (available === 16 && descriptorView.getUint32(0, true) === DESCRIPTOR_SIGNATURE) descriptor = 4;
    if (available - descriptor !== 12 || descriptorView.getUint32(descriptor, true) !== crc ||
        descriptorView.getUint32(descriptor + 4, true) !== compressedSize ||
        descriptorView.getUint32(descriptor + 8, true) !== size) return;
  } else if (stop !== limit || l32(14) !== crc || l32(18) !== compressedSize || l32(22) !== size) {
    return;
  }
  return { source, start, stop, method, size };
}

/** The absence of a digest can be a valid ZIP shape or a transient read failure. */
export interface ZipMemberDigest {
  sha256?: string;
  complete: boolean;
  /** The archive holds an app, whether or not the program is in it. */
  app: boolean;
}

/** Inspect the archive's one program without buffering its output. */
export async function zipMemberDigestFromSource(
  source: ZipMemberSource,
  binary: string,
  apps: MainProgram["app"] = "ignored",
): Promise<ZipMemberDigest> {
  const seen = { app: false };
  try {
    const member = await uniqueProgram(source, binary, apps, seen);
    if (!member) return { complete: true, app: seen.app };
    const compressed = await member.source.stream(member.start, member.stop);
    const payload = member.method === DEFLATED
      ? compressed.pipeThrough(new DecompressionStream("deflate-raw"))
      : compressed;
    let remaining = member.size;
    const checkSize = new TransformStream<Uint8Array, Uint8Array>({
      transform(chunk, controller) {
        remaining -= chunk.byteLength;
        if (remaining < 0) throw new Error("ZIP member exceeds its declared size");
        controller.enqueue(chunk);
      },
      flush() {
        if (remaining !== 0) throw new Error("ZIP member is shorter than its declared size");
      },
    });
    const digest = new crypto.DigestStream("SHA-256");
    const [sum] = await Promise.all([digest.digest, payload.pipeThrough(checkSize).pipeTo(digest)]);
    return { sha256: bytesToHex(new Uint8Array(sum)), complete: true, app: seen.app };
  } catch {
    // Unreadable member payloads do not get a digest; the archive digest still applies.
    return { complete: false, app: seen.app };
  }
}

export async function zipMemberSha256FromSource(source: ZipMemberSource, binary: string): Promise<string | undefined> {
  return (await zipMemberDigestFromSource(source, binary)).sha256;
}

/** Buffered adapter retained for callers and fixtures that already hold a ZIP. */
export function zipMemberSha256(zip: ArrayBuffer, binary: string): Promise<string | undefined> {
  const bytes = new Uint8Array(zip);
  const source: ZipMemberSource = {
    size: bytes.byteLength,
    read: async (start, end) => bytes.subarray(start, end),
    stream: async (start, end) => {
      let offset = start;
      return new ReadableStream<Uint8Array>({
        pull(controller) {
          if (offset === end) {
            controller.close();
            return;
          }
          const next = Math.min(offset + CHUNK_BYTES, end);
          controller.enqueue(bytes.subarray(offset, next));
          offset = next;
        },
      });
    },
  };
  return zipMemberSha256FromSource(source, binary);
}
