# CortexKit documentation site

This site uses the Fumadocs Next.js static export template with Node.js 24 and npm.
From the repository root, build `ck` with `cargo build --release -p subc-core --bin ck`.
Run `CK_BIN=target/release/ck site/scripts/build.sh` to install the locked
dependencies, assemble the content, and export to `site/out/`. For a local
preview instead, run `npm ci` and `CK_BIN=../target/release/ck npm run assemble`
in this directory before `npm run dev`.

The documentation workflow runs `site/scripts/build.sh --build-ck` to build
`ck` and export in one command. It uploads `site/out/` as the `docs-site`
artifact. Only a manual run from the default branch can deploy, and only with
`DOCS_SITE_DEPLOY=true` and a `CLOUDFLARE_API_TOKEN` secret. Set the
`CLOUDFLARE_ACCOUNT_ID` repository variable to select the Cloudflare account.
The Worker serves `docs.cortexkit.io/*` and has no `workers.dev` URL. The pages under
`/magic-context` there belong to the Magic Context plugin: its own Worker has the more
specific routes, and Cloudflare prefers those.

Assembly replaces `content/docs/` with stack pages and a page for every module
in `components.json`. It reads GitHub releases using `GITHUB_TOKEN` when set;
`GITHUB_API_URL` can point at a test server instead of `https://api.github.com`.
The pages of the modules that this repository releases are in `docs/module/`;
each core release publishes them, and `scripts/gate.sh fast module-pages` checks them.
Modules without a verified page get a placeholder, but a release-listing or
download failure stops the build. `.assembled/manifest.json` has a `modules` object keyed
by component id: a placeholder entry has a `reason`; a published entry records
the release `tag` and SHA-256 `digest`.
To correct a page of a release that is out, put the whole corrected page into
`page-corrections/<component id>/<SHA-256 digest of the released page>.md`. It is used
as long as that page is the newest one.
The command reference lists the built-in domains from `ck --help`; assembly
runs `ck` with an isolated home, data directory and `PATH` so locally installed
commands are not included.

The home page renders `content/docs/getting-started/index.md`. The rest of the
routes come from the paths in `content/docs/`, without a `/docs` prefix. The
`meta.json` files in that tree control the order of the sidebar. Fumadocs exports
the search index as a static file that the browser searches locally.

CI sets `DOCS_SITE_OFFLINE=1` to deny network access to `next build` using
`unshare -rn`. Run `scripts/build.sh --replay` to export again using the existing
`content/docs/` tree and installed dependencies, without retrieving any inputs.

`app/look.css` holds the look that CortexKit's websites share: colours, shadows and shapes, in light and
dark. It depends on nothing else, so another site can take the file as it is. `app/global.css` maps
Fumadocs' names onto it. The page follows the system's look until a reader picks one with the switch; the
browser keeps that choice under `theme` in its local storage, and nothing else is stored. Fonts and icons
come from this repository or the locked packages, never from another host.

To run the export tests, build `ck` as above, then run `npm ci`,
`./node_modules/.bin/playwright install chromium`, and `npm run test:export` in
this directory. The tests replace the generated `content/docs/` and `out/`
trees with fixture builds and serve the export over HTTP. Run
`npm run test:assembly` separately for the assembly and settings fixtures.
Run `node --test tests/deploy.test.ts` to check the deploy guards. It needs no
build or installed dependencies and doesn't contact Cloudflare.
