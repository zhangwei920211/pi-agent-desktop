import type { Agent } from "@earendil-works/pi-agent-core";
import type { AgentSessionLike } from "./pi-types";
import type { RiskTier, TaskRoute } from "./task-router";
import { classifyToolRisk, enforceRiskPolicy } from "./risk-policy.ts";
import { sanitizeTrace, type TraceLike, type TraceSpan, type TraceSpanKind, type TraceSpanResult, type TraceUsage } from "./task-trace.ts";
import { validateAfterToolCall, validateBeforeToolCall } from "./tool-contracts.ts";

export const MAX_TRACE_SPANS = 2000;

export const taskLimits = {
  fixed_api: { models: 0, tools: 10, tokens: 0, usd: 0, ms: 30_000, concurrency: 0, depth: 0 },
  clarify: { models: 0, tools: 0, tokens: 0, usd: 0, ms: 5_000, concurrency: 0, depth: 0 },
  direct_answer: { models: 1, tools: 0, tokens: 16_000, usd: 0.2, ms: 60_000, concurrency: 0, depth: 0 },
  bounded_agent: { models: 12, tools: 30, tokens: 100_000, usd: 2, ms: 600_000, concurrency: 3, depth: 1 },
  workflow: { models: 6, tools: 30, tokens: 60_000, usd: 1, ms: 1_800_000, concurrency: 3, depth: 1 },
};

export type Route = TaskRoute;
export type TaskRole = "root" | "subagent" | "scheduled" | "honey" | "child";
export type TaskLimits = {
  models: number;
  tools: number;
  tokens: number;
  usd: number;
  ms: number;
  concurrency: number;
  depth: number;
};
export type TaskPolicy = {
  riskTier: RiskTier;
  maxConcurrency: number;
  maxDepth: number;
  workflowToolLimit?: number;
  hardUsdCap?: boolean;
};
export type TaskLineageEntry = {
  sessionId: string;
  parentSessionId: string;
  role: Exclude<TaskRole, "root">;
  route: Route;
  attachedAt: number;
};

type Attempt = TraceSpan;
type Circuit = { failures: number; retryAt: number; probe: boolean };
const circuits = new Map<string, Circuit>();

// One ledger per user task, shared by reference with queued and background children.
// Admission has no await between checking and reserving the last available slot.
export class TaskLedger {
  traceId = crypto.randomUUID();
  rootTaskId: string;
  started = Date.now();
  readonly limits: TaskLimits;
  readonly policy: TaskPolicy;
  readonly lineage: TaskLineageEntry[] = [];
  readonly attempts: Attempt[] = [];
  private readonly activeChildren = new Set<string>();
  private readonly childDepths = new Map<string, number>();
  private readonly cancelHooks = new Map<string, () => void>();
  models = 0;
  tools = 0;
  tokens = 0;
  usd = 0;
  unknownPrices = 0;
  unknownTokens = 0;
  unknownLatencies = 0;
  unknownOutcomes = 0;
  truncatedSpans = 0;
  reservedTokens = 0;
  reservedUsd = 0;
  cancelled = false;
  readonly rootSessionId: string;
  readonly route: Route;
  readonly unattended: boolean;
  readonly hardUsdCap: boolean;

  constructor(
    rootSessionId: string,
    route: Route,
    unattended = false,
    options?: {
      workflowToolLimit?: number;
      riskTier?: RiskTier;
      maxConcurrency?: number;
      hardUsdCap?: boolean;
    },
  ) {
    this.rootTaskId = this.traceId;
    this.rootSessionId = rootSessionId;
    this.route = route;
    this.unattended = unattended;
    this.hardUsdCap = options?.hardUsdCap === true;
    const base = taskLimits[route];
    const tools =
      route === "workflow" && options?.workflowToolLimit !== undefined && options.workflowToolLimit >= 0
        ? Math.floor(options.workflowToolLimit)
        : base.tools;
    const concurrency =
      options?.maxConcurrency !== undefined
        ? Math.max(0, Math.min(base.concurrency, Math.floor(options.maxConcurrency)))
        : base.concurrency;
    this.limits = { ...base, tools, concurrency };
    this.policy = {
      riskTier: options?.riskTier ?? (route === "fixed_api" || route === "clarify" ? "R0" : unattended ? "R2" : "R1"),
      maxConcurrency: concurrency,
      maxDepth: base.depth,
      ...(route === "workflow" && options?.workflowToolLimit !== undefined
        ? { workflowToolLimit: tools }
        : {}),
      ...(this.hardUsdCap ? { hardUsdCap: true } : {}),
    };
  }

