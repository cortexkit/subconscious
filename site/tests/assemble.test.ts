import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { join, resolve } from 'node:path';
import { test, type TestContext } from 'node:test';
import { promisify } from 'node:util';
import { oramaStaticClient } from 'fumadocs-core/search/client/orama-static';
import { writeCkDouble } from './export-fixtures.ts';

const site = resolve(import.meta.dirname, '..');
const exec = promisify(execFile);
const placeholder = "This module's page is not published yet.";
const realCk = resolve(site, '../target/release/ck');

type Reply = { status?: number; body: string | Buffer } | { disconnect: true };

async function fixture(t: TestContext, ids?: string[]) {
  const scratch = resolve(site, '../target/scratch');
  mkdirSync(scratch, { recursive: true });
  const root = mkdtempSync(join(scratch, 'assemble-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));

  const fixtureSite = join(root, 'site');
  const stack = join(root, 'docs/site');
  const content = join(fixtureSite, 'content/docs');
  const script = join(fixtureSite, 'scripts/assemble.ts');
  const summary = join(root, 'summary.md');
  const ckBin = join(root, 'ck fixture');
  writeCkDouble(ckBin);
  cpSync(join(site, 'scripts'), join(fixtureSite, 'scripts'), { recursive: true });
  cpSync(join(site, 'package.json'), join(fixtureSite, 'package.json'));
  cpSync(join(site, 'components.json'), join(fixtureSite, 'components.json'));
  cpSync(resolve(site, '../docs/site'), stack, { recursive: true });
  symlinkSync(join(site, 'node_modules'), join(fixtureSite, 'node_modules'), 'junction');
  if (ids) writeFileSync(join(fixtureSite, 'components.json'), JSON.stringify(ids.map((id) => ({
    id, repository: `example/${id}`, name: `Plain name for ${id}`, description: `Description for ${id}`,
    ...(id === 'prefix' ? { tagPrefix: 'docs-' } : {}),
  }))));

  const replies = new Map<string, Reply>();
  const requests: { url: string; authorization: string | undefined }[] = [];
  const server = createServer((request, response) => {
    const url = request.url ?? '';
    requests.push({ url, authorization: request.headers.authorization });
    const reply = replies.get(url);
    if (reply && 'disconnect' in reply) {
      request.socket.destroy();
      return;
    }
    const listing = /^\/repos\/[^/]+\/[^/]+\/releases\?per_page=100&page=1$/.test(url);
    response.writeHead(reply?.status ?? (reply || listing ? 200 : 404));
    response.end(reply?.body ?? '[]');
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => new Promise<void>((done) => server.close(() => done())));
  const address = server.address();
  assert(address && typeof address === 'object');
  const api = `http://127.0.0.1:${address.port}`;

  const listPath = (id: string, page = 1) => `/repos/example/${id}/releases?per_page=100&page=${page}`;
  function list(id: string, data: unknown[], page = 1) {
    replies.set(listPath(id, page), { body: JSON.stringify(data) });
  }

  function release(tag: string, day: number, draft = false, prerelease = false) {
    return {
      tag_name: tag, draft, prerelease,
      published_at: `2026-01-${String(day).padStart(2, '0')}T00:00:00Z`,
      assets: [] as { name: string; browser_download_url: string }[],
    };
  }

  function pair(id: string, item: ReturnType<typeof release>, body: string | Buffer, sidecar?: string) {
    const name = `module-${id}.md`;
    const pagePath = `/download/${id}/${item.tag_name}/${name}`;
    const sidecarPath = `${pagePath}.sha256`;
    const digest = createHash('sha256').update(body).digest('hex');
    item.assets = [
      { name, browser_download_url: api + pagePath },
      { name: `${name}.sha256`, browser_download_url: api + sidecarPath },
    ];
    replies.set(pagePath, { body });
    replies.set(sidecarPath, { body: sidecar ?? `${digest}  ${name}\n` });
    return { item, digest, pagePath, sidecarPath };
  }

  function runAssembly(variables: Record<string, string> = {}) {
    return exec(process.execPath, [script], {
      cwd: root,
      encoding: 'utf8',
      env: { ...process.env, CK_BIN: 'ck fixture', GITHUB_API_URL: api, GITHUB_TOKEN: '', GITHUB_STEP_SUMMARY: '', ...variables },
    });
  }

  async function run(variables: Record<string, string> = {}) {
    return (await runAssembly(variables)).stdout;
  }

  function modulePage(id: string) {
    return readFileSync(join(content, 'modules', `${id}.md`), 'utf8');
  }

  function manifest() {
    return JSON.parse(readFileSync(join(fixtureSite, '.assembled/manifest.json'), 'utf8')).modules;
  }

  return { fixtureSite, stack, content, summary, ckBin, run, runAssembly, modulePage, manifest, list, listPath, release, pair, api, replies, requests };
}

function listFixtureToken(fixtureSite: string, token: string) {
  // Add a synthetic entry to the copied policy so tests need no real seat names.
  const checker = join(fixtureSite, 'scripts/check-public-text.ts');
  const original = readFileSync(checker, 'utf8');
  const marker = 'const seatNameHashes = new Set([\n';
  const digest = createHash('sha256').update(token).digest('hex');
  const updated = original.replace(marker, `${marker}  '${digest}',\n`);
  assert.notEqual(updated, original, 'the fixture must add its digest to the policy');
  writeFileSync(checker, updated);
  return checker;
}

test('assembly drops stack source files removed since the previous run', async (t) => {
  const { stack, content, run } = await fixture(t);
  const page = 'how-it-works/removed-page.md';
  const body = '---\ntitle: Temporary page\n---\n\nOnly in the first assembly.\n';
  writeFileSync(join(stack, page), body);

  await run();
  assert.equal(readFileSync(join(content, page), 'utf8'), body);
  assert.ok(!existsSync(join(content, 'module-template.md')));

  rmSync(join(stack, page));
  await run();
  assert.ok(!existsSync(join(content, page)), `${page} survived the second assembly`);
  const retained = 'getting-started/index.md';
  assert.equal(readFileSync(join(content, retained), 'utf8'), readFileSync(join(stack, retained), 'utf8'));
});

test('assembly orders, writes and reports every module placeholder', async (t) => {
  const { content, summary, run, modulePage, manifest } = await fixture(t);
  writeFileSync(summary, 'Earlier step\n');
  const report = await run({ GITHUB_STEP_SUMMARY: summary });

  const components: { id: string; name: string; description: string }[] = JSON.parse(
    readFileSync(join(site, 'components.json'), 'utf8'),
  );
  const ids = 'ckbus subc-mcp aft insula claustrum engram synapse magic-context fusiform astrocyte striatum broca thalamus-harness cingulate entorhinal prefrontal cerebellum plexus basal callosum occipital colliculus motor'.split(' ');
  assert.deepEqual(components.map(({ id }) => id), ids);
  assert.deepEqual(JSON.parse(readFileSync(join(content, 'meta.json'), 'utf8')).pages, [
    'getting-started', 'using-ck', 'how-it-works', 'modules', 'troubleshooting',
  ]);
  assert.deepEqual(JSON.parse(readFileSync(join(content, 'modules/meta.json'), 'utf8')), {
    title: 'Modules',
    pages: ids,
  });

  const outcomes = manifest();
  assert.deepEqual(Object.keys(outcomes), ids);
  for (const { id, name, description } of components) {
    const markdown = modulePage(id);
    assert.ok(markdown.includes(`\ntitle: ${JSON.stringify(name)}\n`), id);
    assert.ok(markdown.includes(`\ndescription: ${JSON.stringify(description)}\n`), id);
    assert.ok(markdown.includes(`\n${placeholder}\n`), id);
    assert.deepEqual(outcomes[id], { reason: 'no release page available' }, id);
  }

  assert.equal(report, ids.map((id) => `module ${id}: no release page available\n`).join(''));
  assert.equal(readFileSync(summary, 'utf8'), `Earlier step\n${report}`);
});

test("a module's short address leads to its page, except the one with a site of its own", async (t) => {
  const { fixtureSite, run } = await fixture(t);
  await run();
  const lines = readFileSync(join(fixtureSite, 'public/_redirects'), 'utf8').split('\n');
  assert.ok(lines.includes('/aft /modules/aft 302'));
  assert.ok(lines.includes('/aft/ /modules/aft 302'));
  assert.ok(!lines.some((line) => line.includes('magic-context')));
  assert.ok(lines.includes('/modules/ /how-it-works/modules-and-daemon 302'));
});

test('assembly selects the newest eligible release carrying both assets', async (t) => {
  const ids = ['newest', 'draft', 'prerelease', 'missing-asset', 'prefix'];
  const { run, modulePage, manifest, list, release, pair, requests } = await fixture(t, ids);
  const expected = new Map(ids.map((id) => {
    const body = `Verified page for ${id}.\n`;
    const digest = createHash('sha256').update(body).digest('hex');
    const chosen = pair(id, release('docs-chosen', 2, false, id === 'prerelease'), body, digest.toUpperCase());
    const older = pair(id, release('docs-older', 1), 'Older good page.\n');
    const newer = id === 'draft' ? pair(id, release('docs-draft', 3, true), 'Draft page.\n').item
      : id === 'prefix' ? pair(id, release('other-tag', 3), 'Other tag page.\n').item
      : id === 'missing-asset' ? pair(id, release('docs-incomplete', 3), 'Incomplete page.\n').item
      : null;
    if (newer && id === 'missing-asset') newer.assets.shift();
    list(id, [older.item, ...(newer ? [newer] : []), chosen.item]);
    return [id, { tag: chosen.item.tag_name, digest, body }];
  }));

  assert.equal(await run({ GITHUB_TOKEN: 'fixture-token' }), '');
  assert.ok(requests.filter(({ url }) => url.startsWith('/repos/')).every(({ authorization }) =>
    authorization === 'Bearer fixture-token'));
  const outcomes = manifest();
  for (const [id, { tag, digest, body }] of expected) {
    assert.deepEqual(outcomes[id], { tag, digest }, id);
    assert.ok(modulePage(id).includes(body), id);
  }
  assert.deepEqual(requests.filter(({ url }) => url.startsWith('/download/')).map(({ url }) => url).sort(),
    ids.flatMap((id) => [`/download/${id}/docs-chosen/module-${id}.md`, `/download/${id}/docs-chosen/module-${id}.md.sha256`]).sort());
});

test('a corrected page replaces the released page that it was made for, and no other', async (t) => {
  const f = await fixture(t, ['alpha']);
  const old = f.pair('alpha', f.release('v1', 1), '# Alpha\n\nRun the wrong command.');
  const correction = join(f.fixtureSite, 'page-corrections/alpha');
  mkdirSync(correction, { recursive: true });
  writeFileSync(join(correction, `${old.digest}.md`), '# Alpha\n\nRun the right command.');
  f.list('alpha', [old.item]);
  await f.run();
  assert.match(f.modulePage('alpha'), /Run the right command\./);
  assert.doesNotMatch(f.modulePage('alpha'), /wrong/);

  const next = f.pair('alpha', f.release('v2', 2), '# Alpha\n\nA newer page.');
  f.list('alpha', [next.item, old.item]);
  await f.run();
  assert.match(f.modulePage('alpha'), /A newer page\./);
});

test('assembly requests up to ten pages of 100 releases before choosing', async (t) => {
  const { run, manifest, list, listPath, release, pair, requests } = await fixture(t, ['paged']);
  const filler = release('no-assets', 1);
  const early = pair('paged', release('earlier-publication', 2), 'Page from first API batch.\n');
  const late = pair('paged', release('later-publication', 3), 'Page from last API batch.\n');
  list('paged', [early.item, ...Array(99).fill(filler)]);
  for (let page = 2; page < 10; page++) list('paged', Array(100).fill(filler), page);
  list('paged', [...Array(99).fill(filler), late.item], 10);

  await run();
  assert.deepEqual(requests.filter(({ url }) => url.startsWith('/repos/')).map(({ url }) => url),
    Array.from({ length: 10 }, (_, index) => listPath('paged', index + 1)));
  assert.deepEqual(manifest().paged, { tag: late.item.tag_name, digest: late.digest });
});

test('assembly reports refused release pages and leaves their placeholders', async (t) => {
  const failures = {
    checksum: 'SHA-256 checksum mismatch',
    filename: 'invalid SHA-256 sidecar',
    malformed: 'invalid SHA-256 sidecar',
    oversized: 'release page exceeds 256 KiB',
    encoding: 'release page is not valid UTF-8',
    absent: 'no release page available',
  };
  const { summary, run, modulePage, manifest, list, release, pair } = await fixture(t, Object.keys(failures));
  const body = 'Refused release body.\n';
  const checksum = pair('checksum', release('new', 2), body, 'a'.repeat(64));
  list('checksum', [checksum.item, pair('checksum', release('old', 1), 'Older good page.\n').item]);
  const digest = createHash('sha256').update(body).digest('hex');
  list('filename', [pair('filename', release('new', 2), body, `${digest}  module-other.md\n`).item]);
  list('malformed', [pair('malformed', release('new', 2), body, 'not-a-digest').item]);
  list('oversized', [pair('oversized', release('new', 2), 'é'.repeat(128 * 1024) + '\n').item]);
  list('encoding', [pair('encoding', release('new', 2), Buffer.from([0xc3, 0x28])).item]);

  const report = await run({ GITHUB_STEP_SUMMARY: summary });
  const outcomes = manifest();
  for (const [id, reason] of Object.entries(failures)) {
    assert.ok(modulePage(id).includes(`\ntitle: "Plain name for ${id}"\n`), id);
    assert.ok(modulePage(id).includes(`\n${placeholder}\n`), id);
    assert.deepEqual(outcomes[id], { reason }, id);
  }
  assert.equal(report, Object.entries(failures).map(([id, reason]) => `module ${id}: ${reason}\n`).join(''));
  assert.equal(readFileSync(summary, 'utf8'), report);
});

test('a sanitizer exception refuses only its release page', async (t) => {
  const { fixtureSite, summary, run, modulePage, manifest, list, release, pair } = await fixture(t, ['refused', 'published']);
  const sanitizer = join(fixtureSite, 'scripts/module-markdown.ts');
  renameSync(sanitizer, join(fixtureSite, 'scripts/module-markdown-original.ts'));
  writeFileSync(sanitizer, `
import { sanitizeModulePage as original } from './module-markdown-original.ts';
export function sanitizeModulePage(source: string) {
  if (source.startsWith('Simulated exception')) throw new Error(source);
  return original(source);
}
`);
  const refused = pair('refused', release('current', 2), 'Simulated exception\nuntrusted report text\n');
  const published = pair('published', release('current', 2), 'A separate verified page.\n');
  list('refused', [refused.item]);
  list('published', [published.item]);

  const reason = 'release page could not be sanitized';
  const report = await run({ GITHUB_STEP_SUMMARY: summary });
  assert.equal(report, `module refused: ${reason}\n`);
  assert.equal(readFileSync(summary, 'utf8'), report);
  assert.match(modulePage('refused'), /This module's page is not published yet\./);
  assert.doesNotMatch(modulePage('refused'), /Simulated exception/);
  assert.match(modulePage('published'), /A separate verified page\./);
  assert.deepEqual(manifest(), { refused: { reason }, published: { tag: 'current', digest: published.digest } });
});

test('assembly replaces a previously verified module body when its checksum breaks', async (t) => {
  const { run, modulePage, manifest, list, release, pair, replies } = await fixture(t, ['changing']);
  const body = 'Distinct body from the first assembly.\n';
  const good = pair('changing', release('current', 2), body);
  list('changing', [good.item]);

  assert.equal(await run(), '');
  assert.ok(modulePage('changing').includes(body));
  assert.deepEqual(manifest().changing, { tag: 'current', digest: good.digest });

  replies.set(good.sidecarPath, { body: 'a'.repeat(64) });
  assert.equal(await run(), 'module changing: SHA-256 checksum mismatch\n');
  assert.ok(!modulePage('changing').includes(body));
  assert.ok(modulePage('changing').includes(placeholder));
  assert.deepEqual(manifest().changing, { reason: 'SHA-256 checksum mismatch' });
});

test('assembly checks even unpublished stack files for whole, case-sensitive seat names', async (t) => {
  const { fixtureSite, stack, run, requests } = await fixture(t, ['test-module']);
  const directory = join(stack, 'how-it-works');
  const token = 'TEST1234';
  listFixtureToken(fixtureSite, token);
  writeFileSync(join(directory, 'notes.txt'), `AFT, ${token.toLowerCase()}, prefix${token} and ${token}2 are allowed.\n`);
  await run();
  assert.equal(requests.length, 1);
  requests.length = 0;

  writeFileSync(join(directory, 'notes.txt'), `A label: (${token}).\n`);
  await assert.rejects(run(), { code: 1, stderr: /docs\/site\/how-it-works\/notes\.txt: forbidden seat-name token/ });
  assert.deepEqual(requests, [], 'invalid authored text is caught before release retrieval');
});

test('assembly rejects forbidden text in a verified release and names the module', async (t) => {
  const { fixtureSite, run, list, release, pair } = await fixture(t, ['test-module']);
  const token = 'TEST1234';
  listFixtureToken(fixtureSite, token);
  list('test-module', [pair('test-module', release('current', 2), `A label: ${token}.\n`).item]);

  await assert.rejects(run(), { code: 1, stderr: /module test-module: .*forbidden seat-name token/ });
});

test('replay text check allows JSON and reports a listed token and its file', async (t) => {
  const { fixtureSite, content, run } = await fixture(t, []);
  const token = 'A9';
  const checker = listFixtureToken(fixtureSite, token);
  await run();
  const file = join(content, 'notes.txt');
  const check = () => exec(process.execPath, [checker]);

  writeFileSync(file, 'JSON is allowed.\n');
  await check();

  writeFileSync(file, `JSON and (${token}).\n`);
  await assert.rejects(check(), { code: 1, stderr: /site\/content\/docs\/notes\.txt: forbidden seat-name token A9\b/ });
});

test('assembly fails and names the repository when listing returns 500 or 429 on a later run', async (t) => {
  const { run, listPath, replies } = await fixture(t, ['available', 'unavailable']);
  await run();
  for (const status of [500, 429]) {
    replies.set(listPath('unavailable'), { status, body: '[]' });
    await assert.rejects(run(), { code: 1, stderr: new RegExp(`example/unavailable: list releases: HTTP ${status}`) });
  }
});

test('a missing repository is an error, unless the module is marked as not public yet', async (t) => {
  const { fixtureSite, run, listPath, replies } = await fixture(t, ['private']);
  replies.set(listPath('private'), { status: 404, body: '{}' });
  await assert.rejects(run(), { code: 1, stderr: /example\/private: list releases: HTTP 404/ });

  const file = join(fixtureSite, 'components.json');
  const components = JSON.parse(readFileSync(file, 'utf8'));
  writeFileSync(file, JSON.stringify(components.map((component: object) => ({ ...component, notPublicYet: true }))));
  await run();
  replies.set(listPath('private'), { status: 500, body: '{}' });
  await assert.rejects(run(), { code: 1, stderr: /example\/private: list releases: HTTP 500/ });
});

test('assembly treats download errors, network errors and malformed release JSON as fatal', async (t) => {
  const { run, list, listPath, release, pair, replies } = await fixture(t, ['failure']);
  const good = pair('failure', release('current', 2), 'Verified page.\n');
  list('failure', [good.item]);
  replies.set(good.pagePath, { status: 404, body: 'Not found' });
  await assert.rejects(run(), { code: 1, stderr: /example\/failure: download module-failure\.md: HTTP 404/ });
  replies.set(good.pagePath, { body: 'Verified page.\n' });
  replies.set(good.sidecarPath, { status: 403, body: 'Forbidden' });
  await assert.rejects(run(), { code: 1, stderr: /example\/failure: download module-failure\.md\.sha256: HTTP 403/ });

  replies.set(listPath('failure'), { disconnect: true });
  await assert.rejects(run(), { code: 1, stderr: /example\/failure: list releases: fetch failed/ });
  replies.set(listPath('failure'), { body: '{invalid JSON' });
  await assert.rejects(run(), { code: 1, stderr: /example\/failure: list releases: malformed release JSON/ });
  list('failure', [{ tag_name: 'broken' }]);
  await assert.rejects(run(), { code: 1, stderr: /example\/failure: list releases: invalid release list/ });
});

test('assembly writes a command reference page and navigation entry for each listed domain', async (t) => {
  const { content, run } = await fixture(t, []);
  await run();
  const reference = join(content, 'using-ck/reference');
  assert.deepEqual(readdirSync(reference).sort(), ['alpha.md', 'beta.md', 'meta.json']);
  assert.deepEqual(JSON.parse(readFileSync(join(reference, 'meta.json'), 'utf8')), {
    title: 'Command reference', pages: ['alpha', 'beta'],
  });
  assert.equal(readFileSync(join(reference, 'beta.md'), 'utf8'), '---\ntitle: "ck beta"\n---\n\n```\nBeta help.\n```\n');
});

for (const [command, diagnostic] of [
  ['top_help', 'returned top-level help'],
  ["printf '%s\\n' 'Useful stdout'; exit 7", 'exited with status 7'],
  ["printf ' \\n'", 'empty help output'],
]) {
  test(`assembly names ck beta when topic help fails: ${diagnostic}`, async (t) => {
    const { ckBin, run } = await fixture(t, []);
    writeCkDouble(ckBin, command);
    await assert.rejects(run(), { code: 1, stderr: new RegExp(`ck beta: ${diagnostic}`) });
  });
}

test('assembly writes exactly the real ck domains, excluding commands installed in PATH and the data home', {
  skip: !existsSync(realCk) && 'build ck with cargo build --release -p subc-core --bin ck',
}, async (t) => {
  const { content, fixtureSite, run } = await fixture(t, []);
  const path = join(fixtureSite, 'caller-bin');
  const data = join(fixtureSite, 'caller-data');
  const home = join(fixtureSite, 'caller-home');
  const managed = join(data, 'cortexkit/bin');
  const env = { NODE_ENV: process.env.NODE_ENV, PATH: path, HOME: home, XDG_DATA_HOME: data };
  for (const dir of [path, managed, home]) mkdirSync(dir, { recursive: true });
  for (const [dir, name] of [[path, 'from-path'], [managed, 'from-data']]) {
    writeFileSync(join(dir, `ck-${name}`), '#!/bin/sh\n[ "$1" = --ck-domain ] && echo "External fixture domain"\n', { mode: 0o755 });
  }

  const { stdout } = await exec(realCk, ['--help'], { env });
  const block = /^commands:\n((?: +\S[^\n]*\n)+)/m.exec(stdout);
  assert.ok(block, 'real ck --help has a commands block');
  const listed = block[1].trim().split('\n').map((line) => line.trim().split(/\s+/)[0])
    .filter((command) => command !== 'help');
  assert.ok(listed.includes('from-path'), 'ck found the PATH fixture without isolation');
  assert.ok(listed.includes('from-data'), 'ck found the data home fixture without isolation');
  const expected = listed.filter((domain) => domain !== 'from-path' && domain !== 'from-data');

  await run({ ...env, CK_BIN: realCk });
  const reference = join(content, 'using-ck/reference');
  assert.deepEqual(readdirSync(reference).sort(), ['meta.json', ...expected.map((domain) => `${domain}.md`)].sort());
  assert.deepEqual(JSON.parse(readFileSync(join(reference, 'meta.json'), 'utf8')).pages, expected);
});

test('verified release pages export as CommonMark while authored MDX still works and command help stays literal and searchable', { timeout: 180_000 }, async (t) => {
  const { fixtureSite, stack, runAssembly, modulePage, manifest, list, release, pair, api, replies } = await fixture(t, ['plain-markdown', 'heading-forms']);
  for (const path of ['app', 'components', 'lib', 'package-lock.json',
    'postcss.config.mjs', 'source.config.ts', 'tsconfig.json']) {
    cpSync(join(site, path), join(fixtureSite, path), { recursive: true });
  }
  cpSync(join(site, 'next.config.mjs'), join(fixtureSite, 'next.original.config.mjs'));
  // Turbopack's root must contain both the fixture and its linked dependencies.
  writeFileSync(join(fixtureSite, 'next.config.mjs'), `
import original from './next.original.config.mjs';
const config = await original;
export default { ...config, turbopack: { ...config.turbopack, root: ${JSON.stringify(resolve(site, '..'))} } };
`);
  writeFileSync(join(stack, 'how-it-works/authored.mdx'), '---\ntitle: Authored MDX\n---\n\n<p>Authored expression {1+1}</p>\n');
  const reference = join(stack, 'using-ck/reference');
  mkdirSync(reference, { recursive: true });
  writeFileSync(join(reference, 'authored.md'), '---\ntitle: Authored Markdown\n---\n\n```\ntrumpetfjord\n```\n');

  const body = [
    '---',
    'title: [malformed front matter',
    'description: Untrusted description',
    '---',
    '# Some Name',
    '',
    "import Foo from './no-release-component.js'",
    'export const frontmatter = { title: "Not the module name" }',
    '',
    'Release expression {1+1}',
    '',
    '<Foo />',
    '',
    '<script id="release-fixture-script">/* example script */</script>',
    '',
    '<div id="release-fixture-div">Literal block HTML</div>',
    '',
    'Literal inline <span>HTML</span>.',
    '',
    '[unsafe](javascript:alert(1)) and ![Image](https://example.com/a.png)',
    '',
    '[Unsafe reference][blocked] and [Relative](./another-page).',
    '',
    '[Get ![badge](https://example.com/badge.svg)](https://example.com/install)',
    '',
    '[![Reference badge][badge]][target]',
    '',
    '[Mail](mailto:docs@example.com) · [Fragment](#/example) · [HTTP](http://example.com)',
    '',
    '~~GFM strikethrough~~',
    '',
    '```',
    'thimbleorchard',
    '```',
    '',
    '[blocked]: data:text/plain,example',
    '[badge]: https://example.com/reference.svg',
    '[target]: https://example.com/reference',
    '',
  ].join('\r\n');
  const { item, digest } = pair('plain-markdown', release('verified', 2), body);
  list('plain-markdown', [item]);
  const headings = pair('heading-forms', release('verified', 2), [
    '---', 'ignored: yes', '---', '', 'Setext heading', '==============', '', '# ATX heading', '',
    '## Settings', '', '### `/login_sharing`', '', 'Controls the quillmarigold policy.', '',
    '### `/login_sharing`', '',
  ].join('\n'));
  list('heading-forms', [headings.item]);

  const { stdout, stderr } = await runAssembly();
  assert.equal(stdout, '');
  assert.equal(stderr, [
    'warning: module heading-forms: module-heading-forms.md:5: demoted H1 to H2',
    'warning: module heading-forms: module-heading-forms.md:8: demoted H1 to H2',
    '',
  ].join('\n'));
  assert.deepEqual(manifest()['plain-markdown'], { tag: 'verified', digest });
  assert.deepEqual(manifest()['heading-forms'], { tag: 'verified', digest: headings.digest });
  assert.match(modulePage('plain-markdown'), /\ndescription: "Description for plain-markdown"\n/);
  assert.doesNotMatch(modulePage('plain-markdown'), /malformed front matter|Untrusted description|Some Name/);
  assert.match(modulePage('heading-forms'), /\nSetext heading\n-+\n\n## ATX heading\n/);

  await exec(join(fixtureSite, 'scripts/build.sh'), ['--replay'], {
    cwd: fixtureSite,
    timeout: 160_000,
  });
  const html = readFileSync(join(fixtureSite, 'out/modules/plain-markdown/index.html'), 'utf8');
  assert.match(html, /<h1[^>]*>Plain name for plain-markdown<\/h1>/);
  assert.equal(html.match(/<h1\b/g)?.length, 1);
  assert.match(html, /import Foo from/);
  assert.match(html, /export const frontmatter/);
  assert.match(html, /<p>Release expression \{1\+1\}<\/p>/);
  assert.match(html, /&lt;Foo \/&gt;/);
  assert.match(html, /&lt;script id=&quot;release-fixture-script&quot;&gt;\/\* example script \*\/&lt;\/script&gt;/);
  assert.match(html, /&lt;div id=&quot;release-fixture-div&quot;&gt;Literal block HTML&lt;\/div&gt;/);
  assert.match(html, /Literal inline &lt;span&gt;HTML&lt;\/span&gt;/);
  assert.doesNotMatch(html, /<Foo\b|<(?:script|div)\b[^>]*id="release-fixture-|<img\b/i);
  assert.doesNotMatch(html, /href="(?:javascript:|data:|\.\/another-page)/i);
  assert.match(html, /<p>unsafe and <a\b[^>]*href="https:\/\/example\.com\/a\.png"[^>]*>Image<\/a><\/p>/);
  assert.match(html, /<p>Unsafe reference and Relative\.<\/p>/);
  assert.match(html, /href="https:\/\/example\.com\/install"[^>]*>Get badge<\/a> <a\b[^>]*href="https:\/\/example\.com\/badge\.svg"[^>]*>badge<\/a>/);
  assert.match(html, /href="https:\/\/example\.com\/reference"[^>]*>Reference badge<\/a> <a\b[^>]*href="https:\/\/example\.com\/reference\.svg"[^>]*>Reference badge<\/a>/);
  assert.match(html, /href="mailto:docs@example\.com"/);
  assert.match(html, /href="#\/example"/);
  assert.match(html, /href="http:\/\/example\.com"/);
  assert.match(html, /<del>GFM strikethrough<\/del>/);

  const headingHtml = readFileSync(join(fixtureSite, 'out/modules/heading-forms/index.html'), 'utf8');
  assert.match(headingHtml, /<h1[^>]*>Plain name for heading-forms<\/h1>/);
  assert.equal(headingHtml.match(/<h1\b/g)?.length, 1);
  assert.match(headingHtml, /<h2\b[^>]*><a\b[^>]*>Setext heading<\/a>/);
  assert.match(headingHtml, /<h2\b[^>]*><a\b[^>]*>ATX heading<\/a>/);
  assert.equal(headingHtml.match(/<h3\b[^>]*\bid="\/login_sharing"/g)?.length, 1);
  assert.match(headingHtml, /<h3\b[^>]*\bid="login_sharing-1"/);
  assert.match(headingHtml, /<div id="nd-toc"[^]*?href="#\/login_sharing"/);
  const authored = readFileSync(join(fixtureSite, 'out/how-it-works/authored/index.html'), 'utf8');
  assert.match(authored, /<p>Authored expression (?:<!-- -->)?2<\/p>/);

  const alpha = readFileSync(join(fixtureSite, 'out/using-ck/reference/alpha/index.html'), 'utf8');
  const help = /<pre\b[^>]*>[^]*?<\/pre>/.exec(alpha)?.[0];
  assert.ok(help, 'command help renders in a code block');
  assert.match(help.replace(/<[^>]*>/g, ''), /Alpha command with &lt;PATH&gt; and \{x\}\.\s*```\s*Still in the same code block\./);

  replies.set('/exported-search', { body: readFileSync(join(fixtureSite, 'out/api/search')) });
  const search = oramaStaticClient({ from: `${api}/exported-search` });
  const results = await search.search('Still in the same code block');
  assert.ok(results.some((result) => /^\/using-ck\/reference\/alpha\/?$/.test(result.url)), 'unique help body text finds the command page');
  const settingResults = await search.search('quillmarigold');
  assert.ok(settingResults.some((result) => /^\/modules\/heading-forms\/?#\/login_sharing$/.test(result.url)),
    'setting body text finds the same fragment as the heading and TOC');
  assert.deepEqual(await search.search('trumpetfjord'), [], 'authored Markdown fences are not indexed');
  assert.deepEqual(await search.search('thimbleorchard'), [], 'module page fences are not indexed');
});
