"use client";

import { useCallback, useEffect, useRef, useState } from "react";
import { AppSelect } from "@/components/AppSelect";
import { useI18n } from "@/hooks/useI18n";
import { listenDesktopEventNative } from "@/lib/desktop-native";
import {
  commands,
  type ActiveRegionLock,
  type ReplayResumeDecision,
  type ReplayRunId,
  type SoftwareAsset,
  type WorkflowActionKind,
  type WorkflowSnapshot,
  type WorkflowStep,
  type WorkflowStepPatch,
  type WorkflowSummary,
} from "@/lib/honey-bindings";
import { CapturePreviewImage } from "./CapturePreviewImage";
import { formatHoneyError, summarizeRegionLockJson, unwrapHoneyResult } from "./honey-utils";
import { StepExplosionDrawer } from "./StepExplosionDrawer";
import { StepFlowList, type StepVisualState } from "./StepFlowList";

export type ReplayRecoveryChoice = "manual" | "heal" | "abort";

export interface HoneyReplayProgressEvent {
  runId: string;
  workflowId: string;
  stepId: string | null;
  stepIndex: number | null;
  totalSteps: number;
  eventKind:
    | "started"
    | "step_running"
    | "step_completed"
    | "paused_anchor_drift"
    | "paused_confirm"
    | "paused_circuit_breaker"
    | "cancelled"
    | "completed"
    | "failed";
  message: string;
  beforeScreenshot: string | null;
  afterScreenshot: string | null;
  recoveryOptions: ReplayRecoveryChoice[];
  unixMs: number;
}

interface ReplayPanelProps {
  software: SoftwareAsset;
  activeLock?: ActiveRegionLock | null;
  workflows: WorkflowSummary[];
  selectedWorkflow: WorkflowSnapshot | null;
  onSelectWorkflow: (workflowId: string) => Promise<void>;
  onRefreshWorkflows: () => Promise<void>;
  onNavigationLockChange: (locked: boolean) => void;
  onRequestAgentHeal?: (args: {
    workflow: WorkflowSnapshot;
    pausedStep: WorkflowStep | null;
    reason: string;
    userConsent: boolean;
  }) => Promise<WorkflowStepPatch | null>;
}

function extractTargetHwndFromLockJson(raw: string | null | undefined): number | null {
  if (!raw || raw.trim().length === 0) return null;
  try {
    const parsed = JSON.parse(raw) as { targetHwnd?: unknown };
    return typeof parsed.targetHwnd === "number" && Number.isFinite(parsed.targetHwnd)
      ? parsed.targetHwnd
      : null;
  } catch {
    return null;
  }
}

