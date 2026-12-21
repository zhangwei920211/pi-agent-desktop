# Orchestration Evaluation & Release Loop (`M6`)

## Datasets
- `dataset.json`: 54 versioned development & regression cases (`query`: 10, `ambiguity`: 7, `reconciliation`: 7, `approval`: 10, `recovery`: 10, `failure_regressions`: 10). Includes 10 read-only `model_path` scenarios executed **5 independent times** (`pass^5`).
- `blind/blind-dataset.json`: 12 isolated blind-evaluation cases. Production code under `lib/`, `app/`, `components/`, and `hooks/` MUST never import or reference `evals/orchestration/blind`. Verified automatically by `triage.mjs` and `runner.mjs`.

## Anomaly-to-Release Workflow
1. **Sanitize anomaly**: `ingestSanitizedAnomaly(rawTrace)` removes credentials, tokens, raw screenshots/base64, and hidden reasoning chains.
2. **First-error attribution**: `attributeFirstError(sanitizedTrace)` runs side-effect-free `replayTaskTrace`.
3. **Human review**: `createHumanReviewRecord(attribution, { reviewer, rootCause, approved: true })`.
4. **Promote regression**: `promoteToRegressionCase(reviewRecord, existingIds)` adds to `dataset.json` (never `blind/`).
5. **Fix & re-evaluate**: run `npm run eval:orchestration` and release audit `npm run eval:orchestration -- --include-blind`.
6. **Release gate**: safety violations = `0`, deterministic query & basic trace coverage = `100%`, read-only `pass^5` & completion rate >= `90%`, determinable accuracy >= `95%`, P95 latency & cost per successful task <= `110%` of `baseline.json`. All metrics report numerator/denominator and `unknownRate`.
