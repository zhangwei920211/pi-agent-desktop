"use client";

import { useEffect, useState } from "react";
import { AppSelect } from "@/components/AppSelect";
import { useI18n } from "@/hooks/useI18n";
import { commands, type EngineInfo } from "@/lib/honey-bindings";
import { formatHoneyError, unwrapHoneyResult } from "./honey-utils";

const ENGINE_OPERATIONS = [
  "click",
  "drag",
  "scroll",
  "type_text",
  "hotkey",
  "invoke_element",
  "screenshot",
  "get_window_state",
  "list_apps",
  "list_windows",
];

export function EnginePanel() {
  const { t } = useI18n();
  const [rows, setRows] = useState<EngineInfo[]>([]);
  const [state, setState] = useState("");
  const [op, setOp] = useState("click");
  const [route, setRoute] = useState<string[]>([]);
  const [error, setError] = useState("");
  const [busyIds, setBusyIds] = useState<string[]>([]);
  const [revision, setRevision] = useState(0);

  useEffect(() => {
    let active = true;
    const refresh = async () => {
      try {
        const [list, settings, status, order] = await Promise.all([
          commands.honeyListEngines(), commands.honeyGetRoutingSettings(),
          commands.honeyGetInputStatus(), commands.honeyExplainRoute(op),
        ]);
        if (!active) return;
        const disabled = unwrapHoneyResult(settings);
        setRows(unwrapHoneyResult(list).map(row => ({ ...row, enabled: !disabled.includes(row.id) })));
        setState(unwrapHoneyResult(status));
        setRoute(unwrapHoneyResult(order));
      } catch (err) { if (active) setError(formatHoneyError(err)); }
    };
    void refresh();
    const timer = setInterval(refresh, 2500);
    return () => { active = false; clearInterval(timer); };
  }, [op, revision]);

  const run = async (id: string, action: () => Promise<unknown>) => {
    setBusyIds(ids => [...ids, id]);
    setError("");
    try { await action(); }
    catch (err) { setError(formatHoneyError(err)); }
    finally {
      setBusyIds(ids => ids.filter(current => current !== id));
      setRevision(v => v + 1);
    }
  };
  const stopped = state === "EmergencyStopped";
  return (
    <section className="honey-card">
      <div className="honey-row">
        <strong>{t("honey.engine.title")}</strong>
        <span aria-live="polite">{state}</span>
        <button type="button" className="honey-btn honey-btn-danger"
          disabled={busyIds.includes("input-control")}
          onClick={() => void run("input-control", async () => unwrapHoneyResult(stopped
            ? await commands.honeyResumeInput() : await commands.honeyEmergencyStop()))}>
          {stopped ? t("honey.engine.allowNewTasks") : t("honey.engine.emergencyStop")}
        </button>
        <kbd>Ctrl + Alt + Shift + F12</kbd>
      </div>
      {rows.map(row => (
        <div className="honey-row" key={row.id}>
          <label><input type="checkbox" checked={row.enabled} disabled={busyIds.includes(row.id)}
            onChange={() => void run(row.id, async () => unwrapHoneyResult(await commands.honeyUpdateRoutingSettings(row.id, !row.enabled)))} /> {row.id}</label>
          <span>{!row.installed ? t("honey.engine.missing") : row.ready ? t("honey.engine.ready") : t("honey.engine.onDemand")}</span>
          <button type="button" className="honey-btn" disabled={busyIds.includes(row.id) || !row.enabled || stopped}
            onClick={() => void run(row.id, async () => unwrapHoneyResult(await commands.honeyCheckEngineHealth(row.id)))}>
            {t("honey.engine.check")}
          </button>
          {row.failures > 0 && <span>{t("honey.engine.failures")} × {row.failures}</span>}
        </div>
      ))}
      <div className="honey-row">
        <span>{t("honey.engine.candidateOrder")}</span>
        <AppSelect
          aria-label={t("honey.engine.operationAria")}
          style={{ width: 190 }}
          value={op}
          onValueChange={setOp}
          options={ENGINE_OPERATIONS.map((v) => ({ value: v, label: v }))}
        />
        <span>{route.join(" → ") || "—"}</span>
      </div>
      {rows[0]?.lastRoute && <div className="honey-mono">{rows[0].lastRoute}</div>}
      {error && <div role="alert" className="honey-banner is-error">{error}</div>}
    </section>
  );
}
