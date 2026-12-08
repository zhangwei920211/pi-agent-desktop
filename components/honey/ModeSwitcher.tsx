"use client";

export type HoneyExecutionMode = "impulse" | "deep_plan" | "ready_replay";

interface ModeSwitcherProps {
  mode: HoneyExecutionMode;
  disabled: boolean;
  onChange: (mode: HoneyExecutionMode) => void;
}

const MODES: ReadonlyArray<{
  id: HoneyExecutionMode;
  title: string;
  desc: string;
}> = [
  {
    id: "impulse",
    title: "临时起意",
    desc: "单次轻量任务，不强制固化工作流快照",
  },
  {
    id: "deep_plan",
    title: "深谋远虑",
    desc: "框选区域、深度理解与规划、逐步截图确认后固化",
  },
  {
    id: "ready_replay",
    title: "蓄势待发",
    desc: "0-LLM 确定性回放已固化快照与实时高亮",
  },
];

export function ModeSwitcher({ mode, disabled, onChange }: ModeSwitcherProps) {
  return (
    <div className="honey-col">
      <div className="honey-mode-tabs" role="tablist" aria-label="Honey 执行模式">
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
              <span className="honey-mode-tab-title">{item.title}</span>
              <span className="honey-mode-tab-desc">{item.desc}</span>
            </button>
          );
        })}
      </div>
      {disabled && (
        <div className="honey-banner">
          请先完成当前软件的 Phase 0 初始化与可实操目录绑定，随后解锁三种执行模式。
        </div>
      )}
    </div>
  );
}
