import { createHash } from 'node:crypto';

type ReleaseAsset = { name: string; browser_download_url: string };
type Release = { tag_name: string; draft: boolean; published_at: string | null; assets: ReleaseAsset[] };
type ReleaseSource = { id: string; repository: string; tagPrefix?: string; notPublicYet?: boolean };
type ReleasePage = { body: string; tag: string; digest: string } | { reason: string };

const pageLimit = 256 * 1024;

/** GitHub has no such repository for us: it doesn't exist or isn't public. */
class NotFound extends Error {}

function isAsset(asset: unknown): asset is ReleaseAsset {
  return typeof asset === 'object' && asset !== null
    && 'name' in asset && typeof asset.name === 'string'
    && 'browser_download_url' in asset && typeof asset.browser_download_url === 'string';
}

function isRelease(release: unknown): release is Release {
  return typeof release === 'object' && release !== null
    && 'tag_name' in release && typeof release.tag_name === 'string'
    && 'draft' in release && typeof release.draft === 'boolean'
    && 'published_at' in release
    && ((release.draft && release.published_at === null)
      || (typeof release.published_at === 'string' && Number.isFinite(Date.parse(release.published_at))))
    && 'assets' in release && Array.isArray(release.assets) && release.assets.every(isAsset);
}

async function readPage(response: Response) {
  const reader = response.body?.getReader();
  const chunks: Uint8Array[] = [];
  let size = 0;
  if (reader) {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      size += value.byteLength;
      if (size > pageLimit) {
        await reader.cancel();
        return null;
      }
      chunks.push(value);
    }
  }
  return Buffer.concat(chunks, size);
}

export function releasePages() {
  const api = (process.env.GITHUB_API_URL || 'https://api.github.com').replace(/\/+$/, '');
  const token = process.env.GITHUB_TOKEN;
  const repos = new Map<string, Release[]>();

  async function request<T>(repository: string, operation: string, url: string, read: (response: Response) => Promise<T>) {
    try {
      const target = new URL(url);
      if (!['https:', 'http:'].includes(target.protocol)) throw new Error('expected an HTTP(S) URL');
      const headers = new Headers({ 'User-Agent': 'cortexkit-docs' });
      // Public assets can be hosted on a different origin; send credentials
      // only to the API. Fetch strips Authorization on cross-origin redirects.
      if (token && target.origin === new URL(api).origin) headers.set('Authorization', `Bearer ${token}`);
      const response = await fetch(target, { headers });
      if (!response.ok) {
        await response.body?.cancel();
        const message = `HTTP ${response.status}`;
        throw response.status === 404 ? new NotFound(message) : new Error(message);
      }
      return await read(response);
    } catch (error) {
      const message = `${repository}: ${operation}: ${error instanceof Error ? error.message : String(error)}`;
      throw error instanceof NotFound ? new NotFound(message) : new Error(message);
    }
  }

  async function listReleases(repository: string) {
    const cached = repos.get(repository);
    if (cached) return cached;
    const releases: Release[] = [];
    for (let page = 1; page <= 10; page++) {
      const url = `${api}/repos/${repository}/releases?per_page=100&page=${page}`;
      const batch = await request(repository, 'list releases', url, async (response) => {
        const data: unknown = await response.json().catch((error: unknown) => {
          if (error instanceof SyntaxError) throw new Error('malformed release JSON');
          throw error;
        });
        if (!Array.isArray(data) || !data.every(isRelease)) throw new Error('invalid release list');
        return data;
      });
      releases.push(...batch);
      if (batch.length < 100) break;
    }
    repos.set(repository, releases);
    return releases;
  }

  return async function findPage({ id, repository, tagPrefix, notPublicYet }: ReleaseSource): Promise<ReleasePage> {
    let releases: Release[];
    try {
      releases = await listReleases(repository);
    } catch (error) {
      // Without this mark, a missing repository is a mistake in components.json.
      if (notPublicYet && error instanceof NotFound) return { reason: 'repository is not public yet' };
      throw error;
    }
    const candidates = releases.filter((release): release is Release & { published_at: string } =>
      !release.draft && release.published_at !== null && release.tag_name.startsWith(tagPrefix ?? ''),
    ).sort((a, b) => Date.parse(b.published_at) - Date.parse(a.published_at));

    const name = `module-${id}.md`;
    for (const release of candidates) {
      const page = release.assets.find((asset) => asset.name === name);
      const sidecar = release.assets.find((asset) => asset.name === `${name}.sha256`);
      if (!page || !sidecar) continue;

      // Once a release supplies the pair, a refusal must not revive older docs.
      const [bytes, checksum] = await Promise.all([
        request(repository, `download ${page.name}`, page.browser_download_url, readPage),
        request(repository, `download ${sidecar.name}`, sidecar.browser_download_url, (response) => response.text()),
      ]);
      if (bytes === null) return { reason: 'release page exceeds 256 KiB' };
      const tokens = checksum.trim().split(/\s+/);
      if (!/^[0-9a-f]{64}$/i.test(tokens[0]) || tokens.length > 2 || (tokens.length === 2 && tokens[1] !== name)) {
        return { reason: 'invalid SHA-256 sidecar' };
      }
      const digest = createHash('sha256').update(bytes).digest('hex');
      if (digest !== tokens[0].toLowerCase()) return { reason: 'SHA-256 checksum mismatch' };
      try {
        return { body: new TextDecoder('utf-8', { fatal: true }).decode(bytes), tag: release.tag_name, digest };
      } catch {
        return { reason: 'release page is not valid UTF-8' };
      }
    }

    return { reason: 'no release page available' };
  };
}
