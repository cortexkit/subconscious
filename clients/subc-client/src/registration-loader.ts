import { ClaimError } from "./claim.js";
import type { Native } from "./registration-native.js";
export type { Native, NativeChannel } from "./registration-native.js";

let load: (() => Native) | undefined;
/** Only the full entry names the helper, so that a bundler finds it from there alone. */
export function provideNative(loader: () => Native): void { load = loader; }
export function native(): Native {
  if (!load) throw new ClaimError("registration_helper_unavailable");
  return load();
}
