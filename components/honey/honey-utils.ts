import type { HoneyError, Result } from "@/lib/honey-bindings";

export function formatHoneyError(error: unknown): string {
  if (error && typeof error === "object") {
    const maybe = error as Partial<HoneyError> & { message?: string };
    if (typeof maybe.code === "string" && typeof maybe.details === "string") {
      return `[${maybe.code}] ${maybe.details}`;
    }
    if (typeof maybe.message === "string" && maybe.message.trim().length > 0) {
      return maybe.message;
    }
  }
  return String(error);
}

export function unwrapHoneyResult<T>(res: Result<T, HoneyError>): T {
  if (res.status === "ok") {
    return res.data;
  }
  throw new Error(formatHoneyError(res.error));
}

export interface RegionLockSummaryLabels {
  unbound?: string;
  invalid?: string;
}

export function summarizeRegionLockJson(
  raw: string | null | undefined,
  labels?: RegionLockSummaryLabels,
): string {
  if (!raw || raw.trim().length === 0) {
    return labels?.unbound ?? "No region lock bound";
  }
  try {
    const parsed = JSON.parse(raw) as {
      processName?: string;
      windowTitle?: string;
      allowedRect?: { x: number; y: number; width: number; height: number };
    };
    const proc = parsed.processName || "window";
    const rect = parsed.allowedRect;
    if (rect) {
      return `${proc} · ${rect.width}×${rect.height} @ (${rect.x},${rect.y})`;
    }
    return proc;
  } catch {
    return labels?.invalid ?? "Corrupted region lock metadata";
  }
}

export interface SnapshotTargetPoint {
  screenX: number;
  screenY: number;
  relX: number;
  relY: number;
  normX: number;
  normY: number;
}

export interface MapSnapshotClickInput {
  clientX: number;
  clientY: number;
  renderedLeft: number;
  renderedTop: number;
  renderedWidth: number;
  renderedHeight: number;
  allowedRect: { x: number; y: number; width: number; height: number };
}

/**
 * Maps a click inside a rendered region snapshot `<img>` to clamped physical desktop coordinates
 * guaranteed to fall within `[allowedRect.x, allowedRect.x + width - 1] x [allowedRect.y, allowedRect.y + height - 1]`.
 */
export function mapSnapshotClickToScreenPoint(
  input: MapSnapshotClickInput,
): SnapshotTargetPoint | null {
  const {
    clientX,
    clientY,
    renderedLeft,
    renderedTop,
    renderedWidth,
    renderedHeight,
    allowedRect,
  } = input;
  if (
    !Number.isFinite(renderedWidth) ||
    !Number.isFinite(renderedHeight) ||
    renderedWidth <= 0 ||
    renderedHeight <= 0 ||
    allowedRect.width <= 0 ||
    allowedRect.height <= 0
  ) {
    return null;
  }

  const normX = Math.min(1, Math.max(0, (clientX - renderedLeft) / renderedWidth));
  const normY = Math.min(1, Math.max(0, (clientY - renderedTop) / renderedHeight));
  const maxRelX = Math.max(0, allowedRect.width - 1);
  const maxRelY = Math.max(0, allowedRect.height - 1);
  const relX = Math.min(maxRelX, Math.max(0, Math.floor(normX * allowedRect.width)));
  const relY = Math.min(maxRelY, Math.max(0, Math.floor(normY * allowedRect.height)));
  return {
    screenX: allowedRect.x + relX,
    screenY: allowedRect.y + relY,
    relX,
    relY,
    normX,
    normY,
  };
}
