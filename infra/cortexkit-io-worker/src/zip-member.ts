import { bytesToHex } from "./hex";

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

function uniqueRootMember(zip: ArrayBuffer, binary: string) {
  const view = new DataView(zip);
  const u16 = (at: number) => view.getUint16(at, true);
  const u32 = (at: number) => view.getUint32(at, true);
  const bytes = new Uint8Array(zip);
  const name = new TextEncoder().encode(binary);

  // The end record follows the central directory and may have a ZIP comment.
  let end = bytes.length - END_BYTES;
  const earliest = Math.max(0, end - MAX_COMMENT_BYTES);
  while (end >= earliest && (u32(end) !== END_SIGNATURE || end + END_BYTES + u16(end + 20) !== bytes.length)) {
    end--;
  }
  if (end < earliest || u16(end + 4) !== 0 || u16(end + 6) !== 0) return;
  const count = u16(end + 10);
  if (count === 0 || count === 0xffff || u16(end + 8) !== count) return;

  const central = u32(end + 16);
  if (central < LOCAL_BYTES || central + u32(end + 12) !== end) return;
  let match: number | undefined;
  const localOffsets: number[] = [];
  let at = central;
  // Use the raw directory records so readers that coalesce duplicate names
  // cannot make an ambiguous ZIP look like it has a single match.
  for (let i = 0; i < count; i++) {
    if (at + CENTRAL_BYTES > end || u32(at) !== CENTRAL_SIGNATURE || u16(at + 34) !== 0) return;
    const nameSize = u16(at + 28);
    const next = at + CENTRAL_BYTES + nameSize + u16(at + 30) + u16(at + 32);
    const local = u32(at + 42);
    if (next > end || local + LOCAL_BYTES > central) return;
    localOffsets.push(local);
    if (nameMatches(bytes, at + CENTRAL_BYTES, nameSize, name)) {
      if (match !== undefined) return;
      match = at;
    }
    at = next;
  }
  if (at !== end || match === undefined) return;

  const flags = u16(match + 8);
  const method = u16(match + 10);
  const crc = u32(match + 16);
  const compressedSize = u32(match + 20);
  const size = u32(match + 24);
  const local = u32(match + 42);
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
  if (offsetsAtMatch !== 1 || u32(local) !== LOCAL_SIGNATURE || u16(local + 6) !== flags ||
      u16(local + 8) !== method || !nameMatches(bytes, local + LOCAL_BYTES, u16(local + 26), name)) return;
  const start = local + LOCAL_BYTES + name.length + u16(local + 28);
  const stop = start + compressedSize;
  if (stop > limit) return;
  if ((flags & HAS_DESCRIPTOR) !== 0) {
    let descriptor = stop;
    if (limit - descriptor === 16 && u32(descriptor) === DESCRIPTOR_SIGNATURE) descriptor += 4;
    if (limit - descriptor !== 12 || u32(descriptor) !== crc ||
        u32(descriptor + 4) !== compressedSize || u32(descriptor + 8) !== size) return;
  } else if (stop !== limit || u32(local + 14) !== crc ||
      u32(local + 18) !== compressedSize || u32(local + 22) !== size) {
    return;
  }
  return { bytes: bytes.subarray(start, stop), method, size };
}

/** Hash the uniquely named root member of a single-disk ZIP, without buffering its output. */
export async function zipMemberSha256(zip: ArrayBuffer, binary: string): Promise<string | undefined> {
  const member = uniqueRootMember(zip, binary);
  if (!member) return;

  try {
    let offset = 0;
    const source = new ReadableStream<Uint8Array>({
      pull(controller) {
        if (offset === member.bytes.length) {
          controller.close();
          return;
        }
        const end = Math.min(offset + CHUNK_BYTES, member.bytes.length);
        controller.enqueue(member.bytes.subarray(offset, end));
        offset = end;
      },
    });
    const payload = member.method === DEFLATED
      ? source.pipeThrough(new DecompressionStream("deflate-raw"))
      : source;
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
    return bytesToHex(new Uint8Array(sum));
  } catch {
    // Unreadable member payloads do not get a digest; the archive digest still applies.
    return undefined;
  }
}
