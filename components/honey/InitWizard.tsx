"use client";

import { useState } from "react";
import {
  commands,
  type InstalledSoftwareCandidate,
  type LocalDocEntry,
  type SoftwareAsset,
} from "@/lib/honey-bindings";
import { formatHoneyError, unwrapHoneyResult } from "./honey-utils";

interface InitWizardProps {
  softwareList: SoftwareAsset[];
  selectedSoftware: SoftwareAsset | null;
  onSelectSoftware: (softwareId: string) => void;
  onAssetUpdated: (asset: SoftwareAsset) => Promise<void>;
}

export function InitWizard({
  softwareList,
  selectedSoftware,
  onSelectSoftware,
  onAssetUpdated,
}: InitWizardProps) {
  const [scanConsent, setScanConsent] = useState(false);
  const [candidates, setCandidates] = useState<InstalledSoftwareCandidate[]>([]);
  const [manualName, setManualName] = useState("");
  const [manualVersion, setManualVersion] = useState("");
  const [manualInstallDir, setManualInstallDir] = useState("");
  const [docs, setDocs] = useState<LocalDocEntry[]>([]);
  const [webUrl, setWebUrl] = useState("");
  const [thirdPartyConsent, setThirdPartyConsent] = useState(false);
  const [practiceDir, setPracticeDir] = useState(selectedSoftware?.practiceDir ?? "");
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  const handleScanSoftware = async () => {
    setErrorMsg(null);
    setStatusMsg(null);
    setBusyAction("scan-sw");
    try {
      const list = unwrapHoneyResult(await commands.honeyScanInstalledSoftware(scanConsent));
      setCandidates(list);
      setStatusMsg(`已扫描本机受权软件列表，共发现 ${list.length} 个版本条目。`);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleRegisterCandidate = async (candidate: InstalledSoftwareCandidate) => {
    setErrorMsg(null);
    setStatusMsg(null);
    setBusyAction("reg-sw");
    try {
      const asset = unwrapHoneyResult(
        await commands.honeyRegisterSoftware({
          displayName: candidate.displayName,
          version: candidate.version,
          publisher: candidate.publisher,
          installDir: candidate.installDir,
          executablePath: candidate.executablePath,
          docSourceTier: "local",
          docSourceRef: candidate.installDir,
        }),
      );
      setPracticeDir(asset.practiceDir ?? "");
      await onAssetUpdated(asset);
      setStatusMsg(`已建档软件：${asset.displayName} ${asset.version}`);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleRegisterManual = async () => {
    setErrorMsg(null);
    setStatusMsg(null);
    if (!manualName.trim() || !manualVersion.trim()) {
      setErrorMsg("请填写软件名称和版本号。");
      return;
    }
    setBusyAction("reg-manual");
    try {
      const trimmedDir = manualInstallDir.trim();
      const asset = unwrapHoneyResult(
        await commands.honeyRegisterSoftware({
          displayName: manualName.trim(),
          version: manualVersion.trim(),
          publisher: null,
          installDir: trimmedDir.length > 0 ? trimmedDir : null,
          executablePath: null,
          docSourceTier: "local",
          docSourceRef: trimmedDir.length > 0 ? trimmedDir : null,
        }),
      );
      setPracticeDir(asset.practiceDir ?? "");
      await onAssetUpdated(asset);
      setStatusMsg(`已登记软件：${asset.displayName} ${asset.version}`);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleScanAndIngestDocs = async () => {
    if (!selectedSoftware) {
      setErrorMsg("请先选择或登记目标软件。");
      return;
    }
    setErrorMsg(null);
    setStatusMsg(null);
    setBusyAction("docs");
    try {
      const found = unwrapHoneyResult(await commands.honeyScanLocalDocs(selectedSoftware.id));
      setDocs(found);
      if (found.length === 0) {
        setStatusMsg("未在安装目录或本地目录发现文档，可通过下方官方 URL 按需补齐。");
        return;
      }
      const stats = unwrapHoneyResult(
        await commands.honeyIngestLocalDocs(
          selectedSoftware.id,
          found.map((d) => d.filePath),
        ),
      );
      setStatusMsg(
        `已索引 ${stats.filesProcessed} 份本地文档（共 ${stats.chunksIndexed} 个分块，跳过 ${stats.skippedFiles} 份）。`,
      );
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleFetchWebDoc = async () => {
    if (!selectedSoftware) {
      setErrorMsg("请先选择目标软件。");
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
        `已抓取引索文档：处理 ${stats.filesProcessed} 份，入库 ${stats.chunksIndexed} 个分块。`,
      );
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleBindPracticeAndReady = async () => {
    if (!selectedSoftware) {
      setErrorMsg("请先选择目标软件。");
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
      setStatusMsg(`初始化完成！已解锁「${readyAsset.displayName} ${readyAsset.version}」全部三种执行模式。`);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusyAction(null);
    }
  };

  return (
    <div className="honey-col">
      <div className="honey-banner">
        <strong>Phase 0 软件初始化门禁：</strong>
        目标软件状态为 <span className="honey-mono">{selectedSoftware?.initStatus ?? "未登记"}</span>
        ；需完成「授权扫描 → 选中或登记软件版本 → 索引本地/网页文档 → 绑定可实操目录」后方可解锁三种执行模式。
      </div>

      {errorMsg && <div className="honey-banner is-error">{errorMsg}</div>}
      {statusMsg && <div className="honey-banner">{statusMsg}</div>}

      <div className="honey-card">
        <div className="honey-card-title">
          <span>1. 授权扫描与选择软件版本（按版本物理隔离）</span>
          <span className="honey-badge">{softwareList.length} 个已登记</span>
        </div>

        <label className="honey-row" style={{ cursor: "pointer" }}>
          <input
            type="checkbox"
            checked={scanConsent}
            onChange={(e) => setScanConsent(e.target.checked)}
          />
          <span className="honey-label">
            我明确授权 Honey 仅扫描本机已安装软件列表用于固定资产建档
          </span>
        </label>

        <div className="honey-row">
          <button
            type="button"
            className="honey-btn honey-btn-primary"
            disabled={busyAction !== null}
            onClick={() => void handleScanSoftware()}
          >
            {busyAction === "scan-sw" ? "扫描中..." : "扫描本机软件"}
          </button>

          {softwareList.length > 0 && (
            <select
              aria-label="选择已登记软件"
              className="honey-select"
              style={{ flex: 1, minWidth: 220 }}
              value={selectedSoftware?.id ?? ""}
              onChange={(e) => onSelectSoftware(e.target.value)}
            >
              {softwareList.map((sw) => (
                <option key={sw.id} value={sw.id}>
                  {sw.displayName} {sw.version} ({sw.initStatus})
                </option>
              ))}
            </select>
          )}
        </div>

        {candidates.length > 0 && (
          <div className="honey-col" style={{ maxHeight: 150, overflowY: "auto" }}>
            {candidates.slice(0, 12).map((c) => (
              <div
                key={`${c.displayName}-${c.version}-${c.installDir ?? ""}`}
                className="honey-step-node"
              >
                <span className="honey-step-summary">
                  {c.displayName} {c.version}
                </span>
                <button
                  type="button"
                  className="honey-btn"
                  disabled={busyAction !== null}
                  onClick={() => void handleRegisterCandidate(c)}
                >
                  登记此版本
                </button>
              </div>
            ))}
          </div>
        )}

        <div className="honey-row">
          <input
            className="honey-input"
            style={{ flex: 1, minWidth: 140 }}
            placeholder="或手动输入软件名称（如 Notepad）"
            value={manualName}
            onChange={(e) => setManualName(e.target.value)}
          />
          <input
            className="honey-input"
            style={{ width: 120 }}
            placeholder="版本（如 1.0）"
            value={manualVersion}
            onChange={(e) => setManualVersion(e.target.value)}
          />
          <input
            className="honey-input"
            style={{ flex: 1, minWidth: 160 }}
            placeholder="安装目录（可选）"
            value={manualInstallDir}
            onChange={(e) => setManualInstallDir(e.target.value)}
          />
          <button
            type="button"
            className="honey-btn"
            disabled={busyAction !== null}
            onClick={() => void handleRegisterManual()}
          >
            手动建档
          </button>
        </div>
      </div>

      <div className="honey-card">
        <div className="honey-card-title">
          <span>2. 软件帮助文档索引（安装目录优先 → 官方/授权网页文档）</span>
          <span className="honey-badge">{docs.length} 份本地候选</span>
        </div>
        <div className="honey-row">
          <button
            type="button"
            className="honey-btn"
            disabled={!selectedSoftware || busyAction !== null}
            onClick={() => void handleScanAndIngestDocs()}
          >
            {busyAction === "docs" ? "索引中..." : "扫描并索引本地文档"}
          </button>
        </div>
        <div className="honey-row">
          <input
            className="honey-input"
            style={{ flex: 1, minWidth: 200 }}
            placeholder="https://... 官方帮助文档 URL（可选，经 ScraperAdapter 清洗）"
            value={webUrl}
            onChange={(e) => setWebUrl(e.target.value)}
          />
          <label className="honey-row" style={{ cursor: "pointer" }}>
            <input
              type="checkbox"
              checked={thirdPartyConsent}
              onChange={(e) => setThirdPartyConsent(e.target.checked)}
            />
            <span className="honey-label">允许第三方/非官方站点</span>
          </label>
          <button
            type="button"
            className="honey-btn"
            disabled={!selectedSoftware || !webUrl.trim() || busyAction !== null}
            onClick={() => void handleFetchWebDoc()}
          >
            获取网页文档
          </button>
        </div>
      </div>

      <div className="honey-card">
        <div className="honey-card-title">
          <span>3. 指定可实操目录并解锁三模式工作台</span>
          <span className="honey-badge honey-badge-accent">必须由用户显式指定</span>
        </div>
        <div className="honey-row">
          <input
            className="honey-input"
            style={{ flex: 1, minWidth: 240 }}
            placeholder="例如 E:\honey_practice_sandbox（仅写入练习工程文件）"
            value={practiceDir}
            onChange={(e) => setPracticeDir(e.target.value)}
          />
          <button
            type="button"
            className="honey-btn honey-btn-primary"
            disabled={!selectedSoftware || !practiceDir.trim() || busyAction !== null}
            onClick={() => void handleBindPracticeAndReady()}
          >
            {busyAction === "ready" ? "验证中..." : "绑定目录并解锁三模式"}
          </button>
        </div>
      </div>
    </div>
  );
}
