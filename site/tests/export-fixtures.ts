import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { join, resolve } from 'node:path';
import type { TestContext } from 'node:test';

export const modulePhrase = 'Copper finches remember their backup schedule';
export const commandPhrase = 'Calibrate the copper compass';
export const verifiedId = 'ckbus';

export function writeCkDouble(path: string, beta = "printf '%s\\n' 'Beta help.'") {
  writeFileSync(path, [
    '#!/bin/sh',
    'top_help() {',
    "  printf '%s\\n' 'ck fixture' 'commands:' '  help     Show help for a command' '  alpha    First domain' '\tbeta    Second domain' '' 'flags:' '  --help    Show help'",
    '}',
    'case "$*" in',
    '  "--help") top_help ;;',
    `  "help alpha") printf '%s\\n' 'Alpha command with <PATH> and {x}.' '\`\`\`' 'Still in the same code block.' '${commandPhrase}.' ;;`,
    `  "help beta") ${beta} ;;`,
    '  *) exit 2 ;;',
    'esac',
    '',
  ].join('\n'), { mode: 0o755 });
}

export async function exportFixtures(t: TestContext, site: string) {
  const scratch = resolve(site, '../target/scratch');
  mkdirSync(scratch, { recursive: true });
  const directory = mkdtempSync(join(scratch, 'docs-export-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const ckDouble = join(directory, 'ck fixture');
  writeCkDouble(ckDouble);

  const filename = `module-${verifiedId}.md`;
  const body = [
    '# Release title is ignored', '', `${modulePhrase}.`, '',
    '<script id="fixture-script">/* example only */</script>', '',
    '<div id="fixture-div">Raw block HTML</div>', '',
    "Literal {1+1} and import x from 'y'.", '',
    '[unsafe](javascript:alert(1)) and ![Diagram](https://example.com/a.png)', '',
    '```json', '{"limit": 1024}', '```', '',
    ...Array(24).fill('More detail on the backup schedule.\n'),
    '## Settings', '', '### `/backup/max_size`', '', 'Sets the backup size limit.', '',
    ...Array(24).fill('More detail on the backup size limit.\n'),
  ].join('\n');
  const digest = createHash('sha256').update(body).digest('hex');
  let sidecar = `${digest}  ${filename}\n`;
  let api: string;
  const server = createServer((request, response) => {
    const url = request.url ?? '';
    if (/^\/repos\/[^/]+\/[^/]+\/releases\?per_page=100&page=1$/.test(url)) {
      const releases = url.startsWith('/repos/cortexkit/subconscious/') ? [{
        tag_name: 'subc-core-v1.2.3', draft: false, prerelease: false,
        published_at: '2026-01-01T00:00:00Z',
        assets: [filename, `${filename}.sha256`].map((name) => ({
          name, browser_download_url: `${api}/download/${name}`,
        })),
      }] : [];
      response.end(JSON.stringify(releases));
    } else if (url === `/download/${filename}`) {
      response.end(body);
    } else if (url === `/download/${filename}.sha256`) {
      response.end(sidecar);
    } else {
      response.writeHead(404).end();
    }
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => new Promise<void>((done) => {
    server.close(() => done());
    // close() waits for active connections; a client's kept-alive request must not hang teardown.
    server.closeAllConnections();
  }));
  const address = server.address();
  assert(address && typeof address === 'object');
  api = `http://127.0.0.1:${address.port}`;

  return { api, ckDouble, breakChecksum: () => { sidecar = '0'.repeat(64); } };
}
