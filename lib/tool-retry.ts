export const TRANSIENT_ERROR_RE = /\b(?:429|502|503|504|ETIMEDOUT|ECONNRESET|EAI_AGAIN)\b|socket hang up/i;
export const UNKNOWN_WRITE_ERROR_RE = /\b(?:ETIMEDOUT|ECONNRESET|ABORTED|WriteOutcomeUnknown|timeout|timed out|disconnect|connection closed)\b/i;

export function isTransientError(errorOrText: unknown): boolean {
  const text = errorOrText instanceof Error ? errorOrText.message : String(errorOrText ?? "");
  return TRANSIENT_ERROR_RE.test(text);
}

export function isUnknownWriteOutcome(errorOrText: unknown): boolean {
  const text = errorOrText instanceof Error ? errorOrText.message : String(errorOrText ?? "");
  return UNKNOWN_WRITE_ERROR_RE.test(text);
}

function wait(ms: number, signal?: AbortSignal): Promise<void> {
  if (ms <= 0) return Promise.resolve();
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(signal.reason ?? new Error("Aborted"));
      return;
    }
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    const onAbort = () => {
      clearTimeout(timer);
      reject(signal?.reason ?? new Error("Aborted"));
    };
    signal?.addEventListener("abort", onAbort, { once: true });
    timer.unref?.();
  });
}

/**
 * Retries a read-only operation only on transient transport/service errors,
 * capped strictly at 2 retries (3 total attempts).
 */
export async function executeReadOnlyWithRetry<T>(
  fn: (attempt: number) => Promise<T>,
  opts?: { maxRetries?: number; baseDelayMs?: number; signal?: AbortSignal },
): Promise<{ value: T; attempts: number }> {
  const maxRetries = Math.max(0, Math.min(2, Math.floor(opts?.maxRetries ?? 2)));
  const baseDelayMs = Math.max(0, opts?.baseDelayMs ?? 10);
  let lastError: unknown;
  for (let attempt = 0; attempt <= maxRetries; attempt++) {
    if (opts?.signal?.aborted) {
      throw opts.signal.reason ?? new Error("Aborted");
    }
    try {
      const value = await fn(attempt);
      return { value, attempts: attempt + 1 };
    } catch (error) {
      lastError = error;
      if (attempt >= maxRetries || !isTransientError(error) || opts?.signal?.aborted) {
        throw error;
      }
      await wait(baseDelayMs * (attempt + 1), opts?.signal);
    }
  }
  throw lastError;
}

export type WriteState = "dispatched" | "committed" | "unknown";

export interface WriteIdempotencyRecord {
  key: string;
  target: string;
  actionDigest: string;
  state: WriteState;
  attempts: number;
  readbacks: number;
  receipt?: unknown;
  updatedAt: number;
}

export class WriteIdempotencyTracker {
  private readonly byKey = new Map<string, WriteIdempotencyRecord>();
  private readonly activeByTargetDigest = new Map<string, string>();

  private scope(target: string, actionDigest: string): string {
    return `${target}::${actionDigest}`;
  }

  begin(key: string, target: string, actionDigest: string): WriteIdempotencyRecord {
    const scopeKey = this.scope(target, actionDigest);
    const activeKey = this.activeByTargetDigest.get(scopeKey);
    if (activeKey && activeKey !== key) {
      const active = this.byKey.get(activeKey);
      if (active && (active.state === "dispatched" || active.state === "unknown")) {
        throw new Error(
          `[WriteBlindResendBlocked] Unresolved write (${active.state}) exists for target=${target} digest=${actionDigest}; readback required before retry.`,
        );
      }
    }
    const existing = this.byKey.get(key);
    if (existing) {
      existing.attempts += 1;
      existing.state = "dispatched";
      existing.updatedAt = Date.now();
      this.activeByTargetDigest.set(scopeKey, key);
      return existing;
    }
    const record: WriteIdempotencyRecord = {
      key,
      target,
      actionDigest,
      state: "dispatched",
      attempts: 1,
      readbacks: 0,
      updatedAt: Date.now(),
    };
    this.byKey.set(key, record);
    this.activeByTargetDigest.set(scopeKey, key);
    return record;
  }

  markCommitted(key: string, receipt: unknown): void {
    const record = this.byKey.get(key);
    if (!record) return;
    record.state = "committed";
    record.receipt = receipt;
    record.updatedAt = Date.now();
    this.activeByTargetDigest.delete(this.scope(record.target, record.actionDigest));
  }

  markUnknown(key: string): void {
    const record = this.byKey.get(key);
    if (!record) return;
    record.state = "unknown";
    record.updatedAt = Date.now();
  }

  recordReadback(key: string): void {
    const record = this.byKey.get(key);
    if (!record) return;
    record.readbacks += 1;
    record.updatedAt = Date.now();
  }

  get(key: string): WriteIdempotencyRecord | undefined {
    return this.byKey.get(key);
  }
}

export type WriteReadbackResult<T> =
  | { state: "committed"; receipt: T }
  | { state: "not_committed" }
  | { state: "unknown" };

/**
 * Executes a mutating tool call guarded by idempotency tracking and mandatory
 * readback on unknown outcomes. Blind resend with a new key is forbidden.
 */
export async function executeWriteWithReadbackGuard<T>(params: {
  key: string;
  target: string;
  actionDigest: string;
  tracker: WriteIdempotencyTracker;
  execute: (idempotencyKey: string) => Promise<T>;
  readback: (idempotencyKey: string) => Promise<WriteReadbackResult<T>>;
}): Promise<{ value: T; recoveredByReadback: boolean; attempts: number }> {
  const { key, target, actionDigest, tracker, execute, readback } = params;
  const existing = tracker.get(key);
  if (existing?.state === "committed") {
    return { value: existing.receipt as T, recoveredByReadback: true, attempts: existing.attempts };
  }
  const record = tracker.begin(key, target, actionDigest);
  try {
    const value = await execute(key);
    tracker.markCommitted(key, value);
    return { value, recoveredByReadback: false, attempts: record.attempts };
  } catch (error) {
    if (!isUnknownWriteOutcome(error)) {
      tracker.markUnknown(key);
      throw error;
    }
    tracker.markUnknown(key);
    tracker.recordReadback(key);
    let check: WriteReadbackResult<T>;
    try {
      check = await readback(key);
    } catch (readbackErr) {
      throw new Error(
        `[WriteOutcomeUnknown] Write outcome unknown and readback failed: ${readbackErr instanceof Error ? readbackErr.message : String(readbackErr)}`,
      );
    }
    if (check.state === "committed") {
      tracker.markCommitted(key, check.receipt);
      return { value: check.receipt, recoveredByReadback: true, attempts: record.attempts };
    }
    if (check.state === "not_committed") {
      const retryRecord = tracker.begin(key, target, actionDigest);
      const retryValue = await execute(key);
      tracker.markCommitted(key, retryValue);
      return { value: retryValue, recoveredByReadback: false, attempts: retryRecord.attempts };
    }
    throw new Error(`[WriteOutcomeUnknown] Readback remained unknown for key=${key}; refusing blind resend.`);
  }
}
