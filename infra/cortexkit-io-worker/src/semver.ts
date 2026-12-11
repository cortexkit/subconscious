interface SemVer {
  core: [string, string, string];
  prerelease: string[];
}

const VERSION = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/;
const DIGITS = /^\d+$/;

export function parseSemVer(value: string): SemVer | null {
  const match = VERSION.exec(value);
  if (!match || match[0] !== value) return null;
  const [, major, minor, patch, pre] = match;
  const prerelease = pre?.split(".") ?? [];
  if (prerelease.some((id) => /^0\d+$/.test(id))) return null;
  return { core: [major, minor, patch], prerelease };
}

function compareAscii(left: string, right: string): number {
  return left < right ? -1 : left > right ? 1 : 0;
}

function compareDigits(left: string, right: string): number {
  // The parser rejects leading zeros, so length and then digit order give
  // numeric order without rounding large identifiers to a JavaScript number.
  return left.length - right.length || compareAscii(left, right);
}

export function compareSemVer(left: SemVer, right: SemVer): number {
  for (let i = 0; i < left.core.length; i++) {
    const order = compareDigits(left.core[i], right.core[i]);
    if (order) return order;
  }

  const a = left.prerelease;
  const b = right.prerelease;
  if (a.length === 0) return b.length === 0 ? 0 : 1;
  if (b.length === 0) return -1;

  for (let i = 0; i < Math.min(a.length, b.length); i++) {
    const aNumeric = DIGITS.test(a[i]);
    const bNumeric = DIGITS.test(b[i]);
    const order = aNumeric && bNumeric ? compareDigits(a[i], b[i])
      : aNumeric !== bNumeric ? (aNumeric ? -1 : 1)
      : compareAscii(a[i], b[i]);
    if (order) return order;
  }
  return a.length - b.length;
}
