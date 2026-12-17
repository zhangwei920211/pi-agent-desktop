import { DESKTOP_API_TOKEN_HEADER } from "./desktop-api.ts";
import { commands } from "./honey-bindings.ts";
import { routeTask, type TaskRoute } from "./task-router.ts";
import { validateAfterToolCall, validateBeforeToolCall } from "./tool-contracts.ts";
import { executeReadOnlyWithRetry, executeWriteWithReadbackGuard, WriteIdempotencyTracker, type WriteReadbackResult } from "./tool-retry.ts";
import { reconcileCrossSystem } from "./reconciliation.ts";
import type {
  ActiveRegionLock,
  CapabilitySearchHit,
  CapabilityScript,
  ScriptDispatchResult,
  DocSearchHit,
  GuardedActionKind,
  GuardedActionReceipt,
  GuardedActionRequest,
  HoneyError,
  IngestDocsStats,
  ObservationPack,
  Result,
  UiaElementSummary,
  WebDocFetchInput,
  WorkflowActionKind,
  WorkflowSnapshot,
  WorkflowStep,
  WorkflowStepPatch,
} from "./honey-bindings";

export interface BoundApprovalDto {
  approvalId: string;
  taskId: string;
  actionDigest: string;
  revision: number;
  target: string;
  expiresAtMs: number;
}

export async function computeActionDigestHex(kind: string, canonicalPayload: string): Promise<string> {
  const bytes = new TextEncoder().encode(`${kind}:${canonicalPayload}`);
  const digest = await globalThis.crypto.subtle.digest("SHA-256", bytes);
  return Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
}

export function createBoundApproval(params: {
  taskId: string;
  actionDigest: string;
  revision: number;
  target: string;
  ttlMs?: number;
}): BoundApprovalDto {
  const ttlMs = Math.max(1_000, Math.min(120_000, params.ttlMs ?? 60_000));
  return {
    approvalId: globalThis.crypto.randomUUID(),
    taskId: params.taskId,
    actionDigest: params.actionDigest,
    revision: params.revision,
    target: params.target,
    expiresAtMs: Date.now() + ttlMs,
  };
}

export interface HoneyBridgeInvoker {
  approveOperation?(description: string): Promise<boolean>;
  honeyListCapabilityScripts?(softwareId: string): Promise<Result<CapabilityScript[], HoneyError>>;
  honeyDispatchCapabilityScript?(
    softwareId: string,
    featurePathOrIntent: string,
    approval?: BoundApprovalDto | null,
  ): Promise<Result<ScriptDispatchResult, HoneyError>>;
  honeyExecuteGuardedAction(
    request: GuardedActionRequest,
  ): Promise<Result<GuardedActionReceipt, HoneyError>>;
  honeyQueryCapabilities(
    softwareId: string,
    query: string | null,
    parentId: string | null,
    limit: number,
  ): Promise<Result<CapabilitySearchHit[], HoneyError>>;
  honeyInspectRegionUia(
    lockId: string,
  ): Promise<Result<UiaElementSummary[], HoneyError>>;
  honeyFetchWebDocViaAdapter(
    input: WebDocFetchInput,
  ): Promise<Result<IngestDocsStats, HoneyError>>;
  honeyGetActiveRegionLock(): Promise<Result<ActiveRegionLock | null, HoneyError>>;
  honeySearchDocChunks?(
    softwareId: string,
    query: string,
    topK: number,
  ): Promise<Result<DocSearchHit[], HoneyError>>;
  verifyWriteReadback?(
    idempotencyKey: string,
    target: string,
    actionDigest: string,
  ): Promise<WriteReadbackResult<GuardedActionReceipt>>;
}

export interface AgentCandidateTitleDescriptor {
  kind: "capability" | "element";
  target: string;
}

export interface AgentCandidateStep {
  summaryTitle: string;
  titleDescriptor?: AgentCandidateTitleDescriptor;
  capabilityNodeId: string | null;
  actionKind: WorkflowActionKind;
  actionPayloadJson: string;
  confirmRequired: boolean;
}

export type DeepPlanProposedStep = AgentCandidateStep;

export type HoneyAgentModel = { provider: string; modelId: string };

export interface RunAgentImpulseTaskInput {
  model?: HoneyAgentModel | null;
  task: string;
  softwareId: string;
  lockId?: string | null;
  consentToken?: string | null;
  fallbackText?: string;
  cwd?: string;
  fallbackOnNoSession?: boolean;
  fetchImpl?: typeof fetch;
  desktopToken?: string | null;
  parentSessionId?: string | null;
  taskRoute?: TaskRoute;
  workflowToolLimit?: number;
}

export type ImpulseSummaryKind =
  | "assistant"
  | "query"
  | "validated_only"
  | "running"
  | "clarify"
  | "pending_approval"
  | "paused"
  | "verified_completed"
  | "failed"
  | "cancelled"
  | "unknown";

export interface RunAgentImpulseTaskResult {
  replayRunId?: string;
  receipt: GuardedActionReceipt | null;
  agentSummary: string | null;
  summaryKind: ImpulseSummaryKind;
  usedLlm: boolean;
  toolCallsExecuted: number;
}

export interface RunAgentDeepPlanStepInput {
  model?: HoneyAgentModel;
  softwareId: string;
  goal: string;
  uiaElements: UiaElementSummary[];
  cwd?: string;
  fallbackOnNoSession?: boolean;
  fetchImpl?: typeof fetch;
  desktopToken?: string | null;
}

export type RunAgentDeepPlanStepResult = (DeepPlanProposedStep & { usedLlm: boolean }) | null;

export interface RunAgentDriftSelfHealInput {
  workflow: WorkflowSnapshot;
  pausedStep: WorkflowStep | null;
  reason: string;
  userConsent: boolean;
  cwd?: string;
  fallbackOnNoSession?: boolean;
  fetchImpl?: typeof fetch;
  desktopToken?: string | null;
}

export type RunAgentDriftSelfHealResult = (WorkflowStepPatch & { usedLlm: boolean }) | null;

const DATA_IMAGE_BASE64_RE = /data:image\/[^;\s]+;base64,/i;
const RAW_BASE64_BLOB_RE = /(?:^|[^A-Za-z0-9+/=])([A-Za-z0-9+/]{512,}={0,2})(?:$|[^A-Za-z0-9+/=])/;
const VALID_WORKFLOW_ACTION_KINDS = new Set<WorkflowActionKind>([
  "click",
  "double_click",
  "right_click",
  "type_text",
  "hotkey",
  "invoke_menu",
  "wait",
]);
export function validHoneyStep(kind: WorkflowActionKind, json: string): boolean {
  let data;
  try { data = JSON.parse(json); } catch { return false; }
  if (!data || Array.isArray(data) || typeof data !== "object") return false;
  const text = (value: unknown) => typeof value === "string" && value.trim().length > 0;
  const integer = (v: unknown) => Number.isSafeInteger(v);
  switch (kind) {
    case "click":
    case "double_click":
    case "right_click":
      return data.rx !== undefined || data.ry !== undefined
        ? integer(data.rx) && integer(data.ry) && data.x === undefined && data.y === undefined
        : integer(data.x) && integer(data.y);
    case "type_text": return typeof data.text === "string" && data.text.length > 0;
    case "hotkey": return Array.isArray(data.keys) && data.keys.length > 0 && data.keys.every(text);
    case "invoke_menu": return text(data.uiaToken ?? data.elementToken);
    case "wait": {
      const ms = data.waitMs ?? data.ms;
      return integer(ms) && ms >= 0 && ms <= 30_000;
    }
    default: return false;
  }
}

