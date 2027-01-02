import { readFileSync } from 'node:fs';
import { join, relative, resolve } from 'node:path';
import type { Root } from 'mdast';
import { remarkHeading } from 'fumadocs-core/mdx-plugins';
import { defineConfig, defineDocs } from 'fumadocs-mdx/config';
import { remarkSettingsAnchors } from './lib/settings-anchors.ts';

// Fumadocs selects the parser by extension: generated module pages are .md,
// so only authored .mdx files can use ESM, JSX, or expressions.
export const docs = defineDocs({ dir: 'content/docs' });

function remarkCommandHelp() {
  return (tree: Root, file: { path?: string }) => {
    const directory = resolve('content/docs/using-ck/reference');
    if (!file.path) return;
    const path = relative(directory, file.path);
    if (!/^[\w-]+\.md$/.test(path)) return;
    const { pages }: { pages: string[] } = JSON.parse(readFileSync(join(directory, 'meta.json'), 'utf8'));
    if (!pages.includes(path.slice(0, -3))) return;

    // Remark Structure skips code blocks by default. Index the printed help
    // for assembled reference pages without changing how the fence renders.
    for (const node of tree.children) {
      if (node.type !== 'code') continue;
      Object.assign(node.data ??= {}, {
        structuredData: { contents: [{ heading: undefined, content: node.value }] },
      });
    }
  };
}

export default defineConfig({
  mdxOptions: {
    // Let the slugger assign normal IDs first, including its duplicate suffixes.
    // Change the selected IDs before the search index and TOC read them.
    remarkPlugins: (defaults) => [remarkCommandHelp, ...defaults.flatMap((entry) =>
      Array.isArray(entry) && entry[0] === remarkHeading ? [entry, remarkSettingsAnchors] : [entry])],
    rehypeCodeOptions: {
      themes: { light: 'github-light', dark: 'github-dark' },
      // GitHub's colours are made for white and for near black. Our code blocks are a warm gray, where these would have
      // less contrast than 4.5 to 1.
      colorReplacements: {
        'github-light': { '#6a737d': '#5f5957', '#d73a49': '#b3293a', '#22863a': '#1c6e30', '#e36209': '#a04000' },
        'github-dark': { '#6a737d': '#aaa29b' },
      },
      fallbackLanguage: 'plaintext',
    },
  },
});
