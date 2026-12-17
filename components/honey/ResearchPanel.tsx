"use client";

import { useState } from "react";
import { AppSelect } from "@/components/AppSelect";
import { useI18n } from "@/hooks/useI18n";
import { commands, type ResearchOverview, type SoftwareAsset } from "@/lib/honey-bindings";
import { unwrapHoneyResult } from "./honey-utils";

export interface StageProps {
  softwareId: string;
  taskId: string;
  busy: boolean;
  run: (work: () => Promise<void>) => void;
}

const purposes = ["menu_bar", "toolbar", "nav_tree", "workspace", "status_bar"];

export function ResearchPanel({ softwareId, taskId, busy, run, asset, research }: StageProps & {
  asset?: SoftwareAsset;
  research: ResearchOverview;
}) {
  const { t } = useI18n();
  const [query, setQuery] = useState("toolbar");
  const [hwnd, setHwnd] = useState("");
  const [source, setSource] = useState("");
  const [title, setTitle] = useState("");
  const [url, setUrl] = useState("");
  const [confirm, setConfirm] = useState("");
  const [note, setNote] = useState<Record<string, string>>({});
  const [license, setLicense] = useState("");
  const label = (key: string) => t(`honey.research.${key}`);
  const staticRows = research.probes.filter(p => p.probeStage === "builtin_static");
  const com = staticRows.filter(p => p.interfaceKind === "com").map(p => p.identifier.split(" · ")[0]);
  const uia = purposes.includes(query);
  const handle = hwnd || staticRows.find(p => p.identifier.startsWith("HWND "))?.identifier.split(" ")[1] || "";
  const ready = staticRows.length > 0;
  const platform = /github\.com/i.test(url) ? "github" : /autohotkey/i.test(url) ? "ahk" : "other";

  return <fieldset className="honey-card honey-stage" disabled={busy}>
    <legend className="honey-card-title">{label("title")} · {asset?.displayName ?? softwareId} {asset?.version}</legend>
    <span className="honey-label">{t("honey.research.docs", { count: research.docCount })}</span>
    {!ready && <button type="button" className="honey-btn honey-btn-primary" onClick={() => run(async () => {
      unwrapHoneyResult(await commands.honeyRunBuiltinInterfaceProbes(softwareId));
    })}>{label("scan")}</button>}
    {ready && <>
      <strong>{label("draft")}</strong>
      <div className="honey-row">
        <AppSelect aria-label={label("draft")} value={query} onValueChange={setQuery}
          options={[...purposes.map(value => ({ value, label: label(value) })), ...com.map(value => ({ value, label: value }))]} />
        {uia && <input className="honey-input" type="number" min={1} placeholder="HWND" aria-label="HWND"
          value={handle} onChange={e => setHwnd(e.target.value)} />}
        <button type="button" className="honey-btn" disabled={!asset?.practiceDir || (uia && Number(handle) <= 0)}
          onClick={() => run(async () => {
            unwrapHoneyResult(await commands.honeySubmitLiveProbeDraft({
              softwareId, taskId, identifier: query, hwnd: uia ? Number(handle) : null, timeoutMs: 8000, docChunkId: null,
            }));
          })}>{label("submit")}</button>
      </div>
      <span className="honey-label">{asset?.practiceDir || label("practice")}</span>
      <details>
        <summary>{label("community")}</summary>
        <div className="honey-col">
          <input className="honey-input" placeholder={label("name")} aria-label={label("name")} value={title} onChange={e => setTitle(e.target.value)} />
          <input className="honey-input" placeholder={label("url")} aria-label={label("url")} value={url} onChange={e => setUrl(e.target.value)} />
          <input className="honey-input" placeholder={label("license")} aria-label={label("license")} value={license} onChange={e => setLicense(e.target.value)} />
          <textarea className="honey-textarea" placeholder={label("source")} aria-label={label("source")} value={source} onChange={e => setSource(e.target.value)} />
          <button type="button" className="honey-btn" disabled={!source.trim() || !title.trim() || !url.trim()} onClick={() => run(async () => {
            unwrapHoneyResult(await commands.honeyRegisterCommunityScript({
              softwareId, taskId, source, title, sourcePlatform: platform, sourceUrl: url, license: license || null,
              coverageSummary: null, maintenanceStatus: null, trustRating: null,
            }));
            setSource(""); setTitle(""); setUrl(""); setLicense("");
          })}>{label("audit")}</button>
        </div>
      </details>
      <strong>{label("decide")}</strong>
      <span className="honey-label">{label("advance")}</span>
      {[...research.probes].reverse().map(p => {
        const live = p.probeStage === "agent_live_readonly";
        return <div key={p.id} className="honey-col honey-queue-task">
          <div className="honey-row">
            <strong>{p.interfaceKind.toUpperCase()} · {p.identifier}</strong>
            <span className="honey-badge">{label(p.verificationStatus)}</span>
            <span className="honey-badge honey-badge-accent">{label(p.adoptionStatus)}</span>
          </div>
          {live && <>
            <code>{p.probeCommandJson}</code>
            <code>SHA-256 · {p.approvedCommandSha256 ?? p.commandSha256}</code>
            {!p.humanApprovedProbe && p.adoptionStatus === "pending" &&
              <button type="button" className="honey-btn honey-btn-primary" onClick={() => run(async () => {
                unwrapHoneyResult(await commands.honeyExecuteApprovedLiveProbe(p.id, p.commandSha256));
              })}>{label("execute")}</button>}
            {p.humanApprovedProbe && <div className="honey-col">
              <span>{label("exit")} {p.evidenceExitCode ?? label("timeout")} · {p.evidenceExcerpt}</span>
              <code>{p.evidenceFilePath} · SHA-256 {p.evidenceSha256}</code>
            </div>}
          </>}
          <div className="honey-row">
            <input className="honey-input" placeholder={label("note")} aria-label={label("note")}
              value={note[p.id] ?? p.adoptionNote ?? ""} onChange={e => setNote({ ...note, [p.id]: e.target.value })} />
            {(["adopted", "reference_only", "rejected"] as const).map(d =>
              <button type="button" className="honey-btn" key={d} disabled={live && d === "adopted" && p.verificationStatus !== "verified_ok"}
                onClick={() => run(async () => {
                  unwrapHoneyResult(await commands.honeyDecideInterfaceAdoption(p.id, d, note[p.id] ?? p.adoptionNote));
                })}>{label(d)}</button>)}
          </div>
        </div>;
      })}
      {research.scripts.map(s => {
        const report: { risks: string[]; sha256: string } = JSON.parse(s.staticAuditJson);
        return <div key={s.id} className="honey-col honey-queue-task">
          <strong>{s.title} · {label(s.adoptionStatus)}</strong>
          <span>{s.sourceUrl} · {s.localSnapshotPath}</span>
          <code>SHA-256 · {s.pinnedSha256 ?? report.sha256}</code>
          <div className="honey-row">
            {report.risks.length ? report.risks.map(risk =>
              <span key={risk} className="honey-badge honey-badge-danger">{label(risk)}</span>) : label("clean")}
          </div>
          <div className="honey-row">
            {(["reference_only", "recipe_only", "rejected"] as const).map(d =>
              <button type="button" key={d} className="honey-btn" onClick={() => run(async () => {
                setConfirm("");
                unwrapHoneyResult(await commands.honeyDecideCommunityScriptAdoption(s.id, d, false));
              })}>{label(d)}</button>)}
            {confirm !== s.id ? <button type="button" className="honey-btn" onClick={() => setConfirm(s.id)}>{label("direct_exec_authorized")}</button> :
              <>
                <span role="alert">{label("confirm")}</span>
                <button type="button" className="honey-btn honey-btn-danger" onClick={() => run(async () => {
                  setConfirm("");
                  unwrapHoneyResult(await commands.honeyDecideCommunityScriptAdoption(s.id, "direct_exec_authorized", true));
                })}>{label("authorize")}</button>
                <button type="button" className="honey-btn" onClick={() => setConfirm("")}>{t("honey.explosion.cancel")}</button>
              </>}
          </div>
        </div>;
      })}
    </>}
  </fieldset>;
}
