import { expect, test } from "bun:test";

import { isRetryableRouteOpenCode } from "../src/client";
import { isRetryableRouteOpenRefusal } from "../src/index";

test("scope bind proof refusals are terminal", () => {
  expect(isRetryableRouteOpenCode("scope_bind_proof_required")).toBe(false);
  expect(isRetryableRouteOpenCode("scope_bind_proof_mismatch")).toBe(false);
  expect(isRetryableRouteOpenCode("scope_epoch_in_use")).toBe(false);
});

test("target_flow_unsupported is a terminal route.open refusal", () => {
  expect(isRetryableRouteOpenCode("target_flow_unsupported")).toBe(false);
});

test("desktop trust refusals are terminal unless verification is unavailable", () => {
  expect(isRetryableRouteOpenCode("operator_carrier_required")).toBe(false);
  expect(isRetryableRouteOpenCode("operator_verification_unavailable")).toBe(true);
});

test("target_agent_run_unsupported is a terminal route.open refusal", () => {
  expect(isRetryableRouteOpenCode("target_agent_run_unsupported")).toBe(false);
});

test("module_removed is terminal while a reloading module remains retryable", () => {
  expect(isRetryableRouteOpenCode("module_reloading")).toBe(true);
  expect(isRetryableRouteOpenCode("module_removed")).toBe(false);
  expect(isRetryableRouteOpenCode("invalid_project_root")).toBe(false);
  expect(isRetryableRouteOpenCode("capability_forbidden")).toBe(false);
});

test("unknown_module is terminal; only late-target codes stay retryable", () => {
  expect(isRetryableRouteOpenCode("unknown_module")).toBe(false);
  expect(isRetryableRouteOpenCode("module_warming")).toBe(true);
  expect(isRetryableRouteOpenCode("target_unavailable")).toBe(true);
  expect(isRetryableRouteOpenCode("module_timeout")).toBe(true);
});

test("a scoped open refused before the owner re-synced or after the scope changed is retryable", () => {
  expect(isRetryableRouteOpenCode("scope_not_synced")).toBe(true);
  expect(isRetryableRouteOpenCode("scope_changed")).toBe(true);
  expect(isRetryableRouteOpenCode("scope_sync_not_authority")).toBe(false);
});

test("only a boolean false recovery verdict overrides a retryable code", () => {
  const code = "target_unavailable";
  expect(isRetryableRouteOpenRefusal({ code, detail: { expected_back: false } })).toBe(false);
  expect(isRetryableRouteOpenRefusal({ code, detail: { expected_back: true } })).toBe(true);
  expect(isRetryableRouteOpenRefusal({ code, detail: {} })).toBe(true);
  expect(isRetryableRouteOpenRefusal({ code, detail: { expected_back: "false" } })).toBe(true);
  expect(isRetryableRouteOpenRefusal({ code: "unknown_module", detail: { expected_back: true } })).toBe(false);
});
