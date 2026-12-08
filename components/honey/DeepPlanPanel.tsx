"use client";

import { useState } from "react";
import {
  commands,
  type ActiveRegionLock,
  type CapabilitySearchHit,
  type GuardedActionKind,
  type GuardedActionReceipt,
  type SoftwareAsset,
  type UiaElementSummary,
  type WorkflowActionKind,
  type WorkflowSnapshot,
  type WorkflowStep,
} from "@/lib/honey-bindings";
import { formatHoneyError, summarizeRegionLockJson, unwrapHoneyResult } from "./honey-utils";
import { StepExplosionDrawer } from "./StepExplosionDrawer";
import { StepFlowList } from "./StepFlowList";

export interface DeepPlanProposedStep {
  summaryTitle: string;
  capabilityNodeId: string | null;
  actionKind: WorkflowActionKind;
  actionPayloadJson: string;
  confirmRequired: boolean;
}

interface PendingStepConfirmation {
  draftStep: WorkflowStep;
  receipt: GuardedActionReceipt;
}

interface DeepPlanPanelProps {
  software: SoftwareAsset;
  activeLock: ActiveRegionLock | null;
  onLockUpdated: (lock: ActiveRegionLock | null) => void;
  onSolidified: (snapshot: WorkflowSnapshot) => Promise<void>;
  onProposeStep?: (args: {
    softwareId: string;
    goal: string;
    uiaElements: UiaElementSummary[];
  }) => Promise<DeepPlanProposedStep | null>;
}

function buildGuardedActionFromStep(
  step: WorkflowStep,
  lock: ActiveRegionLock,
): GuardedActionKind {
  const payload = JSON.parse(step.actionPayloadJson) as {
    x?: number;
    y?: number;
    rx?: number;
    ry?: number;
    text?: string;
    keys?: string[];
    uiaToken?: string;
    elementToken?: string;
    useInvoke?: boolean;
  };
  const rx = typeof payload.rx === "number" ? lock.allowedRect.x + payload.rx : payload.x;
  const ry = typeof payload.ry === "number" ? lock.allowedRect.y + payload.ry : payload.y;
  const cx = typeof rx === "number" ? rx : lock.allowedRect.x + Math.floor(lock.allowedRect.width / 2);
  const cy = typeof ry === "number" ? ry : lock.allowedRect.y + Math.floor(lock.allowedRect.height / 2);

  switch (step.actionKind) {
    case "click":
      return { kind: "click", x: cx, y: cy, button: "left", count: 1 };
    case "double_click":
      return { kind: "double_click", x: cx, y: cy };
    case "right_click":
      return { kind: "right_click", x: cx, y: cy };
    case "type_text":
      return { kind: "type_text", text: payload.text ?? "" };
    case "hotkey":
      return { kind: "hotkey", keys: payload.keys ?? ["Ctrl", "S"] };
    case "invoke_menu":
      return payload.uiaToken || payload.elementToken
        ? {
            kind: "invoke_element",
            element_token: (payload.uiaToken ?? payload.elementToken ?? "").trim(),
          }
        : { kind: "click", x: cx, y: cy, button: "left", count: 1 };
    case "wait":
      throw new Error("wait 步骤无需发起单步实操点击，可直接采纳。");
  }
}

