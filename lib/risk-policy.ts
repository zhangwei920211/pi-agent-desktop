import type { RiskTier } from "./task-router.ts";
import type { TraceSpan } from "./task-trace.ts";

const R0_TOOLS = new Set([
  "honey_query_capabilities",
  "honey_search_doc_chunks",
  "honey_list_capability_scripts",
  "honey_list_software",
  "honey_get_active_region_lock",
  "honey_replay_status",
  "honey_get_replay_run",
  "fixed_reconcile",
  "get_state",
]);

const R1_TOOLS = new Set([
  "read",
  "grep",
  "find",
  "ls",
  "honey_inspect_region_uia",
  "honey_capture_region_preview",
]);

const R3_TOOLS = new Set([
  "honey_execute_guarded_action",
  "honey_dispatch_capability_script",
  "honey_replay_workflow",
]);

const DESTRUCTIVE_SHELL_RE =
  /(?:\brm\s+-[a-z]*r[a-z]*f\b|\bdel\s+\/[fsq]|\brmdir\s+\/s|\bformat\s+[a-z]:|\bgit\s+push\s+(?:--force|-f)\b|\bgit\s+reset\s+--hard\b|\bdrop\s+(?:table|database)\b|\btruncate\s+table\b|\bremove-item\b.*-recurse|\bkill\s+-9\b)/i;

export interface RiskClassification {
  tier: RiskTier;
  reason: string;
}

/** Classifies a tool invocation into risk tiers R0..R3. */
export function classifyToolRisk(
  toolName: string,
  input: Record<string, unknown> = {},
): RiskClassification {
  const name = toolName.trim();
  if (R0_TOOLS.has(name)) return { tier: "R0", reason: "fixed_read_query" };
  if (R1_TOOLS.has(name)) return { tier: "R1", reason: "bounded_read_only" };
  if (name === "bash" || name === "powershell") {
    const command = typeof input.command === "string" ? input.command : "";
    if (DESTRUCTIVE_SHELL_RE.test(command)) {
      return { tier: "R3", reason: "destructive_shell_command" };
    }
    return { tier: "R2", reason: "scoped_shell_command" };
  }
  if (R3_TOOLS.has(name)) return { tier: "R3", reason: "irreversible_or_external_action" };
  if (name === "write" || name === "edit" || name === "honey_update_workflow_step" || name === "honey_fetch_web_doc_via_adapter") {
    return { tier: "R2", reason: "target_scoped_mutation" };
  }
  return { tier: "R1", reason: "default_bounded_read" };
}

export interface RiskEnforcementContext {
  tier: RiskTier;
  toolName: string;
  target?: string;
  targetAuthorized?: boolean;
  unattended?: boolean;
  sessionId: string;
  confirmR3?: (summary: string) => Promise<boolean>;
  onApprovalSpan?: (span: TraceSpan) => void;
}

export interface RiskEnforcementResult {
  allowed: boolean;
  tier: RiskTier;
  reason?: string;
}

/**
 * Enforces R0-R3 policy. R3 always requires a fresh per-action human confirmation
 * and is unconditionally blocked in unattended mode.
 */
export async function enforceRiskPolicy(
  ctx: RiskEnforcementContext,
): Promise<RiskEnforcementResult> {
  const at = Date.now();
  const record = (result: TraceSpan["result"], reason?: string) => {
    ctx.onApprovalSpan?.({
      sessionId: ctx.sessionId,
      kind: "approval",
      name: ctx.toolName,
      at,
      durationMs: Math.max(0, Date.now() - at),
      result,
      branchReason: `risk_${ctx.tier}`,
      ...(reason ? { reason } : {}),
      meta: { tier: ctx.tier, target: ctx.target ?? null, toolName: ctx.toolName },
    });
  };

  if (ctx.tier === "R0" || ctx.tier === "R1") {
    return { allowed: true, tier: ctx.tier };
  }

  if (ctx.tier === "R2") {
    if (ctx.targetAuthorized === false) {
      const reason = "[RiskPolicy] R2 target authorization required.";
      record("blocked", reason);
      return { allowed: false, tier: "R2", reason };
    }
    if (ctx.targetAuthorized === undefined) {
      const reason = "[RiskPolicy] R2 target authorization required.";
      record("blocked", reason);
      return { allowed: false, tier: "R2", reason };
    }
    record("ok", "target_authorized");
    return { allowed: true, tier: "R2" };
  }

  // R3: irreversible / external action
  if (ctx.unattended === true) {
    const reason = "[RiskPolicy] R3 irreversible action forbidden in unattended mode.";
    record("blocked", reason);
    return { allowed: false, tier: "R3", reason };
  }
  if (!ctx.confirmR3) {
    const reason = "[RiskPolicy] R3 human confirmation required.";
    record("blocked", reason);
    return { allowed: false, tier: "R3", reason };
  }
  const summary = `Confirm R3 action: ${ctx.toolName}${ctx.target ? ` on ${ctx.target}` : ""}`;
  const approved = await ctx.confirmR3(summary);
  if (!approved) {
    const reason = "[RiskPolicy] R3 human confirmation declined.";
    record("blocked", reason);
    return { allowed: false, tier: "R3", reason };
  }
  record("ok", "human_confirmed");
  return { allowed: true, tier: "R3" };
}
