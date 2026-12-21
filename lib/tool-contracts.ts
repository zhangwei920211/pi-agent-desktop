import { isHighRiskIntent } from "./task-router.ts";

export interface PreToolCheckContext {
  toolName: string;
  args: Record<string, unknown>;
  cwd?: string;
  softwareId?: string;
  sessionId?: string;
  readOnly?: boolean;
  planning?: boolean;
  chatOnly?: boolean;
  targetApproved?: boolean;
  targetKnown?: boolean;
  allowedWriteRoots?: string[];
}

export interface PostToolCheckContext {
  toolName: string;
  args: Record<string, unknown>;
  result: unknown;
  isError?: boolean;
  softwareId?: string;
}

export interface ContractCheckResult {
  ok: boolean;
  stage: "pre_contract" | "post_contract";
  code?: string;
  reason?: string;
}

const READ_ONLY_TOOLS = new Set([
  "read",
  "grep",
  "find",
  "ls",
  "honey_query_capabilities",
  "honey_search_doc_chunks",
  "honey_inspect_region_uia",
  "honey_get_active_region_lock",
  "honey_list_capability_scripts",
  "honey_replay_status",
  "honey_get_replay_run",
]);

const MUTATING_TOOLS = new Set([
  "write",
  "edit",
  "bash",
  "powershell",
  "honey_execute_guarded_action",
  "honey_dispatch_capability_script",
  "honey_replay_workflow",
  "honey_update_workflow_step",
  "honey_fetch_web_doc_via_adapter",
]);

const TEXT_PAYLOAD_TOOLS = new Set(["read", "grep", "ls", "find", "bash", "write", "edit"]);

const HONEY_SOFTWARE_TOOLS = new Set([
  "honey_query_capabilities",
  "honey_search_doc_chunks",
  "honey_dispatch_capability_script",
  "honey_list_capability_scripts",
]);

const BASE64_DATA_URL_RE = /^data:image\/[a-zA-Z0-9.+-]+;base64,/;

function hasInlineBase64(value: unknown, depth = 0): boolean {
  if (depth > 6 || value == null) return false;
  if (typeof value === "string") {
    return BASE64_DATA_URL_RE.test(value) || (value.length >= 2048 && /^[A-Za-z0-9+/=\s]+$/.test(value));
  }
  if (Array.isArray(value)) return value.some((item) => hasInlineBase64(item, depth + 1));
  if (typeof value === "object") {
    return Object.values(value as Record<string, unknown>).some((item) => hasInlineBase64(item, depth + 1));
  }
  return false;
}

function isWithinRoot(targetPath: string, root: string): boolean {
  // This module is also imported by the desktop webview. Only the server can
  // resolve local filesystem roots. Refuse checks without a native path API.
  const path = typeof process !== "undefined" ? process.getBuiltinModule?.("node:path") : undefined;
  if (!path) return false;
  const resolvedRoot = path.resolve(root);
  const resolvedTarget = path.resolve(resolvedRoot, targetPath);
  const rel = path.relative(resolvedRoot, resolvedTarget);
  return rel === "" || (!rel.startsWith("..") && !path.isAbsolute(rel));
}

function failPre(code: string, reason: string): ContractCheckResult {
  return { ok: false, stage: "pre_contract", code, reason };
}

function failPost(code: string, reason: string): ContractCheckResult {
  return { ok: false, stage: "post_contract", code, reason };
}

/**
 * Validates permission, parameters, resource ownership, and target safety
 * before a tool executes. Fails closed on any contract violation.
 */
