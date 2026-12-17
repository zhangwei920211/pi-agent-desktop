"use client";

import { useI18n } from "@/hooks/useI18n";

interface Props {
  active: boolean;
  disabled?: boolean;
  onOpen: () => void;
}

/** The Honey entry under New Session: opens the Honey desktop automation workspace. */
export function HoneySidebarRow({ active, disabled = false, onOpen }: Props) {
  const { t } = useI18n();
  return (
    <button
      type="button"
      className={`sidebar-header-row sidebar-scheduled-row sidebar-honey-row${active ? " is-active" : ""}`}
      disabled={disabled}
      onClick={onOpen}
      aria-pressed={active}
      title={t("honey.workspace.title")}
    >
      <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
        <polygon points="12 2 20 7 20 17 12 22 4 17 4 7" />
        <circle cx="12" cy="12" r="3" />
      </svg>
      <span className="sidebar-scheduled-label">{t("honey.sidebar.label")}</span>
    </button>
  );
}
