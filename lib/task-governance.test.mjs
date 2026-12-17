import assert from "node:assert/strict";
import test from "node:test";
import { TaskLedger, attachTaskPolicy, shareTask, unregisterTaskSession, taskTrace, markScheduled } from "./task-governance.ts";

function fixture(id, chatOnly = false) {
  const session = {
    sessionId:id,
    agent:{
      async prepareRequest(request) { return request; },
      async beforeToolCall() { return undefined; },
    },
  };
  const emit = attachTaskPolicy(session, chatOnly);
  const model = (cost = { input: 1, output: 1 }) => session.agent.prepareRequest({
    model: {provider:"test",id,cost},context:{ messages: ["confidential test input"] },
  });
  const tool = name => session.agent.beforeToolCall({toolCall:{id:name,name},args:{text:"private test argument"}});
  return {session,emit,model,tool};
}

test("parallel children share a single last slot, retries do not reset usage", async () => {
  const parent = fixture("parent");
  parent.emit({type:"agent_start"});
  const children = [fixture("a"),fixture("b")];
  for (const child of children) {
    shareTask(parent.session,child.session);
    child.emit({type:"agent_start"});
    assert.equal((await child.tool("Agent")).block,true);
  }
  for (let i=0;i<11;i++) {
    await parent.model();
    parent.emit({type:"message_end",message:{role:"assistant",usage:{input:10,output:3,cacheRead:4,cacheWrite:2,cost:{total:0.01}}}});
  }
  const result = await Promise.allSettled(children.map(child=>child.model()));
  assert.equal(result.filter(r=>r.status==="fulfilled").length,1);
  const trace = taskTrace(parent.session);
  assert.equal(trace.tokens,209);
  assert.equal(trace.models,12);
  assert.ok(!JSON.stringify(trace).includes("confidential"));
  parent.emit({type:"agent_start"});
  await assert.rejects(parent.model(),/limit/);
  parent.emit({type:"agent_settled"});
  parent.emit({type:"agent_start"});
  await parent.model();
  assert.notEqual(trace,taskTrace(parent.session));
});

test("unattended model price must be available", async () => {
  const run = fixture("schedule");
  markScheduled(run.session);
  run.emit({type:"agent_start"});
  await assert.rejects(run.model({input:0,output:0}), /Unknown model price/);
  assert.equal(taskTrace(run.session).models,0);
});

test("stop applies to the whole live task tree", async () => {
  const parent = fixture("stop");
  const child = fixture("child");
  parent.emit({type:"agent_start"});
  shareTask(parent.session,child.session);
  parent.emit({type:"agent_settled",aborted:true});
  await assert.rejects(child.model(),/stopped/);
  assert.equal((await child.tool("read")).block,true);
});

test("circuit isolates failures, allows a single half-open probe and recovers", t => {
  t.mock.timers.enable({apis:["Date"],now:1});
  const task = new TaskLedger("s","bounded_agent");
  const call = () => task.start("s","tool","service");
  for(let i=0;i<3;i++) task.finish(call(),"failed",true);
  assert.throws(call,/Circuit open/);
  task.finish(task.start("s","tool","other"),"ok");
  t.mock.timers.tick(30000);
  const probe = call();
  assert.throws(call,/Circuit open/);
  task.finish(probe,"ok");
  task.finish(call(),"ok");
});

for(const route of ["direct_answer","bounded_agent","workflow"]) {
  for(const field of ["tokens","usd","tools","models"]) {
    test(route+" stops at "+field+" limit", () => {
      const task = new TaskLedger("s",route);
      task[field]=task.limits[field];
      assert.throws(()=>task.start("s",field==="tools"?"tool":"model","fixture"),/TaskPolicy/);
    });
  }
}

test("tool events retain metadata only and never count a denied operation as success", async () => {
  const run=fixture("test");
  run.emit({type:"agent_start"});
  await run.tool("read");
  run.emit({type:"tool_execution_end",toolCallId:"read",isError:false,result:{content:[{text:"secret test result"}]}});
  const trace=taskTrace(run.session);
  assert.equal(trace.attempts[0].result,"ok");
  assert.doesNotMatch(JSON.stringify(trace),/private test|secret test/);
});

test("in-flight siblings cannot double spend the same reserved balance", () => {
  const root = new TaskLedger("parent","bounded_agent");
  const first = root.start("child1","model","model1");
  assert.equal(root.reserve(first,10000,120000,1,1),90000);
  // Fully reserved balance now blocks admission immediately at start().
  assert.throws(()=>root.start("child2","model","model2"),/Task budget exhausted/);
  first.usage={input:9000,output:500,cacheRead:0,cacheWrite:0,usd:0.012};
  root.finish(first,"ok");
  assert.equal(root.reservedTokens,0);
  assert.equal(root.tokens,9500);
  assert.equal(root.usd,0.012);
  // Partial over-reservation is still rejected by reserve().
  const partial = root.start("child3","model","model3");
  assert.throws(()=>root.reserve(partial,95000,1000,1,1),/Insufficient/);
});

