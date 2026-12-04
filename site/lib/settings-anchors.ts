import { dirname, resolve } from 'node:path';
import type { Heading, Nodes, Root } from 'mdast';

function* atxHeadings(node: Nodes, source: string): Generator<[Heading, string]> {
  if (node.type === 'heading') {
    const start = node.position?.start;
    if (start?.offset === undefined) return;
    const lineStart = start.offset - start.column + 1;
    const raw = source.slice(lineStart, node.position?.end.offset);

    // The parser already excludes fences. Check the original spelling to
    // exclude setext headings and headings prefixed by a list or quote marker.
    if (/^ {0,3}#{1,6}(?=[ \t]|$)/.test(raw)) yield [node, raw];
  } else if ('children' in node) {
    for (const child of node.children) yield* atxHeadings(child, source);
  }
}

export function remarkSettingsAnchors() {
  const modules = resolve('content/docs/modules');
  return (tree: Root, file: { path?: string; toString(): string }) => {
    if (!file.path?.endsWith('.md') || dirname(resolve(file.path)) !== modules) return;

    let inSettings = false;
    const seen = new Set<string>();
    for (const [heading, raw] of atxHeadings(tree, String(file))) {
      if (!inSettings) {
        if (heading.depth === 2 && /^ {0,3}##[ \t]+Settings(?:[ \t]+#+)?[ \t]*$/.test(raw)) inSettings = true;
        continue;
      }
      if (heading.depth <= 2) break;
      const [code] = heading.children;
      if (heading.depth !== 3 || heading.children.length !== 1 || code?.type !== 'inlineCode') continue;
      if (!code.value.startsWith('/') || seen.has(code.value)) continue;

      seen.add(code.value);
      heading.data ??= {};
      heading.data.hProperties ??= {};
      heading.data.hProperties.id = code.value;
    }
  };
}
