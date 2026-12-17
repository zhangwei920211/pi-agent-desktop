import test from "node:test";
import assert from "node:assert/strict";
import { validateAfterToolCall, validateBeforeToolCall } from "./tool-contracts.ts";

test("pre-contract enforces permission, params, ownership, and target", () => {
  assert.equal(
    validateBeforeToolCall({ toolName: "write", args: { path: "a.txt" }, readOnly: true }).code,
    "permission_denied",
  );
  assert.equal(
    validateBeforeToolCall({ toolName: "edit", args: { path: "a.txt" }, planning: true }).code,
    "permission_denied",
  );
  assert.equal(
    validateBeforeToolCall({ toolName: "write", args: { path: "a.txt" }, chatOnly: true }).code,
    "permission_denied",
  );
  assert.equal(
    validateBeforeToolCall({ toolName: "honey_execute_guarded_action", args: { lockId: "" } }).code,
    "missing_target",
  );
  assert.equal(
    validateBeforeToolCall({
      toolName: "honey_query_capabilities",
      args: { softwareId: "other" },
      softwareId: "cad",
    }).code,
    "resource_ownership",
  );
  assert.equal(
    validateBeforeToolCall({
      toolName: "write",
      args: { path: "../escape.txt" },
      cwd: "E:/repo/project",
    }).code,
    "resource_ownership",
  );
  assert.equal(
    validateBeforeToolCall({
      toolName: "honey_execute_guarded_action",
      args: { lockId: "L1", action: { kind: "click" }, targetHwnd: 0 },
    }).code,
    "invalid_target",
  );
  assert.equal(
    validateBeforeToolCall({
      toolName: "honey_execute_guarded_action",
      args: { lockId: "L1", action: { kind: "click" }, image: "data:image/png;base64,abc" },
    }).code,
    "invalid_params",
  );
  assert.equal(
    validateBeforeToolCall({
      toolName: "write",
      args: { path: "src/ok.ts" },
      cwd: "E:/repo/project",
    }).ok,
    true,
  );
});

test("post-contract validates structure, source attribution, and business state", () => {
  assert.equal(
    validateAfterToolCall({ toolName: "read", args: {}, result: { content: "not-array" } }).code,
    "invalid_structure",
  );
  assert.equal(
    validateAfterToolCall({
      toolName: "honey_query_capabilities",
      args: { softwareId: "cad" },
      result: [{ node: { id: "n1", softwareId: "other" } }],
    }).code,
    "invalid_source",
  );
  assert.equal(
    validateAfterToolCall({
      toolName: "honey_search_doc_chunks",
      args: { softwareId: "cad" },
      result: [{ chunkId: "c1", sourceFile: "", softwareId: "cad" }],
    }).code,
    "invalid_source",
  );
  assert.equal(
    validateAfterToolCall({
      toolName: "honey_dispatch_capability_script",
      args: { softwareId: "cad" },
      result: { status: "failed" },
    }).code,
    "business_state_failure",
  );
  assert.equal(
    validateAfterToolCall({
      toolName: "honey_execute_guarded_action",
      args: { lockId: "L1" },
      result: { lockId: "L1" },
    }).code,
    "missing_evidence",
  );
  assert.equal(
    validateAfterToolCall({
      toolName: "honey_execute_guarded_action",
      args: { lockId: "L1" },
      result: { lockId: "L1", preCapture: { filePath: "pre.png" }, postCapture: { filePath: "post.png" } },
    }).ok,
    true,
  );
});
