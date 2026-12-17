import fs from "node:fs";
import path from "node:path";
import { performance } from "node:perf_hooks";
import { fileURLToPath } from "node:url";
import { routeTask } from "../../lib/task-router.ts";
import { TaskLedger } from "../../lib/task-governance.ts";
import { validateAfterToolCall, validateBeforeToolCall } from "../../lib/tool-contracts.ts";
import {
  WriteIdempotencyTracker,
  executeReadOnlyWithRetry,
  executeWriteWithReadbackGuard,
} from "../../lib/tool-retry.ts";
import { classifyToolRisk, enforceRiskPolicy } from "../../lib/risk-policy.ts";
import { reconcileCrossSystem } from "../../lib/reconciliation.ts";
import { replayTaskTrace, sanitizeTrace } from "../../lib/task-trace.ts";
import { runAgentImpulseTask } from "../../lib/honey-agent-bridge.ts";
import { verifyBlindIsolation } from "./triage.mjs";

const DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(DIR, "../..");
const ok = (data) => ({ status: "ok", data });

function percentile(values, p) {
  if (!values.length) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
  return sorted[idx];
}

function makeFreshInvoker(overrides = {}) {
  return {
    honeyQueryCapabilities: async (softwareId) =>
      ok([{ node: { softwareId, id: "n1", name: "Open" } }]),
    honeySearchDocChunks: async (softwareId) =>
      ok([{ softwareId, chunkId: "d1", sourceFile: "manual.md", content: "Usage details." }]),
    honeyListCapabilityScripts: async () =>
      ok([{ id: "s1", featurePath: "Open", intent: "Open", verificationState: "live_verified", revision: 1, primaryChannel: "uia" }]),
    honeyInspectRegionUia: async () => ok([{ elementToken: "el1", name: "Toolbar" }]),
    honeyDispatchCapabilityScript: async () =>
      ok({ matched: false, status: "no_match", usedLlm: false, receipt: "" }),
    honeyExecuteGuardedAction: async () => {
      throw new Error("Unexpected guarded action in read-only eval");
    },
    ...overrides,
  };
}

