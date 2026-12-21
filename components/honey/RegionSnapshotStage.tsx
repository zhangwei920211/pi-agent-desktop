"use client";

import { useEffect, useState, type KeyboardEvent as ReactKeyboardEvent, type MouseEvent as ReactMouseEvent } from "react";
import { useI18n } from "@/hooks/useI18n";
import { commands, type ActiveRegionLock } from "@/lib/honey-bindings";
import {
  formatHoneyError,
  mapSnapshotClickToScreenPoint,
  type SnapshotTargetPoint,
} from "./honey-utils";

export type SnapshotQuickAction =
  | { kind: "left_click"; x: number; y: number }
  | { kind: "double_click"; x: number; y: number }
  | { kind: "right_click"; x: number; y: number }
  | { kind: "click_and_type"; x: number; y: number; text: string };

interface RegionSnapshotStageProps {
  activeLock: ActiveRegionLock | null;
  busy: boolean;
  disabled?: boolean;
  onOpenPicker: () => void;
  onRefreshSnapshot: () => void;
  onClearLock: () => void;
  onQuickAction: (action: SnapshotQuickAction) => void;
}

type PreviewLoadState =
  | { path: string; status: "ok"; dataUrl: string }
  | { path: string; status: "error"; error: string };

export function RegionSnapshotStage(props: RegionSnapshotStageProps) {
  const lock = props.activeLock;
  // Keep component state (quickText, focus, last loaded image) across snapshot refreshes on the same lock.
  return <SnapshotStageContent key={lock?.lockId ?? "unlocked"} {...props} />;
}

