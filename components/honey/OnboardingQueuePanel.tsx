"use client";

import { useState } from "react";
import { useI18n } from "@/hooks/useI18n";
import { isTauriDesktop, selectDirectoryNative } from "@/lib/desktop-native";
import { commands, type OnboardingQueueItem, type QueueAction, type SoftwareAsset } from "@/lib/honey-bindings";
import { formatHoneyError, unwrapHoneyResult } from "./honey-utils";

interface QueueProps {
  items: OnboardingQueueItem[];
  software: SoftwareAsset[];
  busy: boolean;
  onBusy: (action: string | null) => void;
  onRefresh: () => Promise<void>;
  onCleared: () => Promise<void>;
}

type QueueControl = Extract<QueueAction, string>;
type Operation = QueueControl | "export" | "clear";
const actions: Record<string, QueueControl[]> = {
  queued: ["start", "abort"],
  active: ["pause", "abort"],
  paused: ["resume", "abort"],
  completed: ["rebuild"],
  aborted: ["rebuild"],
};

export function OnboardingQueuePanel({ items, software, busy, onBusy, onRefresh, onCleared }: QueueProps) {
  const { t } = useI18n();
  const [pending, setPending] = useState<{ id: string; action: Operation } | null>(null);
  const [error, setError] = useState("");
  const [output, setOutput] = useState("");
  const active = items.some((task) => task.queueStatus === "active");
  const first = items.find((task) => task.queueStatus === "queued");

  const run = async (task: OnboardingQueueItem, action: Operation) => {
    if (busy || !isTauriDesktop()) return;
    setPending(null);
    onBusy("queue");
    setError("");
    setOutput("");
    try {
      if (action === "export") {
        const dir = await selectDirectoryNative();
        if (dir) setOutput(unwrapHoneyResult(await commands.honeyExportSoftwareBundle(task.softwareId, dir)));
      } else if (action === "clear") {
        unwrapHoneyResult(await commands.honeyClearSoftwareBundle(task.softwareId));
        await onCleared();
      } else {
        unwrapHoneyResult(await commands.honeyAdvanceOrPauseOnboarding(task.id, action));
      }
    } catch (err) {
      setError(formatHoneyError(err));
    } finally {
      await onRefresh().catch((err) => setError(formatHoneyError(err)));
      onBusy(null);
    }
  };

  return (
    <section className="honey-card">
      <div className="honey-card-title">
        <span>{t("honey.queue.title")}</span>
        <span className="honey-badge">{items.length}</span>
      </div>
      {error && <div role="alert" className="honey-banner is-error">{error}</div>}
      {output && <div role="status" className="honey-banner">{t("honey.queue.exported", { path: output })}</div>}
      {!items.length && <span className="honey-label">{t("honey.queue.empty")}</span>}
      {items.map((task) => {
        const asset = software.find((entry) => entry.id === task.softwareId);
        const name = asset ? `${asset.displayName} ${asset.version}` : task.softwareId;
        const controls: Operation[] = [...(actions[task.queueStatus] ?? []), "export", "clear"];
        return (
          <div key={task.id} className="honey-col honey-queue-task">
            <div className="honey-row">
              <strong>{name}</strong>
              <span className="honey-badge honey-badge-accent">{t(`honey.queue.${task.queueStatus}`)}</span>
              <span className="honey-label">{t("honey.queue.step", { step: task.currentStep, generation: task.generation })}</span>
              {task.versionDiscrepancyJson && (
                <span className="honey-badge honey-badge-danger" title={task.versionDiscrepancyJson}>{t("honey.init.discrepancy")}</span>
              )}
            </div>
            <div className="honey-row">
              {pending?.id === task.id ? (
                <>
                  <span role="alert">{t(`honey.queue.confirm.${pending.action}`, { name })}</span>
                  <button type="button" className="honey-btn honey-btn-danger" disabled={busy}
                    onClick={() => void run(task, pending.action)}>{t(`honey.queue.${pending.action}`)}</button>
                  <button type="button" className="honey-btn" onClick={() => setPending(null)}>{t("honey.explosion.cancel")}</button>
                </>
              ) : controls.map((action) => (
                <button key={action} type="button" className={action === "clear" ? "honey-btn honey-btn-danger" : "honey-btn"}
                  disabled={busy || (action === "start" && first?.id !== task.id)
                    || (active && (action === "start" || action === "resume"))
                    || (task.queueStatus === "active" && (action === "clear" || action === "export"))}
                  onClick={() => {
                    if (action === "clear" || action === "rebuild" || action === "abort") setPending({ id: task.id, action });
                    else void run(task, action);
                  }}>{t(`honey.queue.${action}`)}</button>
              ))}
            </div>
          </div>
        );
      })}
    </section>
  );
}
