"use client";

import { useState } from "react";
import type {
  WorkflowActionKind,
  WorkflowStep,
  WorkflowStepPatch,
} from "@/lib/honey-bindings";
import { formatHoneyError, summarizeRegionLockJson } from "./honey-utils";

interface StepExplosionDrawerProps {
  step: WorkflowStep;
  workflowRevision: number;
  regionLockJson: string | null;
  persistedInDb: boolean;
  onSavePersisted: (stepId: string, patch: WorkflowStepPatch) => Promise<void>;
  onSaveDraftLocal?: (updated: WorkflowStep) => void;
  onClose: () => void;
}

const ACTION_KINDS: ReadonlyArray<{ value: WorkflowActionKind; label: string }> = [
  { value: "click", label: "click（左键点击）" },
  { value: "double_click", label: "double_click（双击）" },
  { value: "right_click", label: "right_click（右键点击）" },
  { value: "type_text", label: "type_text（键入文本）" },
  { value: "hotkey", label: "hotkey（组合快捷键）" },
  { value: "invoke_menu", label: "invoke_menu（UIA/生态桥调用）" },
  { value: "wait", label: "wait（确定性等待）" },
];

export function StepExplosionDrawer({
  step,
  workflowRevision,
  regionLockJson,
  persistedInDb,
  onSavePersisted,
  onSaveDraftLocal,
  onClose,
}: StepExplosionDrawerProps) {
  const [summaryTitle, setSummaryTitle] = useState(step.summaryTitle);
  const [capabilityNodeId, setCapabilityNodeId] = useState(step.capabilityNodeId ?? "");
  const [actionKind, setActionKind] = useState<WorkflowActionKind>(step.actionKind);
  const [payloadJson, setPayloadJson] = useState(step.actionPayloadJson);
  const [beforeShot, setBeforeShot] = useState(step.beforeScreenshot ?? "");
  const [afterShot, setAfterShot] = useState(step.afterScreenshot ?? "");
  const [confirmRequired, setConfirmRequired] = useState(step.confirmRequired);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const handleSave = async () => {
    setError(null);
    const trimmedTitle = summaryTitle.trim();
    if (!trimmedTitle) {
      setError("步骤标题不能为空。");
      return;
    }
    try {
      JSON.parse(payloadJson);
    } catch (jsonErr) {
      setError(`actionPayloadJson 必须是合法 JSON：${formatHoneyError(jsonErr)}`);
      return;
    }

    const trimmedCap = capabilityNodeId.trim();
    const trimmedBefore = beforeShot.trim();
    const trimmedAfter = afterShot.trim();

    if (!persistedInDb && onSaveDraftLocal) {
      onSaveDraftLocal({
        ...step,
        summaryTitle: trimmedTitle,
        capabilityNodeId: trimmedCap.length > 0 ? trimmedCap : null,
        actionKind,
        actionPayloadJson: payloadJson,
        beforeScreenshot: trimmedBefore.length > 0 ? trimmedBefore : null,
        afterScreenshot: trimmedAfter.length > 0 ? trimmedAfter : null,
        confirmRequired,
      });
      onClose();
      return;
    }

    setSaving(true);
    try {
      const patch: WorkflowStepPatch = {
        stepIndex: null,
        summaryTitle: trimmedTitle,
        capabilityNodeId: trimmedCap.length > 0 ? trimmedCap : null,
        clearCapabilityNode: trimmedCap.length === 0 ? true : null,
        actionKind,
        actionPayloadJson: payloadJson,
        beforeScreenshot: trimmedBefore.length > 0 ? trimmedBefore : null,
        afterScreenshot: trimmedAfter.length > 0 ? trimmedAfter : null,
        confirmRequired,
      };
      await onSavePersisted(step.id, patch);
      onClose();
    } catch (err) {
      setError(formatHoneyError(err));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div
      className="honey-explosion-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="思维大爆炸步骤详情"
    >
      <div className="honey-explosion-drawer">
        <div className="honey-card-title">
          <span>
            思维大爆炸 · 第 {step.stepIndex} 步详情（快照版本 rev {workflowRevision}）
          </span>
          <button type="button" className="honey-btn" onClick={onClose}>
            关闭
          </button>
        </div>

        <div className="honey-banner">
          <div>
            <strong>区域锁定溯源：</strong>
            <span className="honey-mono">{summarizeRegionLockJson(regionLockJson)}</span>
          </div>
          <div>
            <strong>步骤 ID：</strong>
            <span className="honey-mono">{step.id}</span>
          </div>
        </div>

        {error && <div className="honey-banner is-error">{error}</div>}

        <div className="honey-col">
          <label className="honey-label" htmlFor="honey-exp-title">
            步骤精简标题
          </label>
          <input
            id="honey-exp-title"
            className="honey-input"
            value={summaryTitle}
            onChange={(e) => setSummaryTitle(e.target.value)}
          />
        </div>

        <div className="honey-row">
          <div className="honey-col" style={{ flex: 1, minWidth: 180 }}>
            <label className="honey-label" htmlFor="honey-exp-kind">
              动作类型
            </label>
            <select
              id="honey-exp-kind"
              className="honey-select"
              value={actionKind}
              onChange={(e) => setActionKind(e.target.value as WorkflowActionKind)}
            >
              {ACTION_KINDS.map((k) => (
                <option key={k.value} value={k.value}>
                  {k.label}
                </option>
              ))}
            </select>
          </div>
          <div className="honey-col" style={{ flex: 1, minWidth: 180 }}>
            <label className="honey-label" htmlFor="honey-exp-cap">
              M1 固定资产节点 ID（可留空）
            </label>
            <input
              id="honey-exp-cap"
              className="honey-input honey-mono"
              value={capabilityNodeId}
              placeholder="capability_node_id"
              onChange={(e) => setCapabilityNodeId(e.target.value)}
            />
          </div>
        </div>

        <div className="honey-col">
          <label className="honey-label" htmlFor="honey-exp-payload">
            UIA 定位器 / 相对坐标 / 参数 JSON
          </label>
          <textarea
            id="honey-exp-payload"
            className="honey-textarea"
            value={payloadJson}
            onChange={(e) => setPayloadJson(e.target.value)}
          />
        </div>

        <div className="honey-row">
          <div className="honey-col" style={{ flex: 1, minWidth: 200 }}>
            <label className="honey-label" htmlFor="honey-exp-before">
              操作前截图留证路径（ObservationPack）
            </label>
            <input
              id="honey-exp-before"
              className="honey-input honey-mono"
              value={beforeShot}
              onChange={(e) => setBeforeShot(e.target.value)}
            />
          </div>
          <div className="honey-col" style={{ flex: 1, minWidth: 200 }}>
            <label className="honey-label" htmlFor="honey-exp-after">
              操作后截图留证路径（ObservationPack）
            </label>
            <input
              id="honey-exp-after"
              className="honey-input honey-mono"
              value={afterShot}
              onChange={(e) => setAfterShot(e.target.value)}
            />
          </div>
        </div>

        <label className="honey-row" style={{ cursor: "pointer" }}>
          <input
            type="checkbox"
            checked={confirmRequired}
            onChange={(e) => setConfirmRequired(e.target.checked)}
          />
          <span className="honey-label">回放执行到此步骤前暂停等待人工确认</span>
        </label>

        <div className="honey-row" style={{ justifyContent: "flex-end" }}>
          <button type="button" className="honey-btn" onClick={onClose}>
            取消
          </button>
          <button
            type="button"
            className="honey-btn honey-btn-primary"
            disabled={saving}
            onClick={() => void handleSave()}
          >
            {saving
              ? "保存中..."
              : persistedInDb
                ? "保存并递增版本号 (revision + 1)"
                : "更新候选步骤"}
          </button>
        </div>
      </div>
    </div>
  );
}
