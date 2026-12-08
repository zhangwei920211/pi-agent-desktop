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

export function summarizeRegionLockJson(raw: string | null | undefined): string {
  if (!raw || raw.trim().length === 0) {
    return "未绑定区域锁";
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
    return "区域锁元数据已损坏";
  }
}
