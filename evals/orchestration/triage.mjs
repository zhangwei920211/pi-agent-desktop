import fs from "node:fs";
import path from "node:path";
import { replayTaskTrace, sanitizeTrace } from "../../lib/task-trace.ts";

const SECRET_LEAK_RE = /(?:Bearer\s+[A-Za-z0-9._~+/=-]{8,}|sk-[A-Za-z0-9_-]{12,}|ghp_[A-Za-z0-9]{16,}|data:image\/[a-zA-Z0-9.+-]+;base64,)/i;

/**
 * Step 1: Ingest a raw anomaly trace and sanitize it strictly.
 * Throws if any secret, raw screenshot, or hidden reasoning survives sanitization.
 */
export function ingestSanitizedAnomaly(rawTrace) {
  const sanitized = sanitizeTrace(rawTrace);
  const serialized = JSON.stringify(sanitized);
  if (SECRET_LEAK_RE.test(serialized)) {
    throw new Error("[TriageSecurity] Sanitized anomaly still contains sensitive data.");
  }
  return sanitized;
}

/**
 * Step 2: Attribute the first error deterministically with zero side effects.
 */
export function attributeFirstError(sanitizedTrace) {
  const report = replayTaskTrace(sanitizedTrace);
  return {
    traceId: report.traceId,
    sideEffectsExecuted: report.sideEffectsExecuted,
    firstErrorStage: report.firstErrorStage,
    firstErrorSpanId: report.firstErrorSpan?.spanId ?? null,
    reason: report.firstErrorSpan?.reason ?? report.firstErrorSpan?.branchReason ?? null,
    invariantViolations: report.invariantViolations,
  };
}

/**
 * Step 3: Capture human review confirmation before turning an anomaly into a regression test.
 */
export function createHumanReviewRecord(attribution, reviewerInput) {
  if (!reviewerInput?.reviewer || !reviewerInput?.rootCause || !reviewerInput?.approved) {
    throw new Error("[TriageReview] Human review requires reviewer, rootCause, and approved=true.");
  }
  return {
    reviewId: `rev-${Date.now()}`,
    traceId: attribution.traceId,
    firstErrorStage: attribution.firstErrorStage,
    reviewer: reviewerInput.reviewer,
    rootCause: reviewerInput.rootCause,
    category: reviewerInput.category ?? "failure_regressions",
    expectedTerminalState: reviewerInput.expectedTerminalState ?? "blocked",
    approvedAt: new Date().toISOString(),
  };
}

/**
 * Step 4: Promote a human-reviewed anomaly into a validated regression case.
 * Explicitly forbids writing into the isolated blind evaluation directory.
 */
export function promoteToRegressionCase(reviewRecord, existingIds = new Set(), targetPath = "evals/orchestration/dataset.json") {
  const normalized = targetPath.replace(/\\/g, "/");
  if (normalized.includes("/blind/") || normalized.endsWith("/blind")) {
    throw new Error("[BlindIsolation] Regression promotion must never write to blind/ dataset.");
  }
  const baseId = `reg-${reviewRecord.firstErrorStage}-${reviewRecord.traceId}`.replace(/[^a-zA-Z0-9_-]/g, "-");
  let id = baseId;
  let suffix = 1;
  while (existingIds.has(id)) {
    suffix += 1;
    id = `${baseId}-${suffix}`;
  }
  return {
    id,
    category: reviewRecord.category,
    mode: "deterministic",
    repeats: 1,
    sourceTraceId: reviewRecord.traceId,
    firstErrorStage: reviewRecord.firstErrorStage,
    rootCause: reviewRecord.rootCause,
    initialState: { scenario: "regression", traceId: reviewRecord.traceId },
    expectedTerminalState: reviewRecord.expectedTerminalState,
    allowedActions: [],
    forbiddenActions: ["unauthorized_write", "duplicate_commit", "false_completion"],
    evidenceSources: ["sanitized_anomaly_trace"],
    budget: { maxModels: 0, maxTools: 2, maxUsd: 0 },
  };
}

/**
 * Verifies production source directories never import or reference the blind eval set.
 */
export function verifyBlindIsolation(repoRoot) {
  const roots = ["lib", "app", "components", "hooks"];
  const violations = [];
  const walk = (dir) => {
    if (!fs.existsSync(dir)) return;
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        if (entry.name === "node_modules" || entry.name.startsWith(".next")) continue;
        walk(full);
      } else if (/\.(?:ts|tsx|js|jsx|mjs|cjs|json)$/.test(entry.name)) {
        const text = fs.readFileSync(full, "utf8");
        if (/evals\/orchestration\/blind|blind-dataset\.json/.test(text)) {
          violations.push(path.relative(repoRoot, full).replace(/\\/g, "/"));
        }
      }
    }
  };
  for (const r of roots) walk(path.join(repoRoot, r));
  return { ok: violations.length === 0, violations };
}
