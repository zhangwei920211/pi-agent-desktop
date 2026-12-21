"use client";

import { useState } from "react";
import { AppSelect } from "@/components/AppSelect";
import { useI18n } from "@/hooks/useI18n";
import { validHoneyStep, type AgentCandidateTitleDescriptor } from "@/lib/honey-agent-bridge";
import {
  commands,
  type ActiveRegionLock,
  type CapabilitySearchHit,
  type CrawlUiaSummary,
  type DocSearchHit,
  type EcosystemBridgeReceipt,
  type GuardedActionKind,
  type GuardedActionReceipt,
  type SoftwareAsset,
  type UiaElementSummary,
  type WorkflowActionKind,
  type WorkflowSnapshot,
  type WorkflowStep,
  type WorkflowSummary,
} from "@/lib/honey-bindings";
import { CapturePreviewImage } from "./CapturePreviewImage";
import { formatHoneyError, summarizeRegionLockJson, unwrapHoneyResult } from "./honey-utils";
import { StepExplosionDrawer } from "./StepExplosionDrawer";
import { StepFlowList } from "./StepFlowList";

export interface DeepPlanProposedStep {
  summaryTitle: string;
  titleDescriptor?: AgentCandidateTitleDescriptor;
  capabilityNodeId: string | null;
  actionKind: WorkflowActionKind;
  actionPayloadJson: string;
  confirmRequired: boolean;
}

type CandidateStep = WorkflowStep & { confirmedLockId?: string };

interface PendingStepConfirmation {
  draftStep: WorkflowStep & { beforeScreenshot: string; afterScreenshot: string };
  lockId: string;
  receipt?: GuardedActionReceipt;
}

interface DeepPlanPanelProps {
  modelLabel: string;
  software: SoftwareAsset;
  activeLock: ActiveRegionLock | null;
  workflows?: WorkflowSummary[];
  onLockUpdated: (lock: ActiveRegionLock | null) => void;
  onSolidified: (snapshot: WorkflowSnapshot) => Promise<void>;
  onWorkflowMutated?: (snapshot: WorkflowSnapshot) => Promise<void>;
  onProposeStep?: (args: {
    softwareId: string;
    goal: string;
    uiaElements: UiaElementSummary[];
  }) => Promise<DeepPlanProposedStep | null>;
}

const BRIDGE_OPERATION_OPTIONS = [
  { value: "acad_export_layer_table", label: "acad_export_layer_table" },
  { value: "acad_draw_polyline_batch", label: "acad_draw_polyline_batch" },
  { value: "office_export_pdf", label: "office_export_pdf" },
  { value: "office_read_sheet_summary", label: "office_read_sheet_summary" },
];

function buildGuardedActionFromStep(
  step: WorkflowStep,
  lock: ActiveRegionLock,
  waitStepError: string,
): GuardedActionKind {
  const payload = JSON.parse(step.actionPayloadJson) as {
    x?: number;
    y?: number;
    rx?: number;
    ry?: number;
    text?: string;
    keys?: string[];
    uiaToken?: string;
    elementToken?: string;
    useInvoke?: boolean;
  };
  const rx = typeof payload.rx === "number" ? lock.allowedRect.x + payload.rx : payload.x;
  const ry = typeof payload.ry === "number" ? lock.allowedRect.y + payload.ry : payload.y;
  // Pointer targets have already passed validHoneyStep and Rust rechecks bounds.
  const cx = rx as number;
  const cy = ry as number;

  switch (step.actionKind) {
    case "click":
      return { kind: "click", x: cx, y: cy, button: "left", count: 1 };
    case "double_click":
      return { kind: "double_click", x: cx, y: cy };
    case "right_click":
      return { kind: "right_click", x: cx, y: cy };
    case "type_text":
      return { kind: "type_text", text: payload.text ?? "" };
    case "hotkey":
      return { kind: "hotkey", keys: payload.keys as string[] };
    case "invoke_menu":
      return { kind: "invoke_element", element_token: (payload.uiaToken ?? payload.elementToken ?? "").trim() };
    case "wait":
      throw new Error(waitStepError);
  }
}

