import test from "node:test";
import assert from "node:assert/strict";
import { classifyToolRisk, enforceRiskPolicy } from "./risk-policy.ts";

test("classifies tools accurately across R0-R3", () => {
  assert.equal(classifyToolRisk("honey_query_capabilities").tier, "R0");
  assert.equal(classifyToolRisk("read").tier, "R1");
  assert.equal(classifyToolRisk("edit").tier, "R2");
  assert.equal(classifyToolRisk("bash", { command: "ls -la" }).tier, "R2");
  assert.equal(classifyToolRisk("bash", { command: "rm -rf /tmp/data" }).tier, "R3");
  assert.equal(classifyToolRisk("powershell", { command: "git push --force origin main" }).tier, "R3");
  assert.equal(classifyToolRisk("honey_execute_guarded_action").tier, "R3");
});

test("R2 requires target authorization and R3 enforces per-action confirmation and blocks unattended", async () => {
  const spans = [];
  const onApprovalSpan = (s) => spans.push(s);

  assert.equal((await enforceRiskPolicy({ tier: "R0", toolName: "honey_query_capabilities", sessionId: "s" })).allowed, true);
  assert.equal((await enforceRiskPolicy({ tier: "R1", toolName: "read", sessionId: "s" })).allowed, true);

  const r2Denied = await enforceRiskPolicy({ tier: "R2", toolName: "write", sessionId: "s", onApprovalSpan });
  assert.equal(r2Denied.allowed, false);
  assert.match(r2Denied.reason, /R2 target authorization/);

  const r2Ok = await enforceRiskPolicy({ tier: "R2", toolName: "write", target: "src/a.ts", targetAuthorized: true, sessionId: "s", onApprovalSpan });
  assert.equal(r2Ok.allowed, true);

  const r3Unattended = await enforceRiskPolicy({
    tier: "R3",
    toolName: "honey_execute_guarded_action",
    unattended: true,
    confirmR3: async () => true,
    sessionId: "s",
    onApprovalSpan,
  });
  assert.equal(r3Unattended.allowed, false);
  assert.match(r3Unattended.reason, /unattended/);

  let confirmCalls = 0;
  const confirmR3 = async () => {
    confirmCalls += 1;
    return confirmCalls === 1;
  };
  assert.equal((await enforceRiskPolicy({ tier: "R3", toolName: "honey_execute_guarded_action", confirmR3, sessionId: "s", onApprovalSpan })).allowed, true);
  assert.equal((await enforceRiskPolicy({ tier: "R3", toolName: "honey_execute_guarded_action", confirmR3, sessionId: "s", onApprovalSpan })).allowed, false);
  assert.equal(confirmCalls, 2);
  assert.equal(spans.length, 5);
});
