import assert from "node:assert/strict";
import test from "node:test";
import { createJiti } from "jiti";

const jiti = createJiti(import.meta.url);
const { isMcpTool, isReadOnlySelection, createReadOnlyMcpPolicyExtension, createSubagentMcpPolicyExtension } = await jiti.import("./mcp-read-only-policy.ts");

test("a pinned selection is read-only when it names tools and none can write or run commands", () => {
  assert.equal(isReadOnlySelection(["read", "grep", "find", "ls"]), true);
  assert.equal(isReadOnlySelection(["read"]), true);
  // No pin follows pi's configured tools, and an empty pin is Chat only, which loads no MCP.
  assert.equal(isReadOnlySelection(undefined), false);
  assert.equal(isReadOnlySelection([]), false);
  for (const writer of ["bash", "powershell", "edit", "write"]) {
    assert.equal(isReadOnlySelection(["read", writer]), false, writer);
  }
});

test("MCP tools are the MCP extension's and any named mcp__", () => {
  const source = (path) => ({ path, source: "builtin", scope: "user", origin: "top-level" });
  assert.equal(isMcpTool({ name: "read_mcp_resource", sourceInfo: source("builtin:mcp") }), true);
  assert.equal(isMcpTool({ name: "mcp__docs__search", sourceInfo: source("/ext/other-mcp.ts") }), true);
  assert.equal(isMcpTool({ name: "web_search", sourceInfo: source("/ext/search.ts") }), false);
  assert.equal(isMcpTool({ name: "codemode", sourceInfo: source("builtin:codemode") }), false);
});

test("Honey mutation policy also checks nested calls and subagent scope", () => {
  const getGuard = extension => {
    let guard;
    extension.factory({ on: (_, fn) => { guard = fn; }, getAllTools: () => [] });
    return guard;
  };
  const main = getGuard(createReadOnlyMcpPolicyExtension());
  const child = getGuard(createSubagentMcpPolicyExtension(() => ({ tools: ["read"] })));
  const pin = tools => ({sessionManager:{getEntries:()=>[
    {type:"custom",customType:"pi-web:tool-selection",data:{version:1,tools}},
  ]}});
  for (const toolName of ["honey_execute_guarded_action","honey_dispatch_capability_script","honey_fetch_web_doc_via_adapter"]) {
    const event = {toolName,parentToolCallId:"nested"};
    assert.equal(main(event,pin(["read"])).block,true);
    assert.equal(main(event,pin(["write"])),undefined);
    assert.equal(child(event).block,true);
  }
});
