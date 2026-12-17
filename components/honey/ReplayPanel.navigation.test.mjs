import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const readSource = (name) => readFileSync(new URL(name, import.meta.url), "utf8");
const panel = readSource("./ReplayPanel.tsx");
const workspace = readSource("./HoneyWorkspace.tsx");
const shell = readSource("../AppShell.tsx");
const sidebar = readSource("../SessionSidebar.tsx");
const sidebarRow = readSource("./HoneySidebarRow.tsx");

test("launch and resume hold navigation while waiting for early owned terminal progress", () => {
  assert.match(panel, /pendingReplay\.current = pending;\s*onNavigationLockChange\(true\);[\s\S]*await invoke\(\)/);
  assert.match(panel, /pending\?\.workflowId === payload\.workflowId\) \{\s*pending\.events\.push\(payload\)/);
  assert.match(panel, /run\?\.runId !== payload\.runId \|\| run\.workflowId !== payload\.workflowId\) return false/);
  assert.match(panel, /ownedRunRef\.current = run;[\s\S]*for \(const event of pending\.events\) \{\s*if \(receiveOwnedEvent\(event\)\) stillRunning = false;/);
  assert.match(panel, /pendingReplay\.current = null;\s*if \(!stillRunning\) onNavigationLockChange\(false\)/);
});

test("active Cancel does not depend on the choice of workflow or release navigation on request", () => {
  assert.match(panel, /\{activeRunId && \([\s\S]*onClick=\{\(\) => void handleCancelReplay\(\)\}[\s\S]*\{selectedWorkflow && \(/);
  const cancel = panel.split("const handleCancelReplay")[1].split("const pausedStep")[0];
  assert.match(cancel, /await commands\.honeyCancelReplay\(activeRunId\)/);
  assert.doesNotMatch(cancel, /setActiveRunId\(null\)|onNavigationLockChange\(false\)/);
  assert.match(panel, /if \(terminal\) \{\s*setActiveRunId\(null\);[\s\S]*if \(!pendingReplay\.current\) onNavigationLockChange\(false\)/);
});

test("the replay navigation lock reaches both close controls, software and mode", () => {
  assert.match(workspace, /onNavigationLockChange=\{onReplayNavigationLockChange\}/);
  assert.match(workspace, /aria-label=\{t\("honey\.workspace\.switchSoftwareAria"\)\}[\s\S]*?disabled=\{replayNavigationLocked\}/);
  assert.match(workspace, /disabled=\{replayNavigationLocked\} onClick=\{onClose\}/);
  assert.match(workspace, /<ModeSwitcher\s+mode=\{mode\}\s+disabled=\{replayNavigationLocked\}/);
  assert.match(shell, /honeyDisabled=\{honeyReplayNavigationLocked\}/);
  assert.doesNotMatch(shell, /honey-toggle-btn/);
  assert.match(sidebar, /<HoneySidebarRow[^>]*disabled=\{honeyDisabled\}/);
  assert.match(sidebarRow, /disabled=\{disabled\}/);
  assert.match(shell, /replayNavigationLocked=\{honeyReplayNavigationLocked\}\s+onReplayNavigationLockChange=\{setHoneyReplayNavigationLocked\}/);
  assert.match(shell, /if \(!isRestore && honeyReplayNavigationLockedRef\.current\) return;/);
  assert.match(shell, /const handleNewSession = useCallback\([\s\S]*?if \(honeyReplayNavigationLockedRef\.current\) return;/);
  assert.match(sidebar, /const handleSelectSessionFromList = useCallback\([\s\S]*?if \(honeyDisabled\) return;/);
  assert.match(sidebar, /const handleNewSession = useCallback\([\s\S]*?if \(honeyDisabled\) return;/);
  assert.match(sidebar, /disabled=\{honeyDisabled \|\| \(!selectedCwd && !chatWorkspaceCwd\)\}/);
  assert.match(sidebar, /disabled=\{honeyDisabled \|\| !chatWorkspaceCwd\}/);
});
