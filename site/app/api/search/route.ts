import { source } from '@/lib/source';
import { createFromSource } from 'fumadocs-core/search/server';

export const revalidate = false;

// Export the index as a file so the browser can search without a server.
export const { staticGET: GET } = createFromSource(source, { language: 'english' });
