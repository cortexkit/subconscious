import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { test, type TestContext } from 'node:test';

const site = resolve(import.meta.dirname, '..');

function fixture(t: TestContext) {
  const scratch = resolve(site, '../target/scratch');
  mkdirSync(scratch, { recursive: true });
  const root = mkdtempSync(join(scratch, 'assemble-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));

  const fixtureSite = join(root, 'site');
  const stack = join(root, 'docs/site');
  const content = join(fixtureSite, 'content/docs');
  const script = join(fixtureSite, 'scripts/assemble.ts');
  const summary = join(root, 'summary.md');
  mkdirSync(join(fixtureSite, 'scripts'), { recursive: true });
  cpSync(join(site, 'scripts/assemble.ts'), script);
  cpSync(join(site, 'package.json'), join(fixtureSite, 'package.json'));
  cpSync(join(site, 'components.json'), join(fixtureSite, 'components.json'));
  cpSync(resolve(site, '../docs/site'), stack, { recursive: true });

  function run(variables: Record<string, string> = {}) {
    return execFileSync(process.execPath, [script], {
      cwd: root,
      encoding: 'utf8',
      env: { ...process.env, GITHUB_STEP_SUMMARY: '', ...variables },
    });
  }

  return { fixtureSite, stack, content, summary, run };
}

test('assembly drops stack source files removed since the previous run', (t) => {
  const { stack, content, run } = fixture(t);
  const page = 'how-it-works/removed-page.md';
  const body = '---\ntitle: Temporary page\n---\n\nOnly in the first assembly.\n';
  writeFileSync(join(stack, page), body);

  run();
  assert.equal(readFileSync(join(content, page), 'utf8'), body);
  assert.ok(!existsSync(join(content, 'module-template.md')));

  rmSync(join(stack, page));
  run();
  assert.ok(!existsSync(join(content, page)), `${page} survived the second assembly`);
  const retained = 'getting-started/index.md';
  assert.equal(readFileSync(join(content, retained), 'utf8'), readFileSync(join(stack, retained), 'utf8'));
});

test('assembly orders, writes and reports every module placeholder', (t) => {
  const { fixtureSite, content, summary, run } = fixture(t);
  writeFileSync(summary, 'Earlier step\n');
  const report = run({ GITHUB_STEP_SUMMARY: summary });

  const components: { id: string; name: string; description: string }[] = JSON.parse(
    readFileSync(join(site, 'components.json'), 'utf8'),
  );
  const ids = 'ckbus subc-mcp inspect aft insula claustrum synapse magic-context fusiform astrocyte striatum broca cingulate entorhinal cerebellum plexus basal callosum occipital'.split(' ');
  assert.deepEqual(components.map(({ id }) => id), ids);
  assert.deepEqual(JSON.parse(readFileSync(join(content, 'meta.json'), 'utf8')).pages, [
    'getting-started', 'using-ck', 'how-it-works', 'modules', 'troubleshooting',
  ]);
  assert.deepEqual(JSON.parse(readFileSync(join(content, 'modules/meta.json'), 'utf8')), {
    title: 'Modules',
    pages: ids,
  });

  const manifest = JSON.parse(readFileSync(join(fixtureSite, '.assembled/manifest.json'), 'utf8'));
  assert.deepEqual(Object.keys(manifest.modules), ids);
  for (const { id, name, description } of components) {
    const markdown = readFileSync(join(content, 'modules', `${id}.md`), 'utf8');
    assert.ok(markdown.includes(`\ntitle: ${JSON.stringify(name)}\n`), id);
    assert.ok(markdown.includes(`\ndescription: ${JSON.stringify(description)}\n`), id);
    assert.ok(markdown.includes("\nThis module's page is not published yet.\n"), id);
    assert.deepEqual(manifest.modules[id], { reason: 'no release page available' }, id);
  }

  assert.equal(report, ids.map((id) => `module ${id}: no release page available\n`).join(''));
  assert.equal(readFileSync(summary, 'utf8'), `Earlier step\n${report}`);
});
