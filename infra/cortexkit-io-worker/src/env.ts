export interface Env {
  RELEASE_INDEX: KVNamespace;
  REBUILD_COORDINATOR: DurableObjectNamespace;
  GITHUB_WEBHOOK_SECRET: string;
  ADMIN_TOKEN: string;
  RELEASE_INDEX_SIGNING_KEY: string;
  GITHUB_APP_ID: string;
  GITHUB_APP_INSTALLATION_ID: string;
  GITHUB_APP_PRIVATE_KEY: string;
  /**
   * `"1"` while several components are being released together: a rebuild then
   * makes the next list, and the public one stays as it is. Set for one deploy
   * with `wrangler deploy --var HOLD_LIST:1`, never in wrangler.toml.
   */
  HOLD_LIST?: string;
  /**
   * Releases that only the next list names, as `<component>=<tag>` with commas
   * between them. The public list keeps the version before. Set at the deploy, too.
   */
  NEXT_ONLY?: string;
  /** Our own copies of the released archives, see `files.ts`. */
  RELEASE_FILES?: R2Bucket;
  /** `"1"` when the list names our own copies; otherwise it names GitHub's files. */
  LIST_OWN_FILES?: string;
}

export type FetchFn = (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>;