const DEFAULT_AGENT_SESSION_TIMEOUT_MS = 120_000;
const TOOL_BRIDGE_POLL_INTERVAL_MS = 40;

class PiSessionUnavailableError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "PiSessionUnavailableError";
  }
}

function formatBridgeError(error: HoneyError): string {
  return `[${error.code}] ${error.details}`;
}

function unwrapBridgeResult<T>(res: Result<T, HoneyError>): T {
  if (res.status === "ok") {
    return res.data;
  }
  throw new Error(formatBridgeError(res.error));
}

/** Lazily resolves the Tauri typed bindings module so Node unit tests stay Tauri-free. */
export function createDefaultHoneyBridgeInvoker(): HoneyBridgeInvoker {
  return {
    async approveOperation(description) {
      const { approveHoneyOperation } = await import("./desktop-native");
      return approveHoneyOperation(description);
    },
    honeyListCapabilityScripts: commands.honeyListCapabilityScripts,
    honeyDispatchCapabilityScript: commands.honeyDispatchCapabilityScript,
    honeyExecuteGuardedAction: commands.honeyExecuteGuardedAction,
    honeyQueryCapabilities: commands.honeyQueryCapabilities,
    honeyInspectRegionUia: commands.honeyInspectRegionUia,
    honeyFetchWebDocViaAdapter: commands.honeyFetchWebDocViaAdapter,
    honeyGetActiveRegionLock: commands.honeyGetActiveRegionLock,
    honeySearchDocChunks: commands.honeySearchDocChunks,
  };
}

/** Rejects Base64 image URIs or large encoded blobs in Agent-bridge payloads. */
export function assertNoBase64Payload(value: unknown, path = "payload"): void {
  if (typeof value === "string") {
    if (DATA_IMAGE_BASE64_RE.test(value) || RAW_BASE64_BLOB_RE.test(value)) {
      throw new Error(
        `[AdapterDenied] Base64 binary payload rejected at ${path}; pass ObservationPack disk filePath instead.`,
      );
    }
    return;
  }
  if (Array.isArray(value)) {
    for (let i = 0; i < value.length; i += 1) {
      assertNoBase64Payload(value[i], `${path}[${i}]`);
    }
    return;
  }
  if (value && typeof value === "object") {
    for (const [key, nested] of Object.entries(value)) {
      assertNoBase64Payload(nested, `${path}.${key}`);
    }
  }
}

/** Validates a disk-backed ObservationPack handle before returning it to the Agent context. */
export function sanitizeObservationPack(pack: ObservationPack): ObservationPack {
  assertNoBase64Payload(pack, "observationPack");
  if (!pack.filePath || pack.filePath.trim().length === 0) {
    throw new Error("[InvalidInput] ObservationPack missing disk filePath.");
  }
  if (!pack.sha256 || pack.sha256.trim().length === 0) {
    throw new Error("[InvalidInput] ObservationPack missing sha256 digest.");
  }
  if (pack.width <= 0 || pack.height <= 0) {
    throw new Error("[InvalidInput] ObservationPack dimensions must be positive.");
  }
  return {
    captureId: pack.captureId,
    sessionId: pack.sessionId,
    filePath: pack.filePath,
    sha256: pack.sha256,
    width: pack.width,
    height: pack.height,
    croppedToRegion: pack.croppedToRegion,
    capturedAtMs: pack.capturedAtMs,
  };
}

const defaultWriteTracker = new WriteIdempotencyTracker();

/** Routes every Agent desktop mutation strictly through M2 `honey_execute_guarded_action`. */
export async function dispatchGuardedAgentAction(
  invoker: HoneyBridgeInvoker,
  request: GuardedActionRequest,
  options?: { idempotencyKey?: string; tracker?: WriteIdempotencyTracker },
): Promise<GuardedActionReceipt> {
  const lockId = request.lockId?.trim() ?? "";
  const consentToken = typeof request.consentToken === "string" ? request.consentToken.trim() : "";
  if (lockId.length === 0 && consentToken.length === 0) {
    throw new Error("[OutOfRegion] Guarded Agent action requires a non-empty lockId or valid consentToken.");
  }
  assertNoBase64Payload(request, "guardedActionRequest");
  const normalizedRequest: GuardedActionRequest = {
    ...request,
    lockId,
    consentToken: consentToken.length > 0 ? consentToken : null,
  };
  let receipt: GuardedActionReceipt;
  if (options?.idempotencyKey || invoker.verifyWriteReadback) {
    const tracker = options?.tracker ?? defaultWriteTracker;
    const target = lockId || "impulse";
    const actionDigest = await computeActionDigestHex("guarded_action", JSON.stringify(normalizedRequest.action));
    const key = options?.idempotencyKey ?? `${target}:${actionDigest}:${globalThis.crypto.randomUUID()}`;
    const guarded = await executeWriteWithReadbackGuard<GuardedActionReceipt>({
      key,
      target,
      actionDigest,
      tracker,
      execute: async () => unwrapBridgeResult(await invoker.honeyExecuteGuardedAction(normalizedRequest)),
      readback: async (k) =>
        invoker.verifyWriteReadback
          ? invoker.verifyWriteReadback(k, target, actionDigest)
          : { state: "unknown" },
    });
    receipt = guarded.value;
  } else {
    receipt = unwrapBridgeResult(await invoker.honeyExecuteGuardedAction(normalizedRequest));
  }
  if (receipt.verification && !receipt.verification.verified) throw new Error("[ToolFailed] Verification failed");
  return {
    ...receipt,
    preCapture: sanitizeObservationPack(receipt.preCapture),
    postCapture: sanitizeObservationPack(receipt.postCapture),
  };
}

/** Proposes one confirm-gated candidate step aligned to M1 capabilities and in-region UIA. */
export async function proposeNextPlanStep(
  invoker: HoneyBridgeInvoker,
  input: {
    softwareId: string;
    goal: string;
    uiaElements: UiaElementSummary[];
  },
): Promise<AgentCandidateStep | null> {
  if (!input.softwareId || input.softwareId.trim().length === 0) {
    throw new Error("[InvalidInput] softwareId must not be blank when planning steps.");
  }

  const hits = unwrapBridgeResult(
    await invoker.honeyQueryCapabilities(
      input.softwareId,
      input.goal.trim().length > 0 ? input.goal.trim() : null,
      null,
      6,
    ),
  );

  const normalizedGoal = input.goal.trim().toLowerCase();
  const cap = hits[0]?.node ?? null;
  const capName = cap?.name.trim().toLowerCase() ?? "";
  const clickableElements = input.uiaElements.filter((el) => el.clickable);
  const matches = clickableElements.filter((el) => {
    const elName = el.name.toLowerCase();
    const elAuto = (el.automationId ?? "").toLowerCase();
    if (normalizedGoal.length > 0 && (elName.includes(normalizedGoal) || elAuto.includes(normalizedGoal))) {
      return true;
    }
    return capName.length >= 2 && (elName.includes(capName) || capName.includes(elName));
  });

  const matchedEl = matches[0];
  if (matches.length !== 1 || !matchedEl) {
    return null;
  }

  const lock = unwrapBridgeResult(await invoker.honeyGetActiveRegionLock());
  if (!lock) return null;
  const rx = lock
    ? matchedEl.bounds.x - lock.allowedRect.x + Math.floor(matchedEl.bounds.width / 2)
    : undefined;
  const ry = lock
    ? matchedEl.bounds.y - lock.allowedRect.y + Math.floor(matchedEl.bounds.height / 2)
    : undefined;

  const targetName = cap ? cap.name : matchedEl.name || matchedEl.role;
  return {
    summaryTitle: targetName,
    titleDescriptor: {
      kind: cap ? "capability" : "element",
      target: targetName,
    },
    capabilityNodeId: cap?.id ?? null,
    actionKind: "click",
    actionPayloadJson: JSON.stringify({
      uiaToken: matchedEl.elementToken,
      uiaName: matchedEl.name,
      uiaRole: matchedEl.role,
      uiaAutomationId: matchedEl.automationId,
      ...(rx !== undefined && ry !== undefined ? { rx, ry } : {}),
    }),
    confirmRequired: true,
  };
}

