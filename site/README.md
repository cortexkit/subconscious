# CortexKit documentation site

This site uses the Fumadocs Next.js static export template with Node.js 24 and npm.
Run `npm ci` in this directory to install the locked dependencies. Once the docs
have been assembled into `content/docs/`, run `npm run dev` for a local preview
or `NEXT_TELEMETRY_DISABLED=1 npm run build` to export the site to `out/`.

The home page renders `content/docs/getting-started/index.md`. The rest of the
routes come from the paths in `content/docs/`, without a `/docs` prefix. The
`meta.json` files in that tree control the order of the sidebar. Fumadocs exports
the search index as a static file that the browser searches locally.
