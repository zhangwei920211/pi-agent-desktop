import { randomUUID } from "node:crypto";

export const DEFAULT_HONEY_TOOL_BRIDGE_TIMEOUT_MS = 60_000;

export interface PendingHoneyToolCall {
  callId: string;
  sessionId: string;
  toolName: string;
  args: unknown;
  createdAtMs: number;
}

export interface HoneyToolCallOutcome {
  ok: boolean;
  result?: unknown;
  error?: string;
}

export interface EnqueueToolCallOptions {
  signal?: AbortSignal;
  timeoutMs?: number;
}

interface InternalToolCallEntry {
  claimed?: boolean;
  owner?: boolean;
  pending: PendingHoneyToolCall;
  resolve: (value: unknown) => void;
  reject: (reason: Error) => void;
  timer: ReturnType<typeof setTimeout>;
  cleanupSignal: () => void;
}

interface HoneyToolBridgeStore {
  byCallId: Map<string, InternalToolCallEntry>;
  bySession: Map<string, Set<string>>;
}

const TOOL_BRIDGE_STORE_KEY = Symbol.for("honey.toolBridge");

function getToolBridgeStore(): HoneyToolBridgeStore {
  const globalStore = globalThis as Record<symbol, HoneyToolBridgeStore | undefined>;
  let store = globalStore[TOOL_BRIDGE_STORE_KEY];
  if (!store) {
    store = {
      byCallId: new Map<string, InternalToolCallEntry>(),
      bySession: new Map<string, Set<string>>(),
    };
    globalStore[TOOL_BRIDGE_STORE_KEY] = store;
  }
  return store;
}

function removeEntry(store: HoneyToolBridgeStore, callId: string): InternalToolCallEntry | undefined {
  const entry = store.byCallId.get(callId);
  if (!entry) return undefined;
  store.byCallId.delete(callId);
  const sessionCalls = store.bySession.get(entry.pending.sessionId);
  if (sessionCalls) {
    sessionCalls.delete(callId);
    if (sessionCalls.size === 0) {
      store.bySession.delete(entry.pending.sessionId);
    }
  }
  clearTimeout(entry.timer);
  entry.cleanupSignal();
  return entry;
}

export function enqueueToolCall(
  sessionId: string,
  toolName: string,
  args: unknown,
  signalOrOptions?: AbortSignal | EnqueueToolCallOptions,
  timeoutMsArg?: number,
): Promise<unknown> {
  const trimmedSessionId = sessionId.trim();
  const trimmedToolName = toolName.trim();
  if (!trimmedSessionId) {
    return Promise.reject(new Error("[InvalidInput] Honey tool-bridge requires a non-empty sessionId."));
  }
  if (!trimmedToolName) {
    return Promise.reject(new Error("[InvalidInput] Honey tool-bridge requires a non-empty toolName."));
  }

  let signal: AbortSignal | undefined;
  let timeoutMs = timeoutMsArg;
  if (signalOrOptions && typeof signalOrOptions === "object" && "aborted" in signalOrOptions) {
    signal = signalOrOptions as AbortSignal;
  } else if (signalOrOptions && typeof signalOrOptions === "object") {
    signal = signalOrOptions.signal;
    timeoutMs = timeoutMs ?? signalOrOptions.timeoutMs;
  }

  if (signal?.aborted) {
    return Promise.reject(new Error(`Honey tool call "${trimmedToolName}" was aborted before dispatch.`));
  }

  const effectiveTimeoutMs =
    typeof timeoutMs === "number" && Number.isFinite(timeoutMs) && timeoutMs > 0
      ? timeoutMs
      : DEFAULT_HONEY_TOOL_BRIDGE_TIMEOUT_MS;

  const store = getToolBridgeStore();
  const callId = randomUUID();

  return new Promise<unknown>((resolve, reject) => {
    const onAbort = () => {
      const removed = removeEntry(store, callId);
      if (removed) {
        removed.reject(new Error(`Honey tool call "${trimmedToolName}" was aborted.`));
      }
    };

    const timer = setTimeout(() => {
      const removed = removeEntry(store, callId);
      if (removed) {
        removed.reject(
          new Error(`Honey tool call "${trimmedToolName}" timed out after ${effectiveTimeoutMs}ms.`),
        );
      }
    }, effectiveTimeoutMs);
    timer.unref?.();

    if (signal) {
      signal.addEventListener("abort", onAbort, { once: true });
    }

    const entry: InternalToolCallEntry = {
      pending: {
        callId,
        sessionId: trimmedSessionId,
        toolName: trimmedToolName,
        args,
        createdAtMs: Date.now(),
      },
      resolve,
      reject,
      timer,
      cleanupSignal: () => {
        if (signal) {
          signal.removeEventListener("abort", onAbort);
        }
      },
    };

    store.byCallId.set(callId, entry);
    let sessionCalls = store.bySession.get(trimmedSessionId);
    if (!sessionCalls) {
      sessionCalls = new Set<string>();
      store.bySession.set(trimmedSessionId, sessionCalls);
    }
    sessionCalls.add(callId);
  });
}

export function listPendingToolCalls(sessionId: string, claim = false): PendingHoneyToolCall[] {
  const trimmedSessionId = sessionId.trim();
  if (!trimmedSessionId) return [];
  const store = getToolBridgeStore();
  const callIds = store.bySession.get(trimmedSessionId);
  if (!callIds || callIds.size === 0) return [];
  const pending: PendingHoneyToolCall[] = [];
  for (const callId of [...callIds]) {
    const entry = store.byCallId.get(callId);
    if (!entry || entry.claimed) continue;
    if (claim && actionOf(entry)) {
      // One execution owner per session: a script or action in flight rejects every other write.
      if (hasExecutionOwner(store, callIds)) {
        entry.reject(new Error("[AdapterDenied] Script dispatch already owns this request."));
        removeEntry(store, callId);
        continue;
      }
      entry.owner = true;
    }
    // Multiple webviews can observe one session. Never redeliver a dispatched write.
    if (claim) entry.claimed = true;
    pending.push({ ...entry.pending });
  }
  return pending;
}

export function resolveToolCall(callId: string, outcome: HoneyToolCallOutcome): boolean {
  const trimmedCallId = callId.trim();
  if (!trimmedCallId) return false;
  const store = getToolBridgeStore();
  const entry = removeEntry(store, trimmedCallId);
  if (!entry) return false;

  if (outcome.ok) {
    entry.resolve(outcome.result);
  } else {
    const message = outcome.error?.trim() || `Honey tool call "${entry.pending.toolName}" failed.`;
    entry.reject(new Error(message));
  }
  return true;
}

export function clearSessionToolCalls(
  sessionId: string,
  reason = "Session closed before Honey tool call completed.",
): number {
  const trimmedSessionId = sessionId.trim();
  if (!trimmedSessionId) return 0;
  const store = getToolBridgeStore();
  const callIds = store.bySession.get(trimmedSessionId);
  if (!callIds || callIds.size === 0) return 0;

  let cleared = 0;
  for (const callId of [...callIds]) {
    const entry = removeEntry(store, callId);
    if (entry) {
      cleared += 1;
      entry.reject(new Error(reason));
    }
  }
  return cleared;
}

function actionOf(entry: InternalToolCallEntry) {
  return entry.pending.toolName === "honey_dispatch_capability_script" ||
    entry.pending.toolName === "honey_execute_guarded_action";
}

function hasExecutionOwner(store: HoneyToolBridgeStore, callIds: Set<string>) {
  for (const id of callIds) {
    const entry = store.byCallId.get(id);
    if (entry?.owner && actionOf(entry)) return true;
  }
  return false;
}