/** Policy-checked web documentation fetch routed strictly through M1 Tier-2 adapters. */
export async function curateFallbackWebDoc(
  invoker: HoneyBridgeInvoker,
  input: WebDocFetchInput,
): Promise<IngestDocsStats> {
  let parsedUrl: URL;
  try {
    parsedUrl = new URL(input.url.trim());
  } catch {
    throw new Error("[InvalidInput] Web doc URL must be a valid http(s) URL.");
  }
  if (parsedUrl.protocol !== "http:" && parsedUrl.protocol !== "https:") {
    throw new Error("[AdapterDenied] Only http:// and https:// URLs are permitted.");
  }
  if (input.isThirdParty && !input.userConsentedThirdParty) {
    throw new Error(
      "[ConsentRequired] Fetching third-party web documentation requires explicit user consent.",
    );
  }
  return unwrapBridgeResult(await invoker.honeyFetchWebDocViaAdapter(input));
}

/** Synthesizes a step recovery patch after anchor drift, gated on explicit user consent. */
export async function requestDriftSelfHeal(
  invoker: HoneyBridgeInvoker,
  input: {
    workflow: WorkflowSnapshot;
    pausedStep: WorkflowStep | null;
    reason: string;
    userConsent: boolean;
  },
): Promise<WorkflowStepPatch | null> {
  if (!input.userConsent) {
    throw new Error(
      "[ConsentRequired] User consent is required before invoking Agent drift self-healing.",
    );
  }
  if (!input.pausedStep) {
    return null;
  }

  const lock = unwrapBridgeResult(await invoker.honeyGetActiveRegionLock());
  if (!lock) {
    throw new Error(
      "[OutOfRegion] Target window region lock is required before inspecting UIA for drift repair.",
    );
  }

  const elements = unwrapBridgeResult(await invoker.honeyInspectRegionUia(lock.lockId));
  const titleHint = input.pausedStep.summaryTitle.toLowerCase();
  let origAutoId = "";
  let origName = "";
  try {
    const parsed = JSON.parse(input.pausedStep.actionPayloadJson) as Record<string, unknown>;
    if (typeof parsed.uiaAutomationId === "string") origAutoId = parsed.uiaAutomationId.trim().toLowerCase();
    if (typeof parsed.uiaName === "string") origName = parsed.uiaName.trim().toLowerCase();
  } catch {
    // ignore unparseable legacy payload
  }

  let bestScore = 0;
  let replacement: UiaElementSummary | null = null;
  for (const el of elements) {
    if (!el.clickable) continue;
    let score = 0;
    const elAuto = (el.automationId ?? "").trim().toLowerCase();
    const elName = el.name.trim().toLowerCase();
    if (origAutoId.length > 0 && elAuto === origAutoId) score += 100;
    if (origName.length > 0 && elName === origName) score += 60;
    if (elName.length >= 2 && titleHint.includes(elName)) score += 30;
    if (score > bestScore) {
      bestScore = score;
      replacement = el;
    }
  }

  if (!replacement) {
    return null;
  }

  return {
    stepIndex: null,
    summaryTitle: input.pausedStep.summaryTitle,
    capabilityNodeId: null,
    clearCapabilityNode: null,
    actionKind: input.pausedStep.actionKind,
    actionPayloadJson: JSON.stringify({
      uiaToken: replacement.elementToken,
      uiaName: replacement.name,
      uiaRole: replacement.role,
      uiaAutomationId: replacement.automationId,
      rx:
        replacement.bounds.x -
        lock.allowedRect.x +
        Math.floor(replacement.bounds.width / 2),
      ry:
        replacement.bounds.y -
        lock.allowedRect.y +
        Math.floor(replacement.bounds.height / 2),
    }),
    beforeScreenshot: null,
    afterScreenshot: null,
    // A repaired step must be re-approved before it can run unattended.
    confirmRequired: true,
  };
}

async function resolveDesktopToken(desktopToken?: string | null): Promise<string | null> {
  if (desktopToken !== undefined) {
    const trimmed = desktopToken?.trim();
    return trimmed ? trimmed : null;
  }
  if (typeof window !== "undefined") {
    try {
      const mod = await import("./desktop-native");
      return await mod.getDesktopApiTokenNative();
    } catch {
      return null;
    }
  }
  return null;
}

function buildAuthHeaders(token: string | null, extra?: Record<string, string>): Record<string, string> {
  return {
    ...(extra ?? {}),
    ...(token ? { [DESKTOP_API_TOKEN_HEADER]: token } : {}),
  };
}

async function resolveSessionCwd(
  cwd: string | undefined,
  fetchFn: typeof fetch,
  headers: Record<string, string>,
): Promise<string> {
  if (cwd && cwd.trim().length > 0) {
    return cwd.trim();
  }
  if (typeof window !== "undefined") {
    try {
      const res = await fetchFn("/api/default-cwd", { method: "POST", headers });
      if (res.ok) {
        const data = (await res.json()) as { cwd?: unknown };
        if (typeof data?.cwd === "string" && data.cwd.trim().length > 0) {
          return data.cwd.trim();
        }
      }
    } catch {
      // fall through to fallback cwd
    }
  }
  if (typeof process !== "undefined" && typeof process.cwd === "function") {
    return process.cwd();
  }
  return ".";
}

