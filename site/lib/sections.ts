import type { Node } from 'fumadocs-core/page-tree';
import { source } from '@/lib/source';

const addresses = (node: Node): string[] =>
  node.type === 'page' ? [node.url] : node.type === 'folder' ? [...(node.index ? [node.index.url] : []), ...node.children.flatMap(addresses)] : [];

/** The parts of the documentation in the sidebar's order, each with the addresses of its pages. */
export function sections() {
  return source.getPageTree().children.flatMap((node) => {
    if (node.type !== 'folder') return [];
    const urls = [...new Set(addresses(node))];
    // The home page shows the first page of the first part.
    return [{ name: node.name, urls: urls.includes('/getting-started') ? ['/', ...urls] : urls }];
  });
}
