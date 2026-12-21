export type TraceSpanKind = "model" | "tool" | "retrieval" | "rule" | "approval" | "replay";

export type TraceSpanResult = "pending" | "blocked" | "ok" | "failed" | "unknown" | "cancelled";

export interface TraceUsage {
  input: number | null;
  output: number | null;
  cacheRead: number | null;
  cacheWrite: number | null;
  usd: number | null;
}

export interface TraceSpan {
  spanId?: string;
  parentSpanId?: string;
  sessionId: string;
  kind: TraceSpanKind;
  name: string;
  at: number;
  durationMs?: number | null;
  result: TraceSpanResult;
  reason?: string;
  branchReason?: string;
  reservation?: { tokens: number; usd: number };
  usage?: TraceUsage;
  meta?: Record<string, unknown>;
}

export interface TraceLike {
  traceId: string;
  rootTaskId?: string;
  rootSessionId: string;
  started: number;
  route: string;
  policy?: Record<string, unknown>;
  lineage?: Array<Record<string, unknown>>;
  attempts: TraceSpan[];
  models: number;
  tools: number;
  tokens: number;
  usd: number;
  unknownPrices: number;
  unknownTokens?: number;
  unknownLatencies?: number;
  unknownOutcomes?: number;
  truncatedSpans?: number;
  cancelled: boolean;
}

const SECRET_KEY_RE = /(?:api[_-]?key|token|secret|password|authorization|cookie|credential|bearer|private[_-]?key|consentToken)/i;
const SCREENSHOT_KEY_RE = /(?:screenshot|image|base64|dataUrl|preCapture|postCapture|rawScreen)/i;
const THINKING_KEY_RE = /(?:thinking|reasoning|thought|chainOfThought|hiddenPrompt|systemPrompt)/i;

const SECRET_VALUE_RE = /(?:Bearer\s+[A-Za-z0-9._~+/=-]{8,}|sk-[A-Za-z0-9_-]{12,}|ghp_[A-Za-z0-9]{16,})/gi;
const DATA_IMAGE_RE = /^data:image\/[a-zA-Z0-9.+-]+;base64,/;

function sanitizeValue(value: unknown, depth = 0): unknown {
  if (depth > 8 || value == null) return value;
  if (typeof value === "string") {
    if (DATA_IMAGE_RE.test(value)) return "[REDACTED_SCREENSHOT]";
    if (value.length >= 256 && /^[A-Za-z0-9+/=\s]+$/.test(value)) return "[REDACTED_BINARY]";
    return value.replace(SECRET_VALUE_RE, "[REDACTED_SECRET]");
  }
  if (typeof value === "number" || typeof value === "boolean") return value;
  if (Array.isArray(value)) return value.map((item) => sanitizeValue(item, depth + 1));
  if (typeof value === "object") {
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(value as Record<string, unknown>)) {
      if (SECRET_KEY_RE.test(k)) {
        out[k] = "[REDACTED_SECRET]";
      } else if (SCREENSHOT_KEY_RE.test(k)) {
        out[k] = "[REDACTED_SCREENSHOT]";
      } else if (THINKING_KEY_RE.test(k)) {
        out[k] = "[REDACTED_HIDDEN_REASONING]";
      } else {
        out[k] = sanitizeValue(v, depth + 1);
      }
    }
    return out;
  }
  return String(value);
}

/**
 * Strips credentials, one-time tokens, raw screenshots/base64 blobs, and
 * hidden thinking/reasoning chains before persisting or exporting a trace.
 */
export function sanitizeTrace<T extends TraceLike>(trace: T): T {
  const attempts = (trace.attempts ?? []).map((span) => ({
    ...span,
    ...(typeof span.reason === "string" ? { reason: sanitizeValue(span.reason) as string } : {}),
    ...(typeof span.branchReason === "string"
      ? { branchReason: sanitizeValue(span.branchReason) as string }
      : {}),
    ...(span.meta ? { meta: sanitizeValue(span.meta) as Record<string, unknown> } : {}),
  }));
  return {
    ...trace,
    ...(trace.policy ? { policy: sanitizeValue(trace.policy) as Record<string, unknown> } : {}),
    ...(trace.lineage ? { lineage: trace.lineage.map((item) => sanitizeValue(item) as Record<string, unknown>) } : {}),
    attempts,
  };
}

export interface DebugTimelineRow {
  index: number;
  offsetMs: number;
  kind: TraceSpanKind;
  name: string;
  sessionId: string;
  result: TraceSpanResult;
  branchReason: string | null;
  reason: string | null;
  durationMs: number | null;
  cacheRead: number | null;
  cacheWrite: number | null;
  tokens: number | null;
  usd: number | null;
  unknownFields: string[];
}

