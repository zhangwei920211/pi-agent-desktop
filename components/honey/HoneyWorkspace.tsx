"use client";

import { useCallback, useEffect, useMemo, useState } from "react";
import { AppSelect } from "@/components/AppSelect";
import { useI18n } from "@/hooks/useI18n";
import { getDesktopApiToken, listenDesktopEventNative } from "@/lib/desktop-native";
import { isTauriDesktop } from "@/lib/desktop-updater";
import {
  createDefaultHoneyBridgeInvoker,
  dispatchGuardedAgentAction,
  isHoneyLookup,
  runAgentDeepPlanStep,
  runAgentDriftSelfHeal,
  runAgentImpulseTask,
  type HoneyAgentModel,
} from "@/lib/honey-agent-bridge";
import {
  commands,
  type ActiveRegionLock,
  type GuardedActionReceipt,
  type ImpulseConsentGrant,
  type SoftwareAsset,
  type UiaElementSummary,
  type WorkflowSnapshot,
  type WorkflowStep,
  type WorkflowStepPatch,
  type WorkflowSummary,
} from "@/lib/honey-bindings";
import { CapturePreviewImage } from "./CapturePreviewImage";
import { DeepPlanPanel, type DeepPlanProposedStep } from "./DeepPlanPanel";
import { HoneySettingsPanel } from "./HoneySettingsPanel";
import { InitWizard } from "./InitWizard";
import { ModeSwitcher, type HoneyExecutionMode } from "./ModeSwitcher";
import { RegionSnapshotStage, type SnapshotQuickAction } from "./RegionSnapshotStage";
import { ReplayPanel } from "./ReplayPanel";
import { formatHoneyError, unwrapHoneyResult } from "./honey-utils";

const REGION_LOCK_EVENT_NAME = "honey://region-lock-updated";

function extractReceiptEngine(raw: string): string | null {
  try {
    const parsed = JSON.parse(raw) as unknown;
    if (parsed && typeof parsed === "object" && "engine" in parsed) {
      const engine = (parsed as { engine?: unknown }).engine;
      if (typeof engine === "string" && engine.trim().length > 0) {
        return engine;
      }
    }
  } catch {
    // Non-JSON or legacy payload omits the engine badge cleanly.
  }
  return null;
}

interface HoneyWorkspaceProps {
  onClose: () => void;
  replayNavigationLocked: boolean;
  onReplayNavigationLockChange: (locked: boolean) => void;
}

