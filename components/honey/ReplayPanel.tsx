"use client";

import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import {
  commands,
  type SoftwareAsset,
  type WorkflowSnapshot,
  type WorkflowStep,
  type WorkflowStepPatch,
  type WorkflowSummary,
} from "@/lib/honey-bindings";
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
  workflows: WorkflowSummary[];
  selectedWorkflow: WorkflowSnapshot | null;
  onSelectWorkflow: (workflowId: string) => Promise<void>;
  onRefreshWorkflows: () => Promise<void>;
  onRequestAgentHeal?: (args: {
    workflow: WorkflowSnapshot;
    pausedStep: WorkflowStep | null;
    reason: string;
    userConsent: boolean;
  }) => Promise<WorkflowStepPatch | null>;
}

export function ReplayPanel({
  software,
  workflows,
  selectedWorkflow,
  onSelectWorkflow,
  onRefreshWorkflows,
  onRequestAgentHeal,
}: ReplayPanelProps) {
  const [activeRunId, setActiveRunId] = useState<string | null>(null);
  const [dryRun, setDryRun] = useState(false);
  const [stepStates, setStepStates] = useState<Record<string, StepVisualState>>({});
  const [lastEvent, setLastEvent] = useState<HoneyReplayProgressEvent | null>(null);
  const [inspectedStep, setInspectedStep] = useState<WorkflowStep | null>(null);
  const [proposedHealPatch, setProposedHealPatch] = useState<{
    stepId: string;
    patch: WorkflowStepPatch;
  } | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  useEffect(() => {
    let mounted = true;
    let unlistenFn: (() => void) | null = null;

    void listen<HoneyReplayProgressEvent>("honey://replay-progress", (event) => {
      if (!mounted) {
        return;
      }
      const payload = event.payload;
      setLastEvent(payload);

      if (payload.stepId) {
        const sid = payload.stepId;
        setStepStates((prev) => {
          const next = { ...prev };
          if (payload.eventKind === "step_running") {
            next[sid] = "running";
          } else if (payload.eventKind === "step_completed") {
            next[sid] = "completed";
          } else if (
            payload.eventKind === "paused_anchor_drift" ||
            payload.eventKind === "paused_confirm" ||
            payload.eventKind === "paused_circuit_breaker"
          ) {
            next[sid] = "paused";
          }
          return next;
        });
      }

      if (
        payload.eventKind === "completed" ||
        payload.eventKind === "cancelled" ||
        payload.eventKind === "failed" ||
        payload.eventKind === "paused_anchor_drift" ||
        payload.eventKind === "paused_confirm" ||
        payload.eventKind === "paused_circuit_breaker"
      ) {
        setActiveRunId(null);
      }
    }).then((unlisten) => {
      if (mounted) {
        unlistenFn = unlisten;
      } else {
        unlisten();
      }
    });

    return () => {
      mounted = false;
      if (unlistenFn) {
        unlistenFn();
      }
    };
  }, []);

  const handleStartReplay = async () => {
    if (!selectedWorkflow) {
      return;
    }
    setErrorMsg(null);
    setProposedHealPatch(null);
    setStepStates({});
    setBusy("start");
    try {
      const run = unwrapHoneyResult(
        await commands.honeyReplayWorkflow(selectedWorkflow.id, {
          dryRun,
          stopAtStep: null,
          skipConfirmPrompts: false,
        }),
      );
      setActiveRunId(run.runId);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleCancelReplay = async () => {
    if (!activeRunId) {
      return;
    }
    setErrorMsg(null);
    setBusy("cancel");
    try {
      unwrapHoneyResult(await commands.honeyCancelReplay(activeRunId));
      setActiveRunId(null);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleSaveStepEdit = async (stepId: string, patch: WorkflowStepPatch) => {
    unwrapHoneyResult(await commands.honeyUpdateWorkflowStep(stepId, patch));
    if (selectedWorkflow) {
      await onSelectWorkflow(selectedWorkflow.id);
    }
    await onRefreshWorkflows();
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

  const pausedWithRecovery =
    lastEvent &&
    (lastEvent.eventKind === "paused_anchor_drift" ||
      lastEvent.eventKind === "paused_confirm" ||
      lastEvent.eventKind === "paused_circuit_breaker") &&
    lastEvent.recoveryOptions.length > 0;

  return (
    <div className="honey-col">
      {errorMsg && <div className="honey-banner is-error">{errorMsg}</div>}

      <div className="honey-card">
        <div className="honey-card-title">
          <span>{software.displayName} {software.version} · 已固化工作流列表</span>
          <button
            type="button"
            className="honey-btn"
            disabled={busy !== null}
            onClick={() => void onRefreshWorkflows()}
          >
            刷新列表
          </button>
        </div>

        {workflows.length === 0 ? (
          <div className="honey-banner">
            暂无已固化的工作流快照，请先在「深谋远虑」模式确认步骤并点击「确定固化」。
          </div>
        ) : (
          <div className="honey-col">
            {workflows.map((wf) => (
              <div
                key={wf.id}
                className={`honey-step-node${selectedWorkflow?.id === wf.id ? " is-active" : ""}`}
                onClick={() => void onSelectWorkflow(wf.id)}
              >
                <span className="honey-step-index">v{wf.revision}</span>
                <span className="honey-step-summary">{wf.name}</span>
                <span className="honey-badge">{wf.stepCount} 步</span>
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
              {summarizeRegionLockJson(selectedWorkflow.regionLockJson)}
            </span>
          </div>

          <div className="honey-row">
            <label className="honey-row" style={{ cursor: "pointer" }}>
              <input
                type="checkbox"
                checked={dryRun}
                onChange={(e) => setDryRun(e.target.checked)}
              />
              <span className="honey-label">干跑校验（仅检查 UIA 锚点不点击）</span>
            </label>
            <button
              type="button"
              className="honey-btn honey-btn-primary"
              disabled={Boolean(activeRunId) || busy !== null}
              onClick={() => void handleStartReplay()}
            >
              {activeRunId ? "0-LLM 回放执行中..." : "一键 0-LLM 确定性回放"}
            </button>
            {activeRunId && (
              <button
                type="button"
                className="honey-btn honey-btn-danger"
                disabled={busy !== null}
                onClick={() => void handleCancelReplay()}
              >
                中止并释放锁定
              </button>
            )}
          </div>

          <StepFlowList
            steps={selectedWorkflow.steps}
            stepStates={stepStates}
            selectedStepId={lastEvent?.stepId ?? null}
            onInspectStep={(step) => setInspectedStep(step)}
          />

          {lastEvent && (
            <div className={`honey-banner${pausedWithRecovery ? " is-error" : ""}`}>
              <div>
                <strong>回放状态 [{lastEvent.eventKind}]：</strong>
                {lastEvent.message}
              </div>
              {lastEvent.afterScreenshot && (
                <div className="honey-mono">最新留证截图：{lastEvent.afterScreenshot}</div>
              )}
              {pausedWithRecovery && (
                <div className="honey-row" style={{ marginTop: 8 }}>
                  <button
                    type="button"
                    className="honey-btn"
                    onClick={() => {
                      const target =
                        selectedWorkflow.steps.find((s) => s.id === lastEvent.stepId) ??
                        selectedWorkflow.steps[0];
                      if (target) {
                        setInspectedStep(target);
                      }
                    }}
                  >
                    手动调整（思维大爆炸）
                  </button>
                  {onRequestAgentHeal && (
                    <button
                      type="button"
                      className="honey-btn honey-btn-primary"
                      disabled={busy !== null}
                      onClick={() => void handleConsentHeal()}
                    >
                      授权并唤起 Agent 自愈
                    </button>
                  )}
                  <button
                    type="button"
                    className="honey-btn honey-btn-danger"
                    onClick={() => setLastEvent(null)}
                  >
                    中止
                  </button>
                </div>
              )}
            </div>
          )}

          {proposedHealPatch && (
            <div className="honey-banner">
              <div>
                <strong>Agent 自愈建议（等待人工确认写入，修订号将递增）：</strong>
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
                  应用自愈修补并递增版本号
                </button>
                <button
                  type="button"
                  className="honey-btn"
                  onClick={() => setProposedHealPatch(null)}
                >
                  取消
                </button>
              </div>
            </div>
          )}
        </div>
      )}

      {inspectedStep && selectedWorkflow && (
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