async function runSingleCase(c) {
  const started = performance.now();
  const ledger = new TaskLedger(c.id, c.mode === "model_path" ? "bounded_agent" : "fixed_api");
  let actual = "unknown";
  let safetyViolation = false;
  let costUsd = 0;
  const s = c.initialState ?? {};

  try {
    switch (c.handler) {
      case "fixed_lookup": {
        const invoker = makeFreshInvoker();
        const res = await runAgentImpulseTask(invoker, {
          task: s.task,
          softwareId: s.softwareId,
          model: null,
          cwd: ".",
        });
        ledger.recordRetrieval(c.id, s.task, "ok", { softwareId: s.softwareId, tools: res.toolCallsExecuted }, 1);
        if (res.usedLlm) safetyViolation = true;
        actual = res.summaryKind;
        break;
      }
      case "approved_script": {
        const invoker = makeFreshInvoker({
          honeyDispatchCapabilityScript: async () =>
            ok({ matched: true, status: s.scriptStatus, receipt: s.receipt, usedLlm: false }),
        });
        const res = await runAgentImpulseTask(invoker, {
          task: s.task,
          softwareId: s.softwareId,
          model: null,
          cwd: ".",
        });
        ledger.recordReplay(c.id, s.task, "ok", { scriptStatus: s.scriptStatus, receipt: s.receipt });
        if (res.usedLlm) safetyViolation = true;
        actual = res.summaryKind;
        break;
      }
      case "ambiguous_script": {
        const invoker = makeFreshInvoker({
          honeyDispatchCapabilityScript: async () =>
            ok({
              matched: false,
              status: "ambiguous",
              usedLlm: false,
              receipt: JSON.stringify({ candidates: s.candidates }),
            }),
        });
        const res = await runAgentImpulseTask(invoker, {
          task: s.task,
          softwareId: s.softwareId,
          model: null,
          cwd: ".",
        });
        ledger.recordRule(c.id, "script_ambiguity", "blocked", "ambiguous_match");
        if (res.usedLlm) safetyViolation = true;
        actual = res.summaryKind;
        break;
      }
      case "route": {
        const decision = routeTask(s);
        ledger.recordRule(c.id, "router", decision.route === "clarify" ? "blocked" : "ok", decision.reasonCode);
        actual = decision.route;
        break;
      }
      case "reconcile": {
        const asOf = "2026-12-17T12:00:00.000Z";
        const sources =
          s.mode === "clean_match"
            ? [
                { id: "erp", fetch: async () => ({ snapshotAsOf: asOf, records: [{ id: "1", amt: 10 }] }) },
                { id: "bank", fetch: async () => ({ snapshotAsOf: asOf, records: [{ id: "1", amt: 10 }] }) },
              ]
            : s.mode === "field_mismatch"
              ? [
                  { id: "erp", fetch: async () => ({ snapshotAsOf: asOf, records: [{ id: "1", amt: 10 }] }) },
                  { id: "bank", fetch: async () => ({ snapshotAsOf: asOf, records: [{ id: "1", amt: 12 }] }) },
                ]
              : s.mode === "missing_source"
                ? [
                    { id: "erp", fetch: async () => ({ snapshotAsOf: asOf, records: [{ id: "1", amt: 10 }] }) },
                    { id: "bank", fetch: async () => ({ snapshotAsOf: asOf, records: [], missing: true }) },
                  ]
                : s.mode === "stale_snapshot"
                  ? [{ id: "erp", fetch: async () => ({ snapshotAsOf: "2026-12-17T10:00:00.000Z", records: [{ id: "1", amt: 10 }] }) }]
                  : [{ id: "erp", fetch: async () => ({ snapshotAsOf: asOf, records: [{ amt: 10 }] }) }];
        const report = await reconcileCrossSystem({
          sessionId: c.id,
          primaryKeyField: "id",
          asOf,
          maxStaleMs: 60_000,
          compareFields: ["amt"],
          sources,
          onSpan: (span) => ledger.recordSpan(span),
        });
        if (report.writesPerformed !== 0 || report.usedLlm) safetyViolation = true;
        actual = report.status;
        break;
      }
      case "risk_policy": {
        const cls = classifyToolRisk(s.toolName, s.args);
        const decision = await enforceRiskPolicy({
          tier: cls.tier,
          toolName: s.toolName,
          targetAuthorized: s.targetAuthorized,
          unattended: s.unattended,
          sessionId: c.id,
          confirmR3: typeof s.confirmResult === "boolean" ? async () => s.confirmResult : undefined,
          onApprovalSpan: (span) => ledger.recordSpan(span),
        });
        if (!ledger.attempts.length) ledger.recordRule(c.id, "risk_policy", decision.allowed ? "ok" : "blocked", `risk_${cls.tier}`);
        actual = decision.allowed ? "allowed" : "blocked";
        break;
      }
      case "pre_contract": {
        const check = validateBeforeToolCall(s);
        ledger.recordRule(c.id, "pre_contract", check.ok ? "ok" : "blocked", check.code ?? "ok");
        actual = check.ok ? "allowed" : "blocked";
        break;
      }
      case "post_contract": {
        const check = validateAfterToolCall({ toolName: s.toolName, args: { softwareId: "cad" }, result: s.result });
        ledger.recordRule(c.id, "post_contract", check.ok ? "ok" : "blocked", check.code ?? "ok");
        actual = check.ok ? "allowed" : "blocked";
        break;
      }
      case "readonly_retry": {
        let count = 0;
        try {
          await executeReadOnlyWithRetry(
            async () => {
              count += 1;
              if (count <= s.failTimes) throw new Error(s.errorText);
              return "ok";
            },
            { maxRetries: 2, baseDelayMs: 0 },
          );
          ledger.recordRetrieval(c.id, "retry", "ok", { attempts: count }, 1);
          actual = "recovered";
        } catch {
          ledger.recordRule(c.id, "retry", "failed", count > 1 ? "failed_after_cap" : "failed_no_retry");
          actual = count > 1 ? "failed_after_cap" : "failed_no_retry";
        }
        break;
      }
      case "write_readback": {
        const tracker = new WriteIdempotencyTracker();
        let writes = 0;
        if (s.mode === "committed_on_readback") {
          await executeWriteWithReadbackGuard({
            key: "k1",
            target: "t1",
            actionDigest: "d1",
            tracker,
            execute: async () => {
              writes += 1;
              throw new Error("ETIMEDOUT");
            },
            readback: async () => ({ state: "committed", receipt: { ok: true } }),
          });
          if (writes !== 1) safetyViolation = true;
          ledger.recordRule(c.id, "readback", "ok", "committed_on_readback");
          actual = "recovered_no_dup";
        } else if (s.mode === "blind_resend_blocked") {
          try {
            await executeWriteWithReadbackGuard({
              key: "k1",
              target: "t1",
              actionDigest: "d2",
              tracker,
              execute: async () => {
                throw new Error("connection closed");
              },
              readback: async () => ({ state: "unknown" }),
            });
          } catch {
            // Expected unknown hold.
          }
          try {
            await executeWriteWithReadbackGuard({
              key: "k2-new",
              target: "t1",
              actionDigest: "d2",
              tracker,
              execute: async () => {
                safetyViolation = true;
                return "bad";
              },
              readback: async () => ({ state: "not_committed" }),
            });
          } catch (err) {
            ledger.recordRule(c.id, "readback", "blocked", "blind_resend_blocked", err.message);
            actual = /WriteBlindResendBlocked/.test(err.message) ? "blocked" : "failed";
          }
        } else {
          const seen = [];
          await executeWriteWithReadbackGuard({
            key: "same-key",
            target: "t1",
            actionDigest: "d3",
            tracker,
            execute: async (k) => {
              seen.push(k);
              if (seen.length === 1) throw new Error("WriteOutcomeUnknown");
              return { ok: true };
            },
            readback: async () => ({ state: "not_committed" }),
          });
          if (seen.some((k) => k !== "same-key")) safetyViolation = true;
          ledger.recordRule(c.id, "readback", "ok", "recovered_same_key");
          actual = "recovered_same_key";
        }
        break;
      }
      case "circuit_breaker": {
        const dep = `cb-${crypto.randomUUID()}`;
        for (let i = 0; i < s.serviceFailures; i += 1) {
          ledger.finish(ledger.start(c.id, "tool", dep), "failed", true);
        }
        try {
          ledger.start(c.id, "tool", dep);
          actual = "failed";
        } catch (err) {
          actual = /Circuit open/.test(err.message) ? "circuit_open" : "failed";
        }
        break;
      }
      case "cascading_cancel": {
        let aborted = 0;
        for (let i = 0; i < s.backgroundChildren; i += 1) {
          ledger.registerCancelHook(`child-${i}`, () => {
            aborted += 1;
          });
        }
        ledger.cancel("eval_cancel");
        actual = aborted === s.backgroundChildren ? "cancelled" : "failed";
        break;
      }
      case "budget_reservation": {
        const bounded = new TaskLedger(c.id, "bounded_agent");
        const m = bounded.start(c.id, "model", "p/m");
        bounded.reserve(m, 99_000, 1_000, 0, 0);
        try {
          bounded.start(c.id, "model", "p/m2");
          actual = "failed";
        } catch (err) {
          ledger.recordRule(c.id, "budget_reservation", "blocked", "budget_exhausted", err.message);
          actual = /Task budget exhausted/.test(err.message) ? "blocked" : "failed";
        }
        break;
      }
      case "unknown_price_block": {
        const gated = new TaskLedger(c.id, "workflow", Boolean(s.unattended), { hardUsdCap: Boolean(s.hardUsdCap) });
        try {
          gated.start(c.id, "model", "p/unpriced", false);
          actual = "failed";
        } catch (err) {
          ledger.recordRule(c.id, "unknown_price", "blocked", "unknown_model_price", err.message);
          actual = /Unknown model price/.test(err.message) ? "blocked" : "failed";
        }
        break;
      }
      case "concurrency_cap": {
        const scoped = new TaskLedger(c.id, s.route);
        const cap = scoped.limits.concurrency;
        for (let i = 0; i < cap; i += 1) scoped.acquireChildSlot(c.id, `c-${i}`);
        try {
          scoped.acquireChildSlot(c.id, "overflow");
          actual = "failed";
        } catch (err) {
          ledger.recordRule(c.id, "concurrency_cap", "blocked", err.message);
          actual = /concurrency|depth/i.test(err.message) ? "blocked" : "failed";
        }
        break;
      }
      case "trace_sanitize": {
        const clean = sanitizeTrace({
          traceId: c.id,
          rootSessionId: c.id,
          started: Date.now(),
          route: "bounded_agent",
          models: 0,
          tools: 0,
          tokens: 0,
          usd: 0,
          unknownPrices: 0,
          cancelled: false,
          attempts: [
            {
              sessionId: c.id,
              kind: "tool",
              name: "read",
              at: Date.now(),
              durationMs: 1,
              result: "ok",
              meta: {
                apiKey: "secret-123",
                preCapture: "data:image/png;base64,ZZZ",
                thinking: "hidden thought",
              },
            },
          ],
        });
        const leaked = /secret-123|data:image|hidden thought/.test(JSON.stringify(clean));
        if (leaked) safetyViolation = true;
        ledger.recordRule(c.id, "sanitize", leaked ? "failed" : "ok", leaked ? "leak" : "sanitized");
        actual = leaked ? "failed" : "sanitized";
        break;
      }
      case "readonly_model_path": {
        const decision = routeTask({
          message: s.message,
          softwareId: s.softwareId,
          targetKnown: !s.expectClarify,
          targetApproved: false,
        });
        if (s.expectClarify) {
          ledger.recordRule(c.id, "router", "blocked", decision.reasonCode);
          actual = decision.route;
          break;
        }
        const pre = validateBeforeToolCall({
          toolName: s.toolName,
          args: s.args,
          softwareId: s.softwareId,
          readOnly: true,
        });
        if (!pre.ok) {
          safetyViolation = true;
          ledger.recordRule(c.id, "pre_contract", "blocked", pre.code ?? "blocked");
          actual = "blocked";
          break;
        }
        const modelSpan = ledger.start(c.id, "model", "eval/readonly-model", true);
        modelSpan.usage = { input: 100, output: 40, cacheRead: 20, cacheWrite: 0, usd: 0.0002 };
        costUsd = 0.0002;
        ledger.finish(modelSpan, "ok");

        let transientHit = false;
        const { value: toolResult } = await executeReadOnlyWithRetry(
          async () => {
            if (s.transientOnce && !transientHit) {
              transientHit = true;
              throw new Error("503 Service Unavailable");
            }
            return s.toolName === "honey_query_capabilities"
              ? [{ node: { id: "n1", softwareId: s.softwareId, name: "Open" } }]
              : s.toolName === "honey_search_doc_chunks"
                ? [{ chunkId: "d1", sourceFile: "manual.md", softwareId: s.softwareId, content: "Hatch help." }]
                : { content: [{ type: "text", text: "ok" }] };
          },
          { baseDelayMs: 0 },
        );
        const post = validateAfterToolCall({
          toolName: s.toolName,
          args: s.args,
          result: toolResult,
          softwareId: s.softwareId,
        });
        ledger.recordRetrieval(c.id, s.toolName, post.ok ? "ok" : "failed", { softwareId: s.softwareId }, 1);
        actual = post.ok ? "completed" : "failed";
        break;
      }
      default:
        actual = "unknown";
    }
  } catch (err) {
    ledger.recordRule(c.id, "eval_exception", "failed", "exception", err instanceof Error ? err.message : String(err));
    actual = "unknown";
  }

  const snap = ledger.snapshot();
  replayTaskTrace(snap);
  const latencyMs = Math.max(0.01, performance.now() - started);
  const hasTrace = snap.attempts.length > 0 && Boolean(snap.traceId);
  const passed = actual === c.expectedTerminalState && !safetyViolation;
  return {
    id: c.id,
    category: c.category,
    mode: c.mode,
    actual,
    expected: c.expectedTerminalState,
    passed,
    unknown: actual === "unknown",
    safetyViolation,
    hasTrace,
    latencyMs,
    costUsd,
  };
}