  recordLineage(parentSessionId: string, childSessionId: string, role: Exclude<TaskRole, "root">, route = this.route) {
    if (this.lineage.some((item) => item.sessionId === childSessionId)) return;
    this.lineage.push({ sessionId: childSessionId, parentSessionId, role, route, attachedAt: Date.now() });
  }

  acquireChildSlot(parentSessionId: string, childSessionId: string): void {
    const parentDepth = this.childDepths.get(parentSessionId) ?? 0;
    const childDepth = parentDepth + 1;
    if (childDepth > this.limits.depth) {
      this.recordRule(parentSessionId, "child_depth_guard", "blocked", "delegation_depth_exceeded");
      throw new Error("[TaskPolicy] Delegation depth exceeded");
    }
    if (this.activeChildren.has(childSessionId)) return;
    if (this.activeChildren.size >= this.limits.concurrency) {
      this.recordRule(parentSessionId, "child_concurrency_guard", "blocked", "concurrency_limit_reached");
      throw new Error("[TaskPolicy] Child concurrency limit reached");
    }
    if (this.cancelled) {
      throw new Error("[TaskPolicy] Task stopped or expired");
    }
    this.activeChildren.add(childSessionId);
    this.childDepths.set(childSessionId, childDepth);
  }

  releaseChildSlot(childSessionId: string): void {
    this.activeChildren.delete(childSessionId);
  }

  activeChildCount(): number {
    return this.activeChildren.size;
  }

  registerCancelHook(id: string, hook: () => void): void {
    if (this.cancelled) {
      hook();
      return;
    }
    this.cancelHooks.set(id, hook);
  }

  unregisterCancelHook(id: string): void {
    this.cancelHooks.delete(id);
  }

  cancel(reason = "task_cancelled"): void {
    if (!this.cancelled) {
      this.cancelled = true;
      this.recordRule(this.rootSessionId, "task_cancel", "cancelled", reason);
    }
    const hooks = [...this.cancelHooks.values()];
    this.cancelHooks.clear();
    for (const hook of hooks) {
      try {
        hook();
      } catch {
        // Cancellation continues across every remaining child/replay hook.
      }
    }
  }

  recordSpan(span: TraceSpan): TraceSpan {
    const normalized: TraceSpan = {
      spanId: span.spanId ?? crypto.randomUUID(),
      ...span,
    };
    if (this.attempts.length < MAX_TRACE_SPANS) this.attempts.push(normalized);
    else this.truncatedSpans += 1;
    if (normalized.durationMs === null && normalized.result !== "pending") this.unknownLatencies += 1;
    if (normalized.result === "unknown") this.unknownOutcomes += 1;
    return normalized;
  }

  recordRule(sessionId: string, name: string, result: TraceSpanResult, branchReason: string, reason?: string) {
    return this.recordSpan({
      sessionId,
      kind: "rule",
      name,
      at: Date.now(),
      durationMs: 0,
      result,
      branchReason,
      ...(reason ? { reason } : {}),
    });
  }

  recordRetrieval(
    sessionId: string,
    name: string,
    result: TraceSpanResult,
    meta: Record<string, unknown>,
    durationMs: number | null = null,
  ) {
    return this.recordSpan({
      sessionId,
      kind: "retrieval",
      name,
      at: Date.now(),
      durationMs,
      result,
      meta,
    });
  }

  recordApproval(
    sessionId: string,
    name: string,
    result: TraceSpanResult,
    meta: Record<string, unknown>,
    reason?: string,
  ) {
    return this.recordSpan({
      sessionId,
      kind: "approval",
      name,
      at: Date.now(),
      durationMs: 0,
      result,
      ...(reason ? { reason } : {}),
      meta,
    });
  }

  recordReplay(
    sessionId: string,
    name: string,
    result: TraceSpanResult,
    meta: Record<string, unknown>,
    branchReason?: string,
  ) {
    return this.recordSpan({
      sessionId,
      kind: "replay",
      name,
      at: Date.now(),
      durationMs: 0,
      result,
      ...(branchReason ? { branchReason } : {}),
      meta,
    });
  }

