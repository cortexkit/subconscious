import { mkdirSync } from "node:fs";
import { resolve } from "node:path";
import manifest from "../package.json";

if (Bun.version !== "1.4.4") throw new Error(`Build requires Bun 1.4.4, found ${Bun.version}`);
mkdirSync("dist", { recursive: true });
const output = process.env.RUNNER_OUTFILE ?? resolve("dist", process.platform === "win32" ? "ck-script-runner-bun.exe" : "ck-script-runner-bun");
const target = process.env.BUN_COMPILE_TARGET;
// Windows shows a program by the name and icon inside its file. Bun can write
// them only while it runs on Windows, where the released program is built.
const windowsInfo = process.platform === "win32" && (!target || target.startsWith("bun-windows-"))
  ? [
      "--windows-title=CortexKit",
      "--windows-publisher=CortexKit",
      "--windows-description=CortexKit script runner (TypeScript)",
      `--windows-version=${manifest.version}`,
      `--windows-icon=${resolve("../../crates/windows-program-info/assets/cortexkit.ico")}`,
    ]
  : [];
const child = Bun.spawn([
  process.execPath, "build", "--compile",
  "--no-compile-autoload-bunfig", "--no-compile-autoload-dotenv",
  "--no-compile-autoload-tsconfig", "--no-compile-autoload-package-json",
  ...(target ? ["--target", target] : []),
  ...windowsInfo,
  "--outfile", output, "src/main.ts",
], { stdout: "inherit", stderr: "inherit" });
process.exit(await child.exited);
