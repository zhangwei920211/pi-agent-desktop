import assert from "node:assert/strict";
import test from "node:test";
import {
  clearSessionToolCalls,
  enqueueToolCall,
  listPendingToolCalls,
  resolveToolCall,
} from "./honey-tool-bridge-server.ts";

test("enqueueToolCall rejects blank sessionId, blank toolName, and pre-aborted signals", async () => {
  await assert.rejects(
    enqueueToolCall("   ", "honey_click", {}),
    /non-empty sessionId/,
  );
  await assert.rejects(
    enqueueToolCall("sess-invalid", "  ", {}),
    /non-empty toolName/,
  );
  const controller = new AbortController();
  controller.abort();
  await assert.rejects(
    enqueueToolCall("sess-invalid", "honey_click", {}, controller.signal),
    /aborted before dispatch/,
  );
});

test("listPendingToolCalls honors claim flag so writes are never redelivered", async () => {
  const sessionId = "sess-bridge-claim";
  const pendingPromise = enqueueToolCall(sessionId, "honey_click", { x: 1, y: 2 });

  const peeked = listPendingToolCalls(sessionId, false);
  assert.equal(peeked.length, 1);
  assert.equal(peeked[0].toolName, "honey_click");

  const claimed = listPendingToolCalls(sessionId, true);
  assert.equal(claimed.length, 1);
  assert.equal(claimed[0].callId, peeked[0].callId);

  assert.deepEqual(listPendingToolCalls(sessionId, true), []);

  assert.equal(resolveToolCall(claimed[0].callId, { ok: true, result: { clicked: true } }), true);
  assert.equal(resolveToolCall(claimed[0].callId, { ok: true, result: { clicked: false } }), false);
  assert.deepEqual(await pendingPromise, { clicked: true });
});

test("resolveToolCall rejects failed outcomes with fallback message and trims ids", async () => {
  const sessionId = "sess-bridge-fail";
  const p = enqueueToolCall(sessionId, "honey_type", { text: "hi" });
  const [call] = listPendingToolCalls(sessionId, true);
  assert.equal(resolveToolCall(`  ${call.callId}  `, { ok: false, error: "  " }), true);
  await assert.rejects(p, /Honey tool call "honey_type" failed\./);
});

test("clearSessionToolCalls rejects all queued calls and tolerates blank or unknown sessions", async () => {
  assert.equal(clearSessionToolCalls("   "), 0);
  assert.equal(clearSessionToolCalls("sess-bridge-missing"), 0);

  const sessionId = "sess-bridge-clear";
  const p1 = enqueueToolCall(sessionId, "honey_click", {});
  const p2 = enqueueToolCall(sessionId, "honey_hotkey", {});
  const cleared = clearSessionToolCalls(sessionId, "session disposed");
  assert.equal(cleared, 2);
  await assert.rejects(p1, /session disposed/);
  await assert.rejects(p2, /session disposed/);
  assert.deepEqual(listPendingToolCalls(sessionId), []);
});

test("enqueueToolCall enforces timeoutMs and abort signal via options object", async () => {
  const sessionId = "sess-bridge-timeout";
  const timedOut = enqueueToolCall(sessionId, "honey_wait", {}, { timeoutMs: 25 });
  await assert.rejects(timedOut, /timed out after 25ms/);

  const controller = new AbortController();
  const aborted = enqueueToolCall(
    sessionId,
    "honey_scroll",
    {},
    { signal: controller.signal, timeoutMs: 5_000 },
  );
  controller.abort();
  await assert.rejects(aborted, /was aborted\./);
  assert.deepEqual(listPendingToolCalls(sessionId), []);
});

test("a claimed script rejects another write sharing its task", async () => {
  const sessionId = "sess-script-owner";
  const script = enqueueToolCall(sessionId, "honey_dispatch_capability_script", { taskId: "task-1" });
  const action = enqueueToolCall(sessionId, "honey_execute_guarded_action", { taskId: "task-1" });
  const claimed = listPendingToolCalls(sessionId, true);
  assert.equal(claimed.length, 1);
  assert.equal(claimed[0].toolName, "honey_dispatch_capability_script");
  await assert.rejects(action, /owns this request/);
  resolveToolCall(claimed[0].callId, { ok: true, result: { matched: true } });
  assert.deepEqual(await script, { matched: true });
});

test("script and action stay exclusive without a taskId, as the real tool schemas send", async () => {
  const sessionId = "sess-owner-no-task";
  const script = enqueueToolCall(sessionId, "honey_dispatch_capability_script", { softwareId: "acad", featurePathOrIntent: "line" });
  const action = enqueueToolCall(sessionId, "honey_execute_guarded_action", { lockId: "l1", action: { kind: "click" } });
  const read = enqueueToolCall(sessionId, "honey_query_capabilities", { softwareId: "acad" });
  const claimed = listPendingToolCalls(sessionId, true);
  assert.deepEqual(claimed.map((c) => c.toolName), ["honey_dispatch_capability_script", "honey_query_capabilities"]);
  await assert.rejects(action, /owns this request/);

  // A write queued while the script is still in flight is rejected too.
  const late = enqueueToolCall(sessionId, "honey_execute_guarded_action", { lockId: "l1", action: { kind: "click" } });
  assert.deepEqual(listPendingToolCalls(sessionId, true), []);
  await assert.rejects(late, /owns this request/);

  resolveToolCall(claimed[0].callId, { ok: true, result: { matched: true } });
  resolveToolCall(claimed[1].callId, { ok: true, result: [] });
  assert.deepEqual(await script, { matched: true });
  assert.deepEqual(await read, []);

  // Once the owner settles, a new write is delivered.
  const next = enqueueToolCall(sessionId, "honey_execute_guarded_action", { lockId: "l1", action: { kind: "click" } });
  const [nextCall] = listPendingToolCalls(sessionId, true);
  assert.equal(nextCall.toolName, "honey_execute_guarded_action");
  resolveToolCall(nextCall.callId, { ok: true, result: { ok: 1 } });
  assert.deepEqual(await next, { ok: 1 });
});