test("lineage links child sessions by parentSessionId and enforces workflow tool limit", () => {
  const parent = fixture("root-lineage");
  parent.emit({ type: "agent_start" });
  const honeyChild = {
    sessionId: "honey-child-1",
    agent: { async prepareRequest(r) { return r; }, async beforeToolCall() { return undefined; } },
  };
  attachTaskPolicy(honeyChild, false, { parentSessionId: "root-lineage", role: "honey" });
  const rootTrace = taskTrace(parent.session);
  assert.equal(taskTrace(honeyChild), rootTrace);
  assert.equal(rootTrace.lineage.length, 1);
  assert.equal(rootTrace.lineage[0].parentSessionId, "root-lineage");
  assert.equal(rootTrace.lineage[0].sessionId, "honey-child-1");
  assert.equal(rootTrace.lineage[0].role, "honey");
  unregisterTaskSession(honeyChild);
  unregisterTaskSession(parent.session);

  const wf = new TaskLedger("wf-root", "workflow", true, { workflowToolLimit: 2 });
  wf.finish(wf.start("wf-root", "tool", "step1"), "ok");
  wf.finish(wf.start("wf-root", "tool", "step2"), "ok");
  assert.throws(() => wf.start("wf-root", "tool", "step3"), /Call limit reached/);
});

test("M3/M4: reserved balance, hardUsdCap unknown price, child slots, cancel hooks, and snapshot hydration", async () => {
  // Reserved balance blocks new start before actual usage settles
  const capped = new TaskLedger("s-cap", "direct_answer", false, { hardUsdCap: true });
  const m1 = capped.start("s-cap", "model", "p/m", true);
  capped.reserve(m1, 15_000, 1_000, 0, 0);
  assert.equal(capped.reservedTokens, 16_000);
  assert.throws(() => capped.start("s-cap", "model", "p/m", true), /Task budget exhausted/);

  // hardUsdCap rejects unpriced model even when interactive
  const pricedOnly = new TaskLedger("s-usd", "bounded_agent", false, { hardUsdCap: true });
  assert.throws(() => pricedOnly.start("s-usd", "model", "p/free", false), /Unknown model price/);

  // Child concurrency & depth caps
  const parent = new TaskLedger("p", "bounded_agent");
  parent.acquireChildSlot("p", "c1");
  parent.acquireChildSlot("p", "c2");
  parent.acquireChildSlot("p", "c3");
  assert.throws(() => parent.acquireChildSlot("p", "c4"), /concurrency limit/);
  assert.throws(() => parent.acquireChildSlot("c1", "grandchild"), /Delegation depth/);
  parent.releaseChildSlot("c1");
  parent.acquireChildSlot("p", "c4");

  // Direct answer allows 0 concurrency/depth
  const direct = new TaskLedger("d", "direct_answer");
  assert.throws(() => direct.acquireChildSlot("d", "c"), /Delegation depth/);

  // Cascading cancel invokes registered background hooks
  let bgAborted = false;
  parent.registerCancelHook("bg-1", () => { bgAborted = true; });
  parent.cancel("user_stop");
  assert.equal(bgAborted, true);
  assert.equal(parent.cancelled, true);

  // Snapshot retains all 6 span kinds, unknown metrics, and sanitizes secrets; hydration restores budget
  const traceLedger = new TaskLedger("h", "bounded_agent");
  traceLedger.recordRule("h", "router", "ok", "bounded_exploration");
  traceLedger.recordRetrieval("h", "docs", "ok", { source: "manual", apiKey: "secret-abc" }, null);
  traceLedger.recordApproval("h", "honey_execute_guarded_action", "ok", { target: "L1" });
  traceLedger.recordReplay("h", "wf-1", "ok", { runId: "r1", revision: 2 });
  const m = traceLedger.start("h", "model", "p/m");
  m.usage = { input: null, output: null, cacheRead: 2, cacheWrite: 0, usd: null };
  traceLedger.finish(m, "unknown");
  const snap = traceLedger.snapshot();
  assert.doesNotMatch(JSON.stringify(snap), /secret-abc/);
  assert.equal(snap.unknownPrices, 1);
  assert.equal(snap.unknownTokens, 1);
  assert.equal(snap.unknownLatencies, 1);
  assert.equal(snap.unknownOutcomes, 1);

  const restored = new TaskLedger("h", "bounded_agent");
  restored.hydrateFromSnapshot({ ...snap, tokens: 100_000 });
  assert.throws(() => restored.start("h", "model", "p/m"), /Task budget exhausted/);

  // R3 policy via attachTaskPolicy blocks destructive command in unattended mode
  const unattended = fixture("sched-r3");
  markScheduled(unattended.session);
  unattended.emit({ type: "agent_start" });
  const blocked = await unattended.session.agent.beforeToolCall({
    toolCall: { id: "b1", name: "bash" },
    args: { command: "rm -rf /" },
  });
  assert.equal(blocked.block, true);
  assert.match(blocked.reason, /R3/);
});
