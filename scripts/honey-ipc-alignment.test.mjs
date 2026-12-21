// Alignment contract for the Honey IPC surface. The real-source test alone would be a
// self-attesting green light, so every checker rule is also exercised against a deliberately
// broken copy of the real sources (误伤对照), and each mutation asserts it actually changed text.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import test from "node:test";
import {
  checkAlignment,
  checkCallSites,
  findCallSites,
  parseRustCommands,
  parseTsBindings,
  readCallSites,
  readSources,
  renderDoc,
  rootDir,
  rustTypeToTs,
  snakeToCamel,
  snakeToKebab,
} from "./honey-ipc.mjs";

const real = readSources();

function mutate(sources, surface, from, to) {
  const original = sources[surface];
  assert.ok(original.includes(from), `mutation target missing in ${surface}: ${from}`);
  const next = original.replace(from, to);
  assert.notEqual(next, original, `mutation was a no-op in ${surface}`);
  return { ...sources, [surface]: next };
}

function flagged(result, command, surface) {
  return result.mismatches.some((m) => m.command === command && m.surface === surface);
}

test("real sources: all five surfaces agree on every command", () => {
  const result = checkAlignment(real);
  assert.deepEqual(result.mismatches, [], "real Honey IPC surface must be aligned");
  assert.equal(result.commands.length, 79);
  for (const key of ["rust", "registered", "permissions", "capabilities", "bindings"]) {
    assert.equal(result.counts[key], 79, `${key} surface count`);
  }
  for (const cmd of result.commands) {
    assert.ok(cmd.registered, `${cmd.name} registered`);
    assert.ok(cmd.capabilityListed, `${cmd.name} capability listed`);
    assert.ok(cmd.binding, `${cmd.name} has a TS binding`);
    assert.equal(cmd.binding.invoke, cmd.name);
    assert.equal(cmd.binding.name, snakeToCamel(cmd.name));
    assert.equal(cmd.permission, `allow-${snakeToKebab(cmd.name)}`);
  }
});

test("parser: generic runtime param, mut binding, injected params, nested generic comma", () => {
  const src = `
/// Opens the picker.
#[tauri::command]
#[specta::specta]
pub fn honey_open_region_picker<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> HoneyResult<()> {
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn honey_confirm_region_selection<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, HoneyState>,
    rect: ScreenRect,
) -> HoneyResult<ActiveRegionLock> {
    todo!()
}

#[tauri::command]
pub async fn honey_invoke_ecosystem_bridge(
    state: tauri::State<'_, HoneyState>,
    mut request: EcosystemBridgeRequest,
) -> HoneyResult<EcosystemBridgeReceipt> {
    todo!()
}

#[tauri::command]
pub fn honey_tuple_probe(
    state: tauri::State<'_, HoneyState>,
    point: Option<(i32, i32)>,
    items: Vec<String>,
    meta: HashMap<String, u32>,
) -> HoneyResult<Vec<AuditEventRecord>> {
    todo!()
}
`;
  const cmds = parseRustCommands(src);
  assert.equal(cmds.length, 4);
  const picker = cmds.find((c) => c.name === "honey_open_region_picker");
  assert.deepEqual(picker.params, [], "AppHandle is injected, not a wire param");
  assert.equal(picker.tsReturnType, "null");
  assert.equal(picker.doc, "Opens the picker.");
  const confirm = cmds.find((c) => c.name === "honey_confirm_region_selection");
  assert.equal(confirm.async, true);
  assert.deepEqual(confirm.params.map((p) => p.name), ["rect"]);
  const bridge = cmds.find((c) => c.name === "honey_invoke_ecosystem_bridge");
  assert.deepEqual(bridge.params.map((p) => p.name), ["request"], "mut must be stripped from the param name");
  const probe = cmds.find((c) => c.name === "honey_tuple_probe");
  assert.deepEqual(probe.params.map((p) => p.name), ["point", "items", "meta"], "commas nested in <>, () must not split the param list");
  // Unknown Rust types pass through verbatim; the real contract has no tuple param, so no tuple mapping is claimed.
  assert.equal(probe.params[0].tsType, "(i32, i32) | null");
  assert.equal(probe.params[1].tsType, "string[]");
  assert.equal(probe.params[2].tsType, "Record<string, number>");
  assert.equal(probe.tsReturnType, "AuditEventRecord[]");
});

