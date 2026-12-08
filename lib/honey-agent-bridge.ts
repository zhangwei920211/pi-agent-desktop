import type {
  ActiveRegionLock,
  CapabilitySearchHit,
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

export interface HoneyBridgeInvoker {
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
}

export interface AgentCandidateStep {
  summaryTitle: string;
  capabilityNodeId: string | null;
  actionKind: WorkflowActionKind;
  actionPayloadJson: string;
  confirmRequired: boolean;
}

const DATA_IMAGE_BASE64_RE = /data:image\/[^;\s]+;base64,/i;
const RAW_BASE64_BLOB_RE = /(?:^|[^A-Za-z0-9+/=])([A-Za-z0-9+/]{512,}={0,2})(?:$|[^A-Za-z0-9+/=])/;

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
    async honeyExecuteGuardedAction(request) {
      const mod = await import("./honey-bindings");
      return mod.commands.honeyExecuteGuardedAction(request);
    },
    async honeyQueryCapabilities(softwareId, query, parentId, limit) {
      const mod = await import("./honey-bindings");
      return mod.commands.honeyQueryCapabilities(softwareId, query, parentId, limit);
    },
    async honeyInspectRegionUia(lockId) {
      const mod = await import("./honey-bindings");
      return mod.commands.honeyInspectRegionUia(lockId);
    },
    async honeyFetchWebDocViaAdapter(input) {
      const mod = await import("./honey-bindings");
      return mod.commands.honeyFetchWebDocViaAdapter(input);
    },
    async honeyGetActiveRegionLock() {
      const mod = await import("./honey-bindings");
      return mod.commands.honeyGetActiveRegionLock();
    },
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

/** Routes every Agent desktop mutation strictly through M2 `honey_execute_guarded_action`. */
export async function dispatchGuardedAgentAction(
  invoker: HoneyBridgeInvoker,
  request: GuardedActionRequest,
): Promise<GuardedActionReceipt> {
  if (!request.lockId || request.lockId.trim().length === 0) {
    throw new Error("[OutOfRegion] Guarded Agent action requires a non-empty lockId.");
  }
  assertNoBase64Payload(request, "guardedActionRequest");
  const receipt = unwrapBridgeResult(await invoker.honeyExecuteGuardedAction(request));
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
  const clickableElements = input.uiaElements.filter((el) => el.clickable);
  const matchedEl =
    clickableElements.find(
      (el) =>
        normalizedGoal.length > 0 &&
        (el.name.toLowerCase().includes(normalizedGoal) ||
          (el.automationId ?? "").toLowerCase().includes(normalizedGoal)),
    ) ?? clickableElements[0];

  if (!matchedEl) {
    return null;
  }

  const cap = hits[0]?.node ?? null;
  return {
    summaryTitle: cap
      ? `执行【${cap.name}】`
      : `点击【${matchedEl.name || matchedEl.role}】`,
    capabilityNodeId: cap?.id ?? null,
    actionKind: "click",
    actionPayloadJson: JSON.stringify({
      uiaToken: matchedEl.elementToken,
      uiaName: matchedEl.name,
      uiaAutomationId: matchedEl.automationId,
      x: matchedEl.bounds.x + Math.floor(matchedEl.bounds.width / 2),
      y: matchedEl.bounds.y + Math.floor(matchedEl.bounds.height / 2),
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
  const replacement =
    elements.find(
      (el) =>
        el.clickable &&
        el.name.trim().length > 0 &&
        titleHint.includes(el.name.trim().toLowerCase()),
    ) ?? elements.find((el) => el.clickable);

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
    confirmRequired: null,
  };
}
