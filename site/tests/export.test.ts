import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { once } from 'node:events';
import { readdirSync, readFileSync, rmSync, statSync } from 'node:fs';
import { join, relative, resolve, sep } from 'node:path';
import { createInterface } from 'node:readline';
import { test, type TestContext } from 'node:test';
import { promisify } from 'node:util';
import { staticClient } from 'fumadocs-core/search/client/orama-static';
import { chromium, type Browser, type Page } from 'playwright';
import { commandPhrase, exportFixtures, modulePhrase, verifiedId } from './export-fixtures.ts';

const site = resolve(import.meta.dirname, '..');
const out = join(site, 'out');
const exec = promisify(execFile);
const alpha = 'CortexKit is alpha software: its settings, stored data and interfaces can change between versions.';
const placeholder = "This module's page is not published yet.";
const moduleRoute = `/modules/${verifiedId}`;
const components: { id: string; name: string }[] = JSON.parse(readFileSync(join(site, 'components.json'), 'utf8'));

function build(api: string, ck: string, ...args: string[]) {
  return exec(join(site, 'scripts/build.sh'), args, {
    cwd: site,
    env: { ...process.env, GITHUB_API_URL: api, GITHUB_TOKEN: '', GITHUB_STEP_SUMMARY: '', CK_BIN: ck },
    timeout: 240_000,
  });
}

async function serveExport(t: TestContext) {
  const server = spawn(join(site, 'node_modules/.bin/serve'), [
    out, '--listen', 'tcp://127.0.0.1:0', '--no-clipboard', '--no-request-logging',
  ], { cwd: site, env: { ...process.env, NO_UPDATE_CHECK: '1' }, stdio: ['ignore', 'pipe', 'inherit'] });
  const closed = once(server, 'close');
  t.after(async () => {
    // serve shuts down gracefully on SIGTERM and waits for open connections,
    // and teardown can run while the browser still holds some. Force it after
    // a few seconds so a lingering connection can't hang the test run.
    server.kill();
    const force = setTimeout(() => server.kill('SIGKILL'), 5_000);
    await closed;
    clearTimeout(force);
  });
  const lines = createInterface({ input: server.stdout });
  for await (const line of lines) {
    const url = /Accepting connections at (http:\/\/127\.0\.0\.1:\d+)/.exec(line)?.[1];
    if (url) return url;
  }
  throw new Error('Static export server exited without listening');
}

async function open(page: Page, origin: string, route: string) {
  const response = await page.goto(origin + route);
  assert.ok(response?.ok(), `GET ${route} returned ${response?.status()}`);
}

async function find(page: Page, phrase: string) {
  await page.locator('#nd-sidebar').getByRole('button', { name: /^Search\b/ }).click();
  const dialog = page.getByRole('dialog');
  await dialog.getByRole('combobox', { name: 'Search' }).fill(phrase);
  return dialog;
}

