import test from "node:test";
import assert from "node:assert/strict";
import { buildDebugTimeline, replayTaskTrace, sanitizeTrace } from "./task-trace.ts";

test("sanitizeTrace strips credentials, screenshots, and hidden reasoning", () => {
  const dirty = {
    traceId: "t1",
    rootSessionId: "s1",
    started: 1000,
    route: "bounded_agent",
    models: 1,
    tools: 1,
    tokens: 10,
    usd: 0,
    unknownPrices: 1,
    cancelled: false,
    attempts: [
      {
        sessionId: "s1",
        kind: "tool",
        name: "honey_execute_guarded_action",
        at: 1010,
        durationMs: 25,
        result: "ok",
        reason: "Authorization: Bearer supersecretvalue12345 sk-abcdefghijklmno",
        meta: {
          apiKey: "secret-key",
          consentToken: "tok-1",
          preCapture: "data:image/png;base64,AAA",
          thinking: "internal chain of thought",
          safeField: "kept",
        },
      },
    ],
  };
  const clean = sanitizeTrace(dirty);
  const serialized = JSON.stringify(clean);
  assert.doesNotMatch(serialized, /supersecretvalue|sk-abcdefghijklmno|secret-key|tok-1|data:image|internal chain of thought/);
  assert.equal(clean.attempts[0].meta.safeField, "kept");
  assert.equal(clean.attempts[0].meta.apiKey, "[REDACTED_SECRET]");
  assert.equal(clean.attempts[0].meta.preCapture, "[REDACTED_SCREENSHOT]");
  assert.equal(clean.attempts[0].meta.thinking, "[REDACTED_HIDDEN_REASONING]");
});

test("buildDebugTimeline keeps unknown metrics explicit and never coerces to zero", () => {
  const rows = buildDebugTimeline({
    traceId: "t2",
    rootSessionId: "s1",
    started: 1000,
    route: "bounded_agent",
    models: 1,
    tools: 0,
    tokens: 0,
    usd: 0,
    unknownPrices: 1,
    cancelled: false,
    attempts: [
      {
        sessionId: "s1",
        kind: "model",
        name: "p/m",
        at: 1050,
        result: "unknown",
        branchReason: "timeout",
        usage: { input: 10, output: null, cacheRead: 3, cacheWrite: 1, usd: null },
      },
    ],
  });
  assert.equal(rows[0].offsetMs, 50);
  assert.equal(rows[0].tokens, null);
  assert.equal(rows[0].usd, null);
  assert.equal(rows[0].durationMs, null);
  assert.equal(rows[0].cacheRead, 3);
  assert.deepEqual(rows[0].unknownFields.sort(), ["durationMs", "outcome", "tokens", "usd"]);
});

test("replayTaskTrace attributes first error without side effects across all 6 span kinds", () => {
  const report = replayTaskTrace({
    traceId: "t3",
    rootSessionId: "s1",
    started: 1000,
    route: "workflow",
    models: 0,
    tools: 0,
    tokens: 0,
    usd: 0,
    unknownPrices: 0,
    cancelled: false,
    attempts: [
      { sessionId: "s1", kind: "rule", name: "router", at: 1001, durationMs: 1, result: "ok", branchReason: "explicit_workflow" },
      { sessionId: "s1", kind: "retrieval", name: "doc_search", at: 1002, durationMs: 5, result: "ok", meta: { topK: 4 } },
      { sessionId: "s1", kind: "approval", name: "honey_execute_guarded_action", at: 1003, durationMs: 50, result: "blocked", reason: "User declined consent" },
      { sessionId: "s1", kind: "replay", name: "wf-1", at: 1004, durationMs: 1, result: "cancelled" },
      { sessionId: "s1", kind: "tool", name: "honey_execute_guarded_action", at: 1005, durationMs: 1, result: "ok", meta: { requiresApproval: true } },
    ],
  });
  assert.equal(report.sideEffectsExecuted, 0);
  assert.equal(report.firstErrorStage, "approval");
  assert.equal(report.firstErrorSpan.kind, "approval");
  assert.deepEqual(report.invariantViolations, ["missing_approval:honey_execute_guarded_action"]);
  assert.equal(report.branchDecisions.length, 1);
});
