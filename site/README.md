# CortexKit documentation site

This site uses the Fumadocs Next.js static export template with Node.js 24 and npm.
Run `npm ci` in this directory to install the locked dependencies. From the
repository root, build `ck` with `cargo build --release -p subc-core --bin ck`.
Set `CK_BIN` to the path to that executable (for example, `../target/release/ck`
from this directory). Run `npm run assemble` before `npm run dev` for a local preview, or use
`NEXT_TELEMETRY_DISABLED=1 npm run build` to assemble and export to `out/`.

Assembly replaces `content/docs/` with stack pages and a page for every module
in `components.json`. It reads GitHub releases using `GITHUB_TOKEN` when set;
`GITHUB_API_URL` can point at a test server instead of `https://api.github.com`.
Modules without a verified page get a placeholder, but a release-listing or
download failure stops the build. `.assembled/manifest.json` has a `modules` object keyed
by component id: a placeholder entry has a `reason`; a published entry records
the release `tag` and SHA-256 `digest`.
The command reference lists the built-in domains from `ck --help`; assembly
runs `ck` with an isolated home, data directory and `PATH` so locally installed
commands are not included.

The home page renders `content/docs/getting-started/index.md`. The rest of the
routes come from the paths in `content/docs/`, without a `/docs` prefix. The
`meta.json` files in that tree control the order of the sidebar. Fumadocs exports
the search index as a static file that the browser searches locally.
