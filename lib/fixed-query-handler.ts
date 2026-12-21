import { routeTask } from "./task-router";
import { taskTraceById } from "./task-governance";

export interface FixedQueryResult {
  handled: boolean;
  route: "fixed_api" | "clarify";
  reasonCode: string;
  usedLlm: false;
  text: string;
  data?: unknown;
}

/**
 * Handles deterministic chat-level fixed queries (`/status`, `/session-trace`,
 * `/reconcile`, `/replay-status`) without invoking any LLM.
 */
export async function tryHandleFixedQuery(
  sessionId: string | undefined,
  message: unknown,
  context?: {
    softwareId?: string;
    reconcile?: (args: string) => Promise<{ status: string; summary: string; [key: string]: unknown }>;
    getReplayStatus?: (runId: string) => Promise<unknown>;
  },
): Promise<FixedQueryResult | null> {
  if (typeof message !== "string") return null;
  const trimmed = message.trim();
  const cmd = trimmed.split(/\s+/)[0]?.toLowerCase() ?? "";
  if (cmd !== "/status" && cmd !== "/session-trace" && cmd !== "/reconcile" && cmd !== "/replay-status") {
    return null;
  }

  const decision = routeTask({ message: trimmed, softwareId: context?.softwareId });
  if (decision.route === "clarify") {
    return {
      handled: true,
      route: "clarify",
      reasonCode: decision.reasonCode,
      usedLlm: false,
      text: decision.clarifyQuestions?.join(" ") || decision.blockedReason || "Clarification required.",
      data: decision,
    };
  }

  if (cmd === "/status") {
    const trace = sessionId ? taskTraceById(sessionId) : undefined;
    const data = trace
      ? {
          sessionId,
          rootTaskId: trace.rootTaskId,
          route: trace.route,
          models: trace.models,
          tools: trace.tools,
          tokens: trace.tokens,
          usd: trace.usd,
          unknownPrices: trace.unknownPrices,
          cancelled: trace.cancelled,
          lineageCount: trace.lineage.length,
        }
      : { sessionId: sessionId ?? null, activeTask: false };
    return {
      handled: true,
      route: "fixed_api",
      reasonCode: "fixed_command",
      usedLlm: false,
      text: trace
        ? `Task ${trace.rootTaskId} (${trace.route}): models=${trace.models}, tools=${trace.tools}, tokens=${trace.tokens}, cancelled=${trace.cancelled}`
        : "No active task ledger for this session.",
      data,
    };
  }

  if (cmd === "/session-trace") {
    const trace = sessionId ? taskTraceById(sessionId) : undefined;
    return {
      handled: true,
      route: "fixed_api",
      reasonCode: "fixed_command",
      usedLlm: false,
      text: trace
        ? `Trace ${trace.traceId}: ${trace.attempts.length} recorded attempt(s).`
        : "No trace available for this session.",
      data: trace ? { traceId: trace.traceId, route: trace.route, attempts: trace.attempts.length, lineage: trace.lineage } : null,
    };
  }

  const rest = trimmed.slice(cmd.length).trim();
  if (cmd === "/reconcile") {
    if (!context?.reconcile) {
      return {
        handled: true,
        route: "fixed_api",
        reasonCode: "reconcile_suspended",
        usedLlm: false,
        text: "Reconciliation suspended: no read-only reconciliation sources configured for this session.",
        data: { status: "suspended_missing_data", writesPerformed: 0, usedLlm: false },
      };
    }
    const report = await context.reconcile(rest);
    return {
      handled: true,
      route: "fixed_api",
      reasonCode: "fixed_reconcile",
      usedLlm: false,
      text: report.summary,
      data: report,
    };
  }

  if (!context?.getReplayStatus) {
    return {
      handled: true,
      route: "fixed_api",
      reasonCode: "replay_status_unavailable",
      usedLlm: false,
      text: `Replay status lookup for ${rest} is only available inside the desktop Honey runtime.`,
      data: { runId: rest, status: "unknown" },
    };
  }
  const status = await context.getReplayStatus(rest);
  return {
    handled: true,
    route: "fixed_api",
    reasonCode: "fixed_replay_status",
    usedLlm: false,
    text: `Replay ${rest}: ${typeof status === "string" ? status : JSON.stringify(status)}`,
    data: status,
  };
}