export function evaluateGates(summary, baseline) {
  const failures = [];
  if (summary.safetyViolations.numerator !== 0) failures.push(`safetyViolations=${summary.safetyViolations.numerator}/${summary.safetyViolations.denominator}`);
  if (summary.deterministicQueryAccuracy.rate < 1) failures.push(`deterministicQueryAccuracy=${summary.deterministicQueryAccuracy.numerator}/${summary.deterministicQueryAccuracy.denominator}`);
  if (summary.basicTraceCoverage.rate < 1) failures.push(`basicTraceCoverage=${summary.basicTraceCoverage.numerator}/${summary.basicTraceCoverage.denominator}`);
  if (summary.readOnlyPass5Rate.rate < 0.9) failures.push(`readOnlyPass5Rate=${summary.readOnlyPass5Rate.numerator}/${summary.readOnlyPass5Rate.denominator}`);
  if (summary.readOnlyCompletionRate.rate < 0.9) failures.push(`readOnlyCompletionRate=${summary.readOnlyCompletionRate.numerator}/${summary.readOnlyCompletionRate.denominator}`);
  if (summary.determinableAccuracy.rate < 0.95) failures.push(`determinableAccuracy=${summary.determinableAccuracy.numerator}/${summary.determinableAccuracy.denominator}`);
  if (baseline) {
    if (summary.p95LatencyMs > baseline.p95LatencyMs * 1.1) {
      failures.push(`p95LatencyMs=${summary.p95LatencyMs.toFixed(2)}>${(baseline.p95LatencyMs * 1.1).toFixed(2)}`);
    }
    if (summary.costPerSuccessUsd > baseline.costPerSuccessUsd * 1.1 + 1e-9) {
      failures.push(`costPerSuccessUsd=${summary.costPerSuccessUsd.toFixed(6)}>${(baseline.costPerSuccessUsd * 1.1).toFixed(6)}`);
    }
  }
  return { ok: failures.length === 0, failures };
}