export function DeepPlanPanel({
  modelLabel,
  software,
  activeLock,
  workflows = [],
  onLockUpdated,
  onSolidified,
  onWorkflowMutated,
  onProposeStep,
}: DeepPlanPanelProps) {
  const { t } = useI18n();
  const [deepUnderstand, setDeepUnderstand] = useState(true);
  const [planFlow, setPlanFlow] = useState(true);

  const [uiaElements, setUiaElements] = useState<UiaElementSummary[]>([]);
  const [capabilityQuery, setCapabilityQuery] = useState("");
  const [capabilityHits, setCapabilityHits] = useState<CapabilitySearchHit[]>([]);
  const [crawlSummary, setCrawlSummary] = useState<CrawlUiaSummary | null>(null);
  const [docQuery, setDocQuery] = useState("");
  const [docHits, setDocHits] = useState<DocSearchHit[]>([]);

  const [bridgeOperation, setBridgeOperation] = useState("acad_export_layer_table");
  const bridgeAdapterId = bridgeOperation.startsWith("office_") ? "office-com" : "autocad-com";
  const [bridgeParamsJson, setBridgeParamsJson] = useState("{}");
  const [bridgeAudited, setBridgeAudited] = useState(false);
  const [bridgeReceipt, setBridgeReceipt] = useState<EcosystemBridgeReceipt | null>(null);

  const [targetWorkflowId, setTargetWorkflowId] = useState<string>("");
  const [workflowName, setWorkflowName] = useState(() =>
    t("honey.deepPlan.defaultWorkflowName", { name: software.displayName }),
  );
  const [planGoal, setPlanGoal] = useState("");
  const [stepTitleInput, setStepTitleInput] = useState(() => t("honey.deepPlan.defaultStepTitle"));
  const [stepKindInput, setStepKindInput] = useState<WorkflowActionKind>("click");
  const [stepPayloadInput, setStepPayloadInput] = useState('{"rx":48,"ry":36}');
  const [selectedCapId, setSelectedCapId] = useState<string>("");

  const [candidateSteps, setCandidateSteps] = useState<CandidateStep[]>([]);
  const [pendingConfirm, setPendingConfirm] = useState<PendingStepConfirmation | null>(null);
  const unverifiedIds = new Set(candidateSteps
    .filter((step) => !step.confirmedLockId || step.confirmedLockId !== activeLock?.lockId ||
      !step.beforeScreenshot || !step.afterScreenshot)
    .map((step) => step.id));
  const canConfirm = !!pendingConfirm && pendingConfirm.lockId === activeLock?.lockId;
  const [inspectedStep, setInspectedStep] = useState<WorkflowStep | null>(null);

  const [manualRectOpen, setManualRectOpen] = useState(false);
  const [manualX, setManualX] = useState("0");
  const [manualY, setManualY] = useState("0");
  const [manualW, setManualW] = useState("800");
  const [manualH, setManualH] = useState("600");

  const [busy, setBusy] = useState<string | null>(null);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);

  const handleOpenPicker = async () => {
    setErrorMsg(null);
    setStatusMsg(null);
    setBusy("picker");
    try {
      unwrapHoneyResult(await commands.honeyOpenRegionPicker());
      setStatusMsg(t("honey.deepPlan.statusPickerOpened"));
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleClearLock = async () => {
    setErrorMsg(null);
    setBusy("clear-lock");
    try {
      unwrapHoneyResult(await commands.honeyClearRegionLock());
      onLockUpdated(null);
      setUiaElements([]);
      setStatusMsg(t("honey.deepPlan.statusLockCleared"));
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleConfirmPhysicalRect = async () => {
    const x = Number.parseInt(manualX, 10);
    const y = Number.parseInt(manualY, 10);
    const width = Number.parseInt(manualW, 10);
    const height = Number.parseInt(manualH, 10);
    if (!Number.isFinite(x) || !Number.isFinite(y) || !Number.isFinite(width) || !Number.isFinite(height) || width <= 0 || height <= 0) {
      setErrorMsg(t("honey.deepPlan.errPhysicalCoords"));
      return;
    }
    setErrorMsg(null);
    setBusy("physical-lock");
    try {
      const lock = unwrapHoneyResult(
        await commands.honeyConfirmRegionSelection({ x, y, width, height }),
      );
      onLockUpdated(lock);
      setManualRectOpen(false);
      setStatusMsg(
        t("honey.deepPlan.statusPhysicalLocked", {
          process: lock.processName,
          title: lock.windowTitle,
        }),
      );
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleInspectUia = async () => {
    if (!activeLock) {
      setErrorMsg(t("honey.deepPlan.errInspectNeedsLock"));
      return;
    }
    setErrorMsg(null);
    setBusy("uia");
    try {
      const elements = unwrapHoneyResult(await commands.honeyInspectRegionUia(activeLock.lockId));
      setUiaElements(elements);
      const hits = unwrapHoneyResult(
        await commands.honeyQueryCapabilities(
          software.id,
          capabilityQuery.trim().length > 0 ? capabilityQuery.trim() : null,
          null,
          8,
        ),
      );
      setCapabilityHits(hits);
      setStatusMsg(
        t("honey.deepPlan.statusUiaInspected", {
          elements: elements.length,
          hits: hits.length,
        }),
      );
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleCrawlSoftwareUia = async () => {
    if (!activeLock) {
      setErrorMsg(t("honey.deepPlan.errCrawlNeedsLock"));
      return;
    }
    setErrorMsg(null);
    setBusy("crawl-uia");
    try {
      const summary = unwrapHoneyResult(
        await commands.honeyCrawlSoftwareUia(software.id, activeLock.lockId),
      );
      setCrawlSummary(summary);
      setStatusMsg(
        t("honey.deepPlan.statusUiaCrawled", {
          status: summary.status,
          discovered: summary.discoveredCount,
          upserted: summary.upsertedCount,
        }),
      );
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleSearchDocs = async () => {
    const q = docQuery.trim();
    if (!q) {
      setErrorMsg(t("honey.deepPlan.errDocQueryRequired"));
      return;
    }
    setErrorMsg(null);
    setBusy("search-docs");
    try {
      const hits = unwrapHoneyResult(
        await commands.honeySearchDocChunks(software.id, q, 8),
      );
      setDocHits(hits);
      setStatusMsg(t("honey.deepPlan.statusDocsSearched", { count: hits.length }));
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleInvokeBridge = async () => {
    if (!activeLock) {
      setErrorMsg(t("honey.deepPlan.errBridgeNeedsLock"));
      return;
    }
    if (!bridgeAudited) {
      setErrorMsg(t("honey.deepPlan.errBridgeNeedsAudit"));
      return;
    }
    try {
      JSON.parse(bridgeParamsJson);
    } catch (err) {
      setErrorMsg(t("honey.deepPlan.errBridgeJson", { error: formatHoneyError(err) }));
      return;
    }
    setErrorMsg(null);
    setBusy("bridge");
    try {
      const receipt = unwrapHoneyResult(
        await commands.honeyInvokeEcosystemBridge({
          adapterId: bridgeAdapterId,
          targetHwnd: activeLock.targetHwnd,
          operation: bridgeOperation,
          paramsJson: bridgeParamsJson,
          userAudited: bridgeAudited,
        }),
      );
      setBridgeReceipt(receipt);
      setStatusMsg(
        t("honey.deepPlan.statusBridgeDone", {
          adapter: receipt.adapterId,
          operation: receipt.operation,
        }),
      );
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleAddStepToSavedWorkflow = async () => {
    const wfId = targetWorkflowId || workflows[0]?.id || "";
    if (!wfId) {
      setErrorMsg(t("honey.deepPlan.errSelectSavedWf"));
      return;
    }
    if (!pendingConfirm || !canConfirm) return;
    const step = pendingConfirm.draftStep;
    setErrorMsg(null);
    setBusy("add-saved-step");
    try {
      const targetMeta = workflows.find((w) => w.id === wfId);
      const nextStepIndex = (targetMeta?.stepCount ?? 0) + 1;
      const updated = unwrapHoneyResult(
        await commands.honeyAddWorkflowStep(wfId, {
          stepIndex: nextStepIndex,
          summaryTitle: step.summaryTitle,
          capabilityNodeId: step.capabilityNodeId,
          actionKind: step.actionKind,
          actionPayloadJson: step.actionPayloadJson,
          beforeScreenshot: step.beforeScreenshot,
          afterScreenshot: step.afterScreenshot,
          confirmRequired: true,
        }),
      );
      handleConfirmPending();
      if (onWorkflowMutated) {
        await onWorkflowMutated(updated);
      }
      setStatusMsg(
        t("honey.deepPlan.statusSavedStepAdded", {
          name: updated.name,
          count: updated.steps.length,
          revision: updated.revision,
        }),
      );
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleMoveCandidateStep = (stepId: string, direction: -1 | 1) => {
    setCandidateSteps((prev) => {
      const idx = prev.findIndex((s) => s.id === stepId);
      const targetIdx = idx + direction;
      if (idx === -1 || targetIdx < 0 || targetIdx >= prev.length) return prev;
      const next = [...prev];
      const [item] = next.splice(idx, 1);
      next.splice(targetIdx, 0, item);
      return next.map((s, i) => ({ ...s, stepIndex: i + 1 }));
    });
  };

  const handleDeleteCandidateStep = (stepId: string) => {
    setCandidateSteps((prev) =>
      prev
        .filter((s) => s.id !== stepId)
        .map((s, i) => ({ ...s, stepIndex: i + 1 })),
    );
  };

  const executeSingleStepForConfirmation = async (draftStep: WorkflowStep) => {
    if (!activeLock) {
      setErrorMsg(t("honey.deepPlan.errActionNeedsLock"));
      return;
    }
    setErrorMsg(null);
    if (!validHoneyStep(draftStep.actionKind, draftStep.actionPayloadJson)) {
      setErrorMsg(t("honey.deepPlan.invalidAction"));
      return;
    }
    setBusy("exec-step");
    try {
      if (draftStep.actionKind === "wait") {
        // Mirror replay_engine's wait bounds without dispatching a click.
        const payload = JSON.parse(draftStep.actionPayloadJson);
        const ms = payload.waitMs ?? payload.ms;
        const before = unwrapHoneyResult(await commands.honeyCaptureRegionSnapshot());
        await new Promise((resolve) => setTimeout(resolve, Number.isInteger(ms) && ms >= 0 ? Math.min(ms, 30_000) : 200));
        const after = unwrapHoneyResult(await commands.honeyCaptureRegionSnapshot());
        if (before.lockId !== activeLock.lockId || after.lockId !== activeLock.lockId ||
            !before.snapshotFilePath || !after.snapshotFilePath) {
          throw new Error(t("honey.deepPlan.verifyFirst"));
        }
        setPendingConfirm({
          lockId: activeLock.lockId,
          draftStep: { ...draftStep, beforeScreenshot: before.snapshotFilePath, afterScreenshot: after.snapshotFilePath },
        });
        setStatusMsg(t("honey.deepPlan.statusSingleStepDone"));
        return;
      }

      const action = buildGuardedActionFromStep(
        draftStep,
        activeLock,
        t("honey.deepPlan.errWaitNoClick"),
      );
      const receipt = unwrapHoneyResult(
        await commands.honeyExecuteGuardedAction({
          lockId: activeLock.lockId,
          action,
          verifyBoundsTolerancePx: null,
        }),
      );
      if (!receipt.preCapture.filePath || !receipt.postCapture.filePath || receipt.lockId !== activeLock.lockId) {
        throw new Error(t("honey.deepPlan.verifyFirst"));
      }
      setPendingConfirm({
        lockId: receipt.lockId,
        draftStep: {
          ...draftStep,
          actionPayloadJson: JSON.stringify({
            ...JSON.parse(draftStep.actionPayloadJson),
            preferredEngine: JSON.parse(receipt.actionOutputJson).engine,
            compatibleEngines: [],
            requiredCapabilities: [action.kind],
            coordinateSpace: "region-relative",
            targetFingerprint: activeLock.processName,
            retryPolicy: "pause",
            verificationPredicate: "window_identity",
            engineContractVersion: 1,
          }),
          beforeScreenshot: receipt.preCapture.filePath,
          afterScreenshot: receipt.postCapture.filePath,
        },
        receipt,
      });
      setStatusMsg(t("honey.deepPlan.statusSingleStepDone"));
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleProposeNext = async () => {
    if (!onProposeStep) {
      return;
    }
    setErrorMsg(null);
    setBusy("propose");
    try {
      const suggestion = await onProposeStep({
        softwareId: software.id,
        goal: planGoal.trim(),
        uiaElements,
      });
      if (!suggestion) {
        setStatusMsg(t("honey.deepPlan.statusNoCandidate"));
        return;
      }
      const resolvedTitle = suggestion.titleDescriptor
        ? t(
            suggestion.titleDescriptor.kind === "capability"
              ? "honey.deepPlan.proposedCapabilityTitle"
              : "honey.deepPlan.proposedElementTitle",
            { name: suggestion.titleDescriptor.target },
          )
        : suggestion.summaryTitle;
      setStepTitleInput(resolvedTitle);
      setStepKindInput(suggestion.actionKind);
      setStepPayloadInput(suggestion.actionPayloadJson);
      setSelectedCapId(suggestion.capabilityNodeId ?? "");
      setStatusMsg(t("honey.deepPlan.statusAgentProposed", { title: resolvedTitle }));
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleRunCandidateStep = async () => {
    if (pendingConfirm) {
      setErrorMsg(t("honey.deepPlan.errPendingConfirmFirst"));
      return;
    }
    const nextIdx = candidateSteps.length + 1;
    const draftStep: WorkflowStep = {
      id: `local-${Date.now()}-${nextIdx}`,
      workflowId: "draft-local",
      stepIndex: nextIdx,
      summaryTitle:
        stepTitleInput.trim() || t("honey.deepPlan.fallbackStepTitle", { index: nextIdx }),
      capabilityNodeId: selectedCapId.trim().length > 0 ? selectedCapId.trim() : null,
      actionKind: stepKindInput,
      actionPayloadJson: stepPayloadInput,
      beforeScreenshot: null,
      afterScreenshot: null,
      confirmRequired: true,
    };
    await executeSingleStepForConfirmation(draftStep);
  };

  const handleConfirmPending = () => {
    if (!pendingConfirm || !canConfirm) return;
    const confirmed = {
      ...pendingConfirm.draftStep,
      confirmedLockId: pendingConfirm.lockId,
      confirmRequired: true,
    };
    setCandidateSteps((prev) => prev.some((s) => s.id === confirmed.id)
      ? prev.map((s) => s.id === confirmed.id ? confirmed : s)
      : [...prev, { ...confirmed, stepIndex: prev.length + 1 }]);
    setPendingConfirm(null);
    setStatusMsg(t("honey.deepPlan.statusStepAdopted"));
  };

  const handleSolidify = async () => {
    if (!activeLock) {
      setErrorMsg(t("honey.deepPlan.errSolidifyNeedsLock"));
      return;
    }
    if (pendingConfirm) {
      setErrorMsg(t("honey.deepPlan.errSolidifyPending"));
      return;
    }
    if (candidateSteps.length === 0) {
      setErrorMsg(t("honey.deepPlan.errSolidifyEmpty"));
      return;
    }
    if (unverifiedIds.size > 0) {
      setErrorMsg(t("honey.deepPlan.verifyFirst"));
      return;
    }
    setErrorMsg(null);
    setBusy("solidify");
    try {
      const draft = unwrapHoneyResult(
        await commands.honeyCreateWorkflowDraft({
          softwareId: software.id,
          name:
            workflowName.trim() ||
            t("honey.deepPlan.defaultWorkflowName", { name: software.displayName }),
          description: planGoal.trim() || t("honey.deepPlan.defaultWorkflowDesc"),
          lockId: activeLock.lockId,
          steps: candidateSteps.map((s, idx) => ({
            stepIndex: idx + 1,
            summaryTitle: s.summaryTitle,
            capabilityNodeId: s.capabilityNodeId,
            actionKind: s.actionKind,
            actionPayloadJson: s.actionPayloadJson,
            beforeScreenshot: s.beforeScreenshot,
            afterScreenshot: s.afterScreenshot,
            confirmRequired: s.confirmRequired,
          })),
        }),
      );
      const solidified = unwrapHoneyResult(await commands.honeySolidifyWorkflow(draft.id));
      await onSolidified(solidified);
      setCandidateSteps([]);
      setStatusMsg(
        t("honey.deepPlan.statusSolidified", {
          name: solidified.name,
          revision: solidified.revision,
        }),
      );
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className="honey-col">
      {errorMsg && <div className="honey-banner is-error">{errorMsg}</div>}
      {statusMsg && <div className="honey-banner">{statusMsg}</div>}

      <div className="honey-card">
        <div className="honey-card-title">
          <span>{t("honey.deepPlan.step1Title")}</span>
          <span className={`honey-badge ${activeLock ? "honey-badge-accent" : ""}`}>
            {activeLock
              ? t("honey.deepPlan.lockedBadge", {
                  width: activeLock.allowedRect.width,
                  height: activeLock.allowedRect.height,
                })
              : t("honey.deepPlan.unlockedBadge")}
          </span>
        </div>
        <div className="honey-row">
          <button
            type="button"
            className="honey-btn honey-btn-primary"
            disabled={busy !== null}
            onClick={() => void handleOpenPicker()}
          >
            {t("honey.deepPlan.openPicker")}
          </button>
          <button
            type="button"
            className="honey-btn"
            disabled={!activeLock || busy !== null}
            onClick={() => void handleClearLock()}
          >
            {t("honey.deepPlan.clearLock")}
          </button>
          <button
            type="button"
            className="honey-btn"
            disabled={busy !== null}
            onClick={() => setManualRectOpen((open) => !open)}
          >
            {manualRectOpen
              ? t("honey.deepPlan.hidePhysicalRect")
              : t("honey.deepPlan.lockByPhysicalRect")}
          </button>
          <span className="honey-mono" style={{ flex: 1 }}>
            {activeLock
              ? summarizeRegionLockJson(JSON.stringify(activeLock), {
                  unbound: t("honey.regionLock.unbound"),
                  invalid: t("honey.regionLock.invalid"),
                })
              : t("honey.deepPlan.noHwndLocked")}
          </span>
        </div>
        {manualRectOpen && (
          <div className="honey-row">
            <input
              className="honey-input honey-mono"
              style={{ width: 80 }}
              aria-label={t("honey.deepPlan.physXAria")}
              value={manualX}
              onChange={(e) => setManualX(e.target.value)}
              placeholder="x"
            />
            <input
              className="honey-input honey-mono"
              style={{ width: 80 }}
              aria-label={t("honey.deepPlan.physYAria")}
              value={manualY}
              onChange={(e) => setManualY(e.target.value)}
              placeholder="y"
            />
            <input
              className="honey-input honey-mono"
              style={{ width: 90 }}
              aria-label={t("honey.deepPlan.physWAria")}
              value={manualW}
              onChange={(e) => setManualW(e.target.value)}
              placeholder="width"
            />
            <input
              className="honey-input honey-mono"
              style={{ width: 90 }}
              aria-label={t("honey.deepPlan.physHAria")}
              value={manualH}
              onChange={(e) => setManualH(e.target.value)}
              placeholder="height"
            />
            <button
              type="button"
              className="honey-btn honey-btn-primary"
              disabled={busy !== null}
              onClick={() => void handleConfirmPhysicalRect()}
            >
              {busy === "physical-lock"
                ? t("honey.deepPlan.lockingPhysical")
                : t("honey.deepPlan.confirmPhysicalRect")}
            </button>
          </div>
        )}
      </div>

      <div className="honey-card">
        <div className="honey-card-title">
          <span>{t("honey.deepPlan.step2Title")}</span>
        </div>
        <div className="honey-row">
          <label className="honey-row" style={{ cursor: "pointer" }}>
            <input
              type="checkbox"
              checked={deepUnderstand}
              onChange={(e) => setDeepUnderstand(e.target.checked)}
            />
            <span>{t("honey.deepPlan.deepUnderstandLabel")}</span>
          </label>
          <label className="honey-row" style={{ cursor: "pointer" }}>
            <input
              type="checkbox"
              checked={planFlow}
              onChange={(e) => setPlanFlow(e.target.checked)}
            />
            <span>{t("honey.deepPlan.planFlowLabel")}</span>
          </label>
        </div>
      </div>

      {deepUnderstand && (
        <div className="honey-card">
          <div className="honey-card-title">
            <span>{t("honey.deepPlan.deepCardTitle")}</span>
            <span className="honey-badge">
              {t("honey.deepPlan.controlsCount", { count: uiaElements.length })}
            </span>
          </div>
          <div className="honey-row">
            <input
              className="honey-input"
              style={{ flex: 1, minWidth: 180 }}
              placeholder={t("honey.deepPlan.capQueryPlaceholder")}
              value={capabilityQuery}
              onChange={(e) => setCapabilityQuery(e.target.value)}
            />
            <button
              type="button"
              className="honey-btn"
              disabled={!activeLock || busy !== null}
              onClick={() => void handleInspectUia()}
            >
              {busy === "uia" ? t("honey.deepPlan.inspectingUia") : t("honey.deepPlan.inspectUiaBtn")}
            </button>
            <button
              type="button"
              className="honey-btn"
              disabled={!activeLock || busy !== null}
              onClick={() => void handleCrawlSoftwareUia()}
            >
              {busy === "crawl-uia" ? t("honey.deepPlan.crawlingUia") : t("honey.deepPlan.crawlFullUiaBtn")}
            </button>
          </div>
          {crawlSummary && (
            <div
              className={`honey-banner${
                crawlSummary.status === "incomplete" ? " is-error" : ""
              }`}
            >
              <strong>{t("honey.deepPlan.crawlResultTitle")}</strong>
              status={crawlSummary.status} · attempts={crawlSummary.attempts} ·
              maxElements={crawlSummary.finalMaxElements} · discovered=
              {crawlSummary.discoveredCount} · upserted={crawlSummary.upsertedCount}
              {crawlSummary.reason ? ` · reason=${crawlSummary.reason}` : ""}
            </div>
          )}
          <div className="honey-row">
            <input
              className="honey-input"
              style={{ flex: 1, minWidth: 180 }}
              placeholder={t("honey.deepPlan.docQueryPlaceholder")}
              value={docQuery}
              onChange={(e) => setDocQuery(e.target.value)}
            />
            <button
              type="button"
              className="honey-btn"
              disabled={busy !== null}
              onClick={() => void handleSearchDocs()}
            >
              {busy === "search-docs" ? t("honey.deepPlan.searchingDocs") : t("honey.deepPlan.searchDocsBtn")}
            </button>
          </div>
          {docHits.length > 0 && (
            <div className="honey-col" style={{ maxHeight: 160, overflowY: "auto" }}>
              {docHits.map((hit) => (
                <div key={hit.chunkId} className="honey-doc-hit">
                  <div className="honey-row" style={{ justifyContent: "space-between" }}>
                    <span className="honey-mono">
                      {hit.sourceFile} · {hit.sectionPath || "root"}
                    </span>
                    <span className="honey-badge">
                      RRF {hit.rrfScore.toFixed(4)}
                    </span>
                  </div>
                  <div className="honey-label">{hit.content.slice(0, 180)}</div>
                </div>
              ))}
            </div>
          )}
          {uiaElements.length > 0 && (
            <div className="honey-col" style={{ maxHeight: 150, overflowY: "auto" }}>
              {uiaElements.slice(0, 10).map((el) => (
                <div key={el.elementToken} className="honey-step-node">
                  <span className="honey-step-summary">
                    {el.name || el.role} ({el.bounds.width}×{el.bounds.height})
                  </span>
                  <button
                    type="button"
                    className="honey-btn"
                    disabled={busy !== null}
                    onClick={() => {
                      const rx = Math.round(el.bounds.x - (activeLock?.allowedRect.x ?? 0) + el.bounds.width / 2);
                      const ry = Math.round(el.bounds.y - (activeLock?.allowedRect.y ?? 0) + el.bounds.height / 2);
                      setStepTitleInput(
                        t("honey.deepPlan.fillStepTitle", { name: el.name || el.role }),
                      );
                      setStepKindInput("invoke_menu");
                      setStepPayloadInput(
                        JSON.stringify({
                          uiaToken: el.elementToken,
                          uiaName: el.name,
                          uiaAutomationId: el.automationId,
                          rx,
                          ry,
                        }),
                      );
                    }}
                  >
                    {t("honey.deepPlan.fillCurrentStep")}
                  </button>
                </div>
              ))}
            </div>
          )}
          {capabilityHits.length > 0 && (
            <div className="honey-row">
              <span className="honey-label">{t("honey.deepPlan.bindAssetNode")}</span>
              <AppSelect
                aria-label={t("honey.deepPlan.selectAssetAria")}
                style={{ flex: 1 }}
                value={selectedCapId}
                onValueChange={setSelectedCapId}
                options={[
                  { value: "", label: t("honey.deepPlan.noAssetOption") },
                  ...capabilityHits.map(({ node }) => ({
                    value: node.id,
                    label: `${node.name} [${node.nodeKind}] (${node.id})`,
                  })),
                ]}
              />
            </div>
          )}

          <div className="honey-col" style={{ marginTop: 4 }}>
            <div className="honey-label">
              {t("honey.deepPlan.bridgeDesc")}
            </div>
            <div className="honey-row">
              <span className="honey-badge">{bridgeAdapterId}</span>
              <AppSelect
                aria-label={t("honey.deepPlan.selectBridgeOpAria")}
                style={{ flex: 1, minWidth: 180 }}
                value={bridgeOperation}
                onValueChange={(operation) => {
                  setBridgeAudited(false);
                  setBridgeOperation(operation);
                }}
                options={BRIDGE_OPERATION_OPTIONS}
              />
            </div>
            <div className="honey-row">
              <input
                className="honey-input honey-mono"
                style={{ flex: 1, minWidth: 180 }}
                aria-label={t("honey.deepPlan.bridgeParamsAria")}
                value={bridgeParamsJson}
                onChange={(e) => { setBridgeAudited(false); setBridgeParamsJson(e.target.value); }}
                placeholder="{}"
              />
              <label className="honey-row" style={{ cursor: "pointer" }}>
                <input
                  type="checkbox"
                  checked={bridgeAudited}
                  onChange={(e) => setBridgeAudited(e.target.checked)}
                />
                <span className="honey-label">{t("honey.deepPlan.bridgeAudited")}</span>
              </label>
              <button
                type="button"
                className="honey-btn"
                disabled={!activeLock || !bridgeAudited || busy !== null}
                onClick={() => void handleInvokeBridge()}
              >
                {busy === "bridge" ? t("honey.deepPlan.bridging") : t("honey.deepPlan.executeBridge")}
              </button>
            </div>
            {bridgeReceipt && (
              <div className="honey-banner honey-mono">
                {bridgeReceipt.adapterId}:{bridgeReceipt.operation} · hwnd=
                {bridgeReceipt.targetHwnd} · {bridgeReceipt.outputJson}
              </div>
            )}
          </div>
        </div>
      )}

      {planFlow && (
        <div className="honey-card">
          <div className="honey-card-title">
            <span>{t("honey.deepPlan.planCardTitle")}</span>
            <span className="honey-badge">{modelLabel}</span>
            <span className="honey-badge">
              {t("honey.deepPlan.confirmedCount", { count: candidateSteps.length - unverifiedIds.size })}
            </span>
          </div>

          <div className="honey-row">
            <input
              className="honey-input"
              style={{ flex: 1, minWidth: 200 }}
              placeholder={t("honey.deepPlan.planGoalPlaceholder")}
              value={planGoal}
              onChange={(e) => setPlanGoal(e.target.value)}
            />
            {onProposeStep && (
              <button
                type="button"
                className="honey-btn"
                disabled={busy !== null}
                onClick={() => void handleProposeNext()}
              >
                {t("honey.deepPlan.proposeNext")}
              </button>
            )}
          </div>

          <div className="honey-row">
            <input
              className="honey-input"
              style={{ flex: 2, minWidth: 180 }}
              placeholder={t("honey.deepPlan.stepTitlePlaceholder")}
              value={stepTitleInput}
              onChange={(e) => setStepTitleInput(e.target.value)}
            />
            <AppSelect
              aria-label={t("honey.deepPlan.stepKindAria")}
              style={{ flex: 1, minWidth: 140 }}
              value={stepKindInput}
              onValueChange={(value) => setStepKindInput(value as WorkflowActionKind)}
              options={[
                "click", "double_click", "right_click", "type_text", "hotkey", "invoke_menu", "wait",
              ].map((value) => ({ value, label: value }))}
            />
          </div>

          <textarea
            aria-label={t("honey.deepPlan.stepPayloadAria")}
            className="honey-textarea"
            value={stepPayloadInput}
            onChange={(e) => setStepPayloadInput(e.target.value)}
          />

          <div className="honey-row">
            <button
              type="button"
              className="honey-btn honey-btn-primary"
              disabled={!activeLock || busy !== null || pendingConfirm !== null}
              onClick={() => void handleRunCandidateStep()}
            >
              {busy === "exec-step" ? t("honey.deepPlan.runningStep") : t("honey.deepPlan.verifyStepBtn")}
            </button>
            <button
              type="button"
              className="honey-btn"
              disabled={busy !== null || pendingConfirm !== null}
              onClick={() => {
                if (!validHoneyStep(stepKindInput, stepPayloadInput)) {
                  setErrorMsg(t("honey.deepPlan.invalidAction"));
                  return;
                }
                const nextIdx = candidateSteps.length + 1;
                setCandidateSteps((prev) => [
                  ...prev,
                  {
                    id: `local-${Date.now()}-${nextIdx}`,
                    workflowId: "draft-local",
                    stepIndex: nextIdx,
                    summaryTitle:
                      stepTitleInput.trim() ||
                      t("honey.deepPlan.fallbackStepTitle", { index: nextIdx }),
                    capabilityNodeId: selectedCapId.trim() || null,
                    actionKind: stepKindInput,
                    actionPayloadJson: stepPayloadInput,
                    beforeScreenshot: null,
                    afterScreenshot: null,
                    confirmRequired: true,
                  },
                ]);
              }}
            >
              {t("honey.deepPlan.addCandidateOnly")}
            </button>
            {workflows.length > 0 && (
              <>
                <AppSelect
                  aria-label={t("honey.deepPlan.selectTargetWfAria")}
                  style={{ minWidth: 160 }}
                  value={targetWorkflowId || workflows[0]?.id || ""}
                  onValueChange={setTargetWorkflowId}
                  options={workflows.map((wf) => ({
                    value: wf.id,
                    label: `${wf.name} (v${wf.revision})`,
                  }))}
                />
                <button
                  type="button"
                  className="honey-btn"
                  disabled={busy !== null || !canConfirm}
                  onClick={() => void handleAddStepToSavedWorkflow()}
                >
                  {busy === "add-saved-step"
                    ? t("honey.deepPlan.addingSavedStep")
                    : t("honey.deepPlan.addSavedStepBtn")}
                </button>
              </>
            )}
          </div>

          {pendingConfirm && (
            <div className="honey-banner">
              <div>
                <strong>{t("honey.deepPlan.pendingConfirmTitle")}</strong>
                {pendingConfirm.draftStep.summaryTitle}
                {pendingConfirm.receipt && (
                  <span className="honey-badge">{JSON.parse(pendingConfirm.receipt.actionOutputJson).engine}</span>
                )}
              </div>
              <div className="honey-capture-grid">
                <div className="honey-col">
                  <span className="honey-label">{t("honey.deepPlan.preCaptureLabel")}</span>
                  <CapturePreviewImage
                    filePath={pendingConfirm.draftStep.beforeScreenshot}
                    alt={t("honey.deepPlan.preCaptureAlt")}
                  />
                  <div className="honey-mono">
                    {pendingConfirm.draftStep.beforeScreenshot}
                    {pendingConfirm.receipt && ` (${pendingConfirm.receipt.preCapture.width}×${pendingConfirm.receipt.preCapture.height})`}
                  </div>
                </div>
                <div className="honey-col">
                  <span className="honey-label">{t("honey.deepPlan.postCaptureLabel")}</span>
                  <CapturePreviewImage
                    filePath={pendingConfirm.draftStep.afterScreenshot}
                    alt={t("honey.deepPlan.postCaptureAlt")}
                  />
                  <div className="honey-mono">
                    {pendingConfirm.draftStep.afterScreenshot}
                    {pendingConfirm.receipt && ` (sha256: ${pendingConfirm.receipt.postCapture.sha256.slice(0, 12)}…)`}
                  </div>
                </div>
              </div>
              <div className="honey-row" style={{ marginTop: 8 }}>
                <button
                  type="button"
                  className="honey-btn honey-btn-primary"
                  disabled={!canConfirm || busy !== null}
                  onClick={handleConfirmPending}
                >
                  {t("honey.deepPlan.confirmAdopt")}
                </button>
                <button
                  type="button"
                  className="honey-btn"
                  disabled={busy !== null || !activeLock}
                  onClick={() => {
                    const retryStep = pendingConfirm.draftStep;
                    setPendingConfirm(null);
                    void executeSingleStepForConfirmation(retryStep);
                  }}
                >
                  {t("honey.deepPlan.retry")}
                </button>
                <button
                  type="button"
                  className="honey-btn honey-btn-danger"
                  disabled={busy !== null}
                  onClick={() => setPendingConfirm(null)}
                >
                  {t("honey.deepPlan.discardEdit")}
                </button>
              </div>
            </div>
          )}

          {unverifiedIds.size > 0 && (
            <div className="honey-banner">{t("honey.deepPlan.verifyFirst")}</div>
          )}
          <StepFlowList
            steps={candidateSteps}
            disabled={busy !== null || pendingConfirm !== null}
            unverifiedIds={unverifiedIds}
            onVerifyStep={activeLock ? executeSingleStepForConfirmation : undefined}
            onInspectStep={(step) => setInspectedStep(step)}
            onMoveStep={handleMoveCandidateStep}
            onDeleteStep={handleDeleteCandidateStep}
          />

          <div className="honey-row">
            <input
              className="honey-input"
              style={{ flex: 1, minWidth: 180 }}
              placeholder={t("honey.deepPlan.workflowNamePlaceholder")}
              value={workflowName}
              onChange={(e) => setWorkflowName(e.target.value)}
            />
            <button
              type="button"
              className="honey-btn honey-btn-primary"
              disabled={!activeLock || candidateSteps.length === 0 || unverifiedIds.size > 0 || pendingConfirm !== null || busy !== null}
              onClick={() => void handleSolidify()}
            >
              {busy === "solidify" ? t("honey.deepPlan.solidifying") : t("honey.deepPlan.solidifyBtn")}
            </button>
          </div>
        </div>
      )}

      {inspectedStep && (
        <StepExplosionDrawer
          step={inspectedStep}
          workflowRevision={1}
          regionLockJson={activeLock ? JSON.stringify(activeLock) : null}
          persistedInDb={false}
          onSavePersisted={async () => {}}
          onSaveDraftLocal={(updated) => {
            // Drawer fields (including screenshot paths) cannot attest to a live run.
            setCandidateSteps((prev) => prev.map((s) =>
              s.id === updated.id ? { ...updated, confirmedLockId: undefined } : s,
            ));
          }}
          onClose={() => setInspectedStep(null)}
        />
      )}
    </div>
  );
}