async function snapshot(browser: Browser, origin: string) {
  const routes = readdirSync(out, { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile() && entry.name.endsWith('.html'))
    .map((entry) => `/${relative(out, join(entry.parentPath, entry.name)).split(sep).join('/')}`.replace(/index\.html$/, ''))
    .sort();
  const page = await browser.newPage({ javaScriptEnabled: false });
  try {
    const text = [];
    for (const route of routes) {
      await open(page, origin, route);
      text.push([route, await page.locator('body').innerText()]);
    }
    return text;
  } finally {
    await page.close();
  }
}

test('fixture builds serve searchable, light-only docs and remove stale module content', { timeout: 900_000 }, async (t) => {
  const { api, ckDouble, breakChecksum } = await exportFixtures(t, site);
  await build(api, ckDouble);
  const origin = await serveExport(t);
  const browser = await chromium.launch();
  t.after(() => browser.close());
  const page = await browser.newPage({ viewport: { width: 1440, height: 900 }, colorScheme: 'light' });
  page.setDefaultTimeout(15_000);

  await t.test('renders the five navigation sections in order', async () => {
    await open(page, origin, '/');
    const sections = page.locator('#nd-sidebar').getByText(/^(Getting started|Using ck|How it works|Modules|Troubleshooting)$/);
    assert.deepEqual(await sections.allTextContents(), ['Getting started', 'Using ck', 'How it works', 'Modules', 'Troubleshooting']);
  });

  await t.test('follows search results for stack, verified module and command body text', async () => {
    for (const [phrase, route, title] of [
      ['shared tools, memory, and credentials', '/getting-started', 'What CortexKit is'],
      [modulePhrase, moduleRoute, 'Message Bus'],
      [commandPhrase, '/using-ck/reference/alpha', 'ck alpha'],
    ]) {
      await open(page, origin, '/');
      const dialog = await find(page, phrase);
      await dialog.getByRole('option').filter({ hasText: phrase }).click();
      await page.waitForURL((url) => url.pathname.replace(/\/$/, '') === route);
      await page.getByRole('heading', { level: 1, name: title, exact: true }).waitFor();
      await page.locator('article').getByText(phrase).waitFor();
    }
    const help = await page.locator('article pre').innerText();
    assert.match(help, /Alpha command with <PATH> and \{x\}\./);
  });

  await t.test('scrolls to a settings heading from a direct fragment URL', async () => {
    await open(page, origin, `${moduleRoute}#/backup/max_size`);
    await page.waitForFunction(() => {
      const box = document.getElementById('/backup/max_size')?.getBoundingClientRect();
      return box && window.scrollY > 0 && box.top >= 0 && box.bottom <= window.innerHeight;
    });
    assert.equal(new URL(page.url()).hash, '#/backup/max_size');
    assert.equal(await page.locator('h3[id="/backup/max_size"] code').innerText(), '/backup/max_size');
  });

  await t.test('shows one alpha notice in the same light theme even with a dark system preference', async () => {
    for (const route of ['/', moduleRoute, '/modules/insula']) {
      const colours = [];
      for (const colorScheme of ['light', 'dark'] as const) {
        await page.emulateMedia({ colorScheme });
        await open(page, origin, route);
        assert.equal(await page.evaluate(() => matchMedia('(prefers-color-scheme: dark)').matches), colorScheme === 'dark');
        assert.equal(await page.getByText(alpha, { exact: true }).count(), 1, route);
        assert.equal(await page.locator('html.dark').count(), 0, route);
        assert.equal(await page.locator('[data-theme-toggle], button[aria-label*="theme" i]').count(), 0, route);
        assert.equal(await page.locator('[style*="--shiki-dark"]').count(), 0, route);
        colours.push(await page.locator('body').evaluate((body) => {
          const style = getComputedStyle(body);
          return [style.backgroundColor, style.color];
        }));
      }
      assert.deepEqual(colours[1], colours[0], route);
    }
  });

  await t.test('renders raw HTML as text and leaves no forbidden link targets or module images', async () => {
    await open(page, origin, moduleRoute);
    const article = page.locator('article');
    const body = await article.innerText();
    assert.ok(body.includes('<script id="fixture-script">/* example only */</script>'));
    assert.ok(body.includes('<div id="fixture-div">Raw block HTML</div>'));
    assert.ok(body.includes("Literal {1+1} and import x from 'y'."));
    assert.equal(await page.locator('#fixture-script, #fixture-div').count(), 0);
    assert.equal(await article.locator('[href^="javascript:" i], [href^="data:" i]').count(), 0);
    assert.equal(await article.locator('img').count(), 0);
    assert.deepEqual(await article.getByRole('heading', { level: 1 }).allTextContents(), ['Message Bus']);
  });

  await t.test('exports all placeholder pages with their module names', async () => {
    for (const { id, name } of components.filter(({ id }) => id !== verifiedId)) {
      assert.ok(statSync(join(out, 'modules', id, 'index.html')).isFile(), id);
      await open(page, origin, `/modules/${id}`);
      assert.equal(await page.getByRole('heading', { level: 1, name, exact: true }).count(), 1, id);
      assert.equal(await page.getByText(placeholder, { exact: true }).count(), 1, id);
      assert.equal(await page.locator('article img').count(), 0, id);
    }
  });

  await t.test('the sitemap names every module page and only pages that exist', () => {
    const pages = [...readFileSync(join(out, 'sitemap.xml'), 'utf8').matchAll(/<loc>https:\/\/docs\.cortexkit\.io\/([^<]*)<\/loc>/g)].map(([, path]) => path);
    for (const { id } of components) assert.ok(pages.includes(`modules/${id}/`), id);
    for (const path of pages) assert.ok(statSync(join(out, path, 'index.html')).isFile(), path);
  });

  await t.test('a clean replay of the same assembly exports the same routes and visible text', async () => {
    const initial = await snapshot(browser, origin);
    assert.ok(initial.some(([route]) => route === `${moduleRoute}/`));
    assert.ok(initial.some(([route]) => route === '/using-ck/reference/alpha/'));
    // Keep the assembled input, but do not let the replay use compiler output or caches.
    for (const output of ['.next', '.source', 'out']) rmSync(join(site, output), { recursive: true, force: true });
    await build('http://127.0.0.1:1', 'no-ck', '--replay');
    assert.deepEqual(await snapshot(browser, origin), initial);
  });

  await t.test('after a checksum failure the placeholder replaces the module in the export and search', async () => {
    // The client caches databases by URL. Query the rebuilt file under a
    // fresh URL rather than reusing the database loaded from the first export.
    const search = (revision: string) => staticClient({ from: `${origin}/api/search?revision=${revision}` }).search('finches');
    assert.ok((await search('verified')).some(({ url }) => url.replace(/\/$/, '') === moduleRoute));
    breakChecksum();
    const { stdout } = await build(api, ckDouble);
    assert.ok(stdout.includes(`module ${verifiedId}: SHA-256 checksum mismatch`));
    const fresh = await browser.newPage();
    try {
      await open(fresh, origin, moduleRoute);
      assert.equal(await fresh.getByText(placeholder, { exact: true }).count(), 1);
      assert.ok(!(await fresh.locator('article').innerText()).includes(modulePhrase));
    } finally {
      await fresh.close();
    }
    assert.deepEqual(await search('placeholder'), []);
  });
});

test('real ck build exports one command reference page per built-in domain', { timeout: 300_000 }, async (t) => {
  const { api, ckDouble } = await exportFixtures(t, site);
  const ck = process.env.CK_BIN || resolve(site, '../target/release/ck');
  const home = resolve(ckDouble, '..');
  const { stdout } = await exec(ck, ['--help'], {
    env: { NODE_ENV: process.env.NODE_ENV, HOME: home, XDG_DATA_HOME: home, PATH: home },
  });
  const commands = /^commands:\r?\n((?: +\S[^\n]*\n)+)/m.exec(stdout)?.[1];
  assert.ok(commands, 'real ck --help has a commands block');
  const expected = commands.trim().split('\n').map((line) => line.trim().split(/\s+/)[0])
    .filter((command) => command !== 'help').sort();
  await build(api, ck);
  for (const page of ['index.html', '404.html']) assert.ok(statSync(join(out, page)).isFile(), page);

  const directory = join(out, 'using-ck/reference');
  const exported = readdirSync(directory, { withFileTypes: true }).filter((entry) => entry.isDirectory())
    .map(({ name }) => name).sort();
  assert.deepEqual(exported, expected);
  for (const domain of expected) assert.ok(statSync(join(directory, domain, 'index.html')).isFile(), domain);
});
