#!/usr/bin/env bash
set -euo pipefail

if [[ ${DOCS_SITE_DEPLOY:-} != true ]]; then
  echo 'Skipping docs deployment: DOCS_SITE_DEPLOY is not true.'
  exit 0
fi

if [[ -z ${CLOUDFLARE_API_TOKEN:-} ]]; then
  echo 'Skipping docs deployment: CLOUDFLARE_API_TOKEN is not set.'
  exit 0
fi

site=$(cd -- "$(dirname -- "$0")/.." && pwd)
exec wrangler deploy --config "$site/wrangler.jsonc"
