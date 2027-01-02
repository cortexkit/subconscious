import { source } from '@/lib/source';
import { sections } from '@/lib/sections';
import { DocsBody, DocsPage } from 'fumadocs-ui/layouts/notebook/page';
import { notFound } from 'next/navigation';
import { getMDXComponents } from '@/components/mdx';
import type { Metadata } from 'next';
import { createRelativeLink } from 'fumadocs-ui/mdx';

export const dynamicParams = false;

function getPage(slug: string[] | undefined) {
  return source.getPage(slug?.length ? slug : ['getting-started']);
}

export default async function Page({ params }: PageProps<'/[[...slug]]'>) {
  const { slug } = await params;
  const page = getPage(slug);
  if (!page) notFound();

  const MDX = page.data.body;

  return (
    <DocsPage toc={page.data.toc} full={page.data.full} breadcrumb={{ enabled: false }}>
      <header>
        <p className="look-place">{sections().find(({ urls }) => urls.includes(page.url))?.name}</p>
        <h1 className="look-title">{page.data.title}</h1>
        {page.data.description && <p className="look-lede mt-3.5">{page.data.description}</p>}
      </header>
      <p className="look-hollow notice">
        CortexKit is alpha software: its settings, stored data and interfaces can change between versions.
      </p>
      <DocsBody className="look-card article">
        <MDX
          components={getMDXComponents({
            a: createRelativeLink(source, page),
          })}
        />
      </DocsBody>
    </DocsPage>
  );
}

export function generateStaticParams() {
  return [{ slug: [] }, ...source.generateParams()];
}

export async function generateMetadata({ params }: PageProps<'/[[...slug]]'>): Promise<Metadata> {
  const { slug } = await params;
  const page = getPage(slug);
  if (!page) notFound();

  return {
    title: page.data.title,
    description: page.data.description,
  };
}