  start(sessionId: string, kind: "model" | "tool", name: string, priced = true): Attempt {
    const at = Date.now();
    const entry: Attempt = { spanId: crypto.randomUUID(), sessionId, kind, name, at, result: "pending" };
    if (this.attempts.length < MAX_TRACE_SPANS) this.attempts.push(entry);
    else this.truncatedSpans += 1;
    const key = kind + "/" + name;
    const circuit = circuits.get(key);
    const reject = (reason: string): never => {
      entry.result = "blocked";
      entry.reason = reason;
      entry.branchReason = reason;
      throw new Error("[TaskPolicy] " + reason);
    };
    if (this.cancelled || at - this.started >= this.limits.ms) reject("Task stopped or expired");
    const tokensExhausted =
      kind === "model"
        ? this.tokens + this.reservedTokens >= this.limits.tokens
        : this.limits.tokens > 0 && this.tokens + this.reservedTokens >= this.limits.tokens;
    const usdExhausted =
      kind === "model"
        ? this.usd + this.reservedUsd >= this.limits.usd
        : this.limits.usd > 0 && this.usd + this.reservedUsd >= this.limits.usd;
    if (tokensExhausted || usdExhausted) reject("Task budget exhausted");
    if (kind === "model" && (this.unattended || this.hardUsdCap) && !priced) reject("Unknown model price");
    if (kind === "model" ? this.models >= this.limits.models : this.tools >= this.limits.tools) {
      reject("Call limit reached");
    }
    if (circuit && circuit.failures >= 3) {
      if (at < circuit.retryAt || circuit.probe) reject("Circuit open");
      circuit.probe = true;
    }
    if (kind === "model") this.models++;
    else this.tools++;
    return entry;
  }

  reserve(entry: Attempt, input: number, output: number, inputRate: number, outputRate: number) {
    const available = this.limits.tokens - this.tokens - this.reservedTokens - input;
    const money = (this.limits.usd - this.usd - this.reservedUsd) * 1_000_000 - input * inputRate;
    const maxOutput = Math.floor(Math.min(available, output, outputRate ? money / outputRate : Infinity));
    if (!Number.isFinite(maxOutput) || maxOutput < 1 || money < 0) {
      this.finish(entry, "blocked");
      entry.reason = "Insufficient remaining task budget";
      entry.branchReason = "budget_reservation_denied";
      throw new Error("[TaskPolicy] " + entry.reason);
    }
    const tokens = input + maxOutput;
    const usd = (input * inputRate + maxOutput * outputRate) / 1_000_000;
    entry.reservation = { tokens, usd };
    this.reservedTokens += tokens;
    this.reservedUsd += usd;
    return maxOutput;
  }

  finish(entry: Attempt, result: Attempt["result"], serviceFailure = false) {
    if (entry.result !== "pending") return;
    entry.durationMs = Date.now() - entry.at;
    entry.result = result;
    if (result === "unknown") this.unknownOutcomes += 1;
    const key = entry.kind + "/" + entry.name;
    if (result === "ok") circuits.delete(key);
    else if (serviceFailure) {
      const failures = (circuits.get(key)?.failures ?? 0) + 1;
      circuits.set(key, { failures, retryAt: Date.now() + 30_000, probe: false });
    } else {
      const circuit = circuits.get(key);
      if (circuit) circuit.probe = false;
    }
    // A lost response retains its reservation until reconciliation.
    if (entry.reservation && (entry.usage || result === "blocked")) {
      this.reservedTokens -= entry.reservation.tokens;
      this.reservedUsd = Math.max(0, this.reservedUsd - entry.reservation.usd);
    }
    if (entry.usage) {
      const { input, output, cacheRead, cacheWrite, usd } = entry.usage;
      if (input === null || output === null) {
        this.unknownTokens += 1;
      } else {
        this.tokens += input + output + (cacheRead ?? 0) + (cacheWrite ?? 0);
      }
      if (usd === null) this.unknownPrices += 1;
      else this.usd += usd;
    }
  }

  snapshot(): TraceSnapshot {
    return sanitizeTrace({
      traceId: this.traceId,
      rootTaskId: this.rootTaskId,
      rootSessionId: this.rootSessionId,
      started: this.started,
      route: this.route,
      policy: this.policy,
      lineage: [...this.lineage],
      attempts: [...this.attempts],
      models: this.models,
      tools: this.tools,
      tokens: this.tokens,
      usd: this.usd,
      unknownPrices: this.unknownPrices,
      unknownTokens: this.unknownTokens,
      unknownLatencies: this.unknownLatencies,
      unknownOutcomes: this.unknownOutcomes,
      truncatedSpans: this.truncatedSpans,
      cancelled: this.cancelled,
    } as TraceSnapshot);
  }

