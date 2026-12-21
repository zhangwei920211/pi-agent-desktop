"use client";

import { useCallback, useEffect, useState, type PointerEvent as ReactPointerEvent } from "react";
import { useI18n } from "@/hooks/useI18n";
import { commands, type LogicalSelectionRect, type ScreenRect } from "@/lib/honey-bindings";

interface DragCoords {
  startX: number;
  startY: number;
  currentX: number;
  currentY: number;
}

const MIN_SELECTION_CSS_PX = 8;

function formatHoneyError(error: unknown): string {
  if (error && typeof error === "object" && "details" in error) {
    const details = (error as { details?: unknown }).details;
    if (typeof details === "string" && details.trim().length > 0) {
      return details;
    }
  }
  return error instanceof Error ? error.message : String(error);
}

type PickerStatus =
  | { kind: "initial" }
  | { kind: "too_small" }
  | { kind: "binding" }
  | { kind: "rejected"; error: string }
  | { kind: "failed"; error: string }
  | { kind: "raw"; message: string };

interface CalibrationPicker {
  width: number;
  height: number;
  onDraw: (rect: ScreenRect) => void;
}

export function RegionPickerOverlay({ calibration }: { calibration?: CalibrationPicker } = {}) {
  const { t } = useI18n();
  const [drag, setDrag] = useState<DragCoords | null>(null);
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState<PickerStatus>({ kind: "initial" });

  useEffect(() => {
    if (calibration) return;
    const generation = Number(new URLSearchParams(location.search).get("generation"));
    // A hidden WebView may suspend animation frames until Rust reveals it.
    const reportReady = () => {
      if (!generation) return;
      void commands.honeyPickerReady(generation).then((result) => {
        if (result.status === "error") setStatus({ kind: "raw", message: formatHoneyError(result.error) });
      }).catch((e) => setStatus({ kind: "raw", message: formatHoneyError(e) }));
    };
    const frame = window.setTimeout(reportReady, 0);
    const heartbeat = window.setInterval(reportReady, 1000);
    const prevHtmlBg = document.documentElement.style.background;
    const prevBodyBg = document.body.style.background;
    document.documentElement.style.background = "transparent";
    document.body.style.background = "transparent";
    return () => {
      window.clearTimeout(frame);
      window.clearInterval(heartbeat);
      document.documentElement.style.background = prevHtmlBg;
      document.body.style.background = prevBodyBg;
    };
  }, [calibration]);

  const cancelSelection = useCallback(async () => {
    try {
      await commands.honeyCloseRegionPicker();
    } catch {
      // Window may already be closing.
    }
  }, []);

  useEffect(() => {
    if (calibration) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        void cancelSelection();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [cancelSelection, calibration]);

  const point = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (!calibration) return [event.clientX, event.clientY];
    const frame = event.currentTarget.getBoundingClientRect();
    return [Math.max(0, Math.min(frame.width, event.clientX - frame.left)),
      Math.max(0, Math.min(frame.height, event.clientY - frame.top))];
  };

  const handlePointerDown = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (busy || event.button !== 0) {
      return;
    }
    event.currentTarget.setPointerCapture(event.pointerId);
    const [x, y] = point(event);
    setDrag({
      startX: x,
      startY: y,
      currentX: x,
      currentY: y,
    });
  };

  const handlePointerMove = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (!drag || busy) {
      return;
    }
    const [x, y] = point(event);
    setDrag({
      ...drag,
      currentX: x,
      currentY: y,
    });
  };

  const handlePointerUp = async (event: ReactPointerEvent<HTMLDivElement>) => {
    if (!drag || busy) {
      return;
    }
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId);
    }

    const left = Math.min(drag.startX, drag.currentX);
    const top = Math.min(drag.startY, drag.currentY);
    const width = Math.abs(drag.currentX - drag.startX);
    const height = Math.abs(drag.currentY - drag.startY);
    setDrag(null);

    if (width < MIN_SELECTION_CSS_PX || height < MIN_SELECTION_CSS_PX) {
      setStatus({ kind: "too_small" });
      return;
    }

    if (calibration) {
      const frame = event.currentTarget.getBoundingClientRect();
      const sx = calibration.width / frame.width;
      const sy = calibration.height / frame.height;
      calibration.onDraw({ x: Math.floor(left * sx), y: Math.floor(top * sy),
        width: Math.max(1, Math.floor(width * sx)), height: Math.max(1, Math.floor(height * sy)) });
      return;
    }

    const selection: LogicalSelectionRect = {
      x: left,
      y: top,
      width: Math.max(1, width),
      height: Math.max(1, height),
      originPhysicalX: null,
      originPhysicalY: null,
      dpiScale: null,
    };

    setBusy(true);
    setStatus({ kind: "binding" });
    try {
      const result = await commands.honeyConfirmLogicalRegionSelection(selection, null);
      if (result.status === "error") {
        setStatus({ kind: "rejected", error: formatHoneyError(result.error) });
        setBusy(false);
      }
    } catch (error) {
      setStatus({ kind: "failed", error: formatHoneyError(error) });
      setBusy(false);
    }
  };

  const statusMessage =
    status.kind === "initial"
      ? t("honey.picker.initialHint")
      : status.kind === "too_small"
        ? t("honey.picker.tooSmall")
        : status.kind === "binding"
          ? t("honey.picker.binding")
          : status.kind === "rejected"
            ? t("honey.picker.rejected", { error: status.error })
            : status.kind === "failed"
              ? t("honey.picker.failed", { error: status.error })
              : status.message;

  const box = drag
    ? {
        left: Math.min(drag.startX, drag.currentX),
        top: Math.min(drag.startY, drag.currentY),
        width: Math.abs(drag.currentX - drag.startX),
        height: Math.abs(drag.currentY - drag.startY),
      }
    : null;

  return (
    <div
      onPointerDown={handlePointerDown}
      onPointerCancel={() => { setDrag(null); if (!calibration) void cancelSelection(); }}
      onPointerMove={handlePointerMove}
      onPointerUp={(e) => {
        void handlePointerUp(e);
      }}
      className="honey-region-picker"
      aria-busy={busy}
    >
      {!calibration && <div className="honey-region-picker-hint">{statusMessage}</div>}

      {box && box.width > 0 && box.height > 0 ? (
        <div className="honey-region-picker-selection" style={box} />
      ) : null}
    </div>
  );
}
