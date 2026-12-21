import test from "node:test";
import assert from "node:assert/strict";
import { isHighRiskIntent, routeTask } from "./task-router.ts";

test("empty input routes to clarify", () => {
  const decision = routeTask({ message: "   " });
  assert.equal(decision.route, "clarify");
  assert.equal(decision.reasonCode, "empty_input");
  assert.equal(decision.riskTier, "R0");
});

test("ambiguous script or target match stops and clarifies", () => {
  const scriptAmb = routeTask({ message: "Open file", softwareId: "app", scriptMatchCount: 2 });
  assert.equal(scriptAmb.route, "clarify");
  assert.equal(scriptAmb.reasonCode, "ambiguous_match");

  const targetAmb = routeTask({ message: "Click save", softwareId: "app", targetMatchCount: 3 });
  assert.equal(targetAmb.route, "clarify");
  assert.equal(targetAmb.reasonCode, "ambiguous_match");
});

test("fixed commands route to fixed_api with R0 and clarify on missing params", () => {
  assert.equal(routeTask({ message: "/lookup Open", softwareId: "cad" }).route, "fixed_api");
  assert.equal(routeTask({ message: "/capabilities Export", softwareId: "cad" }).riskTier, "R0");
  assert.equal(routeTask({ message: "/docs Shortcuts", softwareId: "cad" }).matchedCommand, "/docs");
  assert.equal(routeTask({ message: "/reconcile" }).route, "fixed_api");
  assert.equal(routeTask({ message: "/status" }).route, "fixed_api");
  assert.equal(routeTask({ message: "/session-trace" }).route, "fixed_api");
  assert.equal(routeTask({ message: "/replay-status run-1" }).route, "fixed_api");

  const missingQuery = routeTask({ message: "/lookup", softwareId: "cad" });
  assert.equal(missingQuery.route, "clarify");
  assert.equal(missingQuery.reasonCode, "missing_required_parameter");

  const missingSoftware = routeTask({ message: "/docs Help", softwareId: "ad-hoc-windows" });
  assert.equal(missingSoftware.route, "clarify");
  assert.equal(missingSoftware.reasonCode, "missing_required_parameter");

  const missingRunId = routeTask({ message: "/replay-status" });
  assert.equal(missingRunId.route, "clarify");
  assert.equal(missingRunId.reasonCode, "missing_required_parameter");
});

test("exact approved single script routes to fixed_api with approval-aware tier", () => {
  const approved = routeTask({
    message: "Export PDF",
    softwareId: "cad",
    hasApprovedScript: true,
    scriptMatchCount: 1,
    targetApproved: true,
  });
  assert.equal(approved.route, "fixed_api");
  assert.equal(approved.reasonCode, "approved_script");
  assert.equal(approved.riskTier, "R2");

  const unapproved = routeTask({
    message: "Export PDF",
    softwareId: "cad",
    hasApprovedScript: true,
    scriptMatchCount: 1,
    targetApproved: false,
  });
  assert.equal(unapproved.riskTier, "R3");
});

test("unknown high-risk target blocks autonomous execution", () => {
  assert.equal(isHighRiskIntent("删除所有旧数据"), true);
  assert.equal(isHighRiskIntent("What is a polyline?"), false);

  const blocked = routeTask({ message: "Delete the database table", targetKnown: false });
  assert.equal(blocked.route, "clarify");
  assert.equal(blocked.riskTier, "R3");
  assert.equal(blocked.reasonCode, "unknown_high_risk_target");
  assert.ok(blocked.blockedReason);

  const adHocClick = routeTask({ message: "Click the submit button", softwareId: "ad-hoc-windows" });
  assert.equal(adHocClick.route, "clarify");
  assert.equal(adHocClick.reasonCode, "unknown_high_risk_target");

  const knownTarget = routeTask({
    message: "Click polyline button",
    softwareId: "cad",
    targetKnown: true,
    targetApproved: true,
  });
  assert.equal(knownTarget.route, "bounded_agent");
  assert.equal(knownTarget.riskTier, "R2");
});

test("workflow, direct_answer, and bounded_agent routes classify cleanly", () => {
  const scheduled = routeTask({ message: "Summarize nightly logs", unattended: true });
  assert.equal(scheduled.route, "workflow");
  assert.equal(scheduled.reasonCode, "scheduled_workflow");

  const explicitWf = routeTask({ message: "Run checklist", workflowId: "wf-1" });
  assert.equal(explicitWf.route, "workflow");
  assert.equal(explicitWf.reasonCode, "explicit_workflow");

  const direct = routeTask({ message: "Explain TCP", chatOnly: true });
  assert.equal(direct.route, "direct_answer");
  assert.equal(direct.riskTier, "R1");

  const agent = routeTask({ message: "Inspect layout metrics", softwareId: "cad" });
  assert.equal(agent.route, "bounded_agent");
  assert.equal(agent.riskTier, "R1");
});