function sleep(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    if (signal?.aborted) {
      resolve();
      return;
    }
    const onAbort = () => {
      clearTimeout(timer);
      resolve();
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    timer.unref?.();
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

function isSecurityBridgeError(error: unknown): boolean {
  const message = error instanceof Error ? error.message : String(error);
  return (
    message.includes("[AdapterDenied]") ||
    message.includes("[ConsentRequired]") ||
    message.includes("Base64 binary payload rejected")
  );
}

interface PendingBridgeCallDto {
  createdAtMs?: number;
  callId: string;
  sessionId: string;
  toolName: string;
  args: unknown;
}

async function invokeToolBridgeCall(
  invoker: HoneyBridgeInvoker,
  call: PendingBridgeCallDto,
  context: {
    defaultLockId?: string | null;
    defaultConsentToken?: string | null;
    signal?: AbortSignal;
    onReceipt?: (receipt: GuardedActionReceipt) => void;
  },
): Promise<unknown> {
  const args =
    call.args && typeof call.args === "object" && !Array.isArray(call.args)
      ? (call.args as Record<string, unknown>)
      : {};

  const preCheck = validateBeforeToolCall({
    toolName: call.toolName,
    args: {
      ...args,
      ...(call.toolName === "honey_execute_guarded_action" && !args.lockId && context.defaultLockId
        ? { lockId: context.defaultLockId }
        : {}),
      ...(call.toolName === "honey_execute_guarded_action" && !args.consentToken && context.defaultConsentToken
        ? { consentToken: context.defaultConsentToken }
        : {}),
    },
    sessionId: call.sessionId,
  });
  if (!preCheck.ok && call.toolName !== "honey_execute_guarded_action") {
    throw new Error(`[ToolContract:${preCheck.code}] ${preCheck.reason}`);
  }

  let approvedPayload: BoundApprovalDto | null = null;
  if (invoker.approveOperation && ["honey_execute_guarded_action", "honey_dispatch_capability_script", "honey_fetch_web_doc_via_adapter"].includes(call.toolName)) {
    const preview = JSON.stringify({
      action: args.action, target: args.lockId || context.defaultLockId, softwareId: args.softwareId,
      feature: args.featurePathOrIntent, url: args.url,
    });
    const expires = (call.createdAtMs ?? Date.now()) + 60_000;
    if (preview.length > 2000 || context.signal?.aborted || Date.now() >= expires ||
        !await invoker.approveOperation(call.toolName + "\n" + preview) ||
        context.signal?.aborted || Date.now() >= expires) {
      throw new Error("[ConsentRequired] Operation declined or expired.");
    }
    if (call.toolName === "honey_dispatch_capability_script" && typeof args.softwareId === "string" && typeof args.featurePathOrIntent === "string") {
      if (invoker.honeyListCapabilityScripts) {
        const keyLower = args.featurePathOrIntent.trim().toLowerCase();
        const catalog = unwrapBridgeResult(await invoker.honeyListCapabilityScripts(args.softwareId));
        const matched = catalog.filter(
          (item) =>
            item.featurePath.toLowerCase() === keyLower ||
            (typeof item.intent === "string" && item.intent.toLowerCase() === keyLower),
        );
        if (matched.length === 1 && matched[0].scriptSha256) {
          approvedPayload = createBoundApproval({
            taskId: call.sessionId || call.callId,
            actionDigest: matched[0].scriptSha256,
            revision: matched[0].revision,
            target: args.softwareId,
          });
        }
      }
    }
  }
  switch (call.toolName) {
    case "honey_list_capability_scripts": {
      if (!invoker.honeyListCapabilityScripts || typeof args.softwareId !== "string") {
        throw new Error("[AdapterDenied] Script catalog unavailable.");
      }
      const { value: scripts } = await executeReadOnlyWithRetry(
        async () => unwrapBridgeResult(await invoker.honeyListCapabilityScripts!(args.softwareId as string)),
        { signal: context.signal, baseDelayMs: 0 },
      );
      return scripts.map(({ id, featurePath, intent, verificationState, revision, primaryChannel }) =>
        ({ id, featurePath, intent, verificationState, revision, primaryChannel }));
    }
    case "honey_dispatch_capability_script": {
      if (!invoker.honeyDispatchCapabilityScript || typeof args.softwareId !== "string" ||
          typeof args.featurePathOrIntent !== "string") {
        throw new Error("[AdapterDenied] Script dispatch unavailable.");
      }
      const dispatchResult = unwrapBridgeResult(
        await invoker.honeyDispatchCapabilityScript(args.softwareId, args.featurePathOrIntent, approvedPayload),
      );
      const postCheck = validateAfterToolCall({
        toolName: call.toolName,
        args,
        result: dispatchResult,
      });
      if (!postCheck.ok) {
        throw new Error(`[ToolContract:${postCheck.code}] ${postCheck.reason}`);
      }
      return dispatchResult;
    }
    case "honey_query_capabilities": {
      const softwareId = typeof args.softwareId === "string" ? args.softwareId : "";
      const query = typeof args.query === "string" ? args.query : null;
      const parentId = typeof args.parentId === "string" ? args.parentId : null;
      const topK = typeof args.topK === "number" && Number.isFinite(args.topK) ? args.topK : 8;
      const { value } = await executeReadOnlyWithRetry(
        async () => unwrapBridgeResult(await invoker.honeyQueryCapabilities(softwareId, query, parentId, topK)),
        { signal: context.signal, baseDelayMs: 0 },
      );
      const postCheck = validateAfterToolCall({ toolName: call.toolName, args, result: value });
      if (!postCheck.ok) throw new Error(`[ToolContract:${postCheck.code}] ${postCheck.reason}`);
      return value;
    }
    case "honey_search_doc_chunks": {
      if (!invoker.honeySearchDocChunks) {
        throw new Error("[AdapterUnavailable] honeySearchDocChunks is not configured on HoneyBridgeInvoker.");
      }
      const softwareId = typeof args.softwareId === "string" ? args.softwareId : "";
      const query = typeof args.query === "string" ? args.query : "";
      const topK = typeof args.topK === "number" && Number.isFinite(args.topK) ? args.topK : 6;
      const { value } = await executeReadOnlyWithRetry(
        async () => unwrapBridgeResult(await invoker.honeySearchDocChunks!(softwareId, query, topK)),
        { signal: context.signal, baseDelayMs: 0 },
      );
      const postCheck = validateAfterToolCall({ toolName: call.toolName, args, result: value });
      if (!postCheck.ok) throw new Error(`[ToolContract:${postCheck.code}] ${postCheck.reason}`);
      return value;
    }
    case "honey_inspect_region_uia": {
      const lockId = (typeof args.lockId === "string" ? args.lockId : context.defaultLockId ?? "").trim();
      if (!lockId) {
        throw new Error("[OutOfRegion] honey_inspect_region_uia requires a non-empty lockId.");
      }
      return unwrapBridgeResult(await invoker.honeyInspectRegionUia(lockId));
    }
    case "honey_execute_guarded_action": {
      assertNoBase64Payload(args, "honey_execute_guarded_action.args");
      const rawLockId = typeof args.lockId === "string" ? args.lockId.trim() : "";
      const fallbackLockId = (context.defaultLockId ?? "").trim();
      if (rawLockId && context.defaultLockId !== undefined && rawLockId !== fallbackLockId) {
        throw new Error("[AdapterDenied] Target lock mismatch");
      }
      const fallbackToken = (context.defaultConsentToken ?? "").trim();
      const receipt = await dispatchGuardedAgentAction(invoker, {
        lockId: rawLockId || fallbackLockId,
        consentToken: fallbackToken || null,
        action: args.action as GuardedActionKind,
        verifyBoundsTolerancePx:
          typeof args.verifyBoundsTolerancePx === "number" ? args.verifyBoundsTolerancePx : null,
      });
      context.onReceipt?.(receipt);
      return receipt;
    }
    case "honey_fetch_web_doc_via_adapter": {
      return curateFallbackWebDoc(invoker, {
        softwareId: typeof args.softwareId === "string" ? args.softwareId : "",
        url: typeof args.url === "string" ? args.url : "",
        adapterKind:
          args.adapterKind === "browser_adapter" ? "browser_adapter" : "scraper_adapter",
        isThirdParty: Boolean(args.isThirdParty),
        userConsentedThirdParty: Boolean(args.userConsentedThirdParty),
        allowLargePayload: Boolean(args.allowLargePayload),
      });
    }
    default:
      throw new Error(
        `[AdapterDenied] Tool "${call.toolName}" is not permitted in Honey Pi Agent bridge.`,
      );
  }
}

/** Consume the selected trusted desktop project's queue. A server-side claim prevents duplicate delivery. */
export async function serveHoneyProjectSession(sessionId: string, signal: AbortSignal): Promise<void> {
  const token = await resolveDesktopToken();
  if (!token || signal.aborted) return;
  const invoker = createDefaultHoneyBridgeInvoker();
  while (!signal.aborted) {
    const response = await fetch("/api/honey/tool-bridge?sessionId=" + encodeURIComponent(sessionId), {
      headers: buildAuthHeaders(token), cache: "no-store", signal,
    });
    if (!response.ok) throw new Error("Honey poll failed " + response.status);
    const { calls } = await response.json() as { calls: PendingBridgeCallDto[] };
    calls.sort((a, b) => Number(b?.toolName === "honey_dispatch_capability_script")
      - Number(a?.toolName === "honey_dispatch_capability_script"));
    for (const call of calls) {
      if (signal.aborted || call.sessionId !== sessionId) return;
      let result;
      try {
        const value = await invokeToolBridgeCall(invoker, call, { signal });
        assertNoBase64Payload(value);
        result = { callId: call.callId, ok: true, result: value };
      } catch (err) {
        result = { callId: call.callId, ok: false, error: err instanceof Error ? err.message : String(err) };
      }
      const resolved = await fetch("/api/honey/tool-bridge", {
        method: "POST", headers: buildAuthHeaders(token, { "Content-Type": "application/json" }),
        body: JSON.stringify(result),
      });
      if (!resolved.ok) throw new Error("Honey response failed " + resolved.status);
    }
    await sleep(800, signal);
  }
}

function extractTextFromAssistantMessage(message: unknown): string {
  if (!message || typeof message !== "object") return "";
  const content = (message as { content?: unknown }).content;
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content
    .map((block) => {
      if (block && typeof block === "object" && (block as { type?: unknown }).type === "text") {
        const text = (block as { text?: unknown }).text;
        return typeof text === "string" ? text : "";
      }
      return "";
    })
    .join("");
}

async function runPiSessionTurn(
  invoker: HoneyBridgeInvoker,
  options: {
    prompt: string;
    model?: HoneyAgentModel;
    cwd?: string;
    fetchImpl?: typeof fetch;
    desktopToken?: string | null;
    defaultLockId?: string | null;
    defaultConsentToken?: string | null;
    timeoutMs?: number;
    parentSessionId?: string | null;
    taskRoute?: TaskRoute;
    taskRole?: "honey" | "child";
    workflowToolLimit?: number;
  },
): Promise<{
  assistantText: string;
  lastReceipt: GuardedActionReceipt | null;
  toolCallsExecuted: number;
}> {
  const fetchFn = options.fetchImpl ?? globalThis.fetch;
  if (typeof fetchFn !== "function") {
    throw new PiSessionUnavailableError("[AdapterUnavailable] fetch API is unavailable.");
  }

  const token = await resolveDesktopToken(options.desktopToken);
  const authHeaders = buildAuthHeaders(token);
  const cwd = await resolveSessionCwd(options.cwd, fetchFn, authHeaders);

  let newRes: Response;
  try {
    newRes = await fetchFn("/api/agent/new", {
      method: "POST",
      headers: buildAuthHeaders(token, { "Content-Type": "application/json" }),
      body: JSON.stringify({
        cwd,
        type: "prompt",
        message: options.prompt,
        ...(options.defaultLockId === undefined ? { toolNames: [] } : { honeyImpulse: true }),
        provider: options.model?.provider,
        modelId: options.model?.modelId,
        ...(options.parentSessionId ? { parentSessionId: options.parentSessionId } : {}),
        ...(options.taskRoute ? { taskRoute: options.taskRoute } : {}),
        ...(options.taskRole ? { taskRole: options.taskRole } : {}),
        ...(options.workflowToolLimit !== undefined ? { workflowToolLimit: options.workflowToolLimit } : {}),
      }),
    });
  } catch (error) {
    throw new PiSessionUnavailableError(
      `[AdapterUnavailable] Failed to reach /api/agent/new: ${error instanceof Error ? error.message : String(error)}`,
    );
  }

  let newData: {
    success?: boolean;
    sessionId?: string;
    error?: string;
    model?: { provider?: string; modelId?: string } | null;
  } = {};
  try {
    newData = (await newRes.json()) as typeof newData;
  } catch {
    // handled by status check below
  }

  if (!newRes.ok || !newData.success || !newData.sessionId) {
    throw new PiSessionUnavailableError(
      `[AdapterUnavailable] Pi Agent session could not start (HTTP ${newRes.status}): ${newData.error || "unknown error"}`,
    );
  }
  if (newData.model === null) {
    throw new PiSessionUnavailableError(
      "[AdapterUnavailable] No LLM model is configured for Honey Pi Agent session.",
    );
  }

  const sessionId = newData.sessionId;
  const abortController = new AbortController();
  const timeoutMs = options.timeoutMs ?? DEFAULT_AGENT_SESSION_TIMEOUT_MS;
  const timeoutTimer = setTimeout(() => {
    abortController.abort();
  }, timeoutMs);
  timeoutTimer.unref?.();

  let lastReceipt: GuardedActionReceipt | null = null;
  let toolCallsExecuted = 0;
  // Keep concurrent tool batches from racing dispatch with a speculative click.
  let scriptClaimed = false;
  let actionClaimed = false;
  let fatalError: Error | null = null;
  let sseCompleted = false;
  let ended = false;
  let finalAssistantText = "";
  const inFlightCallIds = new Set<string>();
  const inFlightTasks = new Set<Promise<void>>();

  const processCall = async (call: PendingBridgeCallDto) => {
    let ok = true;
    let result: unknown;
    let errorMessage: string | undefined;

    try {
      if (call.sessionId !== sessionId) throw new Error("[AdapterDenied] Session mismatch");
      if (options.defaultLockId === undefined && !["honey_query_capabilities", "honey_search_doc_chunks", "honey_inspect_region_uia"].includes(call.toolName)) {
        throw new Error("[AdapterDenied] Planning is read-only.");
      }
      const dispatch = call.toolName === "honey_dispatch_capability_script";
      if ((actionClaimed || scriptClaimed) && (dispatch || call.toolName === "honey_execute_guarded_action")) {
        throw new Error("[AdapterDenied] Script dispatch already owns this request.");
      }
      if (dispatch) scriptClaimed = true;
      if (call.toolName === "honey_execute_guarded_action") actionClaimed = true;
      result = await invokeToolBridgeCall(invoker, call, {
        signal: abortController.signal,
        defaultLockId: options.defaultLockId,
        defaultConsentToken: options.defaultConsentToken,
        onReceipt: (receipt) => {
          lastReceipt = receipt;
        },
      });
      if (dispatch && (result as ScriptDispatchResult).matched === false &&
          (result as ScriptDispatchResult).status === "no_match") scriptClaimed = false;
      toolCallsExecuted += 1;
    } catch (error) {
      ok = false;
      errorMessage = error instanceof Error ? error.message : String(error);
      if ((call.toolName === "honey_dispatch_capability_script" || call.toolName === "honey_execute_guarded_action" || isSecurityBridgeError(error)) && !fatalError) {
        fatalError = error instanceof Error ? error : new Error(errorMessage);
      }
    }

    try {
      const postRes = await fetchFn("/api/honey/tool-bridge", {
        method: "POST",
        headers: buildAuthHeaders(token, { "Content-Type": "application/json" }),
        body: JSON.stringify({
          callId: call.callId,
          ok,
          ...(ok ? { result } : { error: errorMessage }),
        }),
        signal: abortController.signal,
      });
      if (!postRes.ok && !fatalError) {
        fatalError = new Error(
          `[ConsentRequired] Honey tool-bridge rejected resolution (HTTP ${postRes.status}).`,
        );
        abortController.abort();
      }
    } catch (error) {
      if (!abortController.signal.aborted && !fatalError) {
        fatalError = error instanceof Error ? error : new Error(String(error));
      }
    }
  };

  const pollBridgeOnce = async () => {
    const res = await fetchFn(
      `/api/honey/tool-bridge?sessionId=${encodeURIComponent(sessionId)}`,
      {
        method: "GET",
        headers: authHeaders,
        signal: abortController.signal,
      },
    );
    if (res.status === 401 || res.status === 403) {
      throw new Error(
        `[ConsentRequired] Honey tool-bridge rejected polling (HTTP ${res.status}).`,
      );
    }
    if (!res.ok) throw new Error("[AdapterDenied] Tool bridge unavailable");
    const payload = (await res.json()) as { calls?: PendingBridgeCallDto[] };
    const calls = Array.isArray(payload?.calls) ? payload.calls : [];
    calls.sort((a, b) => Number(b?.toolName === "honey_dispatch_capability_script")
      - Number(a?.toolName === "honey_dispatch_capability_script"));
    for (const call of calls) {
      if (!call?.callId || inFlightCallIds.has(call.callId)) continue;
      inFlightCallIds.add(call.callId);
      const task = processCall(call).finally(() => {
        inFlightCallIds.delete(call.callId);
        inFlightTasks.delete(task);
      });
      inFlightTasks.add(task);
    }
    return calls.length > 0;
  };

  const pumpToolBridge = async () => {
    while (!sseCompleted && !abortController.signal.aborted && !fatalError) {
      try {
        const hadCalls = await pollBridgeOnce();
        if (sseCompleted || abortController.signal.aborted || fatalError) break;
        await sleep(hadCalls ? 10 : TOOL_BRIDGE_POLL_INTERVAL_MS, abortController.signal);
      } catch (error) {
        if (abortController.signal.aborted) break;
        if (isSecurityBridgeError(error)) {
          fatalError = error instanceof Error ? error : new Error(String(error));
          abortController.abort();
          break;
        }
        await sleep(TOOL_BRIDGE_POLL_INTERVAL_MS, abortController.signal);
      }
    }
    if (inFlightTasks.size > 0) {
      await Promise.allSettled([...inFlightTasks]);
    }
  };

  const readSseStream = async () => {
    let sseRes: Response;
    try {
      sseRes = await fetchFn(`/api/agent/${encodeURIComponent(sessionId)}/events`, {
        method: "GET",
        headers: authHeaders,
        signal: abortController.signal,
      });
    } catch (error) {
      if (abortController.signal.aborted) return;
      throw new PiSessionUnavailableError(
        `[AdapterUnavailable] Failed to open agent event stream: ${error instanceof Error ? error.message : String(error)}`,
      );
    }

    if (!sseRes.ok || !sseRes.body) {
      throw new PiSessionUnavailableError(
        `[AdapterUnavailable] Agent event stream returned HTTP ${sseRes.status}.`,
      );
    }

    const reader = sseRes.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";

    try {
      while (!abortController.signal.aborted) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });

        let newlineIndex: number;
        while ((newlineIndex = buffer.indexOf("\n")) !== -1) {
          const line = buffer.slice(0, newlineIndex).replace(/\r$/, "");
          buffer = buffer.slice(newlineIndex + 1);
          if (!line.startsWith("data:")) continue;
          const rawJson = line.slice(5).trim();
          if (!rawJson) continue;

          let event: Record<string, unknown>;
          try {
            event = JSON.parse(rawJson) as Record<string, unknown>;
          } catch {
            continue;
          }

          const eventType = event.type;
          if (eventType === "startup_error") {
            const msg = typeof event.errorMessage === "string" ? event.errorMessage : "Agent startup failed";
            throw new PiSessionUnavailableError(`[AdapterUnavailable] ${msg}`);
          }
          if (eventType === "error") {
            const msg = typeof event.message === "string" ? event.message : "Agent error";
            throw new Error(`[ToolFailed] ${msg}`);
          }
          if (eventType === "message_end") {
            const msg = event.message as { role?: unknown; stopReason?: unknown; errorMessage?: unknown } | undefined;
            if (msg?.role === "assistant") {
              if (msg.stopReason === "aborted" || msg.stopReason === "error" || typeof msg.errorMessage === "string") {
                throw new PiSessionUnavailableError(
                  `[AdapterUnavailable] ${typeof msg.errorMessage === "string" ? msg.errorMessage : "Model turn failed"}`,
                );
              }
              const extracted = extractTextFromAssistantMessage(msg);
              finalAssistantText = extracted;
            }
          } else if (eventType === "agent_end") {
            ended = true;
            return;
          }
        }
      }
    } finally {
      reader.releaseLock();
      sseCompleted = true;
    }
  };

  try {
    const pumpPromise = pumpToolBridge();
    await readSseStream();
    sseCompleted = true;
    await pumpPromise;
    if (fatalError) {
      throw fatalError;
    }
    if (!ended || abortController.signal.aborted || (!finalAssistantText.trim() && !lastReceipt)) {
      throw new Error("[ToolFailed] Missing terminal response; outcome unknown.");
    }
    return {
      assistantText: finalAssistantText.trim(),
      lastReceipt,
      toolCallsExecuted,
    };
  } catch (error) {
    abortController.abort();
    if (fatalError) {
      throw fatalError;
    }
    throw error;
  } finally {
    clearTimeout(timeoutTimer);
  }
}

