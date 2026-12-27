import { source } from '@/lib/source';
import type { MetadataRoute } from 'next';

export const dynamic = 'force-static';

/** Every page, for search engines and for programs that check their links. */
export default function sitemap(): MetadataRoute.Sitemap {
  return source.getPages().map(({ url }) => ({ url: `https://docs.cortexkit.io${url.replace(/\/$/, '')}/` }));
}
