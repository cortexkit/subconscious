import { defineConfig, defineDocs } from 'fumadocs-mdx/config';

// Fumadocs selects the parser by extension: generated module pages are .md,
// so only authored .mdx files can use ESM, JSX, or expressions.
export const docs = defineDocs({ dir: 'content/docs' });

export default defineConfig({
  mdxOptions: {
    rehypeCodeOptions: {
      themes: { light: 'github-light' },
      defaultColor: 'light',
      fallbackLanguage: 'plaintext',
    },
  },
});