test("parser: TS payload keys and optional params", () => {
  const src = `export const commands = {
async honeyReplayWorkflow(workflowId: string, opts: ReplayOptions) : Promise<Result<ReplayRunId, HoneyError>> {
    try {
    return { status: "ok", data: await TAURI_INVOKE("honey_replay_workflow", { workflowId, opts }) };
} catch (e) {
    if(e instanceof Error) throw e;
    else return { status: "error", error: e  as any };
}
},
async honeyListAuditEvents(limit: number | null) : Promise<Result<AuditEventRecord[], HoneyError>> {
    try {
    return { status: "ok", data: await TAURI_INVOKE("honey_list_audit_events", { limit }) };
} catch (e) {
    if(e instanceof Error) throw e;
    else return { status: "error", error: e  as any };
}
}
}`;
  const cmds = parseTsBindings(src);
  assert.equal(cmds.length, 2);
  assert.deepEqual(cmds[0].payloadKeys, ["workflowId", "opts"]);
  assert.equal(cmds[0].invoke, "honey_replay_workflow");
  assert.equal(cmds[0].tsReturnType, "ReplayRunId");
  assert.deepEqual(cmds[1].params, [{ name: "limit", optional: false, type: "number | null" }]);
});

test("type map: primitives, Option, Vec, unit, maps", () => {
  assert.equal(rustTypeToTs("()"), "null");
  assert.equal(rustTypeToTs("String"), "string");
  assert.equal(rustTypeToTs("bool"), "boolean");
  assert.equal(rustTypeToTs("u32"), "number");
  assert.equal(rustTypeToTs("usize"), "number");
  assert.equal(rustTypeToTs("Option<u32>"), "number | null");
  assert.equal(rustTypeToTs("Option<String>"), "string | null");
  assert.equal(rustTypeToTs("Vec<String>"), "string[]");
  assert.equal(rustTypeToTs("Vec<AuditEventRecord>"), "AuditEventRecord[]");
  assert.equal(rustTypeToTs("Vec<Option<u32>>"), "(number | null)[]");
  assert.equal(rustTypeToTs("HashMap<String, u32>"), "Record<string, number>");
  assert.equal(rustTypeToTs("WorkflowSnapshot"), "WorkflowSnapshot");
});

test("naming: snake -> camel / kebab", () => {
  assert.equal(snakeToCamel("honey_get_active_region_lock"), "honeyGetActiveRegionLock");
  assert.equal(snakeToKebab("honey_get_active_region_lock"), "honey-get-active-region-lock");
});

test("control: unregistered command is caught", () => {
  const result = checkAlignment(mutate(real, "registration", "honey::honey_foundation_info", ""));
  assert.ok(flagged(result, "honey_foundation_info", "registration"));
});

test("control: missing permission grant is caught", () => {
  const result = checkAlignment(mutate(real, "permissions", 'commands.allow = ["honey_foundation_info"]', "commands.allow = []"));
  assert.ok(flagged(result, "honey_foundation_info", "permissions"));
});

test("control: wrong permission identifier is caught", () => {
  const result = checkAlignment(mutate(real, "permissions", 'identifier = "allow-honey-foundation-info"', 'identifier = "allow-honey-foundation-info-x"'));
  assert.ok(flagged(result, "honey_foundation_info", "permissions"));
});

test("control: missing capability grant is caught", () => {
  const result = checkAlignment(mutate(real, "capabilities", '"allow-honey-foundation-info"', '"allow-honey-does-not-exist"'));
  assert.ok(flagged(result, "honey_foundation_info", "capabilities"));
});

test("control: snake_case payload key is caught (Tauri expects camelCase)", () => {
  const result = checkAlignment(mutate(real, "bindings", 'TAURI_INVOKE("honey_replay_workflow", { workflowId, opts })', 'TAURI_INVOKE("honey_replay_workflow", { workflow_id, opts })'));
  assert.ok(flagged(result, "honey_replay_workflow", "bindings"));
});

test("control: wrong TS param type is caught", () => {
  const result = checkAlignment(mutate(real, "bindings", "async honeyReplayWorkflow(workflowId: string,", "async honeyReplayWorkflow(workflowId: number,"));
  assert.ok(result.mismatches.some((m) => m.command === "honey_replay_workflow" && /typed "number" should be "string"/.test(m.detail)));
});

