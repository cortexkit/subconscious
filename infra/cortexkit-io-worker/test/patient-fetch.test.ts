import { describe, expect, it } from "vitest";
import type { FetchFn } from "../src/env";
import { patientFetch } from "../src/patient-fetch";

const URL = "https://api.github.com/x";

/** An answer that never begins, unless the caller gives up. */
const hangs: FetchFn = (_input, init) => new Promise((_resolve, reject) => {
  init?.signal?.addEventListener("abort", () => reject(init.signal?.reason));
});

function bodyOf(chunks: string[], ends: boolean): ReadableStream<Uint8Array> {
  const left = chunks.map((chunk) => new TextEncoder().encode(chunk));
  return new ReadableStream({
    pull(out) {
      const chunk = left.shift();
      if (chunk) out.enqueue(chunk);
      else if (ends) out.close();
      else return new Promise(() => {});
    },
  });
}

describe("patientFetch", () => {
  it("asks once more when the answer doesn't begin", async () => {
    let calls = 0;
    const answer = await patientFetch((input, init) => {
      calls += 1;
      return calls === 1 ? hangs(input, init) : Promise.resolve(new Response("ok", { status: 206, headers: { "content-range": "bytes 0-1/2" } }));
    }, 20, 20)(URL, { headers: { a: "b" } });
    expect(calls).toBe(2);
    expect(answer.status).toBe(206);
    expect(answer.headers.get("content-range")).toBe("bytes 0-1/2");
    expect(await answer.text()).toBe("ok");
  });

  it("gives up after the second silence", async () => {
    let calls = 0;
    await expect(patientFetch((input, init) => {
      calls += 1;
      return hangs(input, init);
    }, 20, 20)(URL)).rejects.toThrow("github_no_answer");
    expect(calls).toBe(2);
  });

  it("doesn't repeat a request that failed at once", async () => {
    let calls = 0;
    await expect(patientFetch(() => {
      calls += 1;
      return Promise.reject(new Error("refused"));
    }, 20, 20)(URL)).rejects.toThrow("refused");
    expect(calls).toBe(1);
  });

  it("reads a whole body and ends one that stalls", async () => {
    const whole = await patientFetch(async () => new Response(bodyOf(["a", "b"], true)), 20, 200)(URL);
    expect(await whole.text()).toBe("ab");
    const stalls = await patientFetch(async () => new Response(bodyOf(["a"], false)), 20, 20)(URL);
    await expect(stalls.text()).rejects.toThrow("github_answer_stalled");
  });
});
