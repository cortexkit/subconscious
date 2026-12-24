import type { ParsedZipName } from "./assets";
import moduleApps from "./module-apps.json";
import programs from "./programs.json";

// Programs whose path inside the archive doesn't follow from the archive's
// name. The CortexKit service recognises a program of this table only by its
// checksum, so a release without it can't be listed. Setup places the app under
// the same paths; a test in crates/subc-core/src/setup/desktop.rs reads the JSON
// file and compares them.
const PROGRAMS: Readonly<Partial<Record<string, Readonly<Record<ParsedZipName["os"], string>>>>> = programs;

// The programs that setup accepts in an app on macOS: the service and the menu,
// and the closed list of modules' programs, each with its module. A test in
// crates/subc-core/src/setup/app_bundle/module_app/tests.rs compares that list
// with setup's own, and scripts/fleet/lib/module_app.py reads it too.
const APP_PROGRAMS: ReadonlySet<string> = new Set(["ck-subc", "ck-menu", ...Object.keys(moduleApps)]);

// Archives that hold data and no program.
const DATA_ARCHIVES: ReadonlySet<string> = new Set(["ck-cerebellum-extension", "ck-plexus-catalog"]);

export interface MainProgram {
  path: string;
  /** What an app in the archive means: the program can lie in it, the program
   * has to stay a plain one and the archive is refused, or nothing. */
  app: "allowed" | "refused" | "ignored";
  /** Whether a release without the program's checksum is refused. */
  required: boolean;
}

/**
 * Where an archive's main program is: at the root, or for some programs on
 * macOS in the archive's one app.
 */
export function mainProgram({ binary, os }: Pick<ParsedZipName, "binary" | "os">): MainProgram {
  const listed = PROGRAMS[binary];
  if (listed) return { path: listed[os], app: "ignored", required: true };
  const app = os !== "darwin" || DATA_ARCHIVES.has(binary) ? "ignored"
    : APP_PROGRAMS.has(binary) ? "allowed" : "refused";
  return { path: os === "windows" ? `${binary}.exe` : binary, app, required: false };
}