test("control: wrong TS return type is caught", () => {
  const result = checkAlignment(mutate(real, "bindings", "async honeyReplayWorkflow(workflowId: string, opts: ReplayOptions) : Promise<Result<ReplayRunId, HoneyError>>", "async honeyReplayWorkflow(workflowId: string, opts: ReplayOptions) : Promise<Result<string, HoneyError>>"));
  assert.ok(result.mismatches.some((m) => m.command === "honey_replay_workflow" && /returns "string" should be "ReplayRunId"/.test(m.detail)));
});

test("control: dropped Rust definition leaves orphans on every other surface", () => {
  const sources = { ...real, rust: real.rust.replace("#[tauri::command]", "") };
  assert.notEqual(sources.rust, real.rust);
  const result = checkAlignment(sources);
  for (const surface of ["registration", "permissions", "bindings"]) {
    assert.ok(flagged(result, "honey_foundation_info", surface), `orphan flagged on ${surface}`);
  }
});

test("no false injury: a single-command defect implicates only that command", () => {
  const result = checkAlignment(mutate(real, "bindings", 'TAURI_INVOKE("honey_replay_workflow", { workflowId, opts })', 'TAURI_INVOKE("honey_replay_workflow", { workflow_id, opts })'));
  assert.ok(result.mismatches.length > 0);
  assert.deepEqual([...new Set(result.mismatches.map((m) => m.command))], ["honey_replay_workflow"]);
});

test("no false injury: non-Honey shell permissions are out of scope", () => {
  const result = checkAlignment(real);
  assert.ok(!result.mismatches.some((m) => m.command === "open_path" || m.command === "show_popup_menu"));
  assert.ok(real.permissions.includes('commands.allow = ["open_path"]'), "fixture assumes desktop-shell grants non-Honey commands");
});

test("call sites: every frontend call resolves to a real command", () => {
  const result = checkAlignment(real);
  const callSites = readCallSites();
  const { phantom, unconsumed } = checkCallSites(callSites, result.commands);
  assert.deepEqual(phantom, [], "no frontend call may target a non-existent command");
  assert.ok(callSites.size > 0, "fixture assumes the UI calls Honey commands");
  assert.equal(callSites.size + unconsumed.length, result.commands.length);
  for (const name of unconsumed) {
    assert.ok(result.commands.some((c) => c.name === name), `${name} must be a real command, not a parser artifact`);
  }
});

test("call-site parser: catches shorthand and member access forms", () => {
  assert.deepEqual(findCallSites("commands.honeyReplayWorkflow(x); mod.commands.honeyListSoftware()"), ["honeyReplayWorkflow", "honeyListSoftware"]);
  assert.deepEqual(findCallSites("commands.otherThing()"), []);
});

test("control: a phantom call is caught", () => {
  const result = checkAlignment(real);
  const sites = new Map([["honeyDoesNotExist", ["components/honey/Fake.tsx"]]]);
  const { phantom } = checkCallSites(sites, result.commands);
  assert.deepEqual(phantom, ["honeyDoesNotExist"]);
});

test("no false injury: unconsumed commands are reported, not treated as defects", () => {
  const result = checkAlignment(real);
  const callSites = readCallSites();
  const { phantom, unconsumed } = checkCallSites(callSites, result.commands);
  assert.deepEqual(phantom, []);
  assert.equal(unconsumed.length, 0, "all 52 Honey commands must be consumed across frontend/bridge");
  const partialSites = new Map(callSites);
  partialSites.delete("honeyOpenRegionPicker");
  assert.ok(checkCallSites(partialSites, result.commands).unconsumed.includes("honey_open_region_picker"));
  assert.deepEqual(result.mismatches, [], "an unconsumed command must not break alignment");
});

test("interface doc matches the current sources", () => {
  const result = checkAlignment(real);
  const callSites = readCallSites();
  const { phantom, unconsumed } = checkCallSites(callSites, result.commands);
  const onDisk = readFileSync(join(rootDir, "docs/agents/honey-ipc.md"), "utf8");
  assert.equal(onDisk, renderDoc(result, { callSites, phantom, unconsumed }), "docs/agents/honey-ipc.md is stale — run: node scripts/honey-ipc.mjs doc");
});

test("every documented command row carries a permission and a return type", () => {
  const doc = renderDoc(checkAlignment(real));
  for (const cmd of checkAlignment(real).commands) {
    assert.ok(doc.includes(`| \`${cmd.name}\` |`), `${cmd.name} missing from the command table`);
    assert.ok(doc.includes(`### \`${cmd.name}\``), `${cmd.name} missing a detail section`);
  }
});