export function validateBeforeToolCall(ctx: PreToolCheckContext): ContractCheckResult {
  const toolName = ctx.toolName?.trim() ?? "";
  if (!toolName) return failPre("invalid_tool", "Tool name must not be blank.");

  if (!ctx.args || typeof ctx.args !== "object" || Array.isArray(ctx.args)) {
    return failPre("invalid_params", `Tool ${toolName} requires an object argument payload.`);
  }

  const isMutating = MUTATING_TOOLS.has(toolName) || (!READ_ONLY_TOOLS.has(toolName) && isHighRiskIntent(toolName));

  // 1. Permission
  if ((ctx.readOnly || ctx.planning) && isMutating) {
    return failPre("permission_denied", `Mutating tool ${toolName} is blocked in read-only or planning phase.`);
  }
  if (ctx.chatOnly && isMutating) {
    return failPre("permission_denied", `Mutating tool ${toolName} is blocked in chat-only mode.`);
  }

  // 2. Parameters
  if (toolName.startsWith("honey_") && hasInlineBase64(ctx.args)) {
    return failPre("invalid_params", `Tool ${toolName} rejects inline base64 payloads.`);
  }
  if (HONEY_SOFTWARE_TOOLS.has(toolName)) {
    const sid = ctx.args.softwareId;
    if (typeof sid !== "string" || !sid.trim()) {
      return failPre("invalid_params", `Tool ${toolName} requires a non-blank softwareId.`);
    }
    if (ctx.softwareId && ctx.softwareId !== "ad-hoc-windows" && sid.trim() !== ctx.softwareId) {
      return failPre("resource_ownership", `Tool ${toolName} softwareId ${sid} escapes bound software ${ctx.softwareId}.`);
    }
  }
  if (toolName === "honey_execute_guarded_action") {
    const lockId = typeof ctx.args.lockId === "string" ? ctx.args.lockId.trim() : "";
    const consentToken = typeof ctx.args.consentToken === "string" ? ctx.args.consentToken.trim() : "";
    if (!lockId && !consentToken) {
      return failPre("missing_target", "honey_execute_guarded_action requires a non-blank lockId or consentToken.");
    }
    const action = ctx.args.action;
    if (!action || typeof action !== "object" || typeof (action as { kind?: unknown }).kind !== "string") {
      return failPre("invalid_params", "honey_execute_guarded_action requires action.kind.");
    }
  }
  if (toolName === "honey_dispatch_capability_script") {
    const key = ctx.args.featurePathOrIntent;
    if (typeof key !== "string" || !key.trim()) {
      return failPre("invalid_params", "honey_dispatch_capability_script requires featurePathOrIntent.");
    }
  }

  // 3. Resource ownership (path containment for file mutation tools)
  const filePath =
    typeof ctx.args.path === "string"
      ? ctx.args.path
      : typeof ctx.args.file_path === "string"
        ? ctx.args.file_path
        : undefined;
  if (filePath !== undefined) {
    if (!filePath.trim()) {
      return failPre("invalid_params", `Tool ${toolName} requires a non-blank file path.`);
    }
    if ((toolName === "write" || toolName === "edit") && ctx.cwd) {
      const roots = [ctx.cwd, ...(ctx.allowedWriteRoots ?? [])];
      if (!roots.some((root) => isWithinRoot(filePath, root))) {
        return failPre("resource_ownership", `Path ${filePath} escapes allowed workspace root.`);
      }
    }
  }

  // 4. Target validation
  if (ctx.targetKnown === false && isMutating) {
    return failPre("unknown_target", `Refusing ${toolName} on an unknown target.`);
  }
  if (toolName === "honey_execute_guarded_action") {
    const targetHwnd = ctx.args.targetHwnd;
    if (targetHwnd === 0) {
      return failPre("invalid_target", "targetHwnd must be non-zero.");
    }
    if (ctx.targetApproved === false) {
      return failPre("permission_denied", "Target is not approved for guarded execution.");
    }
  }

  return { ok: true, stage: "pre_contract" };
}

function tryParseJson(raw: unknown): unknown {
  if (typeof raw !== "string") return raw;
  const trimmed = raw.trim();
  if (!trimmed.startsWith("{") && !trimmed.startsWith("[")) return raw;
  try {
    return JSON.parse(trimmed);
  } catch {
    return undefined;
  }
}