export function DeepPlanPanel({
  software,
  activeLock,
  onLockUpdated,
  onSolidified,
  onProposeStep,
}: DeepPlanPanelProps) {
  const [deepUnderstand, setDeepUnderstand] = useState(true);
  const [planFlow, setPlanFlow] = useState(true);

  const [uiaElements, setUiaElements] = useState<UiaElementSummary[]>([]);
  const [capabilityQuery, setCapabilityQuery] = useState("");
  const [capabilityHits, setCapabilityHits] = useState<CapabilitySearchHit[]>([]);

  const [workflowName, setWorkflowName] = useState(`${software.displayName} 标准化流程`);
  const [planGoal, setPlanGoal] = useState("");
  const [stepTitleInput, setStepTitleInput] = useState("点击选区内目标控件");
  const [stepKindInput, setStepKindInput] = useState<WorkflowActionKind>("click");
  const [stepPayloadInput, setStepPayloadInput] = useState('{"rx":48,"ry":36}');
  const [selectedCapId, setSelectedCapId] = useState<string>("");

  const [candidateSteps, setCandidateSteps] = useState<WorkflowStep[]>([]);
  const [pendingConfirm, setPendingConfirm] = useState<PendingStepConfirmation | null>(null);
  const [inspectedStep, setInspectedStep] = useState<WorkflowStep | null>(null);

  const [busy, setBusy] = useState<string | null>(null);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);

  const handleOpenPicker = async () => {
    setErrorMsg(null);
    setStatusMsg(null);
    setBusy("picker");
    try {
      unwrapHoneyResult(await commands.honeyOpenRegionPicker());
      setStatusMsg("透明框选蒙层已启动：请拖动框选目标窗口内部工作区，然后点击「刷新锁定区」。");
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleRefreshLock = async () => {
    setErrorMsg(null);
    setBusy("refresh-lock");
    try {
      const lock = unwrapHoneyResult(await commands.honeyGetActiveRegionLock());
      onLockUpdated(lock);
      setStatusMsg(lock ? `已锁定：${lock.processName} (${lock.windowTitle})` : "当前未绑定任何区域锁。");
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleClearLock = async () => {
    setErrorMsg(null);
    setBusy("clear-lock");
    try {
      unwrapHoneyResult(await commands.honeyClearRegionLock());
      onLockUpdated(null);
      setUiaElements([]);
      setStatusMsg("已解除目标窗口区域锁。");
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleInspectUia = async () => {
    if (!activeLock) {
      setErrorMsg("请先点击「唤起复选框」并绑定目标区域。");
      return;
    }
    setErrorMsg(null);
    setBusy("uia");
    try {
      const elements = unwrapHoneyResult(await commands.honeyInspectRegionUia(activeLock.lockId));
      setUiaElements(elements);
      const hits = unwrapHoneyResult(
        await commands.honeyQueryCapabilities(
          software.id,
          capabilityQuery.trim().length > 0 ? capabilityQuery.trim() : null,
          null,
          8,
        ),
      );
      setCapabilityHits(hits);
      setStatusMsg(`选区内抓取到 ${elements.length} 个可点击 UIA 控件，并关联 ${hits.length} 条固定资产说明。`);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const executeSingleStepForConfirmation = async (draftStep: WorkflowStep) => {
    if (!activeLock) {
      setErrorMsg("请先绑定活动区域锁，严禁无区域边界直接执行桌面动作。");
      return;
    }
    setErrorMsg(null);
    setBusy("exec-step");
    try {
      if (draftStep.actionKind === "wait") {
        setCandidateSteps((prev) => [...prev, draftStep]);
        setStatusMsg(`已添加确定性等待步骤：${draftStep.summaryTitle}`);
        return;
      }

      const action = buildGuardedActionFromStep(draftStep, activeLock);
      const receipt = unwrapHoneyResult(
        await commands.honeyExecuteGuardedAction({
          lockId: activeLock.lockId,
          action,
          verifyBoundsTolerancePx: null,
        }),
      );
      setPendingConfirm({
        draftStep: {
          ...draftStep,
          beforeScreenshot: receipt.preCapture.filePath,
          afterScreenshot: receipt.postCapture.filePath,
        },
        receipt,
      });
      setStatusMsg("单步实操已执行，请核对前后截图后点击「确认采纳」再继续下一步。");
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleProposeNext = async () => {
    if (!onProposeStep) {
      return;
    }
    setErrorMsg(null);
    setBusy("propose");
    try {
      const suggestion = await onProposeStep({
        softwareId: software.id,
        goal: planGoal.trim(),
        uiaElements,
      });
      if (!suggestion) {
        setStatusMsg("未发现匹配的候选控件，请先在选区内抓取 UIA 或手动编辑动作。");
        return;
      }
      setStepTitleInput(suggestion.summaryTitle);
      setStepKindInput(suggestion.actionKind);
      setStepPayloadInput(suggestion.actionPayloadJson);
      setSelectedCapId(suggestion.capabilityNodeId ?? "");
      setStatusMsg(`Agent 建议单步：${suggestion.summaryTitle}（等待您点击实操验证后确认）。`);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  const handleRunCandidateStep = async () => {
    if (pendingConfirm) {
      setErrorMsg("当前有待确认的操作截图，请先确认、重试或取消该步，严禁连续盲点多步。");
      return;
    }
    const nextIdx = candidateSteps.length + 1;
    const draftStep: WorkflowStep = {
      id: `local-${Date.now()}-${nextIdx}`,
      workflowId: "draft-local",
      stepIndex: nextIdx,
      summaryTitle: stepTitleInput.trim() || `第 ${nextIdx} 步动作`,
      capabilityNodeId: selectedCapId.trim().length > 0 ? selectedCapId.trim() : null,
      actionKind: stepKindInput,
      actionPayloadJson: stepPayloadInput,
      beforeScreenshot: null,
      afterScreenshot: null,
      confirmRequired: true,
    };
    await executeSingleStepForConfirmation(draftStep);
  };

  const handleConfirmPending = () => {
    if (!pendingConfirm) {
      return;
    }
    setCandidateSteps((prev) => [
      ...prev,
      {
        ...pendingConfirm.draftStep,
        stepIndex: prev.length + 1,
      },
    ]);
    setPendingConfirm(null);
    setStatusMsg("已确认采纳本步并记录前后截图证据，可继续规划下一步或点击「确定固化」。");
  };

  const handleSolidify = async () => {
    if (!activeLock) {
      setErrorMsg("固化快照必须绑定 ActiveRegionLock 区域溯源。");
      return;
    }
    if (pendingConfirm) {
      setErrorMsg("请先处理当前待确认截图步骤后再固化。");
      return;
    }
    if (candidateSteps.length === 0) {
      setErrorMsg("请至少确认采纳一个步骤后再固化。");
      return;
    }
    setErrorMsg(null);
    setBusy("solidify");
    try {
      const draft = unwrapHoneyResult(
        await commands.honeyCreateWorkflowDraft({
          softwareId: software.id,
          name: workflowName.trim() || `${software.displayName} 工作流`,
          description: planGoal.trim() || "通过深谋远虑模式逐步截图确认固化",
          regionLockJson: JSON.stringify(activeLock),
          steps: candidateSteps.map((s, idx) => ({
            stepIndex: idx + 1,
            summaryTitle: s.summaryTitle,
            capabilityNodeId: s.capabilityNodeId,
            actionKind: s.actionKind,
            actionPayloadJson: s.actionPayloadJson,
            beforeScreenshot: s.beforeScreenshot,
            afterScreenshot: s.afterScreenshot,
            confirmRequired: s.confirmRequired,
          })),
        }),
      );
      const solidified = unwrapHoneyResult(await commands.honeySolidifyWorkflow(draft.id));
      await onSolidified(solidified);
      setCandidateSteps([]);
      setStatusMsg(`已固化工作流「${solidified.name}」(v${solidified.revision})，已切换至蓄势待发可随时复用！`);
    } catch (err) {
      setErrorMsg(formatHoneyError(err));
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className="honey-col">
      {errorMsg && <div className="honey-banner is-error">{errorMsg}</div>}
      {statusMsg && <div className="honey-banner">{statusMsg}</div>}

      <div className="honey-card">
        <div className="honey-card-title">
          <span>第一步 · 唤起复选框锁定外部软件操作区</span>
          <span className={`honey-badge ${activeLock ? "honey-badge-accent" : ""}`}>
            {activeLock ? `已锁 ${activeLock.allowedRect.width}×${activeLock.allowedRect.height}` : "未锁定"}
          </span>
        </div>
        <div className="honey-row">
          <button
            type="button"
            className="honey-btn honey-btn-primary"
            disabled={busy !== null}
            onClick={() => void handleOpenPicker()}
          >
            唤起复选框
          </button>
          <button
            type="button"
            className="honey-btn"
            disabled={busy !== null}
            onClick={() => void handleRefreshLock()}
          >
            刷新当前锁定区
          </button>
          <button
            type="button"
            className="honey-btn"
            disabled={!activeLock || busy !== null}
            onClick={() => void handleClearLock()}
          >
            解除锁定
          </button>
          <span className="honey-mono" style={{ flex: 1 }}>
            {activeLock ? summarizeRegionLockJson(JSON.stringify(activeLock)) : "未锁定任何 HWND 区域"}
          </span>
        </div>
      </div>

      <div className="honey-card">
        <div className="honey-card-title">
          <span>第二步 · 多选子菜单（可单独或同时勾选）</span>
        </div>
        <div className="honey-row">
          <label className="honey-row" style={{ cursor: "pointer" }}>
            <input
              type="checkbox"
              checked={deepUnderstand}
              onChange={(e) => setDeepUnderstand(e.target.checked)}
            />
            <span>深度理解（选区 UIA 控件扫描 + 资产语义关联 + 演示）</span>
          </label>
          <label className="honey-row" style={{ cursor: "pointer" }}>
            <input
              type="checkbox"
              checked={planFlow}
              onChange={(e) => setPlanFlow(e.target.checked)}
            />
            <span>规划流程（逐步实操截图确认 → 确定固化）</span>
          </label>
        </div>
      </div>

      {deepUnderstand && (
        <div className="honey-card">
          <div className="honey-card-title">
            <span>深度理解 · 选区控件与 M1 固定资产映射</span>
            <span className="honey-badge">{uiaElements.length} 控件</span>
          </div>
          <div className="honey-row">
            <input
              className="honey-input"
              style={{ flex: 1, minWidth: 180 }}
              placeholder="检索关联固定资产（如 多段线 / Polyline）"
              value={capabilityQuery}
              onChange={(e) => setCapabilityQuery(e.target.value)}
            />
            <button
              type="button"
              className="honey-btn"
              disabled={!activeLock || busy !== null}
              onClick={() => void handleInspectUia()}
            >
              {busy === "uia" ? "抓取中..." : "抓取选区 UIA 并对齐资产"}
            </button>
          </div>
          {uiaElements.length > 0 && (
            <div className="honey-col" style={{ maxHeight: 150, overflowY: "auto" }}>
              {uiaElements.slice(0, 10).map((el) => (
                <div key={el.elementToken} className="honey-step-node">
                  <span className="honey-step-summary">
                    {el.name || el.role} ({el.bounds.width}×{el.bounds.height})
                  </span>
                  <button
                    type="button"
                    className="honey-btn"
                    disabled={busy !== null}
                    onClick={() => {
                      const rx = Math.round(el.bounds.x - (activeLock?.allowedRect.x ?? 0) + el.bounds.width / 2);
                      const ry = Math.round(el.bounds.y - (activeLock?.allowedRect.y ?? 0) + el.bounds.height / 2);
                      setStepTitleInput(`点击【${el.name || el.role}】`);
                      setStepKindInput("invoke_menu");
                      setStepPayloadInput(
                        JSON.stringify({
                          uiaToken: el.elementToken,
                          uiaName: el.name,
                          uiaAutomationId: el.automationId,
                          rx,
                          ry,
                        }),
                      );
                    }}
                  >
                    填入当前步
                  </button>
                </div>
              ))}
            </div>
          )}
          {capabilityHits.length > 0 && (
            <div className="honey-row">
              <span className="honey-label">绑定资产节点：</span>
              <select
                aria-label="选择 M1 固定资产"
                className="honey-select"
                style={{ flex: 1 }}
                value={selectedCapId}
                onChange={(e) => setSelectedCapId(e.target.value)}
              >
                <option value="">（不绑定固定资产）</option>
                {capabilityHits.map((hit) => (
                  <option key={hit.node.id} value={hit.node.id}>
                    {hit.node.name} [{hit.node.nodeKind}] ({hit.node.id})
                  </option>
                ))}
              </select>
            </div>
          )}
        </div>
      )}

      {planFlow && (
        <div className="honey-card">
          <div className="honey-card-title">
            <span>规划流程 · 逐步实操确认后固化</span>
            <span className="honey-badge">{candidateSteps.length} 步已确认</span>
          </div>

          <div className="honey-row">
            <input
              className="honey-input"
              style={{ flex: 1, minWidth: 200 }}
              placeholder="输入当前阶段目标，用于生成单步建议（如 点击绘图工具栏中的多段线）"
              value={planGoal}
              onChange={(e) => setPlanGoal(e.target.value)}
            />
            {onProposeStep && (
              <button
                type="button"
                className="honey-btn"
                disabled={busy !== null}
                onClick={() => void handleProposeNext()}
              >
                生成下一步建议
              </button>
            )}
          </div>

          <div className="honey-row">
            <input
              className="honey-input"
              style={{ flex: 2, minWidth: 180 }}
              placeholder="极简步骤标题"
              value={stepTitleInput}
              onChange={(e) => setStepTitleInput(e.target.value)}
            />
            <select
              aria-label="步骤动作类型"
              className="honey-select"
              style={{ flex: 1, minWidth: 140 }}
              value={stepKindInput}
              onChange={(e) => setStepKindInput(e.target.value as WorkflowActionKind)}
            >
              <option value="click">click</option>
              <option value="double_click">double_click</option>
              <option value="right_click">right_click</option>
              <option value="type_text">type_text</option>
              <option value="hotkey">hotkey</option>
              <option value="invoke_menu">invoke_menu</option>
              <option value="wait">wait</option>
            </select>
          </div>

          <textarea
            aria-label="步骤参数 JSON"
            className="honey-textarea"
            value={stepPayloadInput}
            onChange={(e) => setStepPayloadInput(e.target.value)}
          />

          <div className="honey-row">
            <button
              type="button"
              className="honey-btn honey-btn-primary"
              disabled={!activeLock || busy !== null || pendingConfirm !== null}
              onClick={() => void handleRunCandidateStep()}
            >
              {busy === "exec-step" ? "单步实操中..." : "实操验证本步（单步截图门禁）"}
            </button>
            <button
              type="button"
              className="honey-btn"
              disabled={busy !== null || pendingConfirm !== null}
              onClick={() => {
                const nextIdx = candidateSteps.length + 1;
                setCandidateSteps((prev) => [
                  ...prev,
                  {
                    id: `local-${Date.now()}-${nextIdx}`,
                    workflowId: "draft-local",
                    stepIndex: nextIdx,
                    summaryTitle: stepTitleInput.trim() || `第 ${nextIdx} 步动作`,
                    capabilityNodeId: selectedCapId.trim() || null,
                    actionKind: stepKindInput,
                    actionPayloadJson: stepPayloadInput,
                    beforeScreenshot: null,
                    afterScreenshot: null,
                    confirmRequired: false,
                  },
                ]);
              }}
            >
              仅添加为候选步骤
            </button>
          </div>

          {pendingConfirm && (
            <div className="honey-banner">
              <div>
                <strong>等待人工确认当前步骤截图：</strong>
                {pendingConfirm.draftStep.summaryTitle}
              </div>
              <div className="honey-mono">
                操作前截图：{pendingConfirm.receipt.preCapture.filePath} (
                {pendingConfirm.receipt.preCapture.width}×{pendingConfirm.receipt.preCapture.height})
              </div>
              <div className="honey-mono">
                操作后截图：{pendingConfirm.receipt.postCapture.filePath} (sha256:
                {pendingConfirm.receipt.postCapture.sha256.slice(0, 12)}…)
              </div>
              <div className="honey-row" style={{ marginTop: 8 }}>
                <button
                  type="button"
                  className="honey-btn honey-btn-primary"
                  onClick={handleConfirmPending}
                >
                  确认采纳本步
                </button>
                <button
                  type="button"
                  className="honey-btn"
                  onClick={() => {
                    const retryStep = pendingConfirm.draftStep;
                    setPendingConfirm(null);
                    void executeSingleStepForConfirmation(retryStep);
                  }}
                >
                  重试
                </button>
                <button
                  type="button"
                  className="honey-btn honey-btn-danger"
                  onClick={() => setPendingConfirm(null)}
                >
                  放弃并修改
                </button>
              </div>
            </div>
          )}

          <StepFlowList
            steps={candidateSteps}
            onInspectStep={(step) => setInspectedStep(step)}
          />

          <div className="honey-row">
            <input
              className="honey-input"
              style={{ flex: 1, minWidth: 180 }}
              placeholder="固化工作流名称"
              value={workflowName}
              onChange={(e) => setWorkflowName(e.target.value)}
            />
            <button
              type="button"
              className="honey-btn honey-btn-primary"
              disabled={!activeLock || candidateSteps.length === 0 || pendingConfirm !== null || busy !== null}
              onClick={() => void handleSolidify()}
            >
              {busy === "solidify" ? "固化中..." : "确定固化"}
            </button>
          </div>
        </div>
      )}

      {inspectedStep && (
        <StepExplosionDrawer
          step={inspectedStep}
          workflowRevision={1}
          regionLockJson={activeLock ? JSON.stringify(activeLock) : null}
          persistedInDb={false}
          onSavePersisted={async () => {}}
          onSaveDraftLocal={(updated) => {
            setCandidateSteps((prev) => prev.map((s) => (s.id === updated.id ? updated : s)));
          }}
          onClose={() => setInspectedStep(null)}
        />
      )}
    </div>
  );
}