function extractJsonPayload(text: string): unknown {
  const trimmed = text.trim();
  if (!trimmed) {
    throw new Error("Empty response from Agent");
  }
  if (trimmed === "null") {
    return null;
  }
  const fenceMatch = trimmed.match(/```(?:json)?\s*([\s\S]*?)```/i);
  const candidate = fenceMatch ? fenceMatch[1].trim() : trimmed;
  if (candidate === "null") {
    return null;
  }
  try {
    return JSON.parse(candidate) as unknown;
  } catch {
    const firstBrace = candidate.indexOf("{");
    const lastBrace = candidate.lastIndexOf("}");
    if (firstBrace !== -1 && lastBrace > firstBrace) {
      return JSON.parse(candidate.slice(firstBrace, lastBrace + 1)) as unknown;
    }
    throw new Error("Response did not contain valid JSON");
  }
}

/** Runs an Impulse Mode task via a Pi Agent session + narrowed Tier-3 tool bridge. */
export function isHoneyLookup(task: string) {
  return /^\/(capabilities|docs|lookup|reconcile)(?:\s|$)/i.test(task.trim());
}

async function runLookup(invoker: HoneyBridgeInvoker, softwareId: string, task: string): Promise<RunAgentImpulseTaskResult> {
  const [command, ...parts] = task.split(/\s+/);
  if (command.toLowerCase() === "/reconcile") {
    const query = parts.join(" ").trim();
    const asOf = new Date().toISOString();
    const report = await reconcileCrossSystem({
      primaryKeyField: "id",
      asOf,
      maxStaleMs: 60_000,
      compareFields: ["name"],
      sources:
        softwareId && softwareId !== "ad-hoc-windows" && query
          ? [
              {
                id: "capabilities",
                fetch: async () => {
                  const hits = unwrapBridgeResult(await invoker.honeyQueryCapabilities(softwareId, query, null, 20));
                  return {
                    snapshotAsOf: asOf,
                    missing: hits.length === 0,
                    records: hits.map((h) => ({ id: h.node.id, name: h.node.name })),
                  };
                },
              },
              ...(invoker.honeySearchDocChunks
                ? [
                    {
                      id: "docs",
                      fetch: async () => {
                        const docs = unwrapBridgeResult(await invoker.honeySearchDocChunks!(softwareId, query, 20));
                        return {
                          snapshotAsOf: asOf,
                          missing: docs.length === 0,
                          records: docs.map((d) => ({ id: d.chunkId, name: d.sourceFile })),
                        };
                      },
                    },
                  ]
                : []),
            ]
          : [],
    });
    return {
      receipt: null,
      summaryKind: report.status === "reconciled" ? "query" : "paused",
      usedLlm: false,
      toolCallsExecuted: report.status === "reconciled" ? 2 : 0,
      agentSummary: JSON.stringify(report),
    };
  }
  const query = parts.join(" ");
  if (!query || !softwareId || softwareId === "ad-hoc-windows") {
    throw new Error("[InvalidInput] Select software and provide a search term.");
  }
  const capabilities = command.toLowerCase() !== "/docs";
  const documents = command.toLowerCase() !== "/capabilities";
  const search = invoker.honeySearchDocChunks?.bind(invoker);
  if (documents && !search) throw new Error("[AdapterUnavailable] Document search unavailable.");
  const [nodes, docs] = await Promise.all([
    capabilities
      ? executeReadOnlyWithRetry(
          async () => unwrapBridgeResult(await invoker.honeyQueryCapabilities(softwareId, query, null, 8)),
          { baseDelayMs: 0 },
        ).then((r) => r.value)
      : [],
    documents && search
      ? executeReadOnlyWithRetry(
          async () => unwrapBridgeResult(await search(softwareId, query, 8)),
          { baseDelayMs: 0 },
        ).then((r) => r.value)
      : [],
  ]);
  if ((capabilities && !nodes.length) || (documents && !docs.length)) {
    throw new Error("[ToolFailed] Missing lookup evidence.");
  }
  const lines = new Map<string, string>();
  for (const { node } of nodes) {
    if (node.softwareId !== softwareId || !node.id || !node.name) throw new Error("[ToolFailed] Invalid capability evidence.");
    lines.set("node:" + node.id, node.name + " · " + node.id);
  }
  for (const doc of docs) {
    if (doc.softwareId !== softwareId || !doc.chunkId || !doc.sourceFile || !doc.content.trim()) {
      throw new Error("[ToolFailed] Invalid document evidence.");
    }
    lines.set("doc:" + doc.chunkId, doc.sourceFile + " · " + doc.chunkId + " · " + doc.content.slice(0, 240));
  }
  return { receipt: null, summaryKind: "query", usedLlm: false,
    toolCallsExecuted: Number(capabilities) + Number(documents), agentSummary: [...lines.values()].join("\n") };
}

