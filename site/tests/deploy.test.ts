import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { test, type TestContext } from 'node:test';
import { promisify } from 'node:util';
import { exportFixtures } from './export-fixtures.ts';

const exec = promisify(execFile);
const site = resolve(import.meta.dirname, '..');

function wranglerStub(t: TestContext) {
  const scratch = resolve(site, '../target/scratch');
  mkdirSync(scratch, { recursive: true });
  const cwd = mkdtempSync(join(scratch, 'docs-deploy-'));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  const calls = join(cwd, 'wrangler-args');
  writeFileSync(join(cwd, 'wrangler'), '#!/bin/sh\nprintf "%s\\n" "$@" > "$WRANGLER_CALL_LOG"\n', { mode: 0o755 });
  const env = {
    ...process.env,
    PATH: `${cwd}:${process.env.PATH}`,
    WRANGLER_CALL_LOG: calls,
    DOCS_SITE_DEPLOY: undefined,
    CLOUDFLARE_API_TOKEN: undefined,
  };
  return {
    env,
    calls,
    run(variables: Record<string, string>) {
      return exec(join(site, 'scripts/deploy.sh'), [], { cwd, env: { ...env, ...variables } });
    },
  };
}

test('deploy.sh skips when the opt-in variable is unset even with a token', async (t) => {
  const wrangler = wranglerStub(t);
  const { stdout } = await wrangler.run({ CLOUDFLARE_API_TOKEN: 'fixture-token' });
  assert.match(stdout, /Skipping docs deployment: DOCS_SITE_DEPLOY is not true/);
  assert.equal(existsSync(wrangler.calls), false);
});

test('the export is built and deploy.sh reports a missing token', { timeout: 800_000 }, async (t) => {
  const wrangler = wranglerStub(t);
  const { api } = await exportFixtures(t, site);
  const out = join(site, 'out');
  rmSync(out, { recursive: true, force: true });
  await exec(join(site, 'scripts/build.sh'), ['--build-ck'], {
    cwd: site,
    env: { ...wrangler.env, DOCS_SITE_DEPLOY: 'true', GITHUB_API_URL: api, GITHUB_TOKEN: '', GITHUB_STEP_SUMMARY: '' },
    timeout: 780_000,
    maxBuffer: 8 * 1024 * 1024,
  });
  const { stdout } = await wrangler.run({ DOCS_SITE_DEPLOY: 'true' });
  assert.match(stdout, /Skipping docs deployment: CLOUDFLARE_API_TOKEN is not set/);
  assert.equal(existsSync(wrangler.calls), false);
  assert.ok(statSync(join(out, 'index.html')).isFile());
  assert.ok(statSync(join(out, '404.html')).isFile());
});

test('deploy.sh invokes Wrangler with the static assets config when both gates are set', async (t) => {
  const wrangler = wranglerStub(t);
  await wrangler.run({ DOCS_SITE_DEPLOY: 'true', CLOUDFLARE_API_TOKEN: 'fixture-token' });
  const args = readFileSync(wrangler.calls, 'utf8').trimEnd().split('\n');
  const configPath = join(site, 'wrangler.jsonc');
  assert.deepEqual(args, ['deploy', '--config', configPath]);
  const config = JSON.parse(readFileSync(configPath, 'utf8'));
  assert.equal(resolve(dirname(configPath), config.assets.directory), join(site, 'out'));
});