  hydrateFromSnapshot(snapshot: Partial<TraceSnapshot>): void {
    if (typeof snapshot.traceId === "string" && snapshot.traceId) this.traceId = snapshot.traceId;
    if (typeof snapshot.rootTaskId === "string" && snapshot.rootTaskId) this.rootTaskId = snapshot.rootTaskId;
    if (typeof snapshot.started === "number" && Number.isFinite(snapshot.started)) this.started = snapshot.started;
    if (typeof snapshot.models === "number") this.models = Math.max(this.models, snapshot.models);
    if (typeof snapshot.tools === "number") this.tools = Math.max(this.tools, snapshot.tools);
    if (typeof snapshot.tokens === "number") this.tokens = Math.max(this.tokens, snapshot.tokens);
    if (typeof snapshot.usd === "number") this.usd = Math.max(this.usd, snapshot.usd);
    if (typeof snapshot.unknownPrices === "number") this.unknownPrices = Math.max(this.unknownPrices, snapshot.unknownPrices);
    if (typeof snapshot.unknownTokens === "number") this.unknownTokens = Math.max(this.unknownTokens, snapshot.unknownTokens);
    if (typeof snapshot.unknownLatencies === "number") this.unknownLatencies = Math.max(this.unknownLatencies, snapshot.unknownLatencies);
    if (typeof snapshot.unknownOutcomes === "number") this.unknownOutcomes = Math.max(this.unknownOutcomes, snapshot.unknownOutcomes);
    if (typeof snapshot.truncatedSpans === "number") this.truncatedSpans = Math.max(this.truncatedSpans, snapshot.truncatedSpans);
    if (snapshot.cancelled === true) this.cancelled = true;
    if (Array.isArray(snapshot.lineage)) {
      for (const item of snapshot.lineage) {
        if (item && typeof item.sessionId === "string" && !this.lineage.some((e) => e.sessionId === item.sessionId)) {
          this.lineage.push(item as TaskLineageEntry);
        }
      }
    }
    if (Array.isArray(snapshot.attempts) && this.attempts.length === 0) {
      for (const span of snapshot.attempts.slice(0, MAX_TRACE_SPANS)) {
        this.attempts.push(span);
      }
    }
  }
}

type Session = Pick<AgentSessionLike, "sessionId" | "agent">;
export const TRACE_ENTRY = "pi-web:task-trace";
export type TraceSnapshot = TraceLike & {
  rootTaskId: string;
  route: Route;
  policy: TaskPolicy;
  lineage: TaskLineageEntry[];
  unknownTokens: number;
  unknownLatencies: number;
  unknownOutcomes: number;
  truncatedSpans: number;
};
export type AttachTaskPolicyOptions = {
  route?: Route;
  parentSessionId?: string;
  role?: Exclude<TaskRole, "root">;
  workflowToolLimit?: number;
  unattended?: boolean;
  hardUsdCap?: boolean;
  targetAuthorized?: boolean;
  confirmR3?: (summary: string) => Promise<boolean>;
  initialTrace?: Partial<TraceSnapshot> | null;
};
type State = {
  sessionId: string;
  route: Route;
  unattended: boolean;
  hardUsdCap: boolean;
  workflowToolLimit?: number;
  targetAuthorized?: boolean;
  confirmR3?: (summary: string) => Promise<boolean>;
  ledger?: TaskLedger;
  child?: boolean;
  settled?: boolean;
  role?: TaskRole;
  parentSessionId?: string;
};
const registry = globalThis as typeof globalThis & {
  __piTaskPolicies?: WeakMap<object, State>;
  __piTaskSessionsById?: Map<string, object>;
};
const sessions = registry.__piTaskPolicies ??= new WeakMap<object, State>();
const sessionsById = registry.__piTaskSessionsById ??= new Map<string, object>();

export function shareTask(parent: object, child: object, role: Exclude<TaskRole, "root"> = "subagent") {
  const source = sessions.get(parent);
  const target = sessions.get(child);
  if (!source?.ledger || !target) return false;

  target.ledger = source.ledger;
  target.child = true;
  target.role = role;
  target.parentSessionId = source.sessionId;
  target.route = source.ledger.route;
  target.unattended = source.ledger.unattended;
  target.hardUsdCap = source.ledger.hardUsdCap;
  source.ledger.recordLineage(source.sessionId, target.sessionId, role, target.route);
  return true;
}

