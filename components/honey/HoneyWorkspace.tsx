"use client";

import { useCallback, useEffect, useState } from "react";
import {
  commands,
  type ActiveRegionLock,
  type GuardedActionReceipt,
  type SoftwareAsset,
  type UiaElementSummary,
  type WorkflowSnapshot,
  type WorkflowStep,
  type WorkflowStepPatch,
  type WorkflowSummary,
} from "@/lib/honey-bindings";
import { DeepPlanPanel, type DeepPlanProposedStep } from "./DeepPlanPanel";
import { InitWizard } from "./InitWizard";
import { ModeSwitcher, type HoneyExecutionMode } from "./ModeSwitcher";
import { ReplayPanel } from "./ReplayPanel";
import { formatHoneyError, summarizeRegionLockJson, unwrapHoneyResult } from "./honey-utils";

interface HoneyWorkspaceProps {
  onClose: () => void;
}

export function HoneyWorkspace({ onClose }: HoneyWorkspaceProps) {
  const [softwareList, setSoftwareList] = useState<SoftwareAsset[]>([]);
  const [selectedSoftwareId, setSelectedSoftwareId] = useState<string>("");
  const [mode, setMode] = useState<HoneyExecutionMode>("deep_plan");
  const [activeLock, setActiveLock] = useState<ActiveRegionLock | null>(null);
  const [workflows, setWorkflows] = useState<WorkflowSummary[]>([]);
  const [selectedWorkflow, setSelectedWorkflow] = useState<WorkflowSnapshot | null>(null);

  const [impulseTask, setImpulseTask] = useState("");
  const [impulseText, setImpulseText] = useState("");
  const [impulseReceipt, setImpulseReceipt] = useState<GuardedActionReceipt | null>(null);

  const [busy, setBusy] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  const selectedSoftware =
    softwareList.find((sw) => sw.id === selectedSoftwareId) ?? softwareList[0] ?? null;
  const isReady = selectedSoftware?.initStatus === "ready";

  const refreshWorkflows = useCallback(async (softwareId: string) => {
    const list = unwrapHoneyResult(
      await commands.honeyListWorkflows(softwareId, "solidified"),
    );
    setWorkflows(list);
    if (list.length > 0) {
      const detail = unwrapHoneyResult(await commands.honeyGetWorkflowDetail(list[0].id));
      setSelectedWorkflow(detail);
    } else {
      setSelectedWorkflow(null);
    }
  }, []);

  useEffect(() => {
    let active = true;
    void (async () => {
      try {
        const listRes = await commands.honeyListSoftware();
        if (!active) {
          return;
        }
        const list = unwrapHoneyResult(listRes);
        setSoftwareList(list);
        const firstId = list[0]?.id ?? "";
        setSelectedSoftwareId(firstId);

        const lockRes = await commands.honeyGetActiveRegionLock();
        if (active && lockRes.status === "ok") {
          setActiveLock(lockRes.data);
        }
        if (firstId) {
          const wfRes = await commands.honeyListWorkflows(firstId, "solidified");
          if (active && wfRes.status === "ok") {
            setWorkflows(wfRes.data);
            if (wfRes.data.length > 0) {
              const detailRes = await commands.honeyGetWorkflowDetail(wfRes.data[0].id);
              if (active && detailRes.status === "ok") {
                setSelectedWorkflow(detailRes.data);
              }
            }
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
  }, []);

  const handleSelectSoftware = (nextId: string) => {
    setSelectedSoftwareId(nextId);
    setErrorMsg(null);
    void refreshWorkflows(nextId).catch((err) => setErrorMsg(formatHoneyError(err)));
  };

  const handleAssetUpdated = async (updated: SoftwareAsset) => {
    const list = unwrapHoneyResult(await commands.honeyListSoftware());
    setSoftwareList(list);
    setSelectedSoftwareId(updated.id);
    await refreshWorkflows(updated.id);
  };

  const handleSelectWorkflow = async (workflowId: string) => {
    const detail = unwrapHoneyResult(await commands.honeyGetWorkflowDetail(workflowId));
    setSelectedWorkflow(detail);
  };

  const handleRunImpulse = async () => {
    if (!activeLock) {
      setErrorMsg("请先绑定区域复选框后再在「临时起意」模式下执行单次桌面动作。");
      return;
    }
    setErrorMsg(null);
    setBusy(true);
    try {
      const cx = activeLock.allowedRect.x + Math.floor(activeLock.allowedRect.width / 2);
      const cy = activeLock.allowedRect.y + Math.floor(activeLock.allowedRect.height / 2);
      const receipt = unwrapHoneyResult(
        await commands.honeyExecuteGuardedAction({
          lockId: activeLock.lockId,
          action:
            impulseText.trim().length > 0
              ? { kind: "type_text", text: impulseText }
              : { kind: "click", x: cx, y: cy, button: "left", count: 1 },
          verifyBoundsTolerancePx: null,
        }),
      );
      setImpulseReceipt(receipt);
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
    const hits = unwrapHoneyResult(
      await commands.honeyQueryCapabilities(
        args.softwareId,
        args.goal || null,
        null,
        4,
      ),
    );
    const matchedEl =
      args.uiaElements.find(
        (el) =>
          args.goal.trim().length > 0 &&
          el.name.toLowerCase().includes(args.goal.trim().toLowerCase()),
      ) ?? args.uiaElements[0];

    if (!matchedEl) {
      return null;
    }

    const cap = hits[0]?.node ?? null;
    return {
      summaryTitle: cap ? `执行【${cap.name}】` : `点击【${matchedEl.name || matchedEl.role}】`,
      capabilityNodeId: cap?.id ?? null,
      actionKind: "click",
      actionPayloadJson: JSON.stringify({
        uiaToken: matchedEl.elementToken,
        uiaName: matchedEl.name,
        uiaAutomationId: matchedEl.automationId,
        x: matchedEl.bounds.x + Math.floor(matchedEl.bounds.width / 2),
        y: matchedEl.bounds.y + Math.floor(matchedEl.bounds.height / 2),
      }),
      confirmRequired: true,
    };
  };

  const handleAgentHeal = async (args: {
    workflow: WorkflowSnapshot;
    pausedStep: WorkflowStep | null;
    reason: string;
    userConsent: boolean;
  }): Promise<WorkflowStepPatch | null> => {
    if (!args.userConsent) {
      throw new Error("未获得用户显式授权，禁止唤起 Agent 自愈。");
    }
    const lock = unwrapHoneyResult(await commands.honeyGetActiveRegionLock());
    if (!lock || !args.pausedStep) {
      return null;
    }
    const elements = unwrapHoneyResult(await commands.honeyInspectRegionUia(lock.lockId));
    const replacement = elements.find((e) => e.clickable);
    if (!replacement) {
      return null;
    }
    return {
      stepIndex: null,
      summaryTitle: args.pausedStep.summaryTitle,
      capabilityNodeId: null,
      clearCapabilityNode: null,
      actionKind: args.pausedStep.actionKind,
      actionPayloadJson: JSON.stringify({
        uiaToken: replacement.elementToken,
        uiaName: replacement.name,
        uiaAutomationId: replacement.automationId,
        rx: replacement.bounds.x - lock.allowedRect.x + Math.floor(replacement.bounds.width / 2),
        ry: replacement.bounds.y - lock.allowedRect.y + Math.floor(replacement.bounds.height / 2),
      }),
      beforeScreenshot: null,
      afterScreenshot: null,
      confirmRequired: null,
    };
  };

  return (
    <div
      className="honey-workspace-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Honey 桌面自动化工作台"
    >
      <div className="honey-workspace-drawer">
        <div className="honey-header">
          <div className="honey-header-title">
            <span>Honey 桌面自动化工作台</span>
            {selectedSoftware && (
              <span className={`honey-badge ${isReady ? "honey-badge-accent" : ""}`}>
                {selectedSoftware.displayName} {selectedSoftware.version} · {selectedSoftware.initStatus}
              </span>
            )}
          </div>
          <div className="honey-row">
            {softwareList.length > 0 && (
              <select
                aria-label="切换当前软件版本"
                className="honey-select"
                style={{ width: 220 }}
                value={selectedSoftware?.id ?? ""}
                onChange={(e) => handleSelectSoftware(e.target.value)}
              >
                {softwareList.map((sw) => (
                  <option key={sw.id} value={sw.id}>
                    {sw.displayName} {sw.version} ({sw.initStatus})
                  </option>
                ))}
              </select>
            )}
            <button type="button" className="honey-btn" onClick={onClose}>
              收起
            </button>
          </div>
        </div>

        <div className="honey-body">
          {errorMsg && <div className="honey-banner is-error">{errorMsg}</div>}

          <ModeSwitcher
            mode={mode}
            disabled={!isReady}
            onChange={(nextMode) => setMode(nextMode)}
          />

          {!selectedSoftware || !isReady ? (
            <InitWizard
              softwareList={softwareList}
              selectedSoftware={selectedSoftware}
              onSelectSoftware={handleSelectSoftware}
              onAssetUpdated={handleAssetUpdated}
            />
          ) : mode === "impulse" ? (
            <div className="honey-card">
              <div className="honey-card-title">
                <span>临时起意 · 单次受控执行（不强制保存工作流快照）</span>
                <span className="honey-mono">
                  {activeLock ? summarizeRegionLockJson(JSON.stringify(activeLock)) : "未锁定区域"}
                </span>
              </div>
              <div className="honey-row">
                <button
                  type="button"
                  className="honey-btn"
                  disabled={busy}
                  onClick={() => void commands.honeyOpenRegionPicker()}
                >
                  唤起复选框
                </button>
                <button
                  type="button"
                  className="honey-btn"
                  disabled={busy}
                  onClick={() => {
                    void commands.honeyGetActiveRegionLock().then((res) => {
                      if (res.status === "ok") {
                        setActiveLock(res.data);
                      }
                    });
                  }}
                >
                  读取区域锁
                </button>
              </div>
              <input
                className="honey-input"
                placeholder="输入一次性任务意图描述（例如：清空当前弹窗并激活主命令栏）"
                value={impulseTask}
                onChange={(e) => setImpulseTask(e.target.value)}
              />
              <input
                className="honey-input"
                placeholder="可选：留空则点击锁区中心，填文本则执行受控键入"
                value={impulseText}
                onChange={(e) => setImpulseText(e.target.value)}
              />
              <div className="honey-row">
                <button
                  type="button"
                  className="honey-btn honey-btn-primary"
                  disabled={!activeLock || busy}
                  onClick={() => void handleRunImpulse()}
                >
                  {busy ? "执行中..." : "通过 M2 网关单次执行"}
                </button>
              </div>
              {impulseReceipt && (
                <div className="honey-banner">
                  <div>
                    <strong>执行回执：</strong>session={impulseReceipt.sessionId}
                  </div>
                  <div className="honey-mono">前截图：{impulseReceipt.preCapture.filePath}</div>
                  <div className="honey-mono">后截图：{impulseReceipt.postCapture.filePath}</div>
                </div>
              )}
            </div>
          ) : mode === "deep_plan" ? (
            <DeepPlanPanel
              software={selectedSoftware}
              activeLock={activeLock}
              onLockUpdated={setActiveLock}
              onProposeStep={handleProposeStep}
              onSolidified={async (snapshot) => {
                await refreshWorkflows(selectedSoftware.id);
                setSelectedWorkflow(snapshot);
                setMode("ready_replay");
              }}
            />
          ) : (
            <ReplayPanel
              software={selectedSoftware}
              workflows={workflows}
              selectedWorkflow={selectedWorkflow}
              onSelectWorkflow={handleSelectWorkflow}
              onRefreshWorkflows={() => refreshWorkflows(selectedSoftware.id)}
              onRequestAgentHeal={handleAgentHeal}
            />
          )}
        </div>
      </div>
    </div>
  );
}
