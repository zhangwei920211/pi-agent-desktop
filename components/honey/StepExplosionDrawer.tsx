"use client";

import { useState } from "react";
import { AppSelect } from "@/components/AppSelect";
import { useI18n } from "@/hooks/useI18n";
import type {
  WorkflowActionKind,
  WorkflowStep,
  WorkflowStepPatch,
} from "@/lib/honey-bindings";
import { formatHoneyError, summarizeRegionLockJson } from "./honey-utils";
import { CapturePreviewImage } from "./CapturePreviewImage";

interface StepExplosionDrawerProps {
  step: WorkflowStep;
  workflowRevision: number;
  regionLockJson: string | null;
  persistedInDb: boolean;
  onSavePersisted: (stepId: string, patch: WorkflowStepPatch) => Promise<void>;
  onSaveDraftLocal?: (updated: WorkflowStep) => void;
  onClose: () => void;
}

const ACTION_KIND_VALUES: ReadonlyArray<WorkflowActionKind> = [
  "click",
  "double_click",
  "right_click",
  "type_text",
  "hotkey",
  "invoke_menu",
  "wait",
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
  const { t } = useI18n();
  const [summaryTitle, setSummaryTitle] = useState(step.summaryTitle);
  const [capabilityNodeId, setCapabilityNodeId] = useState(step.capabilityNodeId ?? "");
  const [actionKind, setActionKind] = useState<WorkflowActionKind>(step.actionKind);
  const [payloadJson, setPayloadJson] = useState(step.actionPayloadJson);
  const [beforeShot, setBeforeShot] = useState(step.beforeScreenshot ?? "");
  const [afterShot, setAfterShot] = useState(step.afterScreenshot ?? "");
  const [confirmRequired, setConfirmRequired] = useState(step.confirmRequired);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const actionKinds = ACTION_KIND_VALUES.map((value) => ({
    value,
    label: t(`honey.explosion.kind.${value}`),
  }));

  const handleSave = async () => {
    setError(null);
    const trimmedTitle = summaryTitle.trim();
    if (!trimmedTitle) {
      setError(t("honey.explosion.errorTitleRequired"));
      return;
    }
    try {
      JSON.parse(payloadJson);
    } catch (jsonErr) {
      setError(t("honey.explosion.errorInvalidJson", { error: formatHoneyError(jsonErr) }));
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
      aria-label={t("honey.explosion.dialogAria")}
    >
      <div className="honey-explosion-drawer">
        <div className="honey-card-title">
          <span>
            {t("honey.explosion.title", {
              index: step.stepIndex,
              revision: workflowRevision,
            })}
          </span>
          <button type="button" className="honey-btn" onClick={onClose}>
            {t("honey.explosion.close")}
          </button>
        </div>

        <div className="honey-banner">
          <div>
            <strong>{t("honey.explosion.regionTrace")}</strong>
            <span className="honey-mono">
              {summarizeRegionLockJson(regionLockJson, {
                unbound: t("honey.regionLock.unbound"),
                invalid: t("honey.regionLock.invalid"),
              })}
            </span>
          </div>
          <div>
            <strong>{t("honey.explosion.stepId")}</strong>
            <span className="honey-mono">{step.id}</span>
          </div>
        </div>

        {error && <div className="honey-banner is-error">{error}</div>}

        <div className="honey-col">
          <label className="honey-label" htmlFor="honey-exp-title">
            {t("honey.explosion.stepTitleLabel")}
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
              {t("honey.explosion.actionKindLabel")}
            </label>
            <AppSelect
              id="honey-exp-kind"
              aria-label={t("honey.explosion.actionKindLabel")}
              value={actionKind}
              onValueChange={(value) => setActionKind(value as WorkflowActionKind)}
              options={actionKinds}
            />
          </div>
          <div className="honey-col" style={{ flex: 1, minWidth: 180 }}>
            <label className="honey-label" htmlFor="honey-exp-cap">
              {t("honey.explosion.capNodeLabel")}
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
            {t("honey.explosion.payloadLabel")}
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
              {t("honey.explosion.beforeShotLabel")}
            </label>
            <input
              id="honey-exp-before"
              className="honey-input honey-mono"
              value={beforeShot}
              onChange={(e) => setBeforeShot(e.target.value)}
            />
            <CapturePreviewImage
              filePath={beforeShot.trim() || null}
              alt={t("honey.explosion.beforeShotAlt")}
            />
          </div>
          <div className="honey-col" style={{ flex: 1, minWidth: 200 }}>
            <label className="honey-label" htmlFor="honey-exp-after">
              {t("honey.explosion.afterShotLabel")}
            </label>
            <input
              id="honey-exp-after"
              className="honey-input honey-mono"
              value={afterShot}
              onChange={(e) => setAfterShot(e.target.value)}
            />
            <CapturePreviewImage
              filePath={afterShot.trim() || null}
              alt={t("honey.explosion.afterShotAlt")}
            />
          </div>
        </div>

        <label className="honey-row" style={{ cursor: "pointer" }}>
          <input
            type="checkbox"
            checked={confirmRequired}
            onChange={(e) => setConfirmRequired(e.target.checked)}
          />
          <span className="honey-label">{t("honey.explosion.confirmBeforeReplay")}</span>
        </label>

        <div className="honey-row" style={{ justifyContent: "flex-end" }}>
          <button type="button" className="honey-btn" onClick={onClose}>
            {t("honey.explosion.cancel")}
          </button>
          <button
            type="button"
            className="honey-btn honey-btn-primary"
            disabled={saving}
            onClick={() => void handleSave()}
          >
            {saving
              ? t("honey.explosion.saving")
              : persistedInDb
                ? t("honey.explosion.savePersisted")
                : t("honey.explosion.updateCandidate")}
          </button>
        </div>
      </div>
    </div>
  );
}