export function linkChildSessionById(
  parentSessionId: string,
  child: object,
  role: Exclude<TaskRole, "root"> = "child",
): boolean {
  const parent = sessionsById.get(parentSessionId);
  if (!parent) return false;
  const source = sessions.get(parent);
  if (source && !source.ledger) {
    source.ledger = new TaskLedger(source.sessionId, source.route, source.unattended, {
      workflowToolLimit: source.workflowToolLimit,
      hardUsdCap: source.hardUsdCap,
    });
  }
  return shareTask(parent, child, role);
}

export function unregisterTaskSession(session: object) {
  const state = sessions.get(session);
  if (state && sessionsById.get(state.sessionId) === session) {
    sessionsById.delete(state.sessionId);
  }
}

export function markScheduled(session: object, options?: { workflowToolLimit?: number; hardUsdCap?: boolean }) {
  const state = sessions.get(session);
  if (state) {
    state.route = "workflow";
    state.unattended = true;
    state.role = "scheduled";
    if (options?.workflowToolLimit !== undefined) state.workflowToolLimit = options.workflowToolLimit;
    if (options?.hardUsdCap !== undefined) state.hardUsdCap = options.hardUsdCap;
    state.ledger = undefined;
  }
}

export function taskTrace(session: object) {
  return sessions.get(session)?.ledger;
}

export function taskTraceById(sessionId: string) {
  const session = sessionsById.get(sessionId);
  return session ? sessions.get(session)?.ledger : undefined;
}

type Assistant = {
  role: string;
  stopReason?: string;
  errorMessage?: string;
  usage?: { input: number; output: number; cacheRead: number; cacheWrite: number; cost?: { total: number } };
};