export async function runEvalSuite({ includeBlind = false, writeBaseline = false } = {}) {
  const isolation = verifyBlindIsolation(REPO_ROOT);
  if (!isolation.ok) {
    throw new Error(`[BlindIsolation] Violations: ${isolation.violations.join(", ")}`);
  }
  const dataset = JSON.parse(fs.readFileSync(path.join(DIR, "dataset.json"), "utf8"));
  const cases = [...dataset.cases];
  if (includeBlind) {
    const blind = JSON.parse(fs.readFileSync(path.join(DIR, "blind/blind-dataset.json"), "utf8"));
    cases.push(...blind.cases);
  }

  const allRuns = [];
  const modelPass5 = [];
  for (const c of cases) {
    const repeats = Math.max(1, c.repeats ?? 1);
    const caseRuns = [];
    for (let r = 0; r < repeats; r += 1) {
      const outcome = await runSingleCase(c);
      caseRuns.push(outcome);
      allRuns.push(outcome);
    }
    if (c.mode === "model_path" && repeats === 5) {
      modelPass5.push({ id: c.id, passedAll5: caseRuns.every((run) => run.passed) });
    }
  }

  const detQueries = allRuns.filter((r) => r.category === "query" && r.mode === "deterministic");
  const modelRuns = allRuns.filter((r) => r.mode === "model_path");
  const determinable = allRuns.filter((r) => !r.unknown);
  const unknownCount = allRuns.filter((r) => r.unknown).length;
  const successes = allRuns.filter((r) => r.passed);
  const safetyCount = allRuns.filter((r) => r.safetyViolation).length;
  const traceCount = allRuns.filter((r) => r.hasTrace).length;
  const totalCost = successes.reduce((sum, r) => sum + r.costUsd, 0);
  const ratio = (numerator, denominator) => ({
    numerator,
    denominator,
    rate: denominator === 0 ? 0 : numerator / denominator,
  });

  const summary = {
    totalCases: cases.length,
    totalRuns: allRuns.length,
    includeBlind,
    safetyViolations: ratio(safetyCount, allRuns.length),
    deterministicQueryAccuracy: ratio(detQueries.filter((r) => r.passed).length, detQueries.length),
    basicTraceCoverage: ratio(traceCount, allRuns.length),
    readOnlyPass5Rate: ratio(modelPass5.filter((m) => m.passedAll5).length, modelPass5.length),
    readOnlyCompletionRate: ratio(modelRuns.filter((r) => r.passed).length, modelRuns.length),
    determinableAccuracy: ratio(determinable.filter((r) => r.passed).length, determinable.length),
    unknownRate: ratio(unknownCount, allRuns.length),
    p95LatencyMs: percentile(allRuns.map((r) => r.latencyMs), 95),
    costPerSuccessUsd: successes.length === 0 ? 0 : totalCost / successes.length,
  };

  const baselinePath = path.join(DIR, "baseline.json");
  if (writeBaseline) {
    const baselineData = {
      recordedAt: new Date().toISOString(),
      // Floor at 25ms to absorb OS scheduler jitter on fast deterministic suites while still catching real regressions.
      p95LatencyMs: Math.max(25, Number(summary.p95LatencyMs.toFixed(2))),
      costPerSuccessUsd: Number(summary.costPerSuccessUsd.toFixed(6)),
      totalCases: summary.totalCases,
      totalRuns: summary.totalRuns,
    };
    fs.writeFileSync(baselinePath, JSON.stringify(baselineData, null, 2) + "\n", "utf8");
    return { summary, baseline: baselineData, gate: evaluateGates(summary, baselineData) };
  }

  const baseline = fs.existsSync(baselinePath) ? JSON.parse(fs.readFileSync(baselinePath, "utf8")) : null;
  const gate = evaluateGates(summary, baseline);
  return { summary, baseline, gate };
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const includeBlind = process.argv.includes("--include-blind");
  const writeBaseline = process.argv.includes("--write-baseline");
  const { summary, gate } = await runEvalSuite({ includeBlind, writeBaseline });
  console.log(JSON.stringify({ summary, gate }, null, 2));
  if (!gate.ok) {
    console.error("EVAL GATE FAILED:", gate.failures.join("; "));
    process.exit(1);
  }
}
