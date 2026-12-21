"use client";

import { useState } from "react";
import { AppSelect } from "@/components/AppSelect";
import { useI18n } from "@/hooks/useI18n";
import { commands, type LaunchConfirmation, type RegionDraft, type WindowStructureDetail, type WindowStructureProposal } from "@/lib/honey-bindings";
import { CapturePreviewImage } from "./CapturePreviewImage";
import { RegionPickerOverlay } from "./RegionPickerOverlay";
import type { StageProps } from "./ResearchPanel";
import { unwrapHoneyResult } from "./honey-utils";

export function StructureCalibrator({ softwareId, taskId, busy, run, name, saved }: StageProps & { name: string; saved: boolean }) {
  const { t } = useI18n();
  const label = (key: string) => t(`honey.structure.${key}`);
  const [key, setKey] = useState("main");
  const [instruction, setInstruction] = useState("");
  const [grant, setGrant] = useState<LaunchConfirmation | null>(null);
  const [proposal, setProposal] = useState<WindowStructureProposal | null>(null);
  const [regions, setRegions] = useState<RegionDraft[]>([]);
  const [selected, setSelected] = useState(0);
  const [library, setLibrary] = useState<WindowStructureDetail[]>([]);
  const update = (i: number, patch: Partial<RegionDraft>) => {
    setRegions(rows => rows.map((r, index) => index !== i ? r : { ...r, ...patch,
      ...(patch.bounds || patch.regionPurpose ? {
        collapsedByInterface: false, humanVerified: false,
        recognitionSource: r.recognitionSource === "human_drawn" ? "human_drawn" : "human_adjusted",
      } : {}),
    }));
  };
  const cancel = () => run(async () => {
    unwrapHoneyResult(await commands.honeyAdvanceOrPauseOnboarding(taskId, "cancel_calibration"));
    setGrant(null); setProposal(null); setRegions([]); setInstruction("");
  });
  return <fieldset disabled={busy} className="honey-card honey-stage">
    <legend className="honey-card-title">{label("title")} · {name}</legend>
    {!saved && !proposal && <>
      <span className="honey-label">{label("manual")}</span>
      <input className="honey-input" value={key} placeholder={label("key")} aria-label={label("key")}
        onChange={e => { setKey(e.target.value); setGrant(null); }} />
      <textarea className="honey-textarea" value={instruction} placeholder={label("instructions")} aria-label={label("instructions")}
        onChange={e => { setInstruction(e.target.value); setGrant(null); }} />
      <button type="button" className="honey-btn honey-btn-primary" disabled={!key.trim() || !instruction.trim()}
        onClick={() => run(async () => {
          setGrant(unwrapHoneyResult(await commands.honeyConfirmLaunchInstruction(softwareId, key, instruction)));
        })}>{label("launch")}</button>
      {grant && !grant.windows.length && <span role="status">{label("empty")}</span>}
      {grant?.windows.map(w => <button type="button" key={w.hwnd} className="honey-btn" onClick={() => run(async () => {
        const p = unwrapHoneyResult(await commands.honeyPreregisterWindowRegions(softwareId, w.hwnd));
        setProposal(p); setRegions(p.regions); setSelected(0);
      })}>{label("capture")} · {w.windowTitle} · HWND {w.hwnd}</button>)}
    </>}
    {!saved && proposal && <>
      <strong>{proposal.windowTitle} · {proposal.width} × {proposal.height} · UIA {label(proposal.uiaCompleteness)}</strong>
      <span className="honey-label">{label("drag")}</span>
      <div className="honey-calibration-frame">
        <CapturePreviewImage filePath={proposal.baselinePath} alt={label("baseline")} className="honey-calibration-image" />
        {regions.map(({ bounds }, i) => <div key={i} className="honey-calibration-box" data-selected={selected === i} style={{
          left: `${100 * bounds.x / proposal.width}%`, top: `${100 * bounds.y / proposal.height}%`,
          width: `${100 * bounds.width / proposal.width}%`, height: `${100 * bounds.height / proposal.height}%`,
        }}>{i + 1}</div>)}
        {!busy && regions[selected] && <RegionPickerOverlay calibration={{ width: proposal.width, height: proposal.height,
          onDraw: bounds => update(selected, { bounds }) }} />}
      </div>
      {regions.map((r, i) => <div className="honey-col honey-queue-task" key={i}>
        <div className="honey-row">
          <button type="button" aria-pressed={i === selected} className={i === selected ? "honey-btn honey-btn-primary" : "honey-btn"}
            onClick={() => setSelected(i)}>{i + 1} · {label("adjust")}</button>
          <input className="honey-input" value={r.regionName} aria-label={label("name")} placeholder={label("name")}
            onFocus={() => setSelected(i)} onChange={e => update(i, { regionName: e.target.value })} />
          <AppSelect value={r.regionPurpose} aria-label={label("purpose")} onValueChange={regionPurpose => update(i, { regionPurpose })}
            options={["menu_bar", "toolbar", "ribbon", "nav_tree", "workspace", "status_bar", "dialog", "other"].map(value =>
              ({ value, label: t(`honey.research.${value}`) }))} />
          {r.collapsedByInterface && <span className="honey-badge honey-badge-accent">{label("collapsed")}</span>}
        </div>
        <div className="honey-row">
          {(["x", "y", "width", "height"] as const).map(field => <label className="honey-label" key={field}>
            {label(field)}
            <input className="honey-input honey-calibration-number" type="number" min={field === "x" || field === "y" ? 0 : 1}
              value={r.bounds[field]} onFocus={() => setSelected(i)}
              onChange={e => update(i, { bounds: { ...r.bounds, [field]: Number(e.target.value) } })} />
          </label>)}
          <label><input type="checkbox" checked={r.humanVerified} onChange={e => update(i, { humanVerified: e.target.checked })} /> {label("verified")}</label>
          <button className="honey-btn" type="button" onClick={() => {
            setRegions(regions.filter((_, index) => index !== i)); setSelected(0);
          }}>{t("honey.stepFlow.delete")}</button>
        </div>
      </div>)}
      <div className="honey-row">
        <button type="button" className="honey-btn" onClick={() => {
          setSelected(regions.length);
          setRegions([...regions, { regionName: `${label("name")} ${regions.length + 1}`, regionPurpose: "other",
            bounds: { x: 0, y: 0, width: Math.min(100, proposal.width), height: Math.min(50, proposal.height) },
            recognitionSource: "human_drawn", collapsedByInterface: false, humanVerified: false }]);
        }}>{label("add")}</button>
        <button type="button" className="honey-btn honey-btn-primary" disabled={!regions.length || regions.some(r => !r.regionName.trim())}
          onClick={() => run(async () => {
            unwrapHoneyResult(await commands.honeySaveCalibratedRegions({ softwareId, proposalId: proposal.proposalId, regions }));
            setProposal(null); setGrant(null);
            setLibrary(unwrapHoneyResult(await commands.honeyListWindowStructures(softwareId)));
          })}>{label("save")}</button>
      </div>
    </>}
    {!saved && <button type="button" className="honey-btn" onClick={cancel}>{t("honey.explosion.cancel")}</button>}
    <button type="button" className="honey-btn" onClick={() => run(async () => {
      setLibrary(unwrapHoneyResult(await commands.honeyListWindowStructures(softwareId)));
    })}>{label("library")}</button>
    {library.map(({ window, regions: rows }) => <details key={window.id}>
      <summary>{window.windowTitleSample} · {window.windowKey} · {rows.length}</summary>
      <code>{window.baselineSnapshotPath} · SHA-256 {window.baselineSnapshotSha256}</code>
      {rows.map(({ id, region, snapshotCropSha256 }) => <p key={id}>{region.regionName} · {snapshotCropSha256}</p>)}
    </details>)}
  </fieldset>;
}