export function ReplayPanel({
  software,
  activeLock = null,
  workflows,
  selectedWorkflow: selectedSnapshot,
  onSelectWorkflow,
  onRefreshWorkflows,
  onNavigationLockChange,
  onRequestAgentHeal,
}: ReplayPanelProps) {
  const { t } = useI18n();
  const selectedWorkflow = selectedSnapshot?.softwareId === software.id ? selectedSnapshot : null;
  const [listenerReady, setListenerReady] = useState(false);
  const [ownedRun, setOwnedRun] = useState<ReplayRunId | null>(null);
  const ownedRunRef = useRef<ReplayRunId | null>(null);
  const pendingReplay = useRef<{
    workflowId: string;
    events: HoneyReplayProgressEvent[];
  } | null>(null);
  const [activeRunId, setActiveRunId] = useState<string | null>(null);
  const [dryRun, setDryRun] = useState(false);
  const [stepStates, setStepStates] = useState<Record<string, StepVisualState>>({});
  const [latestEvent, setLatestEvent] = useState<HoneyReplayProgressEvent | null>(null);
  const sameWorkflow = ownedRun !== null && selectedWorkflow?.id === ownedRun.workflowId;
  const sameRevision = sameWorkflow && selectedWorkflow.revision === ownedRun.revision;
  const lastEvent = sameRevision ? latestEvent : null;
  const [inspectedStep, setInspectedStep] = useState<WorkflowStep | null>(null);
  const [proposedHealPatch, setProposedHealPatch] = useState<{
    stepId: string;
    patch: WorkflowStepPatch;
  } | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [addStepOpen, setAddStepOpen] = useState(false);
  const [newStepTitle, setNewStepTitle] = useState("");
  const [newStepKind, setNewStepKind] = useState<WorkflowActionKind>("click");
  const [newStepPayload, setNewStepPayload] = useState('{"rx":48,"ry":36}');
  const [newStepConfirm, setNewStepConfirm] = useState(false);

  const receiveOwnedEvent = useCallback((payload: HoneyReplayProgressEvent) => {
    const run = ownedRunRef.current;
    if (run?.runId !== payload.runId || run.workflowId !== payload.workflowId) return false;

    setLatestEvent(payload);
    const paused = payload.eventKind === "paused_anchor_drift" ||
      payload.eventKind === "paused_confirm" || payload.eventKind === "paused_circuit_breaker";
    const status = payload.eventKind === "step_running" ? "running"
      : payload.eventKind === "step_completed" ? "completed"
      : paused ? "paused" : null;
    const sid = payload.stepId;
    if (sid && status) {
      setStepStates((prev) => ({ ...prev, [sid]: status }));
    }
    const terminal = paused || payload.eventKind === "completed" || payload.eventKind === "cancelled" || payload.eventKind === "failed";
    if (terminal) {
      setActiveRunId(null);
      setBusy((current) => current === "cancel" ? null : current);
      if (!pendingReplay.current) onNavigationLockChange(false);
    }
    return terminal;
  }, [onNavigationLockChange]);

  useEffect(() => {
    let mounted = true;
    let unlistenFn: (() => void) | null = null;

    void listenDesktopEventNative<HoneyReplayProgressEvent>("honey://replay-progress", (payload) => {
      if (!mounted) return;
      const pending = pendingReplay.current;
      if (pending?.workflowId === payload.workflowId) {
        pending.events.push(payload);
      } else {
        receiveOwnedEvent(payload);
      }
    }).then((unlisten) => {
      if (mounted) {
        unlistenFn = unlisten;
        setListenerReady(true);
      } else {
        unlisten();
      }
    }).catch((err: unknown) => {
      if (mounted) setErrorMsg(formatHoneyError(err));
    });

    return () => {
      mounted = false;
      unlistenFn?.();
    };
  }, [receiveOwnedEvent]);

  const beginReplay = async (workflowId: string, action: "start" | "resume", invoke: () => Promise<ReplayRunId>) => {
    if (!listenerReady || pendingReplay.current || activeRunId) return;
    const pending = { workflowId, events: [] as HoneyReplayProgressEvent[] };
    pendingReplay.current = pending;
    onNavigationLockChange(true);
    let stillRunning = false;
    setErrorMsg(null);
    setBusy(action);
    try {
      const run = await invoke();
      if (run.workflowId !== workflowId) throw new Error(t("honey.replay.errWorkflowMismatch"));
      ownedRunRef.current = run;
      setOwnedRun(run);
      setLatestEvent(null);
      setInspectedStep(null);
      setProposedHealPatch(null);
      if (action === "start") setStepStates({});
      setActiveRunId(run.runId);
      stillRunning = true;
      for (const event of pending.events) {
        if (receiveOwnedEvent(event)) stillRunning = false;
      }
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      pendingReplay.current = null;
      if (!stillRunning) onNavigationLockChange(false);
      setBusy(null);
    }
  };

  const handleStartReplay = async () => {
    if (!selectedWorkflow) return;
    await beginReplay(selectedWorkflow.id, "start", async () => unwrapHoneyResult(
      await commands.honeyReplayWorkflow(selectedWorkflow.id, {
        dryRun,
        stopAtStep: null,
        skipConfirmPrompts: false,
      }),
    ));
  };

  const handleCancelReplay = async () => {
    if (!activeRunId) {
      return;
    }
    setErrorMsg(null);
    setBusy("cancel");
    try {
      // A cancellation request is not a terminal event.
      unwrapHoneyResult(await commands.honeyCancelReplay(activeRunId));
    } catch (err) {
      if (ownedRunRef.current?.runId === activeRunId) {
        setErrorMsg(formatHoneyError(err));
        setBusy((current) => current === "cancel" ? null : current);
      }
    }
  };

  const pausedStep = lastEvent && selectedWorkflow?.steps.find(
    (step) => step.id === lastEvent.stepId && step.stepIndex === lastEvent.stepIndex,
  );
  const pausedWithRecovery = Boolean(pausedStep && lastEvent &&
    (lastEvent.eventKind === "paused_anchor_drift" ||
      lastEvent.eventKind === "paused_confirm" ||
      lastEvent.eventKind === "paused_circuit_breaker") &&
    lastEvent.recoveryOptions.length > 0);

  const handleResumeReplay = async (decision: ReplayResumeDecision) => {
    if (!lastEvent || !pausedWithRecovery) return;
    await beginReplay(lastEvent.workflowId, "resume", async () => unwrapHoneyResult(
      await commands.honeyResumeReplay(lastEvent.runId, decision),
    ));
  };

  const handleSaveStepEdit = async (stepId: string, patch: WorkflowStepPatch) => {
    unwrapHoneyResult(await commands.honeyUpdateWorkflowStep(stepId, patch));
    setLatestEvent(null);
    setInspectedStep(null);
    setProposedHealPatch(null);
    if (selectedWorkflow) {
      await onSelectWorkflow(selectedWorkflow.id);
    }
    await onRefreshWorkflows();
  };

  const handleRebindRegion = async () => {
    if (!selectedWorkflow || !activeLock) {
      setErrorMsg(t("honey.replay.errRebindNeedsLock"));
      return;
    }
    setErrorMsg(null);
    setStatusMsg(null);
    setBusy("rebind");
    try {
      const updated = unwrapHoneyResult(
        await commands.honeyRebindWorkflowRegion(selectedWorkflow.id, activeLock.lockId),
      );
      setLatestEvent(null);
      await onSelectWorkflow(updated.id);
      await onRefreshWorkflows();
      setStatusMsg(
        t("honey.replay.statusRebound", {
          process: activeLock.processName,
          title: activeLock.windowTitle,
        }),
      );
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleResetCircuit = async () => {
    const targetHwnd =
      extractTargetHwndFromLockJson(selectedWorkflow?.regionLockJson) ??
      activeLock?.targetHwnd ??
      null;
    if (targetHwnd === null) {
      setErrorMsg(t("honey.replay.errResetNeedsHwnd"));
      return;
    }
    setErrorMsg(null);
    setStatusMsg(null);
    setBusy("reset-circuit");
    try {
      unwrapHoneyResult(await commands.honeyResetCircuit(targetHwnd));
      setStatusMsg(t("honey.replay.statusCircuitReset", { hwnd: targetHwnd }));
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleMoveStep = async (stepId: string, direction: -1 | 1) => {
    if (!selectedWorkflow) return;
    const ids = selectedWorkflow.steps.map((s) => s.id);
    const idx = ids.indexOf(stepId);
    const targetIdx = idx + direction;
    if (idx === -1 || targetIdx < 0 || targetIdx >= ids.length) return;
    const nextIds = [...ids];
    const [moved] = nextIds.splice(idx, 1);
    nextIds.splice(targetIdx, 0, moved);

    setErrorMsg(null);
    setStatusMsg(null);
    setBusy("reorder");
    try {
      const updated = unwrapHoneyResult(
        await commands.honeyReorderWorkflowSteps(selectedWorkflow.id, nextIds),
      );
      setLatestEvent(null);
      await onSelectWorkflow(updated.id);
      await onRefreshWorkflows();
      setStatusMsg(t("honey.replay.statusReordered", { revision: updated.revision }));
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleDeleteStep = async (stepId: string) => {
    if (!selectedWorkflow) return;
    setErrorMsg(null);
    setStatusMsg(null);
    setBusy("delete-step");
    try {
      const updated = unwrapHoneyResult(await commands.honeyDeleteWorkflowStep(stepId));
      setLatestEvent(null);
      if (inspectedStep?.id === stepId) {
        setInspectedStep(null);
      }
      await onSelectWorkflow(updated.id);
      await onRefreshWorkflows();
      setStatusMsg(t("honey.replay.statusStepDeleted", { revision: updated.revision }));
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleAddStep = async () => {
    if (!selectedWorkflow) return;
    const title = newStepTitle.trim();
    if (!title) {
      setErrorMsg(t("honey.replay.errNewStepTitleRequired"));
      return;
    }
    try {
      JSON.parse(newStepPayload);
    } catch (err) {
      setErrorMsg(t("honey.replay.errNewStepJson", { error: formatHoneyError(err) }));
      return;
    }
    setErrorMsg(null);
    setStatusMsg(null);
    setBusy("add-step");
    try {
      const updated = unwrapHoneyResult(
        await commands.honeyAddWorkflowStep(selectedWorkflow.id, {
          stepIndex: selectedWorkflow.steps.length + 1,
          summaryTitle: title,
          capabilityNodeId: null,
          actionKind: newStepKind,
          actionPayloadJson: newStepPayload,
          beforeScreenshot: null,
          afterScreenshot: null,
          confirmRequired: newStepConfirm,
        }),
      );
      setNewStepTitle("");
      setAddStepOpen(false);
      setLatestEvent(null);
      await onSelectWorkflow(updated.id);
      await onRefreshWorkflows();
      setStatusMsg(t("honey.replay.statusStepAdded", { revision: updated.revision }));
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleConsentHeal = async () => {
    if (!selectedWorkflow || !lastEvent || !onRequestAgentHeal) {
      return;
    }
    setErrorMsg(null);
    setBusy("heal");
    try {
      const pausedStep =
        selectedWorkflow.steps.find((s) => s.id === lastEvent.stepId) ?? null;
      const patch = await onRequestAgentHeal({
        workflow: selectedWorkflow,
        pausedStep,
        reason: lastEvent.message,
        userConsent: true,
      });
      if (patch && pausedStep) {
        setProposedHealPatch({ stepId: pausedStep.id, patch });
      }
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
      {activeRunId && (
        <div className="honey-row">
          <button
            type="button"
            className="honey-btn honey-btn-danger"
            disabled={busy !== null}
            onClick={() => void handleCancelReplay()}
          >
            {t("honey.replay.abortRelease")}
          </button>
        </div>
      )}

      <div className="honey-card">
        <div className="honey-card-title">
          <span>
            {t("honey.replay.listTitle", {
              name: software.displayName,
              version: software.version,
            })}
          </span>
          <button
            type="button"
            className="honey-btn"
            disabled={busy !== null}
            onClick={() => void onRefreshWorkflows()}
          >
            {t("honey.replay.refreshList")}
          </button>
        </div>

        {workflows.length === 0 ? (
          <div className="honey-banner">
            {t("honey.replay.emptyList")}
          </div>
        ) : (
          <div className="honey-col">
            {workflows.map((wf) => (
              <div
                key={wf.id}
                className={`honey-step-node${selectedWorkflow?.id === wf.id ? " is-active" : ""}`}
                onClick={() => { if (!activeRunId && !busy) void onSelectWorkflow(wf.id); }}
              >
                <span className="honey-step-index">v{wf.revision}</span>
                <span className="honey-step-summary">{wf.name}</span>
                <span className="honey-badge">
                  {t("honey.replay.stepsCount", { count: wf.stepCount })}
                </span>
                <span className="honey-badge honey-badge-accent">{wf.status}</span>
              </div>
            ))}
          </div>
        )}
      </div>

      {selectedWorkflow && (
        <div className="honey-card">
          <div className="honey-card-title">
            <span>
              {selectedWorkflow.name} · v{selectedWorkflow.revision}
            </span>
            <span className="honey-mono">
              {summarizeRegionLockJson(selectedWorkflow.regionLockJson, {
                unbound: t("honey.regionLock.unbound"),
                invalid: t("honey.regionLock.invalid"),
              })}
            </span>
          </div>

          <div className="honey-row">
            <label className="honey-row" style={{ cursor: "pointer" }}>
              <input
                type="checkbox"
                checked={dryRun}
                onChange={(e) => setDryRun(e.target.checked)}
              />
              <span className="honey-label">{t("honey.replay.dryRunLabel")}</span>
            </label>
            <button
              type="button"
              className="honey-btn honey-btn-primary"
              disabled={!listenerReady || Boolean(activeRunId) || busy !== null}
              onClick={() => void handleStartReplay()}
            >
              {activeRunId ? t("honey.replay.runningReplay") : t("honey.replay.startReplay")}
            </button>
            <button
              type="button"
              className="honey-btn"
              disabled={!activeLock || Boolean(activeRunId) || busy !== null}
              onClick={() => void handleRebindRegion()}
            >
              {busy === "rebind" ? t("honey.replay.rebinding") : t("honey.replay.rebindRegion")}
            </button>
            <button
              type="button"
              className="honey-btn"
              disabled={
                (extractTargetHwndFromLockJson(selectedWorkflow.regionLockJson) === null &&
                  !activeLock) ||
                Boolean(activeRunId) ||
                busy !== null
              }
              onClick={() => void handleResetCircuit()}
            >
              {busy === "reset-circuit"
                ? t("honey.replay.resettingCircuit")
                : t("honey.replay.resetCircuit")}
            </button>
            <button
              type="button"
              className="honey-btn"
              disabled={Boolean(activeRunId) || busy !== null}
              onClick={() => setAddStepOpen((open) => !open)}
            >
              {addStepOpen ? t("honey.replay.hideAddStep") : t("honey.replay.openAddStep")}
            </button>
          </div>

          {addStepOpen && (
            <div className="honey-banner honey-col">
              <div className="honey-row">
                <input
                  className="honey-input"
                  style={{ flex: 2, minWidth: 160 }}
                  placeholder={t("honey.replay.newStepTitlePlaceholder")}
                  value={newStepTitle}
                  onChange={(e) => setNewStepTitle(e.target.value)}
                />
                <AppSelect
                  aria-label={t("honey.replay.newStepKindAria")}
                  style={{ flex: 1, minWidth: 140 }}
                  value={newStepKind}
                  onValueChange={(value) => setNewStepKind(value as WorkflowActionKind)}
                  options={[
                    "click",
                    "double_click",
                    "right_click",
                    "type_text",
                    "hotkey",
                    "invoke_menu",
                    "wait",
                  ].map((value) => ({ value, label: value }))}
                />
              </div>
              <textarea
                aria-label={t("honey.replay.newStepPayloadAria")}
                className="honey-textarea"
                value={newStepPayload}
                onChange={(e) => setNewStepPayload(e.target.value)}
              />
              <div className="honey-row" style={{ justifyContent: "space-between" }}>
                <label className="honey-row" style={{ cursor: "pointer" }}>
                  <input
                    type="checkbox"
                    checked={newStepConfirm}
                    onChange={(e) => setNewStepConfirm(e.target.checked)}
                  />
                  <span className="honey-label">{t("honey.replay.confirmBeforeStep")}</span>
                </label>
                <button
                  type="button"
                  className="honey-btn honey-btn-primary"
                  disabled={busy !== null}
                  onClick={() => void handleAddStep()}
                >
                  {busy === "add-step"
                    ? t("honey.replay.addingStep")
                    : t("honey.replay.confirmAddStep")}
                </button>
              </div>
            </div>
          )}

          <StepFlowList
            steps={selectedWorkflow.steps}
            stepStates={sameRevision ? stepStates : {}}
            selectedStepId={lastEvent?.stepId ?? null}
            disabled={Boolean(activeRunId) || busy !== null}
            onInspectStep={(step) => setInspectedStep(step)}
            onMoveStep={(stepId, dir) => void handleMoveStep(stepId, dir)}
            onDeleteStep={(stepId) => void handleDeleteStep(stepId)}
          />

          {sameWorkflow && !sameRevision && (
            <div className="honey-banner">{t("honey.replay.revisionChanged")}</div>
          )}

          {lastEvent && (
            <div className={`honey-banner${pausedWithRecovery ? " is-error" : ""}`}>
              <div>
                <strong>{t("honey.replay.statusPrefix", { kind: lastEvent.eventKind })}</strong>
                {lastEvent.message}
              </div>
              {(lastEvent.beforeScreenshot || lastEvent.afterScreenshot) && (
                <div className="honey-capture-grid" style={{ marginTop: 6 }}>
                  {lastEvent.beforeScreenshot && (
                    <div className="honey-col">
                      <span className="honey-label">{t("honey.replay.preCaptureLabel")}</span>
                      <CapturePreviewImage
                        filePath={lastEvent.beforeScreenshot}
                        alt={t("honey.replay.preCaptureAlt")}
                      />
                      <div className="honey-mono">{lastEvent.beforeScreenshot}</div>
                    </div>
                  )}
                  {lastEvent.afterScreenshot && (
                    <div className="honey-col">
                      <span className="honey-label">{t("honey.replay.postCaptureLabel")}</span>
                      <CapturePreviewImage
                        filePath={lastEvent.afterScreenshot}
                        alt={t("honey.replay.postCaptureAlt")}
                      />
                      <div className="honey-mono">
                        {t("honey.replay.postCapturePathPrefix")} {lastEvent.afterScreenshot}
                      </div>
                    </div>
                  )}
                </div>
              )}
              {pausedWithRecovery && pausedStep && (
                <div className="honey-row" style={{ marginTop: 8 }}>
                  {lastEvent.eventKind === "paused_confirm" && (
                    <button
                      type="button"
                      className="honey-btn honey-btn-primary"
                      disabled={busy !== null}
                      onClick={() => void handleResumeReplay({ kind: "confirm" })}
                    >
                      {t("honey.replay.confirmContinue")}
                    </button>
                  )}
                  <button
                    type="button"
                    className="honey-btn"
                    disabled={busy !== null}
                    onClick={() => void handleResumeReplay({ kind: "skip" })}
                  >
                    {t("honey.replay.skipStep")}
                  </button>
                  <button
                    type="button"
                    className="honey-btn"
                    disabled={busy !== null}
                    onClick={() =>
                      void handleResumeReplay({
                        kind: "retry_from_step",
                        step_index: pausedStep.stepIndex,
                      })
                    }
                  >
                    {t("honey.replay.retryStep")}
                  </button>
                  <button
                    type="button"
                    className="honey-btn"
                    disabled={busy !== null}
                    onClick={() => setInspectedStep(pausedStep)}
                  >
                    {t("honey.replay.editStepReplay")}
                  </button>
                  {onRequestAgentHeal && (
                    <button
                      type="button"
                      className="honey-btn honey-btn-primary"
                      disabled={busy !== null}
                      onClick={() => void handleConsentHeal()}
                    >
                      {t("honey.replay.consentHeal")}
                    </button>
                  )}
                  <button
                    type="button"
                    className="honey-btn honey-btn-danger"
                    disabled={busy !== null}
                    onClick={() => setLatestEvent(null)}
                  >
                    {t("honey.replay.abort")}
                  </button>
                </div>
              )}
            </div>
          )}

          {sameRevision && pausedWithRecovery && proposedHealPatch && (
            <div className="honey-banner">
              <div>
                <strong>{t("honey.replay.healTitle")}</strong>
              </div>
              <div className="honey-mono">{JSON.stringify(proposedHealPatch.patch)}</div>
              <div className="honey-row" style={{ marginTop: 6 }}>
                <button
                  type="button"
                  className="honey-btn honey-btn-primary"
                  onClick={() => {
                    void handleSaveStepEdit(proposedHealPatch.stepId, proposedHealPatch.patch).then(
                      () => setProposedHealPatch(null),
                    );
                  }}
                >
                  {t("honey.replay.applyHealPatch")}
                </button>
                <button
                  type="button"
                  className="honey-btn"
                  onClick={() => setProposedHealPatch(null)}
                >
                  {t("honey.replay.cancel")}
                </button>
              </div>
            </div>
          )}
        </div>
      )}

      {inspectedStep && selectedWorkflow?.id === inspectedStep.workflowId && (
        <StepExplosionDrawer
          step={inspectedStep}
          workflowRevision={selectedWorkflow.revision}
          regionLockJson={selectedWorkflow.regionLockJson}
          persistedInDb={true}
          onSavePersisted={handleSaveStepEdit}
          onClose={() => setInspectedStep(null)}
        />
      )}
    </div>
  );
}
