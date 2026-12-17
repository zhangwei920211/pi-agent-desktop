export type TaskRoute =
  | "fixed_api"
  | "direct_answer"
  | "workflow"
  | "bounded_agent"
  | "clarify";

export type RiskTier = "R0" | "R1" | "R2" | "R3";

export interface TaskRouteInput {
  message: string;
  chatOnly?: boolean;
  unattended?: boolean;
  workflowId?: string;
  softwareId?: string;
  hasApprovedScript?: boolean;
  scriptMatchCount?: number;
  targetKnown?: boolean;
  targetApproved?: boolean;
  targetMatchCount?: number;
  allowTools?: boolean;
}

export interface TaskRouteDecision {
  route: TaskRoute;
  riskTier: RiskTier;
  reasonCode: string;
  clarifyQuestions?: string[];
  blockedReason?: string;
  matchedCommand?: string;
}

const FIXED_COMMANDS = new Set([
  "/capabilities",
  "/docs",
  "/lookup",
  "/reconcile",
  "/status",
  "/session-trace",
  "/replay-status",
]);

const REQUIRES_QUERY_COMMANDS = new Set([
  "/capabilities",
  "/docs",
  "/lookup",
]);

const HIGH_RISK_INTENT_RE =
  /(?:\b(?:delete|drop|rm|rmdir|format|reset\s+--hard|push\s+--force|transfer|pay|publish|send|click|type|hotkey|press_key|drag|execute|write|modify|patch|overwrite|wipe|kill)\b|删除|清空|格式化|转账|付款|发布|发送|执行|点击|输入|修改|覆盖|强推|重置)/i;

/** Returns true when a prompt expresses a mutating or irreversible action intent. */
export function isHighRiskIntent(text: string): boolean {
  return HIGH_RISK_INTENT_RE.test(text);
}

/**
 * Classifies a user or system request into one of the five explicit execution
 * routes (`fixed_api`, `direct_answer`, `workflow`, `bounded_agent`, `clarify`)
 * along with its risk tier and branch reason code.
 */
export function routeTask(input: TaskRouteInput): TaskRouteDecision {
  const message = (input.message ?? "").trim();
  if (!message) {
    return {
      route: "clarify",
      riskTier: "R0",
      reasonCode: "empty_input",
      clarifyQuestions: ["Please provide a task or query."],
    };
  }

  if ((input.scriptMatchCount ?? 0) > 1 || (input.targetMatchCount ?? 0) > 1) {
    const kind = (input.scriptMatchCount ?? 0) > 1 ? "approved scripts" : "target windows or assets";
    return {
      route: "clarify",
      riskTier: "R0",
      reasonCode: "ambiguous_match",
      clarifyQuestions: [`Multiple matching ${kind} found. Specify the exact target ID or path.`],
    };
  }

  const firstToken = message.split(/\s+/)[0]?.toLowerCase() ?? "";
  if (FIXED_COMMANDS.has(firstToken)) {
    const rest = message.slice(firstToken.length).trim();
    if (REQUIRES_QUERY_COMMANDS.has(firstToken)) {
      if (!rest) {
        return {
          route: "clarify",
          riskTier: "R0",
          reasonCode: "missing_required_parameter",
          matchedCommand: firstToken,
          clarifyQuestions: [`Provide a search query after ${firstToken}.`],
        };
      }
      if (!input.softwareId || input.softwareId === "ad-hoc-windows") {
        return {
          route: "clarify",
          riskTier: "R0",
          reasonCode: "missing_required_parameter",
          matchedCommand: firstToken,
          clarifyQuestions: [`Select a target software asset before running ${firstToken}.`],
        };
      }
    }
    if (firstToken === "/replay-status" && !rest) {
      return {
        route: "clarify",
        riskTier: "R0",
        reasonCode: "missing_required_parameter",
        matchedCommand: firstToken,
        clarifyQuestions: ["Provide a replay runId after /replay-status."],
      };
    }
    return {
      route: "fixed_api",
      riskTier: "R0",
      reasonCode: "fixed_command",
      matchedCommand: firstToken,
    };
  }

  if (input.hasApprovedScript && (input.scriptMatchCount ?? 1) === 1) {
    return {
      route: "fixed_api",
      riskTier: input.targetApproved ? "R2" : "R3",
      reasonCode: "approved_script",
    };
  }

  const highRisk = isHighRiskIntent(message);
  const unknownTarget =
    input.targetKnown === false ||
    (input.targetKnown !== true &&
      !input.targetApproved &&
      !input.workflowId &&
      (!input.softwareId || input.softwareId === "ad-hoc-windows"));
  if (highRisk && unknownTarget) {
    return {
      route: "clarify",
      riskTier: "R3",
      reasonCode: "unknown_high_risk_target",
      blockedReason: "Autonomous execution on an unknown high-risk target is forbidden.",
      clarifyQuestions: ["Specify and approve the exact target before executing this action."],
    };
  }

  if (input.unattended || Boolean(input.workflowId?.trim())) {
    return {
      route: "workflow",
      riskTier: input.unattended ? "R2" : "R1",
      reasonCode: input.unattended ? "scheduled_workflow" : "explicit_workflow",
    };
  }

  if (input.chatOnly === true || input.allowTools === false) {
    return {
      route: "direct_answer",
      riskTier: "R1",
      reasonCode: "chat_only",
    };
  }

  return {
    route: "bounded_agent",
    riskTier: highRisk ? "R2" : "R1",
    reasonCode: "bounded_exploration",
  };
}
