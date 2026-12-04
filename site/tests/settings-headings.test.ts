import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { test } from 'node:test';
import { applyMdxPreset } from 'fumadocs-mdx/config';
import type { Root } from 'mdast';
import { remark } from 'remark';
import config from '../source.config.ts';

const fixtures = resolve(import.meta.dirname, '../../crates/subc-config/tests/fixtures/settings-headings');
const { mdxOptions } = config;
const options = await applyMdxPreset(typeof mdxOptions === 'function' ? await mdxOptions() : mdxOptions)('bundler');
const processor = remark().use(options.remarkPlugins ?? []);

async function headingIds(value: string) {
  const file = { value, path: resolve('content/docs/modules/fixture.md') };
  const tree = await processor.run(processor.parse(file), file) as Root;
  return tree.children.flatMap((heading) => {
    if (heading.type !== 'heading') return [];
    const id = heading.data?.hProperties?.id;
    assert.ok(typeof id === 'string', 'Fumadocs assigns every heading an ID');
    return [{ line: heading.position!.start.line, id }];
  });
}

const cases = readdirSync(fixtures, { withFileTypes: true }).filter((entry) => entry.isDirectory());
assert.ok(cases.length > 0, 'shared settings-heading fixtures exist');
for (const { name } of cases) {
  test(`settings headings: ${name}`, async () => {
    const directory = join(fixtures, name);
    const page = readFileSync(join(directory, 'page.md'), 'utf8');
    const expected = JSON.parse(readFileSync(join(directory, 'expected.json'), 'utf8'));
    const ids = await headingIds(page);
    assert.deepEqual(ids.filter(({ id }) => id.startsWith('/')), expected.heading_ids);
  });
}

test('only the first ATX Settings section overrides IDs, preserving normal duplicate slugs', async () => {
  const page = [
    '## **Settings**',
    '### `/styled-section`',
    '## Settings ###',
    '### `` /escaped~0~1 `` ###',
    '### `/escaped~0~1`',
    '### `/extra` text',
    '',
    '`/setext`',
    '---------',
    '',
    '   ### `/still-in-settings`',
    '# End',
    '### `/outside`',
    '## Settings',
    '### `/second-section`',
  ].join('\n');
  assert.deepEqual((await headingIds(page)).map(({ id }) => id), [
    'settings', 'styled-section', 'settings-1', '/escaped~0~1', 'escaped01-1', 'extra-text',
    'setext', '/still-in-settings', 'end', 'outside', 'settings-2', 'second-section',
  ]);
});
