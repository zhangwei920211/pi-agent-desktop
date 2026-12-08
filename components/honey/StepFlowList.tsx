"use client";

import type { WorkflowStep } from "@/lib/honey-bindings";

export type StepVisualState = "idle" | "running" | "completed" | "paused";

interface StepFlowListProps {
  steps: WorkflowStep[];
  stepStates?: Record<string, StepVisualState>;
  selectedStepId?: string | null;
  onInspectStep: (step: WorkflowStep) => void;
}

export function StepFlowList({
  steps,
  stepStates,
  selectedStepId,
  onInspectStep,
}: StepFlowListProps) {
  if (steps.length === 0) {
    return (
      <div className="honey-banner">
        暂无步骤节点。请在「深谋远虑」逐步确认操作，或导入规划步骤后固化。
      </div>
    );
  }

  return (
    <div className="honey-col">
      <div className="honey-label">
        极简步骤流（双击任意节点展开「思维大爆炸」详情与参数编辑）
      </div>
      <div className="honey-step-flow" role="list">
        {steps.map((step) => {
          const state = stepStates?.[step.id] ?? "idle";
          const isSelected = selectedStepId === step.id;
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
              title="双击展开思维大爆炸详情"
              className={`honey-step-node${stateClass}`}
              onDoubleClick={() => onInspectStep(step)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  onInspectStep(step);
                }
              }}
            >
              <span className="honey-step-index">{step.stepIndex}</span>
              <span className="honey-step-summary">{step.summaryTitle}</span>
              {step.capabilityNodeId && (
                <span className="honey-badge" title={`关联资产: ${step.capabilityNodeId}`}>
                  资产已溯源
                </span>
              )}
              {step.confirmRequired && (
                <span className="honey-badge honey-badge-accent">需确认</span>
              )}
              {state !== "idle" && (
                <span
                  className={`honey-badge ${
                    state === "paused" ? "honey-badge-danger" : "honey-badge-accent"
                  }`}
                >
                  {state === "running"
                    ? "执行中"
                    : state === "completed"
                      ? "已完成"
                      : "已暂停"}
                </span>
              )}
            </div>
          );
        })}
      </div>
    </div>
  );
}