export async function runAgentImpulseTask(
  invoker: HoneyBridgeInvoker,
  input: RunAgentImpulseTaskInput,
): Promise<RunAgentImpulseTaskResult> {
  assertNoBase64Payload(input, "runAgentImpulseTask.input");
  const task = input.task?.trim() ?? "";
  if (!task) {
    throw new Error("[InvalidInput] task must not be blank in Impulse Mode.");
  }

  if (isHoneyLookup(task)) return runLookup(invoker, input.softwareId, task);

  const lockId = input.lockId?.trim() ?? "";
  const consentToken = typeof input.consentToken === "string" ? input.consentToken.trim() : "";

  // Only an explicit script miss permits exploration.
  if (invoker.honeyDispatchCapabilityScript && input.softwareId !== "ad-hoc-windows") {
    let scriptApproval: BoundApprovalDto | null = null;
    if (invoker.approveOperation) {
      let matchedScript: CapabilityScript | undefined;
      if (invoker.honeyListCapabilityScripts) {
        const keyLower = task.toLowerCase();
        const catalog = unwrapBridgeResult(await invoker.honeyListCapabilityScripts(input.softwareId));
        const matches = catalog.filter(
          (item) =>
            item.featurePath.toLowerCase() === keyLower ||
            (typeof item.intent === "string" && item.intent.toLowerCase() === keyLower),
        );
        if (matches.length > 1) {
          return {
            receipt: null,
            agentSummary: JSON.stringify({ candidates: matches.map((m) => m.id) }),
            summaryKind: "clarify",
            usedLlm: false,
            toolCallsExecuted: 1,
          };
        }
        matchedScript = matches[0];
      }
      if (matchedScript) {
        const preview = JSON.stringify({
          softwareId: input.softwareId,
          feature: task,
          scriptId: matchedScript.id,
          revision: matchedScript.revision,
          sha256: matchedScript.scriptSha256,
        });
        if (preview.length > 2000 || !await invoker.approveOperation("honey_dispatch_capability_script\n" + preview)) {
          return {
            receipt: null,
            agentSummary: "[ConsentRequired] Script dispatch declined.",
            summaryKind: "pending_approval",
            usedLlm: false,
            toolCallsExecuted: 0,
          };
        }
        scriptApproval = createBoundApproval({
          taskId: input.parentSessionId ?? "impulse",
          actionDigest: matchedScript.scriptSha256,
          revision: matchedScript.revision,
          target: input.softwareId,
        });
      }
    }
    const script = unwrapBridgeResult(await invoker.honeyDispatchCapabilityScript(input.softwareId, task, scriptApproval));
    if (script.status === "ambiguous") {
      return {
        receipt: null,
        agentSummary: script.receipt || "Multiple approved scripts match this request; please clarify.",
        summaryKind: "clarify",
        usedLlm: false,
        toolCallsExecuted: 1,
      };
    }
    if (script.matched) {
      if ((script.status !== "verified_dry_run" && script.status !== "validated_only" && script.status !== "replay_started" && script.status !== "started") ||
          ((script.status === "replay_started" || script.status === "started") && !script.receipt?.trim())) {
        throw new Error("[ToolFailed] Invalid script status");
      }
      const isRunning = script.status === "replay_started" || script.status === "started";
      return {
        receipt: null, agentSummary: JSON.stringify(script),
        summaryKind: isRunning ? "running" : "validated_only",
        ...(isRunning ? { replayRunId: script.receipt } : {}),
        usedLlm: false, toolCallsExecuted: 1,
      };
    }
  }

  const routeDecision = routeTask({
    message: task,
    softwareId: input.softwareId,
    targetKnown: Boolean(lockId || consentToken || (input.softwareId && input.softwareId !== "ad-hoc-windows")),
    targetApproved: Boolean(lockId || consentToken),
  });
  if (routeDecision.route === "clarify") {
    return {
      receipt: null,
      agentSummary: routeDecision.blockedReason ?? routeDecision.clarifyQuestions?.join(" ") ?? "Clarification required.",
      summaryKind: "clarify",
      usedLlm: false,
      toolCallsExecuted: 0,
    };
  }

  if (input.model === null) throw new PiSessionUnavailableError("[AdapterUnavailable] No LLM model is configured.");
  const prompt = [
    `You are Honey's bounded desktop automation assistant operating in Impulse Mode.`,
    `Target softwareId: ${input.softwareId}`,
    lockId
      ? `Active region lockId: ${lockId}`
      : consentToken
        ? `Use the local single-use grant with lockId: "" and consentToken: "local" for honey_execute_guarded_action.`
        : `No active region lock or consentToken is bound; do not attempt desktop mutations.`,
    `User task: ${task}`,
    input.fallbackText?.trim() ? `Suggested text input: ${input.fallbackText.trim()}` : "",
    `Only use available Honey tools. A single desktop action is allowed.`,
    `Use Honey tools (honey_query_capabilities, honey_search_doc_chunks, honey_inspect_region_uia, honey_execute_guarded_action) as needed, and respond with a concise summary of what was executed.`,
  ]
    .filter(Boolean)
    .join("\n");

  const outcome = await runPiSessionTurn(invoker, {
    prompt,
    model: input.model,
    cwd: input.cwd,
    fetchImpl: input.fetchImpl,
    desktopToken: input.desktopToken,
    defaultLockId: lockId || null,
    defaultConsentToken: consentToken || null,
    parentSessionId: input.parentSessionId ?? null,
    taskRoute: input.taskRoute ?? routeDecision.route,
    taskRole: "honey",
    workflowToolLimit: input.workflowToolLimit,
  });
  return {
    receipt: outcome.lastReceipt,
    agentSummary: outcome.assistantText || null,
    summaryKind: outcome.assistantText ? "assistant" : "unknown",
    usedLlm: true,
    toolCallsExecuted: outcome.toolCallsExecuted,
  };
}

