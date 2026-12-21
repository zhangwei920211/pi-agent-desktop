"use client";

import { useI18n } from "@/hooks/useI18n";
import type { WorkflowStep } from "@/lib/honey-bindings";

export type StepVisualState = "idle" | "running" | "completed" | "paused";

interface StepFlowListProps {
  steps: WorkflowStep[];
  stepStates?: Record<string, StepVisualState>;
  selectedStepId?: string | null;
  disabled?: boolean;
  unverifiedIds?: ReadonlySet<string>;
  onVerifyStep?: (step: WorkflowStep) => void;
  onInspectStep: (step: WorkflowStep) => void;
  onMoveStep?: (stepId: string, direction: -1 | 1) => void;
  onDeleteStep?: (stepId: string) => void;
}

export function StepFlowList({
  steps,
  stepStates,
  selectedStepId,
  disabled = false,
  unverifiedIds,
  onVerifyStep,
  onInspectStep,
  onMoveStep,
  onDeleteStep,
}: StepFlowListProps) {
  const { t } = useI18n();

  if (steps.length === 0) {
    return (
      <div className="honey-banner">
        {t("honey.stepFlow.empty")}
      </div>
    );
  }

  return (
    <div className="honey-col">
      <div className="honey-label">
        {t("honey.stepFlow.hint")}
      </div>
      <div className="honey-step-flow" role="list">
        {steps.map((step, idx) => {
          const state = stepStates?.[step.id] ?? "idle";
          const isSelected = selectedStepId === step.id;
          const canInspect = !disabled || !unverifiedIds;
          const stateClass =
            state === "running" || isSelected
              ? " is-active"
              : state === "completed"
                ? " is-done"
                : state === "paused"
                  ? " is-paused"
                  : "";

          return (
            <div
              key={step.id}
              role="listitem"
              tabIndex={0}
              title={t("honey.stepFlow.hint")}
              className={`honey-step-node${stateClass}`}
              onDoubleClick={() => canInspect && onInspectStep(step)}
              onKeyDown={(e) => {
                if (canInspect && e.target === e.currentTarget && e.key === "Enter") {
                  e.preventDefault();
                  onInspectStep(step);
                }
              }}
            >
              <span className="honey-step-index">{step.stepIndex}</span>
              <span className="honey-step-summary">{step.summaryTitle}</span>
              {step.capabilityNodeId && (
                <span
                  className="honey-badge"
                  title={t("honey.stepFlow.assetBadgeTitle", { id: step.capabilityNodeId })}
                >
                  {t("honey.stepFlow.assetTraced")}
                </span>
              )}
              {unverifiedIds ? (
                <span className="honey-badge">
                  {t(unverifiedIds.has(step.id) ? "honey.deepPlan.unverified" : "honey.deepPlan.confirmed")}
                </span>
              ) : step.confirmRequired && (
                <span className="honey-badge honey-badge-accent">
                  {t("honey.stepFlow.confirmRequired")}
                </span>
              )}
              {state !== "idle" && (
                <span
                  className={`honey-badge ${
                    state === "paused" ? "honey-badge-danger" : "honey-badge-accent"
                  }`}
                >
                  {state === "running"
                    ? t("honey.stepFlow.state.running")
                    : state === "completed"
                      ? t("honey.stepFlow.state.completed")
                      : t("honey.stepFlow.state.paused")}
                </span>
              )}
              {(onMoveStep || onDeleteStep) && (
                <div
                  className="honey-step-actions"
                  onDoubleClick={(e) => e.stopPropagation()}
                  onClick={(e) => e.stopPropagation()}
                >
                  {unverifiedIds?.has(step.id) && (
                    <button
                      type="button"
                      className="honey-btn honey-btn-xs"
                      disabled={disabled || !onVerifyStep}
                      onClick={() => onVerifyStep?.(step)}
                    >
                      {t("honey.deepPlan.verifyStepBtn")}
                    </button>
                  )}
                  {onMoveStep && (
                    <>
                      <button
                        type="button"
                        className="honey-btn honey-btn-xs"
                        aria-label={t("honey.stepFlow.moveUpAria", { index: step.stepIndex })}
                        title={t("honey.stepFlow.moveUp")}
                        disabled={disabled || idx === 0}
                        onClick={() => onMoveStep(step.id, -1)}
                      >
                        ↑
                      </button>
                      <button
                        type="button"
                        className="honey-btn honey-btn-xs"
                        aria-label={t("honey.stepFlow.moveDownAria", { index: step.stepIndex })}
                        title={t("honey.stepFlow.moveDown")}
                        disabled={disabled || idx === steps.length - 1}
                        onClick={() => onMoveStep(step.id, 1)}
                      >
                        ↓
                      </button>
                    </>
                  )}
                  {onDeleteStep && (
                    <button
                      type="button"
                      className="honey-btn honey-btn-xs honey-btn-danger"
                      aria-label={t("honey.stepFlow.deleteAria", { index: step.stepIndex })}
                      title={t("honey.stepFlow.delete")}
                      disabled={disabled}
                      onClick={() => onDeleteStep(step.id)}
                    >
                      {t("honey.stepFlow.delete")}
                    </button>
                  )}
                </div>
              )}
            </div>
          );
        })}
      </div>
    </div>
  );
}
