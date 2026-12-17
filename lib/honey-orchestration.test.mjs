import test from "node:test";
import assert from "node:assert/strict";
import { runAgentImpulseTask, runAgentDeepPlanStep } from "./honey-agent-bridge.ts";

const ok = data => ({status:"ok",data});
const node = {node:{softwareId:"app",id:"n1",name:"Open"}};
const doc = {softwareId:"app",chunkId:"d1",sourceFile:"manual",content:"Open a file."};

function fixture(overrides = {}) {
  const effects = [];
  const invoker = {
    honeyQueryCapabilities: async () => ok([node,node]),
    honeySearchDocChunks: async () => ok([doc,doc]),
    honeyDispatchCapabilityScript: async () => { effects.push("script"); return ok({matched:false,status:"no_match"}); },
    honeyExecuteGuardedAction: async () => { effects.push("action"); throw Error("unexpected action"); },
    ...overrides,
  };
  const run = (task, options = {}) => runAgentImpulseTask(invoker,{
    task,softwareId:"app",model:null,cwd:".",...options,
    fetchImpl:options.fetchImpl ?? (async () => {effects.push("model"); throw Error("unexpected model");}),
  });
  return {effects,run};
}

for (const [command,count] of [["/capabilities",1],["/docs",1],["/lookup",2],["/LOOKUP",2]]) {
  test("fixed read "+command, async () => {
    const {run,effects}=fixture();
    const result=await run("  "+command+"  Open  ");
    assert.deepEqual(effects,[]);
    assert.equal(result.usedLlm,false);
    assert.equal(result.toolCallsExecuted,count);
    assert.equal(result.agentSummary.split("\n").length,count);
  });
}
for (const [status,expected,receipt] of [
  ["verified_dry_run","validated_only","dry"],["replay_started","running","run1"],
  ["replay_started",null,""],["unrecognized",null,"other"],
]) {
  test("approved script "+status+" "+receipt, async () => {
    const {run,effects}=fixture({honeyDispatchCapabilityScript:async()=>ok({matched:true,status,receipt})});
    if (!expected) await assert.rejects(run("Open"),/Invalid script status/);
    else {
      const r=await run("Open");
      assert.equal(r.summaryKind,expected);
      assert.equal(r.replayRunId,expected==="running"?"run1":undefined);
    }
    assert.deepEqual(effects,[]);
  });
}

for (const [name,overrides] of [
  ["missing document",{honeySearchDocChunks:async()=>ok([])}],
  ["missing node",{honeyQueryCapabilities:async()=>ok([])}],
  ["wrong software",{honeyQueryCapabilities:async()=>ok([{node:{...node.node,softwareId:"other"}}])}],
  ["unattributed document",{honeySearchDocChunks:async()=>ok([{...doc,sourceFile:""}])}],
  ["stale document",{honeySearchDocChunks:async()=>ok([{...doc,softwareId:"other"}])}],
]) {
  test("combined lookup rejects "+name,async()=>{
    const {run,effects}=fixture(overrides);
    await assert.rejects(run("/lookup Open"),/evidence/);
    assert.deepEqual(effects,[]);
  });
}

for (const [task,softwareId] of [["/lookup","app"],["/docs","app"],["/capabilities","app"],["/lookup Open","ad-hoc-windows"],["/docs Open",""]]) {
  test("incomplete query "+task+" "+softwareId,async()=>{
    const {run,effects}=fixture();
    await assert.rejects(run(task,{softwareId}),/InvalidInput/);
    assert.deepEqual(effects,[]);
  });
}

const end={type:"agent_end"};
const assistant=text=>({type:"message_end",message:{role:"assistant",content:[{type:"text",text}]}});
function fakeSession(events, call) {
  let posted;
  const response = new Promise(resolve => {posted=resolve;});
  let delivered=false;
  return async (url,options) => {
    if (url==="/api/agent/new") return Response.json({success:true,sessionId:"s"});
    if (url.endsWith("/events")) {
      if(call) await response;
      return new Response(events.map(e=>"data: "+JSON.stringify(e)+"\n\n").join(""));
    }
    if (options.method==="POST") {
      posted();
      return Response.json({ok:true});
    }
    const calls=call&&!delivered?[call]:[];
    delivered=true;
    return Response.json({calls});
  };
}

for(const kind of ["click","type_text","hotkey","invoke_element","press_key","drag"]) {
  test("approval denied before "+kind,async()=>{
    let approvals=0;
    const {run,effects}=fixture({approveOperation:async()=>{approvals++;return false;}});
    const call={callId:"x",sessionId:"s",toolName:"honey_execute_guarded_action",args:{action:{kind},lockId:"L"}};
    await assert.rejects(run("test",{softwareId:"ad-hoc-windows",model:undefined,lockId:"L",
      fetchImpl:fakeSession([assistant("done"),end],call)}),/declined/);
    assert.equal(approvals,1);
    assert.deepEqual(effects,[]);
  });
}

for (const [name,events] of [
  ["empty",[]],["disconnected",[assistant("done")]],["terminal only",[end]],
  ["invalid", [assistant('{"actionKind":"unknown","summaryTitle":"bad"}'),end]],
  ["missing coordinates",[assistant('{"actionKind":"click","summaryTitle":"bad"}'),end]],
  ["aborted",[{type:"message_end",message:{role:"assistant",stopReason:"aborted"}},end]],
]) {
  test("planner stops on "+name,async()=>{
    await assert.rejects(runAgentDeepPlanStep({}, {
      goal:"Open",softwareId:"app",uiaElements:[],fetchImpl:fakeSession(events),
    }),/unknown|Invalid|Model turn failed/);
  });
}

test("ambiguous script stops with zero LLM calls", async () => {
  const { run, effects } = fixture({
    honeyDispatchCapabilityScript: async () => ok({
      matched: false,
      status: "ambiguous",
      usedLlm: false,
      receipt: JSON.stringify({ candidates: ["s1", "s2"] }),
    }),
  });
  const result = await run("Open");
  assert.equal(result.summaryKind, "clarify");
  assert.equal(result.usedLlm, false);
  assert.equal(result.toolCallsExecuted, 1);
  assert.deepEqual(effects, []);
});

test("unknown high-risk target blocks autonomous execution with zero LLM calls", async () => {
  const { run, effects } = fixture();
  const result = await run("Delete all records", { softwareId: "ad-hoc-windows" });
  assert.equal(result.summaryKind, "clarify");
  assert.equal(result.usedLlm, false);
  assert.equal(result.toolCallsExecuted, 0);
  assert.deepEqual(effects, []);
});

test("/reconcile returns suspended_missing_data with zero LLM calls", async () => {
  const { run, effects } = fixture();
  const result = await run("/reconcile");
  assert.equal(result.summaryKind, "paused");
  assert.equal(result.usedLlm, false);
  assert.match(result.agentSummary ?? "", /suspended_missing_data/);
  assert.deepEqual(effects, []);
});
