"use client";

import { useCallback, useEffect, useState, type PointerEvent as ReactPointerEvent } from "react";
import { commands, type ScreenRect } from "@/lib/honey-bindings";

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

export function RegionPickerOverlay() {
  const [drag, setDrag] = useState<DragCoords | null>(null);
  const [busy, setBusy] = useState(false);
  const [statusMessage, setStatusMessage] = useState(
    "Drag across the target application region to lock bounds (Esc to cancel)",
  );

  useEffect(() => {
    const prevHtmlBg = document.documentElement.style.background;
    const prevBodyBg = document.body.style.background;
    document.documentElement.style.background = "transparent";
    document.body.style.background = "transparent";
    return () => {
      document.documentElement.style.background = prevHtmlBg;
      document.body.style.background = prevBodyBg;
    };
  }, []);

  const cancelSelection = useCallback(async () => {
    try {
      await commands.honeyClearRegionLock();
    } catch {
      // Window may already be closing.
    }
  }, []);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        void cancelSelection();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [cancelSelection]);

  const handlePointerDown = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (busy || event.button !== 0) {
      return;
    }
    event.currentTarget.setPointerCapture(event.pointerId);
    setDrag({
      startX: event.clientX,
      startY: event.clientY,
      currentX: event.clientX,
      currentY: event.clientY,
    });
  };

  const handlePointerMove = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (!drag || busy) {
      return;
    }
    setDrag({
      ...drag,
      currentX: event.clientX,
      currentY: event.clientY,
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
      setStatusMessage("Selection too small; drag at least 8px across target window (Esc to cancel)");
      return;
    }

    const dpr = typeof window.devicePixelRatio === "number" && window.devicePixelRatio > 0
      ? window.devicePixelRatio
      : 1;
    const screenOriginX = typeof window.screenX === "number" ? window.screenX : 0;
    const screenOriginY = typeof window.screenY === "number" ? window.screenY : 0;

    const physicalRect: ScreenRect = {
      x: Math.round((screenOriginX + left) * dpr),
      y: Math.round((screenOriginY + top) * dpr),
      width: Math.max(1, Math.round(width * dpr)),
      height: Math.max(1, Math.round(height * dpr)),
    };

    setBusy(true);
    setStatusMessage("Binding target window and locking region...");
    try {
      const result = await commands.honeyConfirmRegionSelection(physicalRect);
      if (result.status === "error") {
        setStatusMessage(`Region lock rejected: ${formatHoneyError(result.error)}`);
        setBusy(false);
      }
    } catch (error) {
      setStatusMessage(`Region lock failed: ${formatHoneyError(error)}`);
      setBusy(false);
    }
  };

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
      onPointerMove={handlePointerMove}
      onPointerUp={(e) => {
        void handlePointerUp(e);
      }}
      style={{
        position: "fixed",
        inset: 0,
        zIndex: 9999,
        cursor: busy ? "wait" : "crosshair",
        userSelect: "none",
        background: "rgba(15, 23, 42, 0.16)",
      }}
    >
      <div
        style={{
          position: "fixed",
          top: 16,
          left: "50%",
          transform: "translateX(-50%)",
          padding: "8px 14px",
          borderRadius: 8,
          background: "rgba(15, 23, 42, 0.88)",
          color: "#f8fafc",
          fontSize: 13,
          fontFamily: "var(--font-noto-mono), monospace",
          pointerEvents: "none",
          boxShadow: "0 4px 20px rgba(0, 0, 0, 0.35)",
        }}
      >
        {statusMessage}
      </div>

      {box && box.width > 0 && box.height > 0 ? (
        <div
          style={{
            position: "fixed",
            left: box.left,
            top: box.top,
            width: box.width,
            height: box.height,
            border: "2px solid #f59e0b",
            background: "rgba(245, 158, 11, 0.14)",
            pointerEvents: "none",
            boxSizing: "border-box",
          }}
        />
      ) : null}
    </div>
  );
}
