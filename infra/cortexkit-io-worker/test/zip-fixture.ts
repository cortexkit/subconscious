export interface ZipFixtureMember {
  name: string;
  deflated?: boolean;
  descriptor?: boolean;
  contents?: "abc" | "xyz";
}

/** An ordinary ZIP of small, known strings and their CRCs. */
export function zipFixture(members: readonly ZipFixtureMember[], comment = ""): Uint8Array<ArrayBuffer> {
  const encoder = new TextEncoder();
  const commentBytes = encoder.encode(comment);
  const records = members.map(({ name, deflated, descriptor, contents = "abc" }) => ({
    name: encoder.encode(name),
    // Raw DEFLATE bytes independent of the worker's decompression stream.
    data: deflated ? new Uint8Array(contents === "abc" ? [0x4b, 0x4c, 0x4a, 0x06, 0] : [0xab, 0xa8, 0xac, 0x02, 0])
      : encoder.encode(contents),
    crc: contents === "abc" ? 0x352441c2 : 0xeb8eba67,
    method: deflated ? 8 : 0,
    descriptor,
    offset: 0,
  }));
  const localSize = records.reduce((n, r) => n + 30 + r.name.length + r.data.length + (r.descriptor ? 16 : 0), 0);
  const centralSize = records.reduce((n, r) => n + 46 + r.name.length, 0);
  const zip = new Uint8Array(localSize + centralSize + 22 + commentBytes.length);
  const view = new DataView(zip.buffer);
  const u16 = (at: number, value: number) => view.setUint16(at, value, true);
  const u32 = (at: number, value: number) => view.setUint32(at, value, true);

  let at = 0;
  for (const r of records) {
    r.offset = at;
    u32(at, 0x04034b50);
    u16(at + 4, 20);
    u16(at + 6, r.descriptor ? 8 : 0);
    u16(at + 8, r.method);
    if (!r.descriptor) {
      u32(at + 14, r.crc);
      u32(at + 18, r.data.length);
      u32(at + 22, 3);
    }
    u16(at + 26, r.name.length);
    zip.set(r.name, at + 30);
    at += 30 + r.name.length;
    zip.set(r.data, at);
    at += r.data.length;
    if (r.descriptor) {
      u32(at, 0x08074b50);
      u32(at + 4, r.crc);
      u32(at + 8, r.data.length);
      u32(at + 12, 3);
      at += 16;
    }
  }
  for (const r of records) {
    u32(at, 0x02014b50);
    u16(at + 4, 20);
    u16(at + 6, 20);
    u16(at + 8, r.descriptor ? 8 : 0);
    u16(at + 10, r.method);
    u32(at + 16, r.crc);
    u32(at + 20, r.data.length);
    u32(at + 24, 3);
    u16(at + 28, r.name.length);
    u32(at + 42, r.offset);
    zip.set(r.name, at + 46);
    at += 46 + r.name.length;
  }
  u32(at, 0x06054b50);
  u16(at + 8, records.length);
  u16(at + 10, records.length);
  u32(at + 12, centralSize);
  u32(at + 16, localSize);
  u16(at + 20, commentBytes.length);
  zip.set(commentBytes, at + 22);
  return zip;
}
