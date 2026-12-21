"use client";

import { useCallback, useEffect, useRef, useState } from "react";
import { AppSelect } from "@/components/AppSelect";
import { useI18n } from "@/hooks/useI18n";
import { isTauriDesktop, listenDesktopEventNative } from "@/lib/desktop-native";
import { OnboardingQueuePanel } from "./OnboardingQueuePanel";
import { ResearchPanel } from "./ResearchPanel";
import { CapabilityLedgerPanel } from "./CapabilityLedgerPanel";
import { StructureCalibrator } from "./StructureCalibrator";
import {
  commands,
  type ActiveRegionLock,
  type CapabilityNodeInput,
  type CoverageStats,
  type CrawlUiaSummary,
  type InstalledSoftwareCandidate,
  type LocalDocEntry,
  type NodeKind,
  type OnboardingQueueOverview,
  type SoftwareAsset,
} from "@/lib/honey-bindings";
import { formatHoneyError, summarizeRegionLockJson, unwrapHoneyResult } from "./honey-utils";

interface ScanProgress {
  jobId: string;
  phase: "registry" | "shortcuts" | "drives" | "merge";
  scannedDirs: number;
  skippedPermissionDenied: number;
  foundCount: number;
  done: boolean;
  cancelled: boolean;
  cuaUnavailable: boolean;
  error: string | null;
  candidates: InstalledSoftwareCandidate[];
}

interface InitWizardProps {
  softwareList: SoftwareAsset[];
  selectedSoftware: SoftwareAsset | null;
  activeLock?: ActiveRegionLock | null;
  onLockUpdated?: (lock: ActiveRegionLock | null) => void;
  onSelectSoftware: (softwareId: string) => void;
  onAssetUpdated: (asset: SoftwareAsset | null) => Promise<void>;
}

const NODE_KIND_VALUES: ReadonlyArray<NodeKind> = [
  "ribbon_tab",
  "toolbar",
  "menu",
  "group",
  "option",
  "sub_option",
  "command",
];

