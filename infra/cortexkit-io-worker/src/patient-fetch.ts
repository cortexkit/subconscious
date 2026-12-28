import type { FetchFn } from "./env";

/** How long GitHub may take until an answer begins. */
export const ANSWER_MS = 15_000;
/** How long an answer that has begun may bring nothing new. */
export const STALL_MS = 30_000;

/** GitHub left a connection hanging. It says nothing about the release that was asked for. */
export class GitHubSilent extends Error {}

/**
 * Gives up on a connection that GitHub leaves hanging. Without this, one such
 * request held a whole rebuild for the five minutes that the runtime allows,
 * and new releases waited behind it.
 *
 * A request whose answer didn't begin is made once more, because the second one
 * usually gets another connection. A body has no limit on its whole time, since
 * archives are large; it ends with an error when nothing arrives any more, and
 * the coordinator tries the rebuild again.
 */
export function patientFetch(fetchFn: FetchFn, answerMs = ANSWER_MS, stallMs = STALL_MS): FetchFn {
  const once: FetchFn = async (input, init) => {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(new GitHubSilent("github_no_answer")), answerMs);
    try {
      const response = await fetchFn(input, { ...init, signal: controller.signal });
      return response.body ? new Response(watched(response.body, controller, stallMs), response) : response;
    } finally {
      clearTimeout(timer);
    }
  };
  return async (input, init) => {
    try {
      return await once(input, init);
    } catch (error) {
      if (!(error instanceof GitHubSilent)) throw error;
      return once(input, init);
    }
  };
}

function watched(
  body: ReadableStream<Uint8Array>,
  controller: AbortController,
  stallMs: number,
): ReadableStream<Uint8Array> {
  const reader = body.getReader();
  return new ReadableStream<Uint8Array>({
    async pull(out) {
      let timer: ReturnType<typeof setTimeout> | null = null;
      const stalled = new Promise<never>((_, reject) => {
        timer = setTimeout(() => {
          const error = new GitHubSilent("github_answer_stalled");
          reject(error);
          controller.abort(error);
        }, stallMs);
      });
      try {
        const { done, value } = await Promise.race([reader.read(), stalled]);
        if (done) out.close();
        else out.enqueue(value);
      } finally {
        if (timer !== null) clearTimeout(timer);
      }
    },
    cancel: (reason) => reader.cancel(reason),
  }, { highWaterMark: 0 });
}
