"use client";

import { useEffect, useState } from "react";
import { useI18n } from "@/hooks/useI18n";
import { commands } from "@/lib/honey-bindings";
import { formatHoneyError } from "./honey-utils";

interface CapturePreviewImageProps {
  filePath: string | null;
  alt: string;
  className?: string;
}

type PreviewLoadState =
  | { path: string; status: "loading" }
  | { path: string; status: "ok"; dataUrl: string }
  | { path: string; status: "error"; error: string };

export function CapturePreviewImage({
  filePath,
  alt,
  className,
}: CapturePreviewImageProps) {
  const { t } = useI18n();
  const trimmed = filePath?.trim() ?? "";
  const [state, setState] = useState<PreviewLoadState | null>(null);

  useEffect(() => {
    if (!trimmed) {
      return;
    }
    let cancelled = false;
    setState({ path: trimmed, status: "loading" });

    void commands.honeyReadCapturePreview(trimmed)
      .then((res) => {
        if (cancelled) return;
        if (res.status === "ok") {
          setState({ path: trimmed, status: "ok", dataUrl: res.data });
        } else {
          setState({
            path: trimmed,
            status: "error",
            error: formatHoneyError(res.error),
          });
        }
      })
      .catch((err: unknown) => {
        if (cancelled) return;
        setState({
          path: trimmed,
          status: "error",
          error: formatHoneyError(err),
        });
      });

    return () => {
      cancelled = true;
    };
  }, [trimmed]);

  if (!trimmed) {
    return null;
  }

  const active = state?.path === trimmed ? state : null;

  if (active?.status === "ok") {
    return (
      <div className="honey-capture-frame">
        {/* eslint-disable-next-line @next/next/no-img-element */}
        <img
          src={active.dataUrl}
          alt={alt}
          className={className ?? "honey-capture-img"}
        />
      </div>
    );
  }

  return (
    <div className="honey-capture-fallback">
      <span>
        {active?.status === "error"
          ? t("honey.preview.loadFailed", { error: active.error })
          : t("honey.preview.loading")}
      </span>
      <span className="honey-mono">{trimmed}</span>
    </div>
  );
}
