import type { ParsedZipName } from "./assets";
import programs from "./programs.json";

// Programs whose path inside the archive doesn't follow from the archive's
// name. The CortexKit service recognises a program of this table only by its
// checksum, so a release without it can't be listed. Setup places the app under
// the same paths; a test in crates/subc-core/src/setup/desktop.rs reads the JSON
// file and compares them.
const PROGRAMS: Readonly<Partial<Record<string, Readonly<Record<ParsedZipName["os"], string>>>>> = programs;

/** The path of an archive's main program, and whether its checksum is required. */
export function mainProgram({ binary, os }: Pick<ParsedZipName, "binary" | "os">): { path: string; required: boolean } {
  const listed = PROGRAMS[binary];
  if (listed) return { path: listed[os], required: true };
  return { path: os === "windows" ? `${binary}.exe` : binary, required: false };
}
