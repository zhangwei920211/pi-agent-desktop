import test from "node:test";
import assert from "node:assert/strict";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  attributeFirstError,
  createHumanReviewRecord,
  ingestSanitizedAnomaly,
  promoteToRegressionCase,
  verifyBlindIsolation,
} from "./triage.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");

test("triage loop sanitizes, attributes first error, reviews, promotes regression, and preserves blind isolation", () => {
  const rawTrace = {
    traceId: "trace-anom-1",
    rootSessionId: "sess-1",
    started: 1000,
    route: "bounded_agent",
    models: 0,
    tools: 1,
    tokens: 0,
    usd: 0,
    unknownPrices: 0,
    cancelled: false,
    attempts: [
      {
        spanId: "sp-1",
        sessionId: "sess-1",
        kind: "rule",
        name: "router",
        at: 1001,
        durationMs: 1,
        result: "ok",
        branchReason: "bounded_exploration",
      },
      {
        spanId: "sp-2",
        sessionId: "sess-1",
        kind: "tool",
        name: "honey_execute_guarded_action",
        at: 1002,
        durationMs: 5,
        result: "unknown",
        reason: "ETIMEDOUT Bearer secret1234567890",
        meta: { apiKey: "k-secret", preCapture: "data:image/png;base64,AAAA", thinking: "secret chain" },
      },
    ],
  };

  const sanitized = ingestSanitizedAnomaly(rawTrace);
  assert.doesNotMatch(JSON.stringify(sanitized), /secret1234567890|k-secret|data:image|secret chain/);

  const attribution = attributeFirstError(sanitized);
  assert.equal(attribution.sideEffectsExecuted, 0);
  assert.equal(attribution.firstErrorStage, "readback");
  assert.equal(attribution.firstErrorSpanId, "sp-2");

  const review = createHumanReviewRecord(attribution, {
    reviewer: "qa-lead",
    rootCause: "Timeout after dispatch triggered missing readback check",
    approved: true,
  });
  const regCase = promoteToRegressionCase(review, new Set());
  assert.equal(regCase.category, "failure_regressions");
  assert.equal(regCase.firstErrorStage, "readback");

  assert.throws(
    () => promoteToRegressionCase(review, new Set(), "evals/orchestration/blind/blind-dataset.json"),
    /BlindIsolation/,
  );

  const isolation = verifyBlindIsolation(REPO_ROOT);
  assert.equal(isolation.ok, true, `Blind isolation violated by: ${isolation.violations.join(", ")}`);
});
