import { appendFileSync, cpSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

type Component = {
  id: string;
  repository: string;
  name: string;
  description: string;
  tagPrefix?: string;
};

const site = resolve(import.meta.dirname, '..');
const stack = resolve(site, '../docs/site');
const content = join(site, 'content/docs');
const modules = join(content, 'modules');
const assembled = join(site, '.assembled');
const components: Component[] = JSON.parse(readFileSync(join(site, 'components.json'), 'utf8'));

function writeJson(path: string, value: unknown) {
  writeFileSync(path, `${JSON.stringify(value, null, 2)}\n`);
}

function writePlaceholder(component: Component, reason: string) {
  // JSON string literals are also YAML double-quoted scalars, so punctuation in
  // a component name or description cannot create another front matter field.
  writeFileSync(join(modules, `${component.id}.md`), [
    '---',
    `title: ${JSON.stringify(component.name)}`,
    `description: ${JSON.stringify(component.description)}`,
    '---',
    '',
    "This module's page is not published yet.",
    '',
  ].join('\n'));

  const report = `module ${component.id}: ${reason}`;
  console.log(report);
  if (process.env.GITHUB_STEP_SUMMARY) {
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${report}\n`);
  }
}

// Rebuild the generated tree rather than overlaying it so removed pages stop
// appearing in both the export and the search index.
rmSync(content, { recursive: true, force: true });
cpSync(stack, content, {
  recursive: true,
  filter: (source) => source !== join(stack, 'module-template.md'),
});

mkdirSync(modules, { recursive: true });
writeJson(join(modules, 'meta.json'), {
  title: 'Modules',
  pages: components.map(({ id }) => id),
});

const outcomes = Object.fromEntries(components.map((component) => {
  const reason = 'no release page available';
  writePlaceholder(component, reason);
  return [component.id, { reason }];
}));

mkdirSync(assembled, { recursive: true });
writeJson(join(assembled, 'manifest.json'), { modules: outcomes });