function extractPayload(result: unknown, toolName: string): { malformed: boolean; data: unknown; text?: string } {
  if (result == null) return { malformed: true, data: null };
  if (typeof result !== "object") return { malformed: false, data: result };
  const record = result as Record<string, unknown>;
  if ("content" in record) {
    if (!Array.isArray(record.content)) return { malformed: true, data: null };
    const firstText = record.content.find(
      (item): item is { text: string } => Boolean(item && typeof item === "object" && typeof (item as { text?: unknown }).text === "string"),
    )?.text;
    if (firstText !== undefined) {
      const parsed = tryParseJson(firstText);
      if (parsed === undefined) {
        if (TEXT_PAYLOAD_TOOLS.has(toolName)) return { malformed: false, data: firstText, text: firstText };
        return { malformed: true, data: null, text: firstText };
      }
      return { malformed: false, data: parsed, text: firstText };
    }
    return { malformed: false, data: record.structuredContent ?? record };
  }
  return { malformed: false, data: result };
}

/**
 * Validates structure, source attribution, and business state after a tool
 * finishes. Fails closed if a receipt hides failure/unknown state or lacks provenance.
 */
export function validateAfterToolCall(ctx: PostToolCheckContext): ContractCheckResult {
  const toolName = ctx.toolName?.trim() ?? "";
  if (ctx.isError) return { ok: true, stage: "post_contract" };

  const extracted = extractPayload(ctx.result, toolName);
  if (extracted.malformed) {
    return failPost("invalid_structure", `Tool ${toolName} returned a malformed result payload.`);
  }

  const data = extracted.data;
  const expectedSoftwareId =
    ctx.softwareId && ctx.softwareId !== "ad-hoc-windows"
      ? ctx.softwareId
      : typeof ctx.args.softwareId === "string" && ctx.args.softwareId !== "ad-hoc-windows"
        ? ctx.args.softwareId
        : undefined;

  // Source attribution for capability and doc queries
  if (toolName === "honey_query_capabilities" && Array.isArray(data)) {
    for (const hit of data) {
      const node = hit && typeof hit === "object" ? (hit as { node?: Record<string, unknown> }).node ?? (hit as Record<string, unknown>) : null;
      if (!node || typeof node.id !== "string" || !node.id.trim()) {
        return failPost("invalid_source", "Capability hit is missing node.id.");
      }
      if (expectedSoftwareId && typeof node.softwareId === "string" && node.softwareId !== expectedSoftwareId) {
        return failPost("invalid_source", `Capability hit softwareId ${node.softwareId} != ${expectedSoftwareId}.`);
      }
    }
  }

  if (toolName === "honey_search_doc_chunks" && Array.isArray(data)) {
    for (const doc of data) {
      if (!doc || typeof doc !== "object") return failPost("invalid_source", "Document hit must be an object.");
      const rec = doc as Record<string, unknown>;
      if (typeof rec.chunkId !== "string" || !rec.chunkId.trim() || typeof rec.sourceFile !== "string" || !rec.sourceFile.trim()) {
        return failPost("invalid_source", "Document hit is missing chunkId or sourceFile attribution.");
      }
      if (expectedSoftwareId && typeof rec.softwareId === "string" && rec.softwareId !== expectedSoftwareId) {
        return failPost("invalid_source", `Document hit softwareId ${rec.softwareId} != ${expectedSoftwareId}.`);
      }
    }
  }

  // Business state checks on structured receipts
  if (data && typeof data === "object" && !Array.isArray(data)) {
    const rec = data as Record<string, unknown>;
    const status = typeof rec.status === "string" ? rec.status.toLowerCase() : "";
    if (status === "failed" || status === "unknown" || status === "rejected") {
      return failPost("business_state_failure", `Tool ${toolName} returned non-success status "${status}" without isError.`);
    }
    if (toolName === "honey_dispatch_capability_script" && (status === "replay_started" || status === "started")) {
      if (typeof rec.receipt !== "string" || !rec.receipt.trim()) {
        return failPost("missing_evidence", "Started script replay receipt is missing runId.");
      }
    }
    if (toolName === "honey_replay_workflow") {
      if (typeof rec.runId !== "string" || !rec.runId.trim()) {
        return failPost("missing_evidence", "Replay start receipt is missing runId.");
      }
    }
    if (toolName === "honey_execute_guarded_action") {
      if (!rec.preCapture || !rec.postCapture) {
        return failPost("missing_evidence", "Guarded action receipt must include preCapture and postCapture evidence.");
      }
    }
  }

  return { ok: true, stage: "post_contract" };
}