export function HoneyWorkspace({ onClose, replayNavigationLocked, onReplayNavigationLockChange }: HoneyWorkspaceProps) {
  const { t } = useI18n();
  const [softwareList, setSoftwareList] = useState<SoftwareAsset[]>([]);
  const [selectedSoftwareId, setSelectedSoftwareId] = useState<string>("");
  const [mode, setMode] = useState<HoneyExecutionMode>("impulse");
  const [activeLock, setActiveLock] = useState<ActiveRegionLock | null>(null);
  const [workflows, setWorkflows] = useState<WorkflowSummary[]>([]);
  const [selectedWorkflow, setSelectedWorkflow] = useState<WorkflowSnapshot | null>(null);
  const [assetsOpen, setAssetsOpen] = useState(false);

  const [impulseTask, setImpulseTask] = useState("");
  const [impulseText, setImpulseText] = useState("");
  const [bindRegionForImpulse, setBindRegionForImpulse] = useState(true);
  const [consentGrant, setConsentGrant] = useState<ImpulseConsentGrant | null>(null);
  const [impulseRun, setImpulseRun] = useState<string | null>(null);
  const [runStatus, setRunStatus] = useState<string | null>(null);
  useEffect(() => {
    if (!impulseRun) return;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout>;
    const refresh = async () => {
      try {
        const status = unwrapHoneyResult(await commands.honeyReplayStatus(impulseRun));
        if (stopped) return;
        setRunStatus(status);
        if (status !== "started" && status !== "running") {
          try {
            const detail = unwrapHoneyResult(await commands.honeyGetReplayRun(impulseRun));
            if (!stopped) setImpulseSummary((prev) => prev ?? detail.lifecycleDetail ?? detail.status);
          } catch {
            // Keep polled status when detail read is unavailable.
          }
        }
        if (status === "running" || status === "started") timer = setTimeout(refresh, 1000);
      } catch (error) {
        if (!stopped) {
          setRunStatus("unknown");
          setErrorMsg(formatHoneyError(error));
        }
      }
    };
    void refresh();
    return () => { stopped = true; clearTimeout(timer); };
  }, [impulseRun]);
  const [impulseSummary, setImpulseSummary] = useState<string | null>(null);
  const [impulseMeta, setImpulseMeta] = useState<{
    usedLlm: boolean;
    toolCallsExecuted: number;
  } | null>(null);
  const [impulseReceipt, setImpulseReceipt] = useState<GuardedActionReceipt | null>(null);

  const [settingsOpen, setSettingsOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [desktopRuntime] = useState(() => isTauriDesktop());
  const bridgeInvoker = useMemo(() => createDefaultHoneyBridgeInvoker(), []);
  const [agentModel, setAgentModel] = useState<HoneyAgentModel | null>();
  const modelLabel = agentModel
    ? t("honey.workspace.agentModel", { provider: agentModel.provider, model: agentModel.modelId })
    : t(agentModel === undefined ? "honey.workspace.loadingModel" : "honey.workspace.noModel");

  useEffect(() => {
    let controller: AbortController | undefined;
    const loadModel = async () => {
      controller?.abort();
      controller = new AbortController();
      const { signal } = controller;
      try {
        const res = await fetch("/api/models/default", { signal, cache: "no-store" });
        const data = res.ok ? await res.json() : null;
        if (!signal.aborted) setAgentModel(data?.defaultModel ?? null);
      } catch {
        if (!signal.aborted) setAgentModel(null);
      }
    };
    void loadModel();
    window.addEventListener("focus", loadModel);
    return () => {
      controller?.abort();
      window.removeEventListener("focus", loadModel);
    };
  }, []);

  const selectedSoftware =
    softwareList.find((sw) => sw.id === selectedSoftwareId) ?? softwareList[0] ?? null;
  const isReady = selectedSoftware?.initStatus === "ready";

  const loadInitialWorkflow = useCallback(async (softwareId: string) => {
    const list = unwrapHoneyResult(
      await commands.honeyListWorkflows(softwareId, "solidified"),
    );
    const detail = list.length > 0
      ? unwrapHoneyResult(await commands.honeyGetWorkflowDetail(list[0].id))
      : null;
    return { list, detail };
  }, []);

  const refreshWorkflows = useCallback(async (softwareId: string) => {
    const { list, detail } = await loadInitialWorkflow(softwareId);
    setWorkflows(list);
    setSelectedWorkflow(detail);
  }, [loadInitialWorkflow]);

  useEffect(() => {
    if (!desktopRuntime) {
      return;
    }
    let active = true;
    void (async () => {
      try {
        const listRes = await commands.honeyListSoftware();
        if (!active) {
          return;
        }
        const list = unwrapHoneyResult(listRes);
        setSoftwareList(list);
        const firstId = list.find((software) => software.initStatus === "ready")?.id ?? list[0]?.id ?? "";
        setSelectedSoftwareId(firstId);

        if (firstId) {
          try {
            const { list: wfList, detail } = await loadInitialWorkflow(firstId);
            if (active) {
              setWorkflows(wfList);
              setSelectedWorkflow(detail);
            }
          } catch {
            // Preserve partial initial load if workflows fail to fetch on mount.
          }
        }
      } catch (err) {
        if (active) {
          setErrorMsg(formatHoneyError(err));
        }
      }
    })();

    return () => {
      active = false;
    };
  }, [desktopRuntime, loadInitialWorkflow]);

  useEffect(() => {
    if (!desktopRuntime) {
      return;
    }
    let mounted = true;
    let receivedUpdate = false;
    let unlistenFn: (() => void) | null = null;
    void listenDesktopEventNative<ActiveRegionLock | null>(
      REGION_LOCK_EVENT_NAME,
      (payload) => {
        if (!mounted) return;
        receivedUpdate = true;
        setActiveLock(payload ?? null);
        setErrorMsg(null);
      },
    )
      .then((unlisten) => {
        if (mounted) {
          unlistenFn = unlisten;
        } else {
          unlisten();
        }
      })
      .catch((err: unknown) => {
        if (mounted) setErrorMsg(formatHoneyError(err));
      })
      .then(async () => {
        // Subscribe before the initial read. A live change wins over an older response.
        if (!mounted || receivedUpdate) return;
        const result = await commands.honeyGetActiveRegionLock();
        if (mounted && !receivedUpdate) setActiveLock(unwrapHoneyResult(result));
      })
      .catch((err: unknown) => {
        if (mounted && !receivedUpdate) setErrorMsg(formatHoneyError(err));
      });
    return () => {
      mounted = false;
      unlistenFn?.();
    };
  }, [desktopRuntime]);

  const handleSelectSoftware = (nextId: string) => {
    setSelectedSoftwareId(nextId);
    setErrorMsg(null);
    void refreshWorkflows(nextId).catch((err) => setErrorMsg(formatHoneyError(err)));
  };

  const handleAssetUpdated = async (updated: SoftwareAsset | null) => {
    const list = unwrapHoneyResult(await commands.honeyListSoftware());
    setSoftwareList(list);
    const next = updated ?? list.find((asset) => asset.id === selectedSoftwareId) ?? list[0];
    setSelectedSoftwareId(next?.id ?? "");
    if (next) await refreshWorkflows(next.id);
    else {
      setWorkflows([]);
      setSelectedWorkflow(null);
    }
  };

  const handleSelectWorkflow = async (workflowId: string) => {
    const detail = unwrapHoneyResult(await commands.honeyGetWorkflowDetail(workflowId));
    setSelectedWorkflow(detail);
  };

  const handleIssueConsentToken = async () => {
    const taskSummary = impulseTask.trim() || impulseText.trim();
    if (!taskSummary) {
      setErrorMsg(t("honey.workspace.errConsentNeedsTask"));
      return;
    }
    setErrorMsg(null);
    setBusy(true);
    try {
      const grant = unwrapHoneyResult(
        await commands.honeyIssueImpulseConsentToken(
          taskSummary,
          activeLock?.targetHwnd ?? null,
        ),
      );
      setConsentGrant(grant);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(false);
    }
  };

  const handleOpenPicker = async () => {
    setErrorMsg(null);
    try {
      unwrapHoneyResult(await commands.honeyOpenRegionPicker());
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    }
  };

  const handleRefreshSnapshot = async () => {
    if (!activeLock) return;
    setErrorMsg(null);
    setBusy(true);
    try {
      const updated = unwrapHoneyResult(await commands.honeyCaptureRegionSnapshot());
      setActiveLock((prev) => prev?.lockId === updated.lockId ? updated : prev);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(false);
    }
  };

  const handleClearLock = async () => {
    setErrorMsg(null);
    try {
      unwrapHoneyResult(await commands.honeyClearRegionLock());
      setActiveLock(null);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    }
  };

  const syncPostActionSnapshot = useCallback((receipt: GuardedActionReceipt | null) => {
    const postPath = receipt?.postCapture?.filePath?.trim();
    if (!receipt || !postPath) return;
    setActiveLock((prev) =>
      prev?.lockId === receipt.lockId
        ? { ...prev, allowedRect: receipt.allowedRect, snapshotFilePath: postPath }
        : prev,
    );
  }, []);

  const handleQuickSnapshotAction = async (quick: SnapshotQuickAction) => {
    if (!activeLock) {
      setErrorMsg(t("honey.workspace.errImpulseNeedsLock"));
      return;
    }
    setErrorMsg(null);
    setImpulseRun(null);
    setRunStatus(null);
    setImpulseSummary(null);
    setImpulseMeta(null);
    setImpulseReceipt(null);
    setBusy(true);
    try {
      const action =
        quick.kind === "double_click"
          ? ({ kind: "double_click", x: quick.x, y: quick.y } as const)
          : quick.kind === "right_click"
            ? ({ kind: "right_click", x: quick.x, y: quick.y } as const)
            : quick.kind === "click_and_type"
              ? ({ kind: "click_and_type", x: quick.x, y: quick.y, text: quick.text } as const)
              : ({ kind: "click", x: quick.x, y: quick.y, button: "left", count: 1 } as const);

      const receipt = await dispatchGuardedAgentAction(bridgeInvoker, {
        lockId: activeLock.lockId,
        consentToken: null,
        action,
        verifyBoundsTolerancePx: null,
      });

      setImpulseReceipt(receipt);
      syncPostActionSnapshot(receipt);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(false);
    }
  };

  const lookup = isHoneyLookup(impulseTask);
  const handleRunImpulse = async () => {
    if (!lookup && bindRegionForImpulse && !activeLock) {
      setErrorMsg(t("honey.workspace.errImpulseNeedsLock"));
      return;
    }
    if (!lookup && !bindRegionForImpulse && (!consentGrant || consentGrant.usesRemaining <= 0)) {
      setErrorMsg(t("honey.workspace.errImpulseNeedsToken"));
      return;
    }
    const task = impulseTask.trim();
    const text = impulseText.trim();
    if (!task && !text) {
      setErrorMsg(t("honey.workspace.errImpulseNeedsInput"));
      return;
    }

    setErrorMsg(null);
    setImpulseRun(null);
    setRunStatus(null);
    setImpulseSummary(null);
    setImpulseMeta(null);
    setImpulseReceipt(null);
    setBusy(true);
    try {
      const desktopToken = await getDesktopApiToken().catch(() => null);
      if (task.length > 0) {
        const result = await runAgentImpulseTask(bridgeInvoker, {
          task,
          model: agentModel ?? null,
          softwareId: selectedSoftware?.id ?? "ad-hoc-windows",
          lockId: bindRegionForImpulse ? activeLock?.lockId ?? "" : "",
          consentToken: bindRegionForImpulse ? null : consentGrant?.token ?? null,
          fallbackText: text || undefined,
          cwd: selectedSoftware?.practiceDir ?? undefined,
          desktopToken,
        });
        setImpulseRun(result.replayRunId ?? null);
        setImpulseReceipt(result.receipt);
        syncPostActionSnapshot(result.receipt);
        const status = result.summaryKind === "running"
          ? t("honey.replay.runningReplay")
          : result.summaryKind === "validated_only"
            ? t("honey.workspace.validatedOnly")
            : t("honey.workspace.unverified");
        setImpulseSummary(result.replayRunId || result.summaryKind === "query" ? result.agentSummary : [status, result.agentSummary].filter(Boolean).join("\n"));
        setImpulseMeta({
          usedLlm: result.usedLlm,
          toolCallsExecuted: result.toolCallsExecuted,
        });
      } else {
        const receipt = await dispatchGuardedAgentAction(bridgeInvoker, {
          lockId: bindRegionForImpulse ? activeLock?.lockId ?? "" : "",
          consentToken: bindRegionForImpulse ? null : consentGrant?.token ?? null,
          action: { kind: "type_text", text: impulseText },
          verifyBoundsTolerancePx: null,
        });
        setImpulseReceipt(receipt);
        syncPostActionSnapshot(receipt);
      }

      if (!bindRegionForImpulse && consentGrant) {
        setConsentGrant({
          ...consentGrant,
          usesRemaining: Math.max(0, consentGrant.usesRemaining - 1),
        });
      }
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(false);
    }
  };

  const handleProposeStep = async (args: {
    softwareId: string;
    goal: string;
    uiaElements: UiaElementSummary[];
  }): Promise<DeepPlanProposedStep | null> => {
    if (!agentModel) return null;
    const desktopToken = await getDesktopApiToken().catch(() => null);
    return runAgentDeepPlanStep(bridgeInvoker, {
      ...args,
      model: agentModel,
      cwd: selectedSoftware?.practiceDir ?? undefined,
      fallbackOnNoSession: true,
      desktopToken,
    });
  };

  const handleAgentHeal = async (args: {
    workflow: WorkflowSnapshot;
    pausedStep: WorkflowStep | null;
    reason: string;
    userConsent: boolean;
  }): Promise<WorkflowStepPatch | null> => {
    const desktopToken = await getDesktopApiToken().catch(() => null);
    return runAgentDriftSelfHeal(bridgeInvoker, {
      ...args,
      cwd: selectedSoftware?.practiceDir ?? undefined,
      fallbackOnNoSession: true,
      desktopToken,
    });
  };

  return (
    <div
      className="honey-workspace-page"
      role="region"
      aria-label={t("honey.workspace.title")}
    >
      <div className="honey-workspace-surface">
        <div className="honey-header">
          <div className="honey-header-title">
            <span>{t("honey.workspace.title")}</span>
            {selectedSoftware && (
              <span className={`honey-badge ${isReady ? "honey-badge-accent" : ""}`}>
                {selectedSoftware.displayName} {selectedSoftware.version} · {selectedSoftware.initStatus}
              </span>
            )}
          </div>
          <div className="honey-row">
            {softwareList.length > 0 && (
              <AppSelect
                aria-label={t("honey.workspace.switchSoftwareAria")}
                style={{ width: 220, maxWidth: "100%" }}
                value={selectedSoftware?.id ?? ""}
                disabled={replayNavigationLocked}
                onValueChange={handleSelectSoftware}
                options={softwareList.map((sw) => ({
                  value: sw.id,
                  label: `${sw.displayName} ${sw.version} (${sw.initStatus})`,
                }))}
              />
            )}
            <button
              type="button"
              className={`honey-btn${assetsOpen ? " honey-btn-primary" : ""}`}
              disabled={replayNavigationLocked}
              onClick={() => setAssetsOpen((open) => !open)}
            >
              {assetsOpen ? t("honey.workspace.hideAssets") : t("honey.workspace.openAssets")}
            </button>
            <button
              type="button"
              className={`honey-btn${settingsOpen ? " honey-btn-primary" : ""}`}
              disabled={replayNavigationLocked}
              onClick={() => setSettingsOpen((open) => !open)}
            >
              {settingsOpen ? t("honey.workspace.hideSettings") : t("honey.workspace.openSettings")}
            </button>
            <button type="button" className="honey-btn" disabled={replayNavigationLocked} onClick={onClose}>
              {t("honey.workspace.switchToChat")}
            </button>
          </div>
        </div>

        <div className="honey-body">
          {!desktopRuntime && (
            <div className="honey-banner">
              {t("honey.workspace.browserBanner")}
            </div>
          )}
          {errorMsg && <div className="honey-banner is-error">{errorMsg}</div>}

          <RegionSnapshotStage
            activeLock={activeLock}
            busy={busy}
            disabled={!desktopRuntime || replayNavigationLocked}
            onOpenPicker={() => void handleOpenPicker()}
            onRefreshSnapshot={() => void handleRefreshSnapshot()}
            onClearLock={() => void handleClearLock()}
            onQuickAction={(quick) => void handleQuickSnapshotAction(quick)}
          />

          <ModeSwitcher
            mode={mode}
            disabled={replayNavigationLocked}
            onChange={(nextMode) => {
              setMode(nextMode);
              setAssetsOpen(false);
            }}
          />

          {settingsOpen && (
            <HoneySettingsPanel desktopRuntime={desktopRuntime} />
          )}

          {assetsOpen || (mode !== "impulse" && (!selectedSoftware || !isReady)) ? (
            <InitWizard
              softwareList={softwareList}
              selectedSoftware={selectedSoftware}
              activeLock={activeLock}
              onLockUpdated={setActiveLock}
              onSelectSoftware={handleSelectSoftware}
              onAssetUpdated={handleAssetUpdated}
            />
          ) : mode === "impulse" ? (
            <div className="honey-card">
              <div className="honey-card-title">
                <span>{t("honey.workspace.impulseTitle")}</span>
                <span className="honey-badge">{modelLabel}</span>
              </div>
              <div className="honey-row" style={{ justifyContent: "space-between" }}>
                <label className="honey-row" style={{ cursor: "pointer" }}>
                  <input
                    type="checkbox"
                    checked={bindRegionForImpulse}
                    disabled={busy}
                    onChange={(e) => {
                      setBindRegionForImpulse(e.target.checked);
                      setErrorMsg(null);
                    }}
                  />
                  <span className="honey-label">
                    {t("honey.workspace.bindRegionLabel")}
                  </span>
                </label>
              </div>
              <input
                className="honey-input"
                placeholder={t("honey.workspace.impulseTaskPlaceholder")}
                value={impulseTask}
                onChange={(e) => setImpulseTask(e.target.value)}
              />
              <input
                className="honey-input"
                placeholder={t("honey.workspace.impulseTextPlaceholder")}
                value={impulseText}
                onChange={(e) => setImpulseText(e.target.value)}
              />
              {!bindRegionForImpulse && (
                <div className="honey-banner honey-consent-grant">
                  <div className="honey-row" style={{ justifyContent: "space-between" }}>
                    <span className="honey-label">
                      {t("honey.workspace.locklessNotice")}
                    </span>
                    <button
                      type="button"
                      className="honey-btn"
                      disabled={busy || !(impulseTask.trim() || impulseText.trim())}
                      onClick={() => void handleIssueConsentToken()}
                    >
                      {t("honey.workspace.issueConsentToken")}
                    </button>
                  </div>
                  {consentGrant && (
                    <div className="honey-mono">
                      token={consentGrant.token.slice(0, 12)}… · usesRemaining=
                      {consentGrant.usesRemaining} · ttl=
                      {Math.max(0, Math.round((consentGrant.expiresAtMs - consentGrant.issuedAtMs) / 1000))}s
                      {consentGrant.targetHwnd
                        ? ` · targetHwnd=${consentGrant.targetHwnd}`
                        : ` · ${t("honey.workspace.autoResolveForeground")}`}
                    </div>
                  )}
                </div>
              )}
              <div className="honey-row">
                <button
                  type="button"
                  className="honey-btn honey-btn-primary"
                  disabled={
                    busy || runStatus === "running" ||
                    !(impulseTask.trim() || impulseText.trim()) ||
                    (!lookup && (bindRegionForImpulse
                      ? !activeLock
                      : !consentGrant || consentGrant.usesRemaining <= 0))
                  }
                  onClick={() => void handleRunImpulse()}
                >
                  {busy
                    ? t("honey.workspace.executing")
                    : bindRegionForImpulse
                      ? t("honey.workspace.executeViaM2")
                      : t("honey.workspace.executeLockless")}
                </button>
              </div>
              {(impulseSummary || impulseReceipt) && (
                <div className="honey-banner honey-col">
                  {impulseSummary && (
                    <div>
                      <strong>{t("honey.workspace.agentSummaryLabel")}</strong>
                      {impulseRun && <span role="status">
                        {!runStatus || runStatus === "running" || runStatus === "started"
                          ? t("honey.stepFlow.state.started")
                          : runStatus === "validated_only"
                            ? t("honey.stepFlow.state.validated_only")
                            : runStatus === "pending_approval"
                              ? t("honey.stepFlow.state.pending_approval")
                              : runStatus === "paused"
                                ? t("honey.stepFlow.state.paused")
                                : runStatus === "verified_completed"
                                  ? t("honey.stepFlow.state.verified_completed")
                                  : runStatus === "failed"
                                    ? t("honey.stepFlow.state.failed")
                                    : runStatus === "cancelled"
                                      ? t("honey.stepFlow.state.cancelled")
                                      : t("honey.stepFlow.state.unknown")} · {runStatus}{" "}
                      </span>}
                      <span style={{ whiteSpace: "pre-wrap" }}>{impulseSummary}</span>
                      {impulseMeta && (
                        <span className="honey-badge" style={{ marginLeft: 8 }}>
                          {impulseMeta.usedLlm
                            ? t("honey.workspace.llmBadge")
                            : t("honey.workspace.fallbackBadge")}{" "}
                          ·{" "}
                          {t("honey.workspace.toolCallsCount", {
                            count: impulseMeta.toolCallsExecuted,
                          })}
                        </span>
                      )}
                    </div>
                  )}
                  {impulseReceipt && (
                    <>
                      <div>
                        <strong>{t("honey.workspace.receiptLabel")}</strong>session={impulseReceipt.sessionId}
                        {(() => {
                          const engine = extractReceiptEngine(impulseReceipt.actionOutputJson);
                          return engine ? <span className="honey-badge">{engine}</span> : null;
                        })()}
                      </div>
                      <div className="honey-capture-grid">
                        <div className="honey-col">
                          <span className="honey-label">{t("honey.workspace.preCaptureLabel")}</span>
                          <CapturePreviewImage
                            filePath={impulseReceipt.preCapture.filePath}
                            alt={t("honey.workspace.preCaptureAlt")}
                          />
                          <div className="honey-mono">
                            {t("honey.workspace.preCapturePathPrefix")}{" "}
                            {impulseReceipt.preCapture.filePath}
                          </div>
                        </div>
                        <div className="honey-col">
                          <span className="honey-label">{t("honey.workspace.postCaptureLabel")}</span>
                          <CapturePreviewImage
                            filePath={impulseReceipt.postCapture.filePath}
                            alt={t("honey.workspace.postCaptureAlt")}
                          />
                          <div className="honey-mono">
                            {t("honey.workspace.postCapturePathPrefix")}{" "}
                            {impulseReceipt.postCapture.filePath}
                          </div>
                        </div>
                      </div>
                    </>
                  )}
                </div>
              )}
            </div>
          ) : mode === "deep_plan" ? (
            <DeepPlanPanel
              key={selectedSoftware.id}
              modelLabel={modelLabel}
              software={selectedSoftware}
              activeLock={activeLock}
              workflows={workflows}
              onLockUpdated={setActiveLock}
              onProposeStep={agentModel ? handleProposeStep : undefined}
              onWorkflowMutated={async (snapshot) => {
                await refreshWorkflows(selectedSoftware.id);
                setSelectedWorkflow(snapshot);
              }}
              onSolidified={async (snapshot) => {
                await refreshWorkflows(selectedSoftware.id);
                setSelectedWorkflow(snapshot);
                setMode("ready_replay");
              }}
            />
          ) : (
            <ReplayPanel
              software={selectedSoftware}
              activeLock={activeLock}
              workflows={workflows}
              selectedWorkflow={selectedWorkflow}
              onSelectWorkflow={handleSelectWorkflow}
              onRefreshWorkflows={() => refreshWorkflows(selectedSoftware.id)}
              onNavigationLockChange={onReplayNavigationLockChange}
              onRequestAgentHeal={handleAgentHeal}
            />
          )}
        </div>
      </div>
    </div>
  );
}
