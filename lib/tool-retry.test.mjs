import test from "node:test";
import assert from "node:assert/strict";
import {
  WriteIdempotencyTracker,
  executeReadOnlyWithRetry,
  executeWriteWithReadbackGuard,
  isTransientError,
} from "./tool-retry.ts";

test("read-only retry caps at 2 retries for transient errors and stops on permanent errors", async () => {
  assert.equal(isTransientError(new Error("HTTP 503 Service Unavailable")), true);
  assert.equal(isTransientError(new Error("permission denied")), false);

  let count = 0;
  const ok = await executeReadOnlyWithRetry(
    async () => {
      count += 1;
      if (count < 3) throw new Error("ETIMEDOUT");
      return "recovered";
    },
    { maxRetries: 5, baseDelayMs: 0 },
  );
  assert.equal(ok.value, "recovered");
  assert.equal(ok.attempts, 3);

  let permCount = 0;
  await assert.rejects(
    executeReadOnlyWithRetry(
      async () => {
        permCount += 1;
        throw new Error("InvalidInput");
      },
      { maxRetries: 2, baseDelayMs: 0 },
    ),
    /InvalidInput/,
  );
  assert.equal(permCount, 1);

  let alwaysTransient = 0;
  await assert.rejects(
    executeReadOnlyWithRetry(
      async () => {
        alwaysTransient += 1;
        throw new Error("429 Too Many Requests");
      },
      { maxRetries: 2, baseDelayMs: 0 },
    ),
    /429/,
  );
  assert.equal(alwaysTransient, 3);
});

test("write unknown outcome recovers via readback without duplicate write", async () => {
  const tracker = new WriteIdempotencyTracker();
  let writes = 0;
  let readbacks = 0;
  const res = await executeWriteWithReadbackGuard({
    key: "k1",
    target: "cad:win1",
    actionDigest: "sha256:abc",
    tracker,
    execute: async () => {
      writes += 1;
      throw new Error("ETIMEDOUT after dispatch");
    },
    readback: async () => {
      readbacks += 1;
      return { state: "committed", receipt: { ok: true, id: "r1" } };
    },
  });
  assert.equal(writes, 1);
  assert.equal(readbacks, 1);
  assert.equal(res.recoveredByReadback, true);
  assert.deepEqual(res.value, { ok: true, id: "r1" });
});

test("write unknown outcome blocks blind resend with a new key", async () => {
  const tracker = new WriteIdempotencyTracker();
  await assert.rejects(
    executeWriteWithReadbackGuard({
      key: "k1",
      target: "cad:win1",
      actionDigest: "sha256:def",
      tracker,
      execute: async () => {
        throw new Error("connection closed");
      },
      readback: async () => ({ state: "unknown" }),
    }),
    /WriteOutcomeUnknown/,
  );
  await assert.rejects(
    executeWriteWithReadbackGuard({
      key: "k2-new",
      target: "cad:win1",
      actionDigest: "sha256:def",
      tracker,
      execute: async () => "should-not-run",
      readback: async () => ({ state: "not_committed" }),
    }),
    /WriteBlindResendBlocked/,
  );
});

test("write confirmed not_committed retries once with exact same key", async () => {
  const tracker = new WriteIdempotencyTracker();
  const seenKeys = [];
  const res = await executeWriteWithReadbackGuard({
    key: "k-same",
    target: "cad:win1",
    actionDigest: "sha256:ghi",
    tracker,
    execute: async (k) => {
      seenKeys.push(k);
      if (seenKeys.length === 1) throw new Error("WriteOutcomeUnknown");
      return { ok: true };
    },
    readback: async () => ({ state: "not_committed" }),
  });
  assert.deepEqual(seenKeys, ["k-same", "k-same"]);
  assert.equal(res.recoveredByReadback, false);
  assert.equal(res.attempts, 2);
});