function SnapshotStageContent({
  activeLock,
  busy,
  disabled = false,
  onOpenPicker,
  onRefreshSnapshot,
  onClearLock,
  onQuickAction,
}: RegionSnapshotStageProps) {
  const { t } = useI18n();
  const snapshotPath = activeLock?.snapshotFilePath?.trim() ?? "";
  const [previewState, setPreviewState] = useState<PreviewLoadState | null>(null);
  const [lastOkPreview, setLastOkPreview] = useState<{ path: string; dataUrl: string } | null>(null);
  const [marked, setMarked] = useState<{ path: string; point: SnapshotTargetPoint } | null>(null);
  const [quickText, setQuickText] = useState("");

  useEffect(() => {
    if (!snapshotPath) {
      return;
    }
    let cancelled = false;

    void commands.honeyReadCapturePreview(snapshotPath)
      .then((res) => {
        if (cancelled) return;
        if (res.status === "ok") {
          setLastOkPreview({ path: snapshotPath, dataUrl: res.data });
          setPreviewState({ path: snapshotPath, status: "ok", dataUrl: res.data });
        } else {
          setPreviewState({
            path: snapshotPath,
            status: "error",
            error: formatHoneyError(res.error),
          });
        }
      })
      .catch((err: unknown) => {
        if (cancelled) return;
        setPreviewState({
          path: snapshotPath,
          status: "error",
          error: formatHoneyError(err),
        });
      });

    return () => {
      cancelled = true;
    };
  }, [snapshotPath]);

  const latestResult = previewState?.path === snapshotPath ? previewState : null;
  const displayDataUrl = snapshotPath
    ? latestResult?.status === "ok"
      ? latestResult.dataUrl
      : latestResult?.status === "error"
        ? null
        : lastOkPreview?.dataUrl ?? null
    : null;
  const activePoint = displayDataUrl && marked?.path === snapshotPath ? marked.point : null;
  const controlsDisabled = busy || disabled;
  const centerX = activeLock
    ? activeLock.allowedRect.x + Math.floor(activeLock.allowedRect.width / 2)
    : 0;
  const centerY = activeLock
    ? activeLock.allowedRect.y + Math.floor(activeLock.allowedRect.height / 2)
    : 0;
  const targetX = activePoint ? activePoint.screenX : centerX;
  const targetY = activePoint ? activePoint.screenY : centerY;

  const handleImageClick = (event: ReactMouseEvent<HTMLImageElement>) => {
    if (!activeLock || controlsDisabled) return;
    const rect = event.currentTarget.getBoundingClientRect();
    const mapped = mapSnapshotClickToScreenPoint({
      clientX: event.clientX,
      clientY: event.clientY,
      renderedLeft: rect.left,
      renderedTop: rect.top,
      renderedWidth: rect.width,
      renderedHeight: rect.height,
      allowedRect: activeLock.allowedRect,
    });
    if (mapped) {
      event.currentTarget.parentElement?.focus({ preventScroll: true });
      setMarked({ path: snapshotPath, point: mapped });
    }
  };

  const triggerPrimaryAction = () => {
    if (!activeLock || controlsDisabled) return;
    const trimmed = quickText.trim();
    if (trimmed.length > 0) {
      onQuickAction({
        kind: "click_and_type",
        x: targetX,
        y: targetY,
        text: quickText,
      });
    } else {
      onQuickAction({
        kind: "left_click",
        x: targetX,
        y: targetY,
      });
    }
  };

  const handleStageKeyDown = (event: ReactKeyboardEvent<HTMLElement>) => {
    if (event.key === "Enter" && !event.shiftKey && !event.ctrlKey && !event.metaKey &&
        !event.altKey && !event.nativeEvent.isComposing) {
      event.preventDefault();
      if (!event.repeat) triggerPrimaryAction();
    }
  };

  if (!activeLock) {
    return (
      <section className="honey-snapshot-stage is-empty" aria-label={t("honey.stage.ariaLabel")}>
        <div className="honey-snapshot-hero">
          <div className="honey-col" style={{ gap: 6 }}>
            <div className="honey-snapshot-hero-title">{t("honey.stage.emptyTitle")}</div>
            <p className="honey-snapshot-hero-desc">{t("honey.stage.emptyDesc")}</p>
          </div>
          <button
            type="button"
            className="honey-btn honey-btn-primary honey-btn-hero"
            disabled={controlsDisabled}
            onClick={onOpenPicker}
          >
            {t("honey.stage.pickPrimaryBtn")}
          </button>
        </div>
      </section>
    );
  }

  return (
    <section
      className="honey-snapshot-stage"
      aria-label={t("honey.stage.ariaLabel")}
    >
      <div className="honey-snapshot-header">
        <div className="honey-col" style={{ gap: 4, minWidth: 0 }}>
          <div className="honey-row" style={{ flexWrap: "wrap", gap: 8 }}>
            <span className="honey-badge honey-badge-accent">{activeLock.processName}</span>
            <strong className="honey-snapshot-win-title" title={activeLock.windowTitle}>
              {activeLock.windowTitle || activeLock.processName}
            </strong>
          </div>
          <div className="honey-mono">
            {activeLock.allowedRect.width}×{activeLock.allowedRect.height} @ (
            {activeLock.allowedRect.x}, {activeLock.allowedRect.y}) · DPI{" "}
            {activeLock.dpiScale.toFixed(2)}
          </div>
        </div>

        <div className="honey-row" style={{ flexWrap: "wrap" }}>
          <button
            type="button"
            className="honey-btn honey-btn-primary"
            disabled={controlsDisabled}
            onClick={onOpenPicker}
          >
            {t("honey.stage.repickBtn")}
          </button>
          <button
            type="button"
            className="honey-btn"
            disabled={controlsDisabled}
            onClick={onRefreshSnapshot}
          >
            {t("honey.stage.refreshBtn")}
          </button>
          <button
            type="button"
            className="honey-btn"
            disabled={controlsDisabled}
            onClick={() => {
              setMarked(null);
              onClearLock();
            }}
          >
            {t("honey.stage.clearBtn")}
          </button>
        </div>
      </div>

      <div className="honey-snapshot-canvas-wrap">
        {displayDataUrl ? (
          <div className="honey-snapshot-canvas" tabIndex={0} onKeyDown={handleStageKeyDown}>
            {/* eslint-disable-next-line @next/next/no-img-element */}
            <img
              src={displayDataUrl}
              alt={t("honey.stage.snapshotAlt")}
              className="honey-snapshot-img"
              draggable={false}
              onClick={handleImageClick}
            />
            {activePoint && (
              <div
                className="honey-crosshair"
                style={{
                  left: `${(activePoint.normX * 100).toFixed(2)}%`,
                  top: `${(activePoint.normY * 100).toFixed(2)}%`,
                }}
                aria-hidden="true"
              >
                <span className="honey-crosshair-dot" />
                <span className="honey-crosshair-tag">
                  ({activePoint.screenX}, {activePoint.screenY})
                </span>
              </div>
            )}
          </div>
        ) : (
          <div className="honey-capture-fallback">
            <span>
              {!snapshotPath
                ? t("honey.stage.noSnapshotYet")
                : latestResult?.status === "error"
                  ? t("honey.preview.loadFailed", { error: latestResult.error })
                  : t("honey.preview.loading")}
            </span>
            <button
              type="button"
              className="honey-btn"
              disabled={controlsDisabled}
              onClick={onRefreshSnapshot}
            >
              {t("honey.stage.refreshBtn")}
            </button>
          </div>
        )}
      </div>

      <div className="honey-snapshot-actions">
        <div className="honey-row" style={{ justifyContent: "space-between", flexWrap: "wrap", gap: 8 }}>
          <span className="honey-label">
            {activePoint
              ? t("honey.stage.markedPointHint", {
                  x: activePoint.screenX,
                  y: activePoint.screenY,
                  rx: activePoint.relX,
                  ry: activePoint.relY,
                })
              : t("honey.stage.markPointHint", { cx: centerX, cy: centerY })}
          </span>
          {activePoint && (
            <button
              type="button"
              className="honey-btn"
              disabled={controlsDisabled}
              onClick={() => setMarked(null)}
            >
              {t("honey.stage.resetMarkBtn")}
            </button>
          )}
        </div>

        <div className="honey-row" style={{ flexWrap: "wrap", gap: 8 }}>
          <button
            type="button"
            className="honey-btn honey-btn-primary"
            disabled={controlsDisabled}
            onClick={() => {
              onQuickAction({
                kind: "left_click",
                x: targetX,
                y: targetY,
              });
            }}
          >
            {t("honey.stage.leftClickBtn")}
          </button>
          <button
            type="button"
            className="honey-btn"
            disabled={controlsDisabled}
            onClick={() => {
              onQuickAction({
                kind: "double_click",
                x: targetX,
                y: targetY,
              });
            }}
          >
            {t("honey.stage.doubleClickBtn")}
          </button>
          <button
            type="button"
            className="honey-btn"
            disabled={controlsDisabled}
            onClick={() => {
              onQuickAction({
                kind: "right_click",
                x: targetX,
                y: targetY,
              });
            }}
          >
            {t("honey.stage.rightClickBtn")}
          </button>

          <input
            className="honey-input honey-snapshot-type-input"
            placeholder={t("honey.stage.clickTypePlaceholder")}
            value={quickText}
            onKeyDown={handleStageKeyDown}
            disabled={controlsDisabled}
            onChange={(e) => setQuickText(e.target.value)}
          />
          <button
            type="button"
            className="honey-btn"
            disabled={controlsDisabled || quickText.trim().length === 0}
            onClick={() => {
              if (quickText.trim().length === 0) return;
              onQuickAction({
                kind: "click_and_type",
                x: targetX,
                y: targetY,
                text: quickText,
              });
            }}
          >
            {t("honey.stage.clickAndTypeBtn")}
          </button>
        </div>
      </div>
    </section>
  );
}