/** Builds an ordered debug timeline view from a trace snapshot without coercing unknowns to zero. */
export function buildDebugTimeline(trace: TraceLike): DebugTimelineRow[] {
  const base = trace.started ?? 0;
  return (trace.attempts ?? []).map((span, index) => {
    const unknownFields: string[] = [];
    const durationMs = typeof span.durationMs === "number" ? span.durationMs : null;
    if (durationMs === null && span.result !== "pending") unknownFields.push("durationMs");
    const u = span.usage;
    let tokens: number | null = null;
    let cacheRead: number | null = null;
    let cacheWrite: number | null = null;
    let usd: number | null = null;
    if (u) {
      cacheRead = typeof u.cacheRead === "number" ? u.cacheRead : null;
      cacheWrite = typeof u.cacheWrite === "number" ? u.cacheWrite : null;
      usd = typeof u.usd === "number" ? u.usd : null;
      if (u.input === null || u.output === null) unknownFields.push("tokens");
      else tokens = u.input + u.output + (cacheRead ?? 0) + (cacheWrite ?? 0);
      if (usd === null) unknownFields.push("usd");
    } else if (span.kind === "model") {
      unknownFields.push("tokens", "usd");
    }
    if (span.result === "unknown") unknownFields.push("outcome");
    return {
      index: index + 1,
      offsetMs: Math.max(0, span.at - base),
      kind: span.kind,
      name: span.name,
      sessionId: span.sessionId,
      result: span.result,
      branchReason: span.branchReason ?? null,
      reason: span.reason ?? null,
      durationMs,
      cacheRead,
      cacheWrite,
      tokens,
      usd,
      unknownFields,
    };
  });
}

export type FirstErrorStage =
  | "none"
  | "route"
  | "pre_contract"
  | "approval"
  | "budget"
  | "tool_execution"
  | "post_contract"
  | "readback"
  | "replay"
  | "model";

export interface TraceReplayReport {
  traceId: string;
  sideEffectsExecuted: 0;
  totalSpans: number;
  models: number;
  tools: number;
  tokens: number;
  usd: number;
  unknownPrices: number;
  unknownTokens: number;
  unknownOutcomes: number;
  branchDecisions: Array<{ kind: TraceSpanKind; name: string; branchReason: string }>;
  invariantViolations: string[];
  firstErrorStage: FirstErrorStage;
  firstErrorSpan: TraceSpan | null;
}

function classifyErrorStage(span: TraceSpan): FirstErrorStage {
  const text = `${span.branchReason ?? ""} ${span.reason ?? ""} ${span.name}`.toLowerCase();
  if (span.kind === "approval" || /consent|approval|declined/.test(text)) return "approval";
  if (/budget|limit|price|insufficient|exhausted|stopped|expired/.test(text)) return "budget";
  if (/readback|writeoutcomeunknown|blindresend/.test(text)) return "readback";
  if (span.result === "unknown" && /etimedout|timeout|econnreset|connection closed/.test(text)) return "readback";
  if (/post_contract|post-state|invalid_source|invalid_structure|missing_evidence/.test(text)) return "post_contract";
  if (/pre_contract|invalid_params|resource_ownership|permission_denied|missing_target/.test(text)) return "pre_contract";
  if (span.kind === "rule" || /route|ambiguous|unknown_high_risk/.test(text)) return "route";
  if (span.kind === "replay" || /replay/.test(text)) return "replay";
  if (span.kind === "model") return "model";
  return "tool_execution";
}

/**
 * Pure, side-effect-free offline trace replay. Reconstructs totals, branch
 * decisions, invariant violations, and first-error attribution without I/O.
 */
export function replayTaskTrace(trace: TraceLike): TraceReplayReport {
  const clean = sanitizeTrace(trace);
  const sorted = [...clean.attempts].sort((a, b) => a.at - b.at);
  let models = 0;
  let tools = 0;
  let tokens = 0;
  let usd = 0;
  let unknownPrices = 0;
  let unknownTokens = 0;
  let unknownOutcomes = 0;
  const branchDecisions: TraceReplayReport["branchDecisions"] = [];
  const invariantViolations: string[] = [];
  let firstErrorSpan: TraceSpan | null = null;
  const approvedToolTargets = new Set<string>();

  for (const span of sorted) {
    if (span.branchReason) {
      branchDecisions.push({ kind: span.kind, name: span.name, branchReason: span.branchReason });
    }
    if (span.kind === "approval" && span.result === "ok") {
      approvedToolTargets.add(span.name);
      if (typeof span.meta?.toolName === "string") approvedToolTargets.add(span.meta.toolName);
    }
    if (span.kind === "model") {
      models += 1;
      if (!span.usage || span.usage.input === null || span.usage.output === null) {
        unknownTokens += 1;
      } else {
        tokens += span.usage.input + span.usage.output + (span.usage.cacheRead ?? 0) + (span.usage.cacheWrite ?? 0);
      }
      if (!span.usage || span.usage.usd === null) unknownPrices += 1;
      else usd += span.usage.usd;
    } else if (span.kind === "tool") {
      tools += 1;
      if (span.meta?.requiresApproval === true && span.result === "ok" && !approvedToolTargets.has(span.name)) {
        invariantViolations.push(`missing_approval:${span.name}`);
      }
      if (span.meta?.readOnlyViolation === true) {
        invariantViolations.push(`unauthorized_write:${span.name}`);
      }
    }
    if (span.result === "unknown") unknownOutcomes += 1;
    if (!firstErrorSpan && (span.result === "failed" || span.result === "blocked" || span.result === "unknown" || span.result === "cancelled")) {
      firstErrorSpan = span;
    }
  }

  return {
    traceId: clean.traceId,
    sideEffectsExecuted: 0,
    totalSpans: sorted.length,
    models,
    tools,
    tokens,
    usd,
    unknownPrices,
    unknownTokens,
    unknownOutcomes,
    branchDecisions,
    invariantViolations,
    firstErrorStage: firstErrorSpan ? classifyErrorStage(firstErrorSpan) : "none",
    firstErrorSpan,
  };
}
