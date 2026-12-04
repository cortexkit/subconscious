import type { Definition, Heading, Link, Nodes, Parent, RootContent, Text } from 'mdast';
import { defaultHandlers, type Handle } from 'mdast-util-to-markdown';
import { remark } from 'remark';
import remarkGfm from 'remark-gfm';

const setextHeadings = new WeakSet<Heading>();

// Keep Setext headings Setext. The module template counts only ATX headings as a
// page's Settings section and setting entries, so writing a Setext heading back
// as ATX could create a Settings heading the author never wrote.
const heading: Handle = (node: Heading, parent, state, info) =>
  defaultHandlers.heading(node, parent, {
    ...state, options: { ...state.options, setext: setextHeadings.has(node) },
  }, info);

const markdown = remark().use(remarkGfm).data('settings', { handlers: { heading } });

function withoutFrontMatter(source: string): string {
  const opening = /^---[ \t]*(?:\r\n|[\r\n])/.exec(source);
  if (!opening) return source;

  const closing = /^(?:---|\.\.\.)[ \t]*(?:\r\n|[\r\n]|$)/gm;
  closing.lastIndex = opening[0].length;
  if (!closing.test(source)) return source;

  // Ignore even malformed YAML, but retain line breaks for heading warnings.
  const end = closing.lastIndex;
  return source.slice(0, end).replace(/[^\r\n]/g, '') + source.slice(end);
}

function walk(node: Nodes, visit: (node: Nodes) => void) {
  visit(node);
  if ('children' in node) node.children.forEach((child) => walk(child, visit));
}

function allowed(url: string): boolean {
  return /^(?:https?:|mailto:|#)/i.test(url);
}

function text(value: string): Text {
  return { type: 'text', value };
}

function label(node: RootContent): string {
  if ('children' in node) return node.children.map(label).join('');
  if ('value' in node) return node.value;
  return node.type === 'break' ? '\n' : '';
}

export function sanitizeModulePage(source: string): { body: string; demotedLines: number[] } {
  const input = withoutFrontMatter(source);
  const tree = markdown.parse(input);
  const definitions = new Map<string, Definition>();
  const demotedLines: number[] = [];

  walk(tree, (node) => {
    // CommonMark uses the first definition for a reference identifier.
    if (node.type === 'definition' && !definitions.has(node.identifier)) definitions.set(node.identifier, node);
    if (node.type === 'heading' && !/^#{1,6}(?=[ \t\r\n]|$)/.test(input.slice(node.position?.start.offset))) {
      setextHeadings.add(node);
    }
  });

  const first = tree.children[0];
  if (first?.type === 'heading' && first.depth === 1 && !setextHeadings.has(first)) tree.children.shift();

  function reference(identifier: string): Definition {
    const definition = definitions.get(identifier);
    if (!definition) throw new Error('Unresolved Markdown reference');
    return definition;
  }

  function rewriteChildren(parent: Parent, liftedImages?: (Link | Text)[]) {
    parent.children = parent.children.flatMap((node) => rewrite(node, parent, liftedImages));
  }

  function rewrite(node: RootContent, parent: Parent, liftedImages?: (Link | Text)[]): RootContent[] {
    switch (node.type) {
      case 'definition': return [];
      case 'html': {
        const literal = text(node.value);
        const block = ['root', 'blockquote', 'listItem', 'footnoteDefinition'].includes(parent.type);
        return [block ? { type: 'paragraph', children: [literal] } : literal];
      }
      case 'image':
      case 'imageReference': {
        const { url } = node.type === 'image' ? node : reference(node.identifier);
        const caption = text(node.alt || url);
        const replacement: Link | Text = allowed(url) ? { type: 'link', url, children: [caption] } : caption;
        if (!liftedImages) return [replacement];
        liftedImages.push(replacement);
        return [text(node.alt ?? '')];
      }
      case 'link':
      case 'linkReference': {
        const { url, title } = node.type === 'link' ? node : reference(node.identifier);
        const images: (Link | Text)[] = [];
        rewriteChildren(node, images);
        const caption = label(node);
        // A linked image becomes two adjacent links, never a link inside a link.
        const emptyImageLabel = images.length > 0 && !caption.trim();
        const children = emptyImageLabel ? [text(url)] : node.children;
        const replacement: RootContent = allowed(url) ? { type: 'link', url, title, children } : text(emptyImageLabel ? url : caption);
        return [replacement, ...images.flatMap((image) => [text(' '), image])];
      }
      case 'heading':
        if (node.depth === 1) {
          node.depth = 2;
          demotedLines.push(node.position!.start.line);
        }
        break;
    }
    if ('children' in node) rewriteChildren(node, liftedImages);
    return [node];
  }

  rewriteChildren(tree);
  const body = markdown.stringify(tree);
  // The compiler parses the generated Markdown again. Check what it will read,
  // not just the tree we handed to the serializer.
  walk(markdown.parse(body), (node) => {
    if (node.type === 'html' || node.type === 'image' || node.type === 'imageReference' ||
        node.type === 'linkReference' || (node.type === 'link' && !allowed(node.url)) ||
        (node.type === 'heading' && node.depth === 1)) {
      throw new Error('Unsafe Markdown after serialization');
    }
  });
  return { body, demotedLines };
}
