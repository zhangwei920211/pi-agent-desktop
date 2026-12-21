"use client";

import { useCallback, useEffect, useState } from "react";
import { useI18n } from "@/hooks/useI18n";
import {
  commands,
  type AdapterConfig,
  type AdapterHealthReport,
  type AdaptersPolicySummary,
  type AuditEventRecord,
  type HoneyFoundationInfo,
  type SidecarHealthReport,
} from "@/lib/honey-bindings";
import { EnginePanel } from "./EnginePanel";
import { formatHoneyError, unwrapHoneyResult } from "./honey-utils";

interface HoneySettingsPanelProps {
  desktopRuntime: boolean;
}

function disabledByPolicy(report: AdapterHealthReport) {
  return /disabled by policy/i.test(report.message);
}

export function HoneySettingsPanel({ desktopRuntime }: HoneySettingsPanelProps) {
  const { t } = useI18n();
  const [foundation, setFoundation] = useState<HoneyFoundationInfo | null>(null);
  const [sidecar, setSidecar] = useState<SidecarHealthReport | null>(null);
  const [policy, setPolicy] = useState<AdaptersPolicySummary | null>(null);
  const [adapterHealth, setAdapterHealth] = useState<Record<string, AdapterHealthReport>>({});
  const [editingDrafts, setEditingDrafts] = useState<
    Record<string, { executable: string; argsText: string; notes: string }>
  >({});
  const [auditEvents, setAuditEvents] = useState<AuditEventRecord[]>([]);
  const [auditLimit, setAuditLimit] = useState<number>(30);
  const [busy, setBusy] = useState<string | null>(null);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  const syncDrafts = (summary: AdaptersPolicySummary) => {
    const next: Record<string, { executable: string; argsText: string; notes: string }> = {};
    for (const adapter of summary.adapters) {
      next[adapter.id] = {
        executable: adapter.executable,
        argsText: (adapter.args ?? []).join(" "),
        notes: adapter.notes ?? "",
      };
    }
    setEditingDrafts(next);
  };

  const refreshAll = useCallback(
    async (limit = auditLimit) => {
      if (!desktopRuntime) return;
      setErrorMsg(null);
      setBusy("refresh");
      try {
        const [fRes, aRes, eRes] = await Promise.all([
          commands.honeyFoundationInfo(),
          commands.honeyListAdapters(),
          commands.honeyListAuditEvents(limit),
        ]);
        setFoundation(unwrapHoneyResult(fRes));
        const adaptersSummary = unwrapHoneyResult(aRes);
        setPolicy(adaptersSummary);
        syncDrafts(adaptersSummary);
        setAuditEvents(unwrapHoneyResult(eRes));
      } catch (err) {
        setErrorMsg(formatHoneyError(err));
      } finally {
        setBusy(null);
      }
    },
    [auditLimit, desktopRuntime],
  );

  useEffect(() => {
    void refreshAll(30);
  }, [refreshAll]);

  const handleCheckAdapter = async (adapterId: string) => {
    setErrorMsg(null);
    setStatusMsg(null);
    setBusy(`check-${adapterId}`);
    try {
      const report = unwrapHoneyResult(await commands.honeyCheckAdapterHealth(adapterId));
      setAdapterHealth((prev) => ({ ...prev, [adapterId]: report }));
      setStatusMsg(
        t("honey.settings.statusAdapterChecked", {
          id: adapterId,
          status: disabledByPolicy(report)
            ? t("honey.settings.policyDisabled")
            : report.healthy ? t("honey.settings.available") : t("honey.settings.unavailable"),
          message: report.message,
        }),
      );
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleUpdateAdapter = async (nextConfig: AdapterConfig) => {
    setErrorMsg(null);
    setStatusMsg(null);
    setBusy(`save-${nextConfig.id}`);
    try {
      const updated = unwrapHoneyResult(await commands.honeyUpdateAdapterConfig(nextConfig));
      setPolicy(updated);
      setAdapterHealth((prev) => {
        const next = { ...prev };
        delete next[nextConfig.id];
        return next;
      });
      syncDrafts(updated);
      setStatusMsg(t("honey.settings.statusAdapterSaved", { id: nextConfig.id }));
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleRefreshAudit = async (limit: number) => {
    setAuditLimit(limit);
    setErrorMsg(null);
    setBusy("audit");
    try {
      const events = unwrapHoneyResult(await commands.honeyListAuditEvents(limit));
      setAuditEvents(events);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className="honey-card honey-settings-section">
      <div className="honey-card-title">
        <span>{t("honey.settings.title")}</span>
        <button
          type="button"
          className="honey-btn"
          disabled={!desktopRuntime || busy !== null}
          onClick={() => void refreshAll(auditLimit)}
        >
          {busy === "refresh" ? t("honey.settings.refreshing") : t("honey.settings.refreshAll")}
        </button>
      </div>

      {desktopRuntime && <EnginePanel />}
      {!desktopRuntime && (
        <div className="honey-banner">
          {t("honey.settings.browserDisabled")}
        </div>
      )}
      {errorMsg && <div className="honey-banner is-error">{errorMsg}</div>}
      {statusMsg && <div className="honey-banner">{statusMsg}</div>}

      {foundation && (
        <div className="honey-banner">
          <div>
            <strong>{t("honey.settings.runtimeBase")}</strong>
            {foundation.productName} · {t("honey.settings.dataDir")}{" "}
            <span className="honey-mono">{foundation.dataDir}</span>
          </div>
          <div className="honey-mono">clock unixMs = {foundation.unixMs}</div>
        </div>
      )}

      <button type="button" className="honey-btn" disabled={!desktopRuntime || busy !== null}
        onClick={() => void commands.honeySidecarHealth().then((result) => setSidecar(unwrapHoneyResult(result))).catch((err) => setErrorMsg(formatHoneyError(err)))}>
        {t("honey.settings.probeSidecar")}
      </button>
      {sidecar && (
        <div className={`honey-banner${sidecar.available && sidecar.contractMatched ? "" : " is-error"}`}>
          <div>
            <strong>{t("honey.settings.sidecarTitle")}</strong>
            {sidecar.available ? t("honey.settings.available") : t("honey.settings.unavailable")} · {t("honey.settings.version")}{" "}
            <span className="honey-mono">{sidecar.driverVersion ?? "unknown"}</span> · {t("honey.settings.contract")}{" "}
            <span className="honey-mono">{sidecar.contractVersion}</span> (
            {sidecar.contractMatched ? t("honey.settings.matched") : t("honey.settings.mismatched")}) · {t("honey.settings.protocol")}{" "}
            <span className="honey-mono">{sidecar.expectedMcpProtocol}</span>
          </div>
          <div className="honey-mono">
            source={sidecar.source ?? "none"} · activeChildren={sidecar.activeChildren} ·{" "}
            {sidecar.binaryPath ?? t("honey.settings.unresolvedDriver")}
          </div>
          {sidecar.uiaHelperPath && (
            <div className="honey-mono">uiaHelper={sidecar.uiaHelperPath}</div>
          )}
          <div className="honey-label">{sidecar.message}</div>
        </div>
      )}

      {policy && (
        <div className="honey-col">
          <div className="honey-row" style={{ justifyContent: "space-between" }}>
            <span className="honey-label">
              {t("honey.settings.tier1Domains")}
            </span>
            <span className="honey-mono">{policy.configPath}</span>
          </div>
          <div className="honey-row">
            {policy.tier1FixedDomains.map((domain) => (
              <span key={domain} className="honey-badge honey-badge-accent">
                {domain}
              </span>
            ))}
          </div>

          <div className="honey-label" style={{ marginTop: 4 }}>
            {t("honey.settings.tier2Adapters", { version: policy.schemaVersion })}
          </div>
          <div className="honey-col">
            {policy.adapters.map((adapter) => {
              const draft = editingDrafts[adapter.id] ?? {
                executable: adapter.executable,
                argsText: (adapter.args ?? []).join(" "),
                notes: adapter.notes ?? "",
              };
              const health = adapterHealth[adapter.id];
              return (
                <div key={adapter.id} className="honey-adapter-card">
                  <div className="honey-row" style={{ justifyContent: "space-between" }}>
                    <div className="honey-row">
                      <strong>{adapter.id}</strong>
                      <span className="honey-badge">{adapter.kind}</span>
                      <span
                        className={`honey-badge ${
                          adapter.enabled ? "honey-badge-accent" : ""
                        }`}
                      >
                        {adapter.enabled ? t("honey.settings.enabled") : t("honey.settings.disabled")}
                      </span>
                    </div>
                    <div className="honey-row">
                      <button
                        type="button"
                        className="honey-btn"
                        disabled={busy !== null}
                        onClick={() => void handleCheckAdapter(adapter.id)}
                      >
                        {busy === `check-${adapter.id}`
                          ? t("honey.settings.probing")
                          : t("honey.settings.probeHealth")}
                      </button>
                      <button
                        type="button"
                        className="honey-btn"
                        disabled={busy !== null}
                        onClick={() =>
                          void handleUpdateAdapter({
                            ...adapter,
                            enabled: !adapter.enabled,
                          })
                        }
                      >
                        {adapter.enabled ? t("honey.settings.disable") : t("honey.settings.enable")}
                      </button>
                    </div>
                  </div>

                  <div className="honey-row">
                    <input
                      className="honey-input honey-mono"
                      style={{ flex: "1 1 160px" }}
                      aria-label={t("honey.settings.executableAria", { id: adapter.id })}
                      value={draft.executable}
                      onChange={(e) =>
                        setEditingDrafts((prev) => ({
                          ...prev,
                          [adapter.id]: { ...draft, executable: e.target.value },
                        }))
                      }
                      placeholder="executable"
                    />
                    <input
                      className="honey-input honey-mono"
                      style={{ flex: "2 1 220px" }}
                      aria-label={t("honey.settings.argsAria", { id: adapter.id })}
                      value={draft.argsText}
                      onChange={(e) =>
                        setEditingDrafts((prev) => ({
                          ...prev,
                          [adapter.id]: { ...draft, argsText: e.target.value },
                        }))
                      }
                      placeholder={t("honey.settings.argsPlaceholder")}
                    />
                    <label className="honey-row" style={{ cursor: "pointer" }}>
                      <input
                        type="checkbox"
                        checked={adapter.requireUserAudit ?? true}
                        disabled={busy !== null}
                        onChange={(e) =>
                          void handleUpdateAdapter({
                            ...adapter,
                            requireUserAudit: e.target.checked,
                          })
                        }
                      />
                      <span className="honey-label">{t("honey.settings.requireAudit")}</span>
                    </label>
                    <button
                      type="button"
                      className="honey-btn honey-btn-primary"
                      disabled={busy !== null}
                      onClick={() =>
                        void handleUpdateAdapter({
                          ...adapter,
                          executable: draft.executable.trim(),
                          args: draft.argsText
                            .split(/\s+/)
                            .map((s) => s.trim())
                            .filter(Boolean),
                          notes: draft.notes,
                        })
                      }
                    >
                      {t("honey.settings.saveConfig")}
                    </button>
                  </div>

                  {health && (disabledByPolicy(health) ? (
                    <span className="honey-badge">{t("honey.settings.policyDisabled")}</span>
                  ) : (
                    <div
                      className={`honey-mono ${
                        health.healthy ? "honey-label" : "honey-banner is-error"
                      }`}
                    >
                      [{health.healthy ? "HEALTHY" : "UNHEALTHY"}]{" "}
                      {health.resolvedPath ?? health.executable} — {health.message}
                    </div>
                  ))}
                </div>
              );
            })}
          </div>
        </div>
      )}

      <div className="honey-col">
        <div className="honey-row" style={{ justifyContent: "space-between" }}>
          <span className="honey-label">
            {t("honey.settings.auditRecent", { count: auditEvents.length })}
          </span>
          <div className="honey-row">
            {[20, 50, 100].map((limit) => (
              <button
                key={limit}
                type="button"
                className={`honey-btn${auditLimit === limit ? " honey-btn-primary" : ""}`}
                disabled={!desktopRuntime || busy !== null}
                onClick={() => void handleRefreshAudit(limit)}
              >
                {t("honey.settings.auditLimitBtn", { limit })}
              </button>
            ))}
          </div>
        </div>
        {auditEvents.length === 0 ? (
          <div className="honey-banner">{t("honey.settings.auditEmpty")}</div>
        ) : (
          <div className="honey-audit-list">
            {auditEvents.map((ev) => (
              <div key={ev.id} className="honey-audit-row">
                <div className="honey-row" style={{ justifyContent: "space-between" }}>
                  <span className="honey-mono">
                    [{ev.eventKind}] {ev.actionKind}
                  </span>
                  <span
                    className={`honey-badge ${
                      ev.outcome === "allowed" || ev.outcome === "ok"
                        ? "honey-badge-accent"
                        : "honey-badge-danger"
                    }`}
                  >
                    {ev.outcome}
                  </span>
                </div>
                <div className="honey-mono">
                  ts={ev.createdAtMs} · hwnd={ev.targetHwnd ?? "none"} · lock={ev.lockId ?? "none"}
                  {ev.reason ? ` · reason=${ev.reason}` : ""}
                </div>
              </div>
            ))}
          </div>
        )}
      </div>
    </div>
  );
}
