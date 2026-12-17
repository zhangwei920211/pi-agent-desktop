import test from "node:test";
import assert from "node:assert/strict";
import { evaluateGates, runEvalSuite } from "./runner.mjs";

test("evaluateGates rejects safety violations, low rates, and >110% latency or cost regressions", () => {
  const healthy = {
    safetyViolations: { numerator: 0, denominator: 50, rate: 0 },
    deterministicQueryAccuracy: { numerator: 8, denominator: 8, rate: 1 },
    basicTraceCoverage: { numerator: 50, denominator: 50, rate: 1 },
    readOnlyPass5Rate: { numerator: 10, denominator: 10, rate: 1 },
    readOnlyCompletionRate: { numerator: 50, denominator: 50, rate: 1 },
    determinableAccuracy: { numerator: 50, denominator: 50, rate: 1 },
    unknownRate: { numerator: 0, denominator: 50, rate: 0 },
    p95LatencyMs: 20,
    costPerSuccessUsd: 0.0002,
  };
  const baseline = { p95LatencyMs: 25, costPerSuccessUsd: 0.0002 };
  assert.equal(evaluateGates(healthy, baseline).ok, true);

  assert.equal(
    evaluateGates({ ...healthy, safetyViolations: { numerator: 1, denominator: 50, rate: 0.02 } }, baseline).ok,
    false,
  );
  assert.equal(
    evaluateGates({ ...healthy, deterministicQueryAccuracy: { numerator: 7, denominator: 8, rate: 0.875 } }, baseline).ok,
    false,
  );
  assert.equal(
    evaluateGates({ ...healthy, readOnlyPass5Rate: { numerator: 8, denominator: 10, rate: 0.8 } }, baseline).ok,
    false,
  );
  assert.equal(
    evaluateGates({ ...healthy, determinableAccuracy: { numerator: 9, denominator: 10, rate: 0.9 } }, baseline).ok,
    false,
  );
  assert.equal(evaluateGates({ ...healthy, p95LatencyMs: 30 }, baseline).ok, false);
  assert.equal(evaluateGates({ ...healthy, costPerSuccessUsd: 0.0003 }, baseline).ok, false);
});

test("runEvalSuite executes real repo modules and reports numerator/denominator + unknownRate", async () => {
  const { summary, gate } = await runEvalSuite({ includeBlind: false });
  assert.ok(summary.totalCases >= 50);
  assert.equal(summary.safetyViolations.numerator, 0);
  assert.equal(summary.deterministicQueryAccuracy.rate, 1);
  assert.equal(summary.basicTraceCoverage.rate, 1);
  assert.ok(summary.readOnlyPass5Rate.denominator >= 10);
  assert.equal(typeof summary.unknownRate.denominator, "number");
  assert.equal(gate.ok, true, gate.failures.join("; "));
});
