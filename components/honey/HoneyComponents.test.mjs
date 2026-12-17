import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import test from "node:test";
import { createJiti } from "jiti";

const readSource = (name) =>
  readFileSync(new URL(name, import.meta.url), "utf8").replace(/\r\n/g, "\n");

const capturePreviewSrc = readSource("./CapturePreviewImage.tsx");
const settingsPanelSrc = readSource("./HoneySettingsPanel.tsx");
const regionPickerSrc = readSource("./RegionPickerOverlay.tsx");
const stepExplosionSrc = readSource("./StepExplosionDrawer.tsx");
const stepFlowSrc = readSource("./StepFlowList.tsx");
const initWizardSrc = readSource("./InitWizard.tsx");
const deepPlanSrc = readSource("./DeepPlanPanel.tsx");
const replayPanelSrc = readSource("./ReplayPanel.tsx");
const workspaceSrc = readSource("./HoneyWorkspace.tsx");

const jiti = createJiti(import.meta.url, {
  jsx: { runtime: "automatic" },
  tsconfigPaths: true,
});
const React = await jiti.import("react");
const { renderToStaticMarkup } = await jiti.import("react-dom/server");
const { I18nProvider } = await jiti.import("@/hooks/useI18n");
const withI18n = (node) => React.createElement(I18nProvider, null, node);

