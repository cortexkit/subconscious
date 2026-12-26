import { appendFileSync, cpSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { checkPublicText } from './check-public-text.ts';
import { writeCommandReference } from './command-reference.ts';
import { sanitizeModulePage } from './module-markdown.ts';
import { releasePages } from './release-page.ts';

type Component = {
  id: string;
  repository: string;
  name: string;
  description: string;
  tagPrefix?: string;
  notPublicYet?: boolean;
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

function writeModule(component: Component, body: string) {
  // Fumadocs compiles .md as CommonMark; release bodies must never become .mdx.
  // JSON string literals are also YAML double-quoted scalars, so punctuation in
  // a component name or description cannot create another front matter field.
  writeFileSync(join(modules, `${component.id}.md`), [
    '---',
    `title: ${JSON.stringify(component.name)}`,
    `description: ${JSON.stringify(component.description)}`,
    '---',
    '',
    body,
    '',
  ].join('\n'));
}

function reportPlaceholder(component: Component, reason: string) {
  const report = `module ${component.id}: ${reason}`;
  console.log(report);
  if (process.env.GITHUB_STEP_SUMMARY) {
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${report}\n`);
  }
}

checkPublicText('docs/site');

// Rebuild the generated tree rather than overlaying it so removed pages stop
// appearing in both the export and the search index.
rmSync(content, { recursive: true, force: true });
cpSync(stack, content, {
  recursive: true,
  filter: (source) => source !== join(stack, 'module-template.md'),
});
writeCommandReference(join(content, 'using-ck/reference'));

mkdirSync(modules, { recursive: true });
writeJson(join(modules, 'meta.json'), {
  title: 'Modules',
  pages: components.map(({ id }) => id),
});

const findPage = releasePages();

async function preparePage(component: Component): Promise<
  { reason: string } | { body: string; tag: string; digest: string; demotedLines: number[] }
> {
  // Release API and download failures are fatal, not page refusals.
  const page = await findPage(component);
  if ('reason' in page) return page;
  // A published release can't be changed. A corrected copy of its page counts
  // until the next release brings another one.
  const corrected = join(site, 'page-corrections', component.id, `${page.digest}.md`);
  const body = existsSync(corrected) ? readFileSync(corrected, 'utf8') : page.body;
  try {
    return { ...page, ...sanitizeModulePage(body) };
  } catch {
    return { reason: 'release page could not be sanitized' };
  }
}

const outcomes: Record<string, { reason: string } | { tag: string; digest: string }> = {};
for (const component of components) {
  const page = await preparePage(component);
  if ('reason' in page) {
    writeModule(component, "This module's page is not published yet.");
    reportPlaceholder(component, page.reason);
    outcomes[component.id] = { reason: page.reason };
  } else {
    writeModule(component, page.body);
    for (const line of page.demotedLines) {
      console.warn(`warning: module ${component.id}: module-${component.id}.md:${line}: demoted H1 to H2`);
    }
    outcomes[component.id] = { tag: page.tag, digest: page.digest };
  }
}

// A module's release text links to /<module id>/, which has to answer before
// the first release exists. Magic Context's own site serves that address itself.
mkdirSync(join(site, 'public'), { recursive: true });
writeFileSync(join(site, 'public/_redirects'), components
  .filter(({ id }) => id !== 'magic-context')
  .flatMap(({ id }) => [`/${id} /modules/${id} 302`, `/${id}/ /modules/${id} 302`])
  // The folder has no page of its own.
  .concat('/modules /how-it-works/modules-and-daemon 302', '/modules/ /how-it-works/modules-and-daemon 302')
  .map((line) => `${line}\n`)
  .join(''));

checkPublicText('site/content/docs');
mkdirSync(assembled, { recursive: true });
writeJson(join(assembled, 'manifest.json'), { modules: outcomes });
