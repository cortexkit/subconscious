/**
 * Lets plain Node load the Worker's sources unchanged. Wrangler's bundler and
 * the Workers runtime provide two things that Node doesn't: imports without a
 * file extension (and of JSON without an import attribute), and
 * `crypto.DigestStream`. Import this file first, then load the sources with
 * `await import(...)`, because static imports resolve before this file runs.
 */
import { createHash } from "node:crypto";
import { registerHooks } from "node:module";

const SOURCES = new URL("../src/", import.meta.url).href;

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier.startsWith("./") && context.parentURL?.startsWith(SOURCES)) {
      const { href } = new URL(specifier, context.parentURL);
      if (href.endsWith(".json")) {
        return { url: href, format: "json", importAttributes: { type: "json" }, shortCircuit: true };
      }
      if (!href.endsWith(".ts")) return nextResolve(`${specifier}.ts`, context);
    }
    return nextResolve(specifier, context);
  },
});

class DigestStream extends WritableStream<Uint8Array> {
  readonly digest: Promise<ArrayBuffer>;

  constructor(algorithm: string) {
    if (algorithm !== "SHA-256") throw new Error(`DigestStream: ${algorithm} isn't supported here`);
    const hash = createHash("sha256");
    const { promise, resolve, reject } = Promise.withResolvers<ArrayBuffer>();
    super({
      write: (chunk) => { hash.update(chunk); },
      close: () => resolve(new Uint8Array(hash.digest()).buffer),
      abort: reject,
    });
    this.digest = promise;
  }
}

Object.assign(crypto, { DigestStream });