test("Gate 1 is the sole enqueue action and the Pi tool bridge cannot approve or export", () => {
  assert.equal(initWizardSrc.match(/commands\.honeyEnqueueOnboardingSoftware\(/g)?.length, 1);
  assert.match(initWizardSrc, /const confirmSelection = async[\s\S]*?!checked\.length[\s\S]*?commands\.honeyEnqueueOnboardingSoftware\(ids\)/);
  assert.match(initWizardSrc, /onClick=\{\(\) => void confirmSelection\(\)\}/);
  assert.match(initWizardSrc, /listenDesktopEventNative<ScanProgress>[\s\S]*?commands\.honeyStartCrossScan\(\{ authorized: scanConsent, deepFullDisk \}\)/);
  for (const path of ["../../lib/honey-pi-extension.ts", "../../lib/honey-tool-bridge-server.ts"]) {
    assert.doesNotMatch(readSource(path), /honey_?(?:enqueue_?onboarding|get_?onboarding|advance_?or_?pause_?onboarding|(?:export|clear)_?software_?bundle|(?:start|cancel)_?cross_?scan)/i);
  }
});

test("research and calibration approvals stay in the main UI and require separate actions", async () => {
  for (const path of ["../../lib/honey-pi-extension.ts", "../../lib/honey-tool-bridge-server.ts", "../../lib/honey-agent-bridge.ts"]) {
    assert.doesNotMatch(readSource(path).replaceAll("_", ""), /honey(?:executeapprovedliveprobe|decideinterfaceadoption|decidecommunityscriptadoption|confirmlaunchinstruction|preregisterwindowregions|savecalibratedregions)/i);
  }
  const { ResearchPanel } = await jiti.import("./ResearchPanel.tsx");
  const { StructureCalibrator } = await jiti.import("./StructureCalibrator.tsx");
  const props = { softwareId: "a", taskId: "t", busy: false, run: () => assert.fail("render must never execute") };
  const panel = renderToStaticMarkup(withI18n(React.createElement(ResearchPanel, {
    ...props, research: { docCount: 2, probes: [
      { id: "p", probeStage: "builtin_static", interfaceKind: "uia", identifier: "UIA", verificationStatus: "untested", adoptionStatus: "pending" },
      { id: "d", probeStage: "agent_live_readonly", interfaceKind: "uia", identifier: "toolbar", commandSha256: "a".repeat(64),
        verificationStatus: "untested", adoptionStatus: "pending" },
    ], scripts: [{ id: "s", title: "test", adoptionStatus: "pending", staticAuditJson: '{"risks":["network"]}' }] },
  })));
  assert.match(panel, /a{64}/);
  assert.match(panel, /Approve and run/);
  assert.match(panel, /Network transfer/);
  assert.doesNotMatch(panel, /Confirm and pin/);
  const html = renderToStaticMarkup(withI18n(React.createElement(StructureCalibrator, { ...props, name: "App", saved: false })));
  assert.match(html, /Confirm launch instructions/);
  assert.doesNotMatch(html, /Capture and detect|Approve and save/);
});

test("queue controls respect active ownership, FIFO and terminal states", async () => {
  const { OnboardingQueuePanel } = await jiti.import("./OnboardingQueuePanel.tsx");
  const panel = (...statuses) => renderToStaticMarkup(withI18n(React.createElement(OnboardingQueuePanel, {
    items: statuses.map((queueStatus, id) => ({ id, softwareId: String(id), currentStep: 2, generation: 1, queueStatus })),
    software: [], busy: false,
  })));
  const active = panel("active", "queued", "paused");
  assert.match(active, /<button[^>]*>Pause<\/button>/);
  for (const label of ["Start", "Resume", "Clear bundle", "Export bundle"]) {
    assert.match(active, new RegExp("<button[^>]*disabled[^>]*>" + label + "</button>"));
  }
  const fifo = panel("queued", "queued");
  assert.equal(fifo.match(/<button[^>]*disabled[^>]*>Start<\/button>/g)?.length, 1);
  assert.equal(panel("completed", "aborted").match(/>Rebuild<\/button>/g)?.length, 2);
  assert.doesNotMatch(panel("paused"), /<button[^>]*disabled[^>]*>Resume<\/button>/);
});

test("CapturePreviewImage invokes honeyReadCapturePreview, renders <img> with dataUrl, and mounts across panels", async () => {
  assert.match(capturePreviewSrc, /commands\.honeyReadCapturePreview\(/);
  assert.match(capturePreviewSrc, /status:\s*"ok",\s*dataUrl:\s*res\.data/);
  assert.match(capturePreviewSrc, /<img[\s\S]*?src=\{active\.dataUrl\}[\s\S]*?alt=\{alt\}/);
  assert.match(capturePreviewSrc, /className=\{className \?\? "honey-capture-img"\}/);

  for (const [label, src, minMounts] of [
    ["DeepPlanPanel.tsx", deepPlanSrc, 2],
    ["StepExplosionDrawer.tsx", stepExplosionSrc, 2],
    ["ReplayPanel.tsx", replayPanelSrc, 2],
    ["HoneyWorkspace.tsx", workspaceSrc, 2],
  ]) {
    assert.match(src, /import \{ CapturePreviewImage \} from "\.\/CapturePreviewImage"/, `${label} imports CapturePreviewImage`);
    const mounts = src.match(/<CapturePreviewImage\b/g) ?? [];
    assert.ok(
      mounts.length >= minMounts,
      `${label} must mount CapturePreviewImage at least ${minMounts} times (found ${mounts.length})`,
    );
  }

  const { CapturePreviewImage } = await jiti.import("./CapturePreviewImage.tsx");
  assert.equal(
    renderToStaticMarkup(withI18n(React.createElement(CapturePreviewImage, { filePath: null, alt: "empty" }))),
    "",
  );
  const loadingHtml = renderToStaticMarkup(
    withI18n(
      React.createElement(CapturePreviewImage, {
        filePath: "captures/pre-check.png",
        alt: "before-capture",
      }),
    ),
  );
  assert.match(loadingHtml, /honey-capture-fallback/);
  assert.match(loadingHtml, /captures\/pre-check\.png/);
});

test("RegionPickerOverlay Esc calls honeyCloseRegionPicker (never honeyClearRegionLock) and confirms logical coords without DPR scaling", () => {
  const cancelMatch = regionPickerSrc.match(/const cancelSelection = useCallback\(async \(\) => \{[\s\S]*?\}, \[\]\);/);
  assert.ok(cancelMatch, "cancelSelection callback must exist");
  assert.match(cancelMatch[0], /await commands\.honeyCloseRegionPicker\(\)/);
  assert.match(
    regionPickerSrc,
    /if \(event\.key === "Escape"\) \{[\s\S]*?event\.preventDefault\(\);[\s\S]*?void cancelSelection\(\);/,
  );
  assert.doesNotMatch(regionPickerSrc, /honeyClearRegionLock/);

  assert.match(
    regionPickerSrc,
    /const selection:\s*LogicalSelectionRect\s*=\s*\{[\s\S]*?x:\s*left,[\s\S]*?y:\s*top,[\s\S]*?width:\s*Math\.max\(1,\s*width\),[\s\S]*?height:\s*Math\.max\(1,\s*height\),[\s\S]*?originPhysicalX:\s*null,[\s\S]*?originPhysicalY:\s*null,[\s\S]*?dpiScale:\s*null,[\s\S]*?\}/,
  );
  assert.match(regionPickerSrc, /await commands\.honeyConfirmLogicalRegionSelection\(selection,\s*null\)/);
  assert.doesNotMatch(regionPickerSrc, /devicePixelRatio|screenOriginX|honeyConfirmRegionSelection/);
});

test("HoneyWorkspace wires impulseTask -> runAgentImpulseTask, explicit lock toggle + user-triggered consent token, and mounts HoneySettingsPanel", () => {
  assert.match(workspaceSrc, /useState<HoneyExecutionMode>\("impulse"\)/);
  assert.match(workspaceSrc, /listenDesktopEventNative<ActiveRegionLock \| null>\(\s*REGION_LOCK_EVENT_NAME/);
  assert.match(workspaceSrc, /<RegionSnapshotStage\b/);
  assert.match(workspaceSrc, /runAgentImpulseTask\(bridgeInvoker,\s*\{[\s\S]*?task,[\s\S]*?softwareId:\s*selectedSoftware\?\.id \?\? "ad-hoc-windows",[\s\S]*?lockId:\s*bindRegionForImpulse \? activeLock\?\.lockId \?\? "" : "",[\s\S]*?consentToken:\s*bindRegionForImpulse \? null : consentGrant\?\.token \?\? null,/);
  assert.match(workspaceSrc, /type="checkbox"[\s\S]*?checked=\{bindRegionForImpulse\}[\s\S]*?setBindRegionForImpulse\(e\.target\.checked\)/);
  assert.match(workspaceSrc, /const handleIssueConsentToken = async \(\) => \{[\s\S]*?await commands\.honeyIssueImpulseConsentToken\(/);
  assert.match(workspaceSrc, /onClick=\{\(\) => void handleIssueConsentToken\(\)\}[\s\S]*?t\("honey\.workspace\.issueConsentToken"\)/);

  // Ensure consent tokens are never auto-issued inside any useEffect hook on mount.
  const effectMatches = workspaceSrc.match(/useEffect\(\(\) => \{[\s\S]*?\}, \[[^\]]*\]\);/g) ?? [];
  assert.ok(effectMatches.length >= 1, "expected mount useEffect in HoneyWorkspace");
  for (const effectBlock of effectMatches) {
    assert.doesNotMatch(effectBlock, /honeyIssueImpulseConsentToken/);
  }

  assert.match(workspaceSrc, /import \{ HoneySettingsPanel \} from "\.\/HoneySettingsPanel"/);
  assert.match(workspaceSrc, /onClick=\{\(\) => setSettingsOpen\(\(open\) => !open\)\}/);
  assert.match(workspaceSrc, /\{settingsOpen && \(\s*<HoneySettingsPanel desktopRuntime=\{desktopRuntime\} \/>\s*\)\}/);
});

test("HoneySettingsPanel invokes foundation, sidecar, adapter, and audit IPC commands", () => {
  for (const cmd of [
    "honeyFoundationInfo",
    "honeySidecarHealth",
    "honeyListAdapters",
    "honeyCheckAdapterHealth",
    "honeyUpdateAdapterConfig",
    "honeyListAuditEvents",
  ]) {
    assert.match(
      settingsPanelSrc,
      new RegExp(`commands\\.${cmd}\\(`),
      `HoneySettingsPanel must invoke commands.${cmd}`,
    );
  }
});

test("InitWizard, DeepPlanPanel, ReplayPanel, and StepFlowList wire M1/M2/M3 IPC commands and step CRUD controls", async () => {
  for (const cmd of [
    "honeyGetSoftwareCoverageStats",
    "honeyCrawlSoftwareUia",
    "honeyUpsertCapabilityTree",
  ]) {
    assert.match(initWizardSrc, new RegExp(`commands\\.${cmd}\\(`), `InitWizard must invoke ${cmd}`);
  }

  for (const cmd of [
    "honeyCrawlSoftwareUia",
    "honeySearchDocChunks",
    "honeyInvokeEcosystemBridge",
    "honeyAddWorkflowStep",
  ]) {
    assert.match(deepPlanSrc, new RegExp(`commands\\.${cmd}\\(`), `DeepPlanPanel must invoke ${cmd}`);
  }

  for (const cmd of [
    "honeyRebindWorkflowRegion",
    "honeyResetCircuit",
    "honeyAddWorkflowStep",
    "honeyDeleteWorkflowStep",
    "honeyReorderWorkflowSteps",
  ]) {
    assert.match(replayPanelSrc, new RegExp(`commands\\.${cmd}\\(`), `ReplayPanel must invoke ${cmd}`);
  }

  assert.match(
    replayPanelSrc,
    /<StepFlowList[\s\S]*?onMoveStep=\{\(stepId, dir\) => void handleMoveStep\(stepId, dir\)\}[\s\S]*?onDeleteStep=\{\(stepId\) => void handleDeleteStep\(stepId\)\}/,
  );
  assert.match(
    deepPlanSrc,
    /<StepFlowList[\s\S]*?onMoveStep=\{handleMoveCandidateStep\}[\s\S]*?onDeleteStep=\{handleDeleteCandidateStep\}/,
  );

  assert.match(stepFlowSrc, /onMoveStep\(step\.id,\s*-1\)/);
  assert.match(stepFlowSrc, /onMoveStep\(step\.id,\s*1\)/);
  assert.match(stepFlowSrc, /onDeleteStep\(step\.id\)/);

  const { StepFlowList } = await jiti.import("./StepFlowList.tsx");
  const sampleSteps = [
    {
      id: "step-1",
      workflowId: "wf-1",
      stepIndex: 1,
      summaryTitle: "点击多段线",
      capabilityNodeId: "cap-1",
      actionKind: "click",
      actionPayloadJson: '{"rx":10,"ry":20}',
      beforeScreenshot: null,
      afterScreenshot: null,
      confirmRequired: true,
    },
    {
      id: "step-2",
      workflowId: "wf-1",
      stepIndex: 2,
      summaryTitle: "确认坐标",
      capabilityNodeId: null,
      actionKind: "wait",
      actionPayloadJson: '{"ms":500}',
      beforeScreenshot: null,
      afterScreenshot: null,
      confirmRequired: false,
    },
  ];
  const html = renderToStaticMarkup(
    withI18n(
      React.createElement(StepFlowList, {
        steps: sampleSteps,
        onInspectStep: () => {},
        onMoveStep: () => {},
        onDeleteStep: () => {},
      }),
    ),
  );
  assert.match(html, /aria-label="Move step 1 up"[^>]*disabled=""/);
  assert.match(html, /aria-label="Move step 2 down"[^>]*disabled=""/);
  assert.match(html, /aria-label="Delete step 1"/);
  assert.match(html, /aria-label="Delete step 2"/);
  assert.match(html, /↑/);
  assert.match(html, /↓/);
  assert.match(html, />Delete</);
  const draft = renderToStaticMarkup(withI18n(React.createElement(StepFlowList, {
    steps: sampleSteps,
    unverifiedIds: new Set(["step-1"]),
    onInspectStep: () => {},
    onVerifyStep: () => {},
    onDeleteStep: () => {},
  })));
  assert.equal(draft.match(/Awaiting live verification/g)?.length, 1);
  assert.equal(draft.match(/Execute &amp; verify step/g)?.length, 1);
});

test("Deep Plan requires live confirmation for the bound lock, including after draft edits", () => {
  assert.match(deepPlanSrc, /step\.confirmedLockId !== activeLock\?\.lockId\s*\|\|\s*!step\.beforeScreenshot \|\| !step\.afterScreenshot/);
  assert.match(deepPlanSrc, /confirmedLockId: pendingConfirm\.lockId/);
  assert.match(deepPlanSrc, /onSaveDraftLocal=[\s\S]*?confirmedLockId: undefined/);
  assert.match(deepPlanSrc, /count: candidateSteps\.length - unverifiedIds\.size/);
  assert.match(deepPlanSrc, /if \(unverifiedIds\.size > 0\) \{[^}]*return;[\s\S]*?commands\.honeyCreateWorkflowDraft/);
  assert.match(deepPlanSrc, /candidateSteps\.length === 0 \|\| unverifiedIds\.size > 0 \|\| pendingConfirm !== null/);
});

test("Honey UI components route all Tauri calls through wrappers, avoid native <select>, and keep CJK copy in i18n packs", () => {
  const dirUrl = new URL("./", import.meta.url);
  for (const file of readdirSync(dirUrl)) {
    if (!file.endsWith(".tsx") && !file.endsWith(".ts")) continue;
    const src = readSource(`./${file}`);
    assert.doesNotMatch(src, /@tauri-apps\/api/, `${file} must not import @tauri-apps/api directly`);
    assert.doesNotMatch(src, /<select\b/, `${file} must use AppSelect instead of native <select>`);
    assert.doesNotMatch(src, /[\u4e00-\u9fff]/, `${file} must route UI strings through useI18n()`);
  }
});

test("mapSnapshotClickToScreenPoint maps & clamps coordinates and RegionSnapshotStage renders empty/locked states", async () => {
  const { mapSnapshotClickToScreenPoint } = await jiti.import("./honey-utils.ts");
  const mapped = mapSnapshotClickToScreenPoint({
    clientX: 150,
    clientY: 125,
    renderedLeft: 100,
    renderedTop: 100,
    renderedWidth: 200,
    renderedHeight: 100,
    allowedRect: { x: 1000, y: 500, width: 400, height: 200 },
  });
  assert.deepEqual(mapped, {
    screenX: 1100,
    screenY: 550,
    relX: 100,
    relY: 50,
    normX: 0.25,
    normY: 0.25,
  });

  // Boundary clamp: clicking right/bottom edge must stay strictly inside [x, x + width - 1].
  const clamped = mapSnapshotClickToScreenPoint({
    clientX: 999,
    clientY: 999,
    renderedLeft: 100,
    renderedTop: 100,
    renderedWidth: 200,
    renderedHeight: 100,
    allowedRect: { x: 10, y: 20, width: 50, height: 40 },
  });
  assert.equal(clamped.screenX, 59);
  assert.equal(clamped.screenY, 59);

  assert.equal(
    mapSnapshotClickToScreenPoint({
      clientX: 10,
      clientY: 10,
      renderedLeft: 0,
      renderedTop: 0,
      renderedWidth: 0,
      renderedHeight: 100,
      allowedRect: { x: 0, y: 0, width: 50, height: 50 },
    }),
    null,
  );

  const { RegionSnapshotStage } = await jiti.import("./RegionSnapshotStage.tsx");
  const emptyHtml = renderToStaticMarkup(
    withI18n(
      React.createElement(RegionSnapshotStage, {
        activeLock: null,
        busy: false,
        onOpenPicker: () => {},
        onRefreshSnapshot: () => {},
        onClearLock: () => {},
        onQuickAction: () => {},
      }),
    ),
  );
  assert.match(emptyHtml, /honey-btn-hero/);
  assert.match(emptyHtml, /Alt\+Shift\+X/);

  const lockedHtml = renderToStaticMarkup(
    withI18n(
      React.createElement(RegionSnapshotStage, {
        activeLock: {
          lockId: "lock-stage-1",
          targetHwnd: 101,
          targetPid: 202,
          processName: "notepad.exe",
          windowTitle: "Demo - Notepad",
          allowedRect: { x: 10, y: 20, width: 300, height: 180 },
          relativeRect: { x: 10, y: 20, width: 300, height: 180 },
          dpiScale: 1.25,
          lockedAt: "1700000000000",
          snapshotFilePath: "captures/lock-demo.png",
        },
        busy: false,
        onOpenPicker: () => {},
        onRefreshSnapshot: () => {},
        onClearLock: () => {},
        onQuickAction: () => {},
      }),
    ),
  );
  assert.match(lockedHtml, /notepad\.exe/);
  assert.match(lockedHtml, /Left Click/);
  assert.match(lockedHtml, /Double Click/);
  assert.match(lockedHtml, /Right Click/);
  assert.match(lockedHtml, /Click &amp; Type/);
  assert.match(lockedHtml, /locked region center \(160, 110\)/);
  for (const label of ["Left Click", "Double Click", "Right Click"]) {
    assert.doesNotMatch(lockedHtml, new RegExp(`<button[^>]*disabled[^>]*>${label}</button>`));
  }
  assert.match(lockedHtml, /<button[^>]*disabled[^>]*>Click &amp; Type<\/button>/);
  assert.doesNotMatch(lockedHtml, /<button[^>]*disabled[^>]*>Refresh Snapshot/);
});

test("snapshot actions default to center, dispatch atomic click_and_type, safely parse receipt engine, keep hero CSS precedence, and drop manual lock buttons", () => {
  const stage = readSource("./RegionSnapshotStage.tsx");
  assert.doesNotMatch(stage, /<section[^>]*onKeyDown/);
  assert.match(stage, /key=\{lock\?\.lockId \?\? "unlocked"\}/);
  assert.match(stage, /className="honey-snapshot-canvas"[^>]*onKeyDown=\{handleStageKeyDown\}/);
  assert.match(stage, /<input[^>]*onKeyDown=\{handleStageKeyDown\}/);
  assert.match(stage, /!event\.repeat/);
  assert.match(stage, /!event\.nativeEvent\.isComposing/);
  assert.match(workspaceSrc, /prev\?\.lockId === receipt\.lockId/);
  assert.match(workspaceSrc, /allowedRect: receipt\.allowedRect, snapshotFilePath: postPath/);
  assert.match(workspaceSrc, /kind: "click_and_type", x: quick\.x, y: quick\.y, text: quick\.text/);
  assert.doesNotMatch(workspaceSrc, /action: \{ kind: "type_text", text: quick\.text \}/);
  assert.match(workspaceSrc, /function extractReceiptEngine\(/);
  assert.doesNotMatch(workspaceSrc, /JSON\.parse\(impulseReceipt\.actionOutputJson\)\.engine/);
  assert.match(workspaceSrc, /if \(!task && !text\)/);
  assert.doesNotMatch(deepPlanSrc, /honey\.deepPlan\.refreshLock/);
  assert.doesNotMatch(initWizardSrc, /honey\.init\.readLock/);

  const themeCss = readSource("../../app/native-theme.css");
  const baseBtnIdx = themeCss.indexOf(".honey-btn {");
  const heroBtnIdx = themeCss.indexOf(".honey-btn.honey-btn-hero {");
  assert.ok(baseBtnIdx > -1 && heroBtnIdx > baseBtnIdx, ".honey-btn.honey-btn-hero must follow .honey-btn");
  assert.doesNotMatch(themeCss, /\.honey-workspace-backdrop|\.honey-workspace-drawer/);
});

test("onboarding stages have distinct keys and follow the active software", () => {
  assert.ok(initWizardSrc.includes('<ResearchPanel key={`research-${activeTask.id}`}'));
  assert.ok(initWizardSrc.includes('<StructureCalibrator key={`structure-${activeTask.id}`}'));
  assert.ok(initWizardSrc.includes('<CapabilityLedgerPanel key={`catalog-${catalogTask.id}`}'));
  assert.match(initWizardSrc, /selectedSoftwareId !== activeTask\.softwareId\) \{\s*onSelectSoftware\(activeTask\.softwareId\)/);
});

test("catalog stages require main-window decisions and start with Gate 4 closed", async () => {
  const { CapabilityLedgerPanel } = await jiti.import("./CapabilityLedgerPanel.tsx");
  const render = (step, queueStatus = "active") => renderToStaticMarkup(withI18n(
    React.createElement(CapabilityLedgerPanel, {
      name: "Editor", busy: false, run: () => assert.fail("render must not mutate"),
      task: { id: "task", softwareId: "editor", currentStep: step, queueStatus, step4State: "pending" },
    }),
  ));
  assert.match(initWizardSrc, /<CapabilityLedgerPanel/);
  assert.match(render(4), /Index controls/);
  const review = render(5);
  assert.match(review, /Export CSV/);
  assert.match(review, /Export Markdown/);
  assert.match(review, /<button[^>]*disabled[^>]*>Approve visible pending entries as blank/);
  for (const html of [render(4), render(5, "paused"), render(5, "completed")]) {
    assert.doesNotMatch(html, /Approve visible pending entries as blank/);
  }
  assert.match(review, /<button[^>]*disabled[^>]*>Approve and complete onboarding/);
  assert.doesNotMatch(render(5, "completed"), /Approve and complete onboarding/);
  for (const file of ["honey-agent-bridge.ts", "honey-pi-extension.ts", "honey-tool-bridge-server.ts"]) {
    const source = readSource("../../lib/" + file).replaceAll("_", "");
    assert.doesNotMatch(source, /annotateledgerentry|approveledger|adoptlocalmanual|exportcapabilityledger|solidifycapabilityscript|advanceorpauseonboarding/i);
  }
});