/** Proposes one confirm-gated Deep Plan step via Pi Agent + M1/M2 tool bridge. */
export async function runAgentDeepPlanStep(
  invoker: HoneyBridgeInvoker,
  input: RunAgentDeepPlanStepInput,
): Promise<RunAgentDeepPlanStepResult> {
  if (!input.softwareId || input.softwareId.trim().length === 0) {
    throw new Error("[InvalidInput] softwareId must not be blank when planning steps.");
  }
  assertNoBase64Payload(input, "runAgentDeepPlanStep.input");

  const uiaSummary = input.uiaElements
    .filter((el) => el.clickable)
    .slice(0, 30)
    .map((el) => ({
      elementToken: el.elementToken,
      name: el.name,
      role: el.role,
      automationId: el.automationId,
      bounds: el.bounds,
    }));

  const prompt = [
    `You are Honey's Deep Plan step proposer.`,
    `softwareId: ${input.softwareId}`,
    `goal: ${input.goal}`,
    `Clickable in-region UIA elements: ${JSON.stringify(uiaSummary)}`,
    `Use only the supplied evidence.`,
    `Return ONLY JSON (or literal null if no match) matching:`,
    `{ "summaryTitle": string, "capabilityNodeId": string | null, "actionKind": "click"|"double_click"|"right_click"|"type_text"|"hotkey"|"invoke_menu"|"wait", "actionPayloadJson": string | object, "confirmRequired": true }`,
  ].join("\n");

  try {
    const outcome = await runPiSessionTurn(invoker, {
      prompt,
      model: input.model,
      cwd: input.cwd,
      fetchImpl: input.fetchImpl,
      desktopToken: input.desktopToken,
    });
    const parsed = extractJsonPayload(outcome.assistantText);
    if (parsed === null) {
      return null;
    }
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      throw new Error("[ToolFailed] Agent Deep Plan output must be a JSON object or null.");
    }
    assertNoBase64Payload(parsed, "runAgentDeepPlanStep.output");
    const obj = parsed as Record<string, unknown>;
    const summaryTitle = typeof obj.summaryTitle === "string" ? obj.summaryTitle.trim() : "";
    if (!summaryTitle) {
      throw new Error("[ToolFailed] Agent Deep Plan output missing summaryTitle.");
    }
    const actionKind = obj.actionKind as WorkflowActionKind;
    if (!VALID_WORKFLOW_ACTION_KINDS.has(actionKind)) throw new Error("[ToolFailed] Invalid actionKind");
    const actionPayloadJson =
      typeof obj.actionPayloadJson === "string"
        ? obj.actionPayloadJson
        : JSON.stringify(obj.actionPayloadJson ?? {});

    if (!validHoneyStep(actionKind, actionPayloadJson)) throw new Error("[ToolFailed] Invalid action payload");
    return {
      summaryTitle,
      capabilityNodeId: typeof obj.capabilityNodeId === "string" ? obj.capabilityNodeId : null,
      actionKind,
      actionPayloadJson,
      confirmRequired: true,
      usedLlm: true,
    };
  } catch (error) {
    if (!(error instanceof PiSessionUnavailableError) || !input.fallbackOnNoSession) {
      throw error;
    }
    const fallback = await proposeNextPlanStep(invoker, input);
    return fallback ? { ...fallback, usedLlm: false } : null;
  }
}

