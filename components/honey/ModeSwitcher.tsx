"use client";

import { useI18n } from "@/hooks/useI18n";

export type HoneyExecutionMode = "impulse" | "deep_plan" | "ready_replay";

interface ModeSwitcherProps {
  mode: HoneyExecutionMode;
  disabled: boolean;
  onChange: (mode: HoneyExecutionMode) => void;
}

const MODES: ReadonlyArray<{
  id: HoneyExecutionMode;
  titleKey: string;
  descKey: string;
}> = [
  {
    id: "impulse",
    titleKey: "honey.mode.impulse.title",
    descKey: "honey.mode.impulse.desc",
  },
  {
    id: "deep_plan",
    titleKey: "honey.mode.deepPlan.title",
    descKey: "honey.mode.deepPlan.desc",
  },
  {
    id: "ready_replay",
    titleKey: "honey.mode.readyReplay.title",
    descKey: "honey.mode.readyReplay.desc",
  },
];

export function ModeSwitcher({ mode, disabled, onChange }: ModeSwitcherProps) {
  const { t } = useI18n();
  return (
    <div className="honey-col">
      <div className="honey-mode-tabs" role="tablist" aria-label={t("honey.mode.tablistAria")}>
        {MODES.map((item) => {
          const active = mode === item.id;
          return (
            <button
              key={item.id}
              type="button"
              role="tab"
              aria-selected={active}
              disabled={disabled}
              className={`honey-mode-tab${active ? " is-active" : ""}`}
              onClick={() => onChange(item.id)}
            >
              <span className="honey-mode-tab-title">{t(item.titleKey)}</span>
              <span className="honey-mode-tab-desc">{t(item.descKey)}</span>
            </button>
          );
        })}
      </div>
      {disabled && (
        <div className="honey-banner">
          {t("honey.mode.lockedBanner")}
        </div>
      )}
    </div>
  );
}