export function InitWizard({
  softwareList,
  selectedSoftware,
  activeLock = null,
  onSelectSoftware,
  onAssetUpdated,
}: InitWizardProps) {
  const { t } = useI18n();
  const [scanConsent, setScanConsent] = useState(false);
  const [candidates, setCandidates] = useState<InstalledSoftwareCandidate[]>([]);
  const [deepFullDisk, setDeepFullDisk] = useState(false);
  const [progress, setProgress] = useState<ScanProgress | null>(null);
  const [jobId, setJobId] = useState<string | null>(null);
  const stopScan = useRef<(() => void) | null>(null);
  const [checked, setChecked] = useState<string[]>([]);
  const [queue, setQueue] = useState<OnboardingQueueOverview>({ items: [], research: null });
  const [softwareSearch, setSoftwareSearch] = useState("");
  const query = softwareSearch.trim().toLowerCase();
  const matches = query
    ? candidates.filter(({ displayName, publisher, version, installDir }) =>
        [displayName, publisher, version, installDir].some((field) => field?.toLowerCase().includes(query)),
      )
    : candidates;
  const [manualName, setManualName] = useState("");
  const [manualVersion, setManualVersion] = useState("");
  const [manualInstallDir, setManualInstallDir] = useState("");
  const [docs, setDocs] = useState<LocalDocEntry[]>([]);
  const [webUrl, setWebUrl] = useState("");
  const [thirdPartyConsent, setThirdPartyConsent] = useState(false);
  const [coverageStats, setCoverageStats] = useState<CoverageStats | null>(null);
  const [crawlSummary, setCrawlSummary] = useState<CrawlUiaSummary | null>(null);
  const [capName, setCapName] = useState("");
  const [capKind, setCapKind] = useState<NodeKind>("option");
  const [capParentId, setCapParentId] = useState("");
  const [capShortcut, setCapShortcut] = useState("");
  const [capDescription, setCapDescription] = useState("");
  const [capJsonMode, setCapJsonMode] = useState(false);
  const [capJsonInput, setCapJsonInput] = useState("[]");
  const [practiceDir, setPracticeDir] = useState(selectedSoftware?.practiceDir ?? "");
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  const selectedSoftwareId = selectedSoftware?.id ?? null;

  const refreshCoverage = useCallback(async (softwareId: string) => {
    const stats = unwrapHoneyResult(
      await commands.honeyGetSoftwareCoverageStats(softwareId),
    );
    setCoverageStats(stats);
    return stats;
  }, []);

  useEffect(() => {
    setPracticeDir(selectedSoftware?.practiceDir ?? "");
    setCrawlSummary(null);
    if (!selectedSoftwareId || !isTauriDesktop()) {
      setCoverageStats(null);
      return;
    }
    let active = true;
    void commands
      .honeyGetSoftwareCoverageStats(selectedSoftwareId)
      .then((res) => {
        if (!active) return;
        if (res.status === "ok") {
          setCoverageStats(res.data);
        }
      })
      .catch(() => {
        // Ignore background stats refresh errors in non-desktop or transient state.
      });
    return () => {
      active = false;
    };
  }, [selectedSoftwareId, selectedSoftware?.practiceDir]);

  const refreshQueue = useCallback(async () => {
    setQueue(unwrapHoneyResult(await commands.honeyGetOnboardingState()));
  }, []);

  useEffect(() => {
    if (!isTauriDesktop()) return;
    let live = true;
    void commands.honeyGetOnboardingState().then((res) => {
      if (live) setQueue(unwrapHoneyResult(res));
    }).catch((err) => {
      if (live) setErrorMsg(formatHoneyError(err));
    });
    return () => {
      live = false;
      stopScan.current?.();
    };
  }, []);

  const replaceScan = (list: InstalledSoftwareCandidate[]) => {
    const manual = candidates.filter((row) => row.source === "manual");
    setCandidates([...manual, ...list]);
    setChecked((prev) => prev.filter((id) => manual.some((row) => row.candidateId === id)));
    setSoftwareSearch("");
  };

  const handleCrossScan = async () => {
    if (!isTauriDesktop() || !scanConsent || busyAction) return;
    setErrorMsg(null);
    setStatusMsg(null);
    setProgress(null);
    setBusyAction("cross-scan");
    let disposed = false;
    let unlisten: (() => void) | undefined;
    let id: string | undefined;
    const early: ScanProgress[] = [];
    const rows: InstalledSoftwareCandidate[] = [];
    const cancel = (key: string) => commands.honeyCancelCrossScan(key).then(unwrapHoneyResult);
    stopScan.current = () => {
      disposed = true;
      unlisten?.();
      if (id) void cancel(id).catch(() => {});
    };
    const finish = () => {
      disposed = true;
      unlisten?.();
      stopScan.current = null;
      setJobId(null);
      setBusyAction(null);
    };
    const receive = (event: ScanProgress) => {
      if (disposed) return;
      // The worker can emit before invoke resolves, especially for small scans.
      if (!id) {
        early.push(event);
        return;
      }
      if (event.jobId !== id) return;
      rows.push(...event.candidates);
      setProgress(event);
      if (!event.done) return;
      finish();
      if (event.error) setErrorMsg(event.error);
      else if (event.cancelled) setStatusMsg(t("honey.init.cancelled"));
      else {
        replaceScan(rows);
        setStatusMsg(t("honey.init.statusScanned", { count: rows.length }));
      }
    };
    try {
      unlisten = await listenDesktopEventNative<ScanProgress>("honey://cross-scan-progress", receive);
      if (disposed) return unlisten();
      id = unwrapHoneyResult(await commands.honeyStartCrossScan({ authorized: scanConsent, deepFullDisk })).jobId;
      if (disposed) return void cancel(id).catch(() => {});
      setJobId(id);
      early.forEach(receive);
    } catch (err) {
      if (disposed) return;
      finish();
      setErrorMsg(formatHoneyError(err));
    }
  };

  const handleScanSoftware = async () => {
    if (!isTauriDesktop() || !scanConsent) return;
    setProgress(null);
    setErrorMsg(null);
    setStatusMsg(null);
    setBusyAction("scan-sw");
    try {
      const list = unwrapHoneyResult(await commands.honeyScanInstalledSoftware(scanConsent));
      replaceScan(list);
      setStatusMsg(t("honey.init.statusScanned", { count: list.length }));
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusyAction(null);
    }
  };

  const addManual = () => {
    const displayName = manualName.trim();
    const version = manualVersion.trim();
    if (!displayName || !version) {
      setErrorMsg(t("honey.init.errFillNameVersion"));
      return;
    }
    const candidateId = crypto.randomUUID();
    setCandidates((prev) => [{
      candidateId, displayName, version, installDir: manualInstallDir.trim() || null,
      source: "manual", publisher: null, executablePath: null,
      normalizedNameHint: displayName.toLowerCase(), versionDiscrepancyJson: null,
    }, ...prev]);
    setChecked((prev) => [...prev, candidateId]);
    setManualName("");
    setManualVersion("");
    setManualInstallDir("");
    setSoftwareSearch("");
    setErrorMsg(null);
  };

  const confirmSelection = async () => {
    if (!isTauriDesktop() || busyAction || !checked.length) return;
    setBusyAction("enqueue");
    setErrorMsg(null);
    setStatusMsg(null);
    let last: SoftwareAsset | null = null;
    try {
      const byId = new Map(candidates.map((row) => [row.candidateId, row]));
      const batch = checked.map((id) => byId.get(id)).filter((row) => row !== undefined);
      if (batch.length !== checked.length) return;
      const keys = new Set(batch.map((row) => JSON.stringify([row.displayName, row.version])));
      if (keys.size !== batch.length) throw new Error(t("honey.init.rename"));
      const ids: string[] = [];
      for (const row of batch) {
        last = softwareList.find((asset) => asset.id === row.candidateId) ?? unwrapHoneyResult(await commands.honeyRegisterSoftware({
          displayName: row.displayName, version: row.version, publisher: row.publisher,
          installDir: row.installDir, executablePath: row.executablePath,
          docSourceTier: "local", docSourceRef: row.installDir,
        }));
        ids.push(last.id);
      }
      unwrapHoneyResult(await commands.honeyEnqueueOnboardingSoftware(ids));
      setChecked([]);
      await refreshQueue();
    } catch (err) {
      const message = formatHoneyError(err);
      setErrorMsg(message.includes("different installation path") ? t("honey.init.rename") : message);
    } finally {
      if (last) await onAssetUpdated(last).catch((err) => setErrorMsg(formatHoneyError(err)));
      setBusyAction(null);
    }
  };

  const handleScanAndIngestDocs = async () => {
    if (!selectedSoftware) {
      setErrorMsg(t("honey.init.errSelectOrRegister"));
      return;
    }
    setErrorMsg(null);
    setStatusMsg(null);
    setBusyAction("docs");
    try {
      const found = unwrapHoneyResult(await commands.honeyScanLocalDocs(selectedSoftware.id));
      setDocs(found);
      if (found.length === 0) {
        setStatusMsg(t("honey.init.statusNoLocalDocs"));
        return;
      }
      const stats = unwrapHoneyResult(
        await commands.honeyIngestLocalDocs(
          selectedSoftware.id,
          found.map((d) => d.filePath),
        ),
      );
      setStatusMsg(
        t("honey.init.statusIndexedLocalDocs", {
          files: stats.filesProcessed,
          chunks: stats.chunksIndexed,
          skipped: stats.skippedFiles,
        }),
      );
      await refreshQueue();
      await refreshCoverage(selectedSoftware.id);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleFetchWebDoc = async () => {
    if (!selectedSoftware) {
      setErrorMsg(t("honey.init.errSelectTarget"));
      return;
    }
    setErrorMsg(null);
    setStatusMsg(null);
    setBusyAction("web-doc");
    try {
      const stats = unwrapHoneyResult(
        await commands.honeyFetchWebDocViaAdapter({
          softwareId: selectedSoftware.id,
          url: webUrl.trim(),
          adapterKind: "scraper_adapter",
          isThirdParty: thirdPartyConsent,
          userConsentedThirdParty: thirdPartyConsent,
          allowLargePayload: false,
        }),
      );
      setStatusMsg(
        t("honey.init.statusFetchedWebDoc", {
          files: stats.filesProcessed,
          chunks: stats.chunksIndexed,
        }),
      );
      await refreshQueue();
      await refreshCoverage(selectedSoftware.id);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleRefreshCoverage = async () => {
    if (!selectedSoftware) return;
    setErrorMsg(null);
    setBusyAction("coverage");
    try {
      const stats = await refreshCoverage(selectedSoftware.id);
      setStatusMsg(
        t("honey.init.statusCoverageRefreshed", {
          nodes: stats.totalNodes,
          chunks: stats.docChunkCount,
        }),
      );
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleCrawlUia = async () => {
    if (!selectedSoftware) {
      setErrorMsg(t("honey.init.errSelectTarget"));
      return;
    }
    if (!activeLock) {
      setErrorMsg(t("honey.init.errPickRegionForUia"));
      return;
    }
    setErrorMsg(null);
    setStatusMsg(null);
    setBusyAction("crawl-uia");
    try {
      const summary = unwrapHoneyResult(
        await commands.honeyCrawlSoftwareUia(selectedSoftware.id, activeLock.lockId),
      );
      setCrawlSummary(summary);
      await refreshCoverage(selectedSoftware.id);
      setStatusMsg(
        t("honey.init.statusUiaCrawled", {
          status: summary.status,
          attempts: summary.attempts,
          discovered: summary.discoveredCount,
          upserted: summary.upsertedCount,
        }),
      );
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleUpsertCapabilities = async () => {
    if (!selectedSoftware) {
      setErrorMsg(t("honey.init.errSelectTarget"));
      return;
    }
    setErrorMsg(null);
    setStatusMsg(null);
    let nodes: CapabilityNodeInput[];
    if (capJsonMode) {
      try {
        const parsed = JSON.parse(capJsonInput) as unknown;
        if (!Array.isArray(parsed) || parsed.length === 0) {
          setErrorMsg(t("honey.init.errCapJsonArray"));
          return;
        }
        nodes = parsed as CapabilityNodeInput[];
      } catch (err) {
        setErrorMsg(t("honey.init.errCapJsonParse", { error: formatHoneyError(err) }));
        return;
      }
    } else {
      const trimmedName = capName.trim();
      if (!trimmedName) {
        setErrorMsg(t("honey.init.errCapNameRequired"));
        return;
      }
      nodes = [
        {
          id: null,
          parentId: capParentId.trim() || null,
          nodeKind: capKind,
          name: trimmedName,
          uiaAutomationId: null,
          uiaControlType: null,
          uiaPath: null,
          shortcut: capShortcut.trim() || null,
          description: capDescription.trim(),
          sourceKind: "doc",
          verifiedLive: false,
          sortOrder: (coverageStats?.totalNodes ?? 0) + 1,
        },
      ];
    }

    setBusyAction("upsert-cap");
    try {
      const stats = unwrapHoneyResult(
        await commands.honeyUpsertCapabilityTree(selectedSoftware.id, nodes),
      );
      await refreshCoverage(selectedSoftware.id);
      if (!capJsonMode) {
        setCapName("");
        setCapShortcut("");
        setCapDescription("");
      }
      setStatusMsg(
        t("honey.init.statusCapsUpserted", {
          count: stats.upsertedCount,
          fts: stats.ftsSynced,
          vec: stats.vecSynced,
        }),
      );
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleBindPracticeAndReady = async () => {
    if (!selectedSoftware) {
      setErrorMsg(t("honey.init.errSelectTarget"));
      return;
    }
    setErrorMsg(null);
    setStatusMsg(null);
    setBusyAction("ready");
    try {
      const afterDir = unwrapHoneyResult(
        await commands.honeySetPracticeDir(selectedSoftware.id, practiceDir.trim()),
      );
      const readyAsset = unwrapHoneyResult(
        await commands.honeyCompleteSoftwareInit(afterDir.id),
      );
      await onAssetUpdated(readyAsset);
      setStatusMsg(
        t("honey.init.statusInitComplete", {
          name: readyAsset.displayName,
          version: readyAsset.version,
        }),
      );
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusyAction(null);
    }
  };

  const activeTask = queue.items.find(task => task.queueStatus === "active");
  const catalogTask = activeTask ?? queue.items.find(task => task.softwareId === selectedSoftwareId && task.queueStatus === "completed");
  const activeAsset = softwareList.find(asset => asset.id === activeTask?.softwareId);
  useEffect(() => {
    if (activeTask && activeAsset && selectedSoftwareId !== activeTask.softwareId) {
      onSelectSoftware(activeTask.softwareId);
    }
  }, [activeTask, activeAsset, selectedSoftwareId, onSelectSoftware]);

  const runStage = async (work: () => Promise<void>) => {
    if (busyAction || !isTauriDesktop()) return;
    setBusyAction("onboarding");
    setErrorMsg(null);
    setStatusMsg(null);
    try {
      await work();
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      await refreshQueue().catch(err => setErrorMsg(formatHoneyError(err)));
      setBusyAction(null);
    }
  };

  const nodeKindOptions = NODE_KIND_VALUES.map((value) => ({
    value,
    label: t(`honey.init.nodeKind.${value}`),
  }));

  return (
    <div className="honey-col">
      <div className="honey-banner">
        <strong>{t("honey.init.bannerPrefix")}</strong>
        <span className="honey-mono">
          {selectedSoftware?.initStatus ?? t("honey.init.unregistered")}
        </span>
        {" "}
        {t("honey.init.bannerSuffix")}
      </div>

      {errorMsg && <div className="honey-banner is-error">{errorMsg}</div>}
      {statusMsg && <div className="honey-banner">{statusMsg}</div>}

      <div className="honey-card">
        <div className="honey-card-title">
          <span>{t("honey.init.card1Title")}</span>
          <span className="honey-badge">
            {t("honey.init.registeredCount", { count: softwareList.length })}
          </span>
        </div>

        <label className="honey-row" style={{ cursor: "pointer" }}>
          <input
            type="checkbox"
            disabled={busyAction !== null || !isTauriDesktop()}
            checked={scanConsent}
            onChange={(e) => setScanConsent(e.target.checked)}
          />
          <span className="honey-label">
            {t("honey.init.scanConsent")}
          </span>
        </label>

        <div className="honey-row">
          <button type="button" className="honey-btn honey-btn-primary"
            disabled={!scanConsent || busyAction !== null}
            onClick={() => void handleCrossScan()}>{t("honey.init.crossScan")}</button>
          <label className="honey-row">
            <input type="checkbox" checked={deepFullDisk} disabled={!scanConsent || busyAction !== null}
              onChange={(event) => setDeepFullDisk(event.target.checked)} />
            {t("honey.init.deepFullDisk")}
          </label>
          {jobId && (
            <button type="button" className="honey-btn" onClick={() => {
              void commands.honeyCancelCrossScan(jobId).then(unwrapHoneyResult).catch((err) => setErrorMsg(formatHoneyError(err)));
            }}>{t("honey.init.cancelScan")}</button>
          )}
        </div>
        {progress && (
          <div className="honey-col">
            <span role="status" className="honey-label">
              {t("honey.init.progress", {
                phase: t(`honey.init.phase.${progress.done ? "done" : progress.phase}`),
                dirs: progress.scannedDirs, skipped: progress.skippedPermissionDenied, found: progress.foundCount,
              })}
            </span>
            {progress.cuaUnavailable && <span className="honey-label">{t("honey.init.cuaUnavailable")}</span>}
          </div>
        )}
        <div className="honey-row">
          <button
            type="button"
            className="honey-btn"
            disabled={!scanConsent || busyAction !== null}
            onClick={() => void handleScanSoftware()}
          >
            {busyAction === "scan-sw" ? t("honey.init.scanning") : t("honey.init.scanSoftware")}
          </button>

          {softwareList.length > 0 && (
            <AppSelect
              aria-label={t("honey.init.selectRegisteredAria")}
              style={{ flex: "1 1 220px" }}
              value={selectedSoftware?.id ?? ""}
              onValueChange={onSelectSoftware}
              options={softwareList.map((sw) => ({
                value: sw.id,
                label: `${sw.displayName} ${sw.version} (${sw.initStatus})`,
              }))}
            />
          )}
          {selectedSoftware && (
            <button type="button" className="honey-btn" disabled={busyAction !== null || checked.includes(selectedSoftware.id)}
              onClick={() => {
                const row = selectedSoftware;
                setCandidates((prev) => [{
                  ...row, candidateId: row.id, source: "manual", normalizedNameHint: row.displayName.toLowerCase(),
                  versionDiscrepancyJson: null,
                }, ...prev.filter((entry) => entry.candidateId !== row.id)]);
                setChecked((prev) => [...prev, row.id]);
                setSoftwareSearch("");
              }}>{t("honey.init.addCurrent")}</button>
          )}
        </div>

        {candidates.length > 0 && (
          <div className="honey-col">
            <div className="honey-row">
              <input
                className="honey-input"
                type="search"
                aria-label={t("honey.init.searchSoftware")}
                placeholder={t("honey.init.searchSoftware")}
                value={softwareSearch}
                onChange={(event) => setSoftwareSearch(event.target.value)}
              />
              <span className="honey-label" aria-live="polite">
                {t("honey.init.matchCount", { count: matches.length, total: candidates.length })}
              </span>
            </div>
            <div className="honey-col honey-software-results">
              {matches.map((c) => (
                <div key={c.candidateId} className="honey-step-node">
                  <label className="honey-candidate">
                    <input type="checkbox" checked={checked.includes(c.candidateId)} disabled={busyAction !== null}
                      onChange={(event) => {
                        const include = event.target.checked;
                        setChecked((prev) => include ? [...prev, c.candidateId] : prev.filter((id) => id !== c.candidateId));
                      }} />
                    <span>
                      {c.displayName} {c.version}
                      {c.publisher && ` · ${c.publisher}`}
                      <small className="honey-label">{c.installDir ?? c.executablePath}</small>
                    </span>
                  </label>
                  {c.versionDiscrepancyJson && (
                    <span className="honey-badge honey-badge-danger" title={c.versionDiscrepancyJson}>
                      {t("honey.init.discrepancy")}
                    </span>
                  )}
                  <button type="button" className="honey-btn" disabled={busyAction !== null}
                    onClick={() => {
                      setManualName(c.displayName);
                      setManualVersion(c.version);
                      setManualInstallDir(c.installDir ?? "");
                      setChecked((prev) => prev.filter((id) => id !== c.candidateId));
                    }}>{t("honey.init.editName")}</button>
                </div>
              ))}
            </div>
          </div>
        )}

        <div className="honey-row">
          <input
            className="honey-input"
            style={{ flex: 1, minWidth: 140 }}
            placeholder={t("honey.init.manualNamePlaceholder")}
            value={manualName}
            onChange={(e) => setManualName(e.target.value)}
          />
          <input
            className="honey-input"
            style={{ width: 120 }}
            placeholder={t("honey.init.manualVersionPlaceholder")}
            value={manualVersion}
            onChange={(e) => setManualVersion(e.target.value)}
          />
          <input
            className="honey-input"
            style={{ flex: 1, minWidth: 160 }}
            placeholder={t("honey.init.manualInstallDirPlaceholder")}
            value={manualInstallDir}
            onChange={(e) => setManualInstallDir(e.target.value)}
          />
          <button
            type="button"
            className="honey-btn"
            disabled={busyAction !== null || !isTauriDesktop()}
            onClick={addManual}
          >
            {t("honey.init.addManual")}
          </button>
        </div>
        <div className="honey-row">
          <button type="button" className="honey-btn honey-btn-primary"
            disabled={!checked.length || busyAction !== null || !isTauriDesktop()}
            onClick={() => void confirmSelection()}>{t("honey.init.confirmGate")}</button>
          <span className="honey-label">{t("honey.init.checked", { count: checked.length })}</span>
        </div>
      </div>

      <OnboardingQueuePanel items={queue.items} software={softwareList} busy={busyAction !== null}
        onBusy={setBusyAction} onRefresh={refreshQueue} onCleared={() => onAssetUpdated(null)} />
      {activeTask && activeTask.currentStep === 2 && queue.research?.taskId === activeTask.id &&
        <ResearchPanel key={`research-${activeTask.id}`} softwareId={activeTask.softwareId} taskId={activeTask.id}
          research={activeTask.step2State === "awaiting_adoption" ? queue.research : { ...queue.research, probes: [] }}
          asset={activeAsset} busy={busyAction !== null} run={runStage} />}
      {activeTask && activeTask.currentStep >= 3 &&
        <StructureCalibrator key={`structure-${activeTask.id}`} softwareId={activeTask.softwareId} taskId={activeTask.id}
          name={activeAsset?.displayName ?? activeTask.softwareId} saved={activeTask.currentStep > 3}
          busy={busyAction !== null} run={runStage} />}
      {catalogTask && catalogTask.currentStep >= 4 &&
        <CapabilityLedgerPanel key={`catalog-${catalogTask.id}`} task={catalogTask} busy={busyAction !== null}
          name={activeAsset?.displayName ?? selectedSoftware?.displayName ?? catalogTask.softwareId} run={runStage} />}

      <div className="honey-card">
        <div className="honey-card-title">
          <span>{t("honey.init.card2Title")}</span>
          <span className="honey-badge">
            {t("honey.init.localDocsCount", { count: docs.length })}
          </span>
        </div>
        <div className="honey-row">
          <button
            type="button"
            className="honey-btn"
            disabled={!selectedSoftware || busyAction !== null}
            onClick={() => void handleScanAndIngestDocs()}
          >
            {busyAction === "docs" ? t("honey.init.indexingDocs") : t("honey.init.scanIngestDocs")}
          </button>
        </div>
        <div className="honey-row">
          <input
            className="honey-input"
            style={{ flex: 1, minWidth: 200 }}
            placeholder={t("honey.init.webUrlPlaceholder")}
            value={webUrl}
            onChange={(e) => setWebUrl(e.target.value)}
          />
          <label className="honey-row" style={{ cursor: "pointer" }}>
            <input
              type="checkbox"
              checked={thirdPartyConsent}
              onChange={(e) => setThirdPartyConsent(e.target.checked)}
            />
            <span className="honey-label">{t("honey.init.thirdPartyConsent")}</span>
          </label>
          <button
            type="button"
            className="honey-btn"
            disabled={!selectedSoftware || !webUrl.trim() || busyAction !== null}
            onClick={() => void handleFetchWebDoc()}
          >
            {t("honey.init.fetchWebDoc")}
          </button>
        </div>
      </div>

      <div className="honey-card">
        <div className="honey-card-title">
          <span>{t("honey.init.card3Title")}</span>
          <button
            type="button"
            className="honey-btn"
            disabled={!selectedSoftware || busyAction !== null}
            onClick={() => void handleRefreshCoverage()}
          >
            {t("honey.init.refreshCoverage")}
          </button>
        </div>

        {coverageStats && (
          <div className="honey-stats-grid">
            <div className="honey-stat-item">
              <span className="honey-label">{t("honey.init.statTotalNodes")}</span>
              <strong>{coverageStats.totalNodes}</strong>
            </div>
            <div className="honey-stat-item">
              <span className="honey-label">{t("honey.init.statTopContainers")}</span>
              <strong>{coverageStats.topContainerCount}</strong>
            </div>
            <div className="honey-stat-item">
              <span className="honey-label">{t("honey.init.statOptions")}</span>
              <strong>
                {coverageStats.optionCount} / {coverageStats.subOptionCount}
              </strong>
            </div>
            <div className="honey-stat-item">
              <span className="honey-label">{t("honey.init.statDocVerified")}</span>
              <strong>
                {coverageStats.documentedCount} / {coverageStats.verifiedLiveCount}
              </strong>
            </div>
            <div className="honey-stat-item">
              <span className="honey-label">{t("honey.init.statChunksCoverage")}</span>
              <strong>
                {coverageStats.docChunkCount} ·{" "}
                {Math.round(coverageStats.coverageRatio * 100)}%
              </strong>
            </div>
          </div>
        )}

        <div className="honey-row">
          <button
            type="button"
            className="honey-btn"
            disabled={busyAction !== null}
            onClick={() => {
              void commands.honeyOpenRegionPicker().catch((err) => {
                setErrorMsg(formatHoneyError(err));
              });
            }}
          >
            {t("honey.init.pickTargetWindow")}
          </button>
          <button
            type="button"
            className="honey-btn honey-btn-primary"
            disabled={!selectedSoftware || !activeLock || busyAction !== null}
            onClick={() => void handleCrawlUia()}
          >
            {busyAction === "crawl-uia" ? t("honey.init.crawlingUia") : t("honey.init.crawlUiaTree")}
          </button>
          <span className="honey-mono" style={{ flex: 1 }}>
            {activeLock
              ? summarizeRegionLockJson(JSON.stringify(activeLock), {
                  unbound: t("honey.regionLock.unbound"),
                  invalid: t("honey.regionLock.invalid"),
                })
              : t("honey.init.noTargetLocked")}
          </span>
        </div>

        {crawlSummary && (
          <div
            className={`honey-banner${
              crawlSummary.status === "incomplete" ? " is-error" : ""
            }`}
          >
            <strong>{t("honey.init.crawlSummaryTitle")}</strong>
            status={crawlSummary.status} · attempts={crawlSummary.attempts} ·
            maxElements={crawlSummary.finalMaxElements} · discovered=
            {crawlSummary.discoveredCount} · upserted={crawlSummary.upsertedCount}
            {crawlSummary.reason ? ` · reason=${crawlSummary.reason}` : ""}
          </div>
        )}

        <div className="honey-row" style={{ justifyContent: "space-between" }}>
          <span className="honey-label">{t("honey.init.manualCapHint")}</span>
          <label className="honey-row" style={{ cursor: "pointer" }}>
            <input
              type="checkbox"
              checked={capJsonMode}
              onChange={(e) => setCapJsonMode(e.target.checked)}
            />
            <span className="honey-label">{t("honey.init.capJsonMode")}</span>
          </label>
        </div>

        {capJsonMode ? (
          <div className="honey-col">
            <textarea
              aria-label={t("honey.init.capJsonAria")}
              className="honey-textarea"
              value={capJsonInput}
              onChange={(e) => setCapJsonInput(e.target.value)}
            />
          </div>
        ) : (
          <div className="honey-col">
            <div className="honey-row">
              <input
                className="honey-input"
                style={{ flex: 2, minWidth: 160 }}
                placeholder={t("honey.init.capNamePlaceholder")}
                value={capName}
                onChange={(e) => setCapName(e.target.value)}
              />
              <AppSelect
                aria-label={t("honey.init.capKindAria")}
                style={{ flex: 1, minWidth: 160 }}
                value={capKind}
                onValueChange={(value) => setCapKind(value as NodeKind)}
                options={nodeKindOptions}
              />
              <input
                className="honey-input honey-mono"
                style={{ flex: 1, minWidth: 120 }}
                placeholder={t("honey.init.capParentPlaceholder")}
                value={capParentId}
                onChange={(e) => setCapParentId(e.target.value)}
              />
              <input
                className="honey-input honey-mono"
                style={{ width: 110 }}
                placeholder={t("honey.init.capShortcutPlaceholder")}
                value={capShortcut}
                onChange={(e) => setCapShortcut(e.target.value)}
              />
            </div>
            <input
              className="honey-input"
              placeholder={t("honey.init.capDescPlaceholder")}
              value={capDescription}
              onChange={(e) => setCapDescription(e.target.value)}
            />
          </div>
        )}

        <div className="honey-row" style={{ justifyContent: "flex-end" }}>
          <button
            type="button"
            className="honey-btn"
            disabled={!selectedSoftware || busyAction !== null}
            onClick={() => void handleUpsertCapabilities()}
          >
            {busyAction === "upsert-cap" ? t("honey.init.upsertingCaps") : t("honey.init.writeCapabilities")}
          </button>
        </div>
      </div>

      <div className="honey-card">
        <div className="honey-card-title">
          <span>{t("honey.init.card4Title")}</span>
          <span className="honey-badge honey-badge-accent">
            {t("honey.init.explicitRequired")}
          </span>
        </div>
        <div className="honey-row">
          <input
            className="honey-input"
            style={{ flex: 1, minWidth: 240 }}
            placeholder={t("honey.init.practiceDirPlaceholder")}
            value={practiceDir}
            onChange={(e) => setPracticeDir(e.target.value)}
          />
          <button
            type="button"
            className="honey-btn honey-btn-primary"
            disabled={!selectedSoftware || !practiceDir.trim() || busyAction !== null}
            onClick={() => void handleBindPracticeAndReady()}
          >
            {busyAction === "ready" ? t("honey.init.verifying") : t("honey.init.bindAndUnlock")}
          </button>
        </div>
      </div>
    </div>
  );
}