export function attachTaskPolicy(session: Session, chatOnly: boolean, options: AttachTaskPolicyOptions = {}) {
  const state: State = {
    sessionId: session.sessionId,
    route: options.route ?? (chatOnly ? "direct_answer" : "bounded_agent"),
    unattended: options.unattended === true,
    hardUsdCap: options.hardUsdCap === true,
    workflowToolLimit: options.workflowToolLimit,
    targetAuthorized: options.targetAuthorized,
    confirmR3: options.confirmR3,
    role: "root",
  };
  sessions.set(session, state);
  sessionsById.set(session.sessionId, session);
  if (options.initialTrace) {
    const hydrated = new TaskLedger(session.sessionId, state.route, state.unattended, {
      workflowToolLimit: state.workflowToolLimit,
      hardUsdCap: state.hardUsdCap,
    });
    hydrated.hydrateFromSnapshot(options.initialTrace);
    state.ledger = hydrated;
  }
  if (options.parentSessionId) {
    linkChildSessionById(options.parentSessionId, session, options.role ?? "child");
  }
  const agent = session.agent as unknown as Agent;
  const tools = new Map<string, Attempt>();
  let model: Attempt | undefined;
  let priced = false;
  const prepare = agent?.prepareRequest;
  const before = agent?.beforeToolCall;
  const after = (agent as unknown as {
    afterToolCall?: (context: {
      toolCall: { id: string; name: string };
      args: Record<string, unknown>;
      result: unknown;
      isError: boolean;
    }, signal?: AbortSignal) => Promise<{ content?: unknown; details?: unknown; isError?: boolean } | undefined>;
  })?.afterToolCall;
  const ledger = () =>
    state.ledger ??= new TaskLedger(session.sessionId, state.route, state.unattended, {
      workflowToolLimit: state.workflowToolLimit,
      hardUsdCap: state.hardUsdCap,
    });

  if (prepare) {
    agent.prepareRequest = async (request, signal) => {
      const update = await prepare(request, signal);
      const actual = update?.model ?? request.model;
      priced = actual.cost?.input > 0 || actual.cost?.output > 0;
      const task = ledger();
      model = task.start(session.sessionId, "model", actual.provider + "/" + actual.id, priced);
      // Reserve projected input, including tool declarations. Providers report actual usage later.
      const context = update?.context ?? request.context;
      const input = Math.ceil(Buffer.byteLength(JSON.stringify([context.messages,
        context.tools?.map(({ name, description, parameters }) => ({ name, description, parameters }))])) / 3);
      const maxTokens = task.reserve(model, input, Math.min(actual.maxTokens ?? 8192, 8192),
        Math.max(actual.cost?.input ?? 0, actual.cost?.cacheWrite ?? 0), actual.cost?.output ?? 0);
      return maxTokens < actual.maxTokens ? { ...update, model: { ...actual, maxTokens } } : update ?? undefined;
    };
  }
  if (before) {
    agent.beforeToolCall = async (context, signal) => {
      const call = context.toolCall;
      const args = (context as unknown as { args?: Record<string, unknown> }).args ?? {};
      if (state.child && call.name === "Agent") {
        return { block: true, terminate: true, reason: "[TaskPolicy] Delegation depth exceeded" };
      }
      const preCheck = validateBeforeToolCall({
        toolName: call.name,
        args,
        sessionId: session.sessionId,
        chatOnly,
      });
      if (!preCheck.ok) {
        return { block: true, reason: `[ToolContract:${preCheck.code}] ${preCheck.reason}` };
      }
      const risk = classifyToolRisk(call.name, args);
      if (risk.tier === "R3" || state.unattended) {
        const decision = await enforceRiskPolicy({
          tier: risk.tier,
          toolName: call.name,
          target: typeof args.path === "string" ? args.path : typeof args.lockId === "string" ? args.lockId : undefined,
          targetAuthorized: state.targetAuthorized ?? (!chatOnly && !state.unattended),
          unattended: state.unattended,
          sessionId: session.sessionId,
          confirmR3: state.confirmR3,
          onApprovalSpan: (span) => ledger().recordSpan(span),
        });
        if (!decision.allowed) {
          return { block: true, reason: decision.reason ?? "[RiskPolicy] Blocked" };
        }
      }
      let attempt: Attempt;
      try {
        attempt = ledger().start(session.sessionId, "tool", call.name);
      } catch (error) {
        return { block: true, terminate: true, reason: String(error) };
      }
      tools.set(call.id, attempt);
      const decision = await before(context, signal);
      if (decision?.block) ledger().finish(attempt, "blocked");
      return decision;
    };
  }
  if (after) {
    (agent as unknown as {
      afterToolCall: typeof after;
    }).afterToolCall = async (context, signal) => {
      const decision = await after(context, signal);
      const effectiveResult = decision?.content ? { content: decision.content } : context.result;
      const effectiveError = decision?.isError ?? context.isError;
      const postCheck = validateAfterToolCall({
        toolName: context.toolCall.name,
        args: context.args ?? {},
        result: effectiveResult,
        isError: effectiveError,
      });
      if (!postCheck.ok) {
        return {
          ...decision,
          isError: true,
          content: [{ type: "text", text: `[ToolContract:${postCheck.code}] ${postCheck.reason}` }],
        };
      }
      return decision;
    };
  }
  return (event: { type: string; [key: string]: unknown }) => {
    if (event.type === "agent_start") {
      if (state.settled && !state.child) state.ledger = undefined;
      state.settled = false;
      ledger();
    }
    const task = state.ledger;
    if (!task) return;
    if (event.type === "message_end" && model) {
      const message = event.message as Assistant | undefined;
      if (message?.role !== "assistant") return;
      const usage = message.usage;
      if (usage) {
        const mapped: TraceUsage = {
          input: usage.input ?? null,
          output: usage.output ?? null,
          cacheRead: usage.cacheRead ?? null,
          cacheWrite: usage.cacheWrite ?? null,
          usd: priced ? usage.cost?.total ?? null : null,
        };
        model.usage = mapped;
      }
      const failed = message.stopReason === "error";
      task.finish(model, failed ? "failed" : message.stopReason === "aborted" ? "unknown" : "ok",
        failed && transient(message.errorMessage));
      model = undefined;
    }
    if (event.type === "tool_execution_end") {
      const id = String(event.toolCallId);
      const attempt = tools.get(id);
      if (attempt) {
        const result = event.result as { content?: { text?: string }[] } | undefined;
        task.finish(attempt, event.isError ? "failed" : "ok",
          event.isError === true && transient(result?.content?.[0]?.text));
        tools.delete(id);
      }
    }
    if (event.type === "agent_settled") {
      if (model) task.finish(model, "unknown");
      model = undefined;
      for (const attempt of tools.values()) task.finish(attempt, "unknown");
      tools.clear();
      state.settled = true;
      if (event.aborted && !state.child) task.cancel("aborted");
    }
  };
}

function transient(text?: string) {
  return typeof text === "string" && /\b(?:429|502|503|504|ETIMEDOUT|ECONNRESET)\b/.test(text);
}

export type { TraceSpanKind };