/** Synthesizes a drift self-healing patch via Pi Agent, gated strictly on `userConsent`. */
export async function runAgentDriftSelfHeal(
  invoker: HoneyBridgeInvoker,
  input: RunAgentDriftSelfHealInput,
): Promise<RunAgentDriftSelfHealResult> {
  if (!input.userConsent) {
    throw new Error(
      "[ConsentRequired] User consent is required before invoking Agent drift self-healing.",
    );
  }
  if (!input.pausedStep) {
    return null;
  }
  assertNoBase64Payload(input, "runAgentDriftSelfHeal.input");

  const prompt = [
    `You are Honey's consent-gated drift self-healing assistant.`,
    `workflowId: ${input.workflow.id}, softwareId: ${input.workflow.softwareId}, name: ${input.workflow.name}`,
    `pausedStep: ${JSON.stringify({
      id: input.pausedStep.id,
      stepIndex: input.pausedStep.stepIndex,
      summaryTitle: input.pausedStep.summaryTitle,
      actionKind: input.pausedStep.actionKind,
      actionPayloadJson: input.pausedStep.actionPayloadJson,
    })}`,
    `driftReason: ${input.reason}`,
    `Use honey_inspect_region_uia (and honey_query_capabilities if helpful) to locate the updated UI element.`,
    `Return ONLY JSON matching WorkflowStepPatch (or literal null if no repair exists):`,
    `{ "stepIndex": null, "summaryTitle": string | null, "capabilityNodeId": string | null, "clearCapabilityNode": null, "actionKind": "click"|"double_click"|"right_click"|"type_text"|"hotkey"|"invoke_menu"|"wait"|null, "actionPayloadJson": string | object | null, "beforeScreenshot": null, "afterScreenshot": null, "confirmRequired": null }`,
  ].join("\n");

  try {
    const outcome = await runPiSessionTurn(invoker, {
      prompt,
      cwd: input.cwd,
      fetchImpl: input.fetchImpl,
      desktopToken: input.desktopToken,
    });
    const parsed = extractJsonPayload(outcome.assistantText);
    if (parsed === null) {
      return null;
    }
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      throw new Error("[ToolFailed] Agent drift self-heal output must be a JSON object or null.");
    }
    assertNoBase64Payload(parsed, "runAgentDriftSelfHeal.output");
    const obj = parsed as Record<string, unknown>;
    if (obj.actionKind != null && !VALID_WORKFLOW_ACTION_KINDS.has(obj.actionKind as WorkflowActionKind)) {
      throw new Error("[ToolFailed] Invalid actionKind");
    }
    const rawKind =
      typeof obj.actionKind === "string" && VALID_WORKFLOW_ACTION_KINDS.has(obj.actionKind as WorkflowActionKind)
        ? (obj.actionKind as WorkflowActionKind)
        : input.pausedStep.actionKind;
    const actionPayloadJson =
      obj.actionPayloadJson === undefined || obj.actionPayloadJson === null
        ? null
        : typeof obj.actionPayloadJson === "string"
          ? obj.actionPayloadJson
          : JSON.stringify(obj.actionPayloadJson);

    if (rawKind !== input.pausedStep.actionKind ||
        (actionPayloadJson !== null && !validHoneyStep(rawKind, actionPayloadJson))) {
      throw new Error("[ToolFailed] Invalid repair payload");
    }
    return {
      stepIndex: null,
      summaryTitle: typeof obj.summaryTitle === "string" ? obj.summaryTitle : input.pausedStep.summaryTitle,
      capabilityNodeId: typeof obj.capabilityNodeId === "string" ? obj.capabilityNodeId : null,
      clearCapabilityNode: typeof obj.clearCapabilityNode === "boolean" ? obj.clearCapabilityNode : null,
      actionKind: rawKind,
      actionPayloadJson,
      beforeScreenshot: null,
      afterScreenshot: null,
      confirmRequired: true,
      usedLlm: true,
    };
  } catch (error) {
    if (!(error instanceof PiSessionUnavailableError) || !input.fallbackOnNoSession) {
      throw error;
    }
    const fallback = await requestDriftSelfHeal(invoker, input);
    return fallback ? { ...fallback, usedLlm: false } : null;
  }
}
