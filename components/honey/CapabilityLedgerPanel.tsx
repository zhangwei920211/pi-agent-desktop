"use client";

import { useEffect, useState } from "react";
import { AppSelect } from "@/components/AppSelect";
import { useI18n } from "@/hooks/useI18n";
import {
  commands, type CapabilityLedgerEntry, type CapabilityScript, type DocSearchHit,
  type OnboardingQueueItem, type SavedRegion, type ScriptChannelStep, type WorkflowSummary,
} from "@/lib/honey-bindings";
import type { StageProps } from "./ResearchPanel";
import { formatHoneyError, unwrapHoneyResult } from "./honey-utils";

type Props = Pick<StageProps, "busy" | "run"> & { task: OnboardingQueueItem; name: string };

export function CapabilityLedgerPanel({ task, name, busy, run }: Props) {
  const { t } = useI18n();
  const label = (key: string) => t(`honey.catalog.${key}`);
  const { id: taskId, softwareId, currentStep } = task;
  const building = currentStep === 4;
  const reviewing = currentStep === 5 && task.queueStatus === "active";
  const [rows, setRows] = useState<CapabilityLedgerEntry[]>([]);
  const [scripts, setScripts] = useState<CapabilityScript[]>([]);
  const [workflows, setWorkflows] = useState<WorkflowSummary[]>([]);
  const [regions, setRegions] = useState<SavedRegion[]>([]);
  const [target, setTarget] = useState("");
  const [search, setSearch] = useState("");
  const [channel, setChannel] = useState("all");
  const [status, setStatus] = useState("all");
  const [edit, setEdit] = useState("");
  const [output, setOutput] = useState("");
  const [error, setError] = useState("");
  const [refresh, setRefresh] = useState(0);

  useEffect(() => {
    let live = true;
    async function load() {
      const ledger = unwrapHoneyResult(await commands.honeyGetCapabilityLedger(softwareId, null));
      const catalog = unwrapHoneyResult(await commands.honeyListCapabilityScripts(softwareId));
      if (live) {
        setRows(ledger);
        setScripts(catalog);
        setError("");
      }
      if (building) {
        const flows = unwrapHoneyResult(await commands.honeyListWorkflows(softwareId, "solidified"));
        const windows = unwrapHoneyResult(await commands.honeyListWindowStructures(softwareId));
        if (live) {
          setWorkflows(flows);
          setRegions(windows.flatMap(w => w.regions).filter(r => r.region.humanVerified));
        }
      }
    }
    void load().catch(err => { if (live) setError(formatHoneyError(err)); });
    return () => { live = false; };
  }, [softwareId, building, refresh]);

  const done = () => { setEdit(""); setRefresh(r => r + 1); };
  const visible = rows.filter(r => (status === "all" || r.reviewStatus === status)
    && (channel === "all" || r.implChannel === channel)
    && [r.entryPath, r.description, r.tooltip].some(s => s.toLowerCase().includes(search.trim().toLowerCase())));
  const pending = rows.filter(r => r.reviewStatus !== "verified").length;
  const visiblePending = visible.filter(row => row.reviewStatus === "pending_human_calibration");
  const approveVisibleBlanks = () => run(async () => {
    try {
      for (const row of visiblePending) {
        unwrapHoneyResult(await commands.honeyAnnotateLedgerEntry({
          softwareId, taskId, entryId: row.id, annotationSource: "human_annotated",
          approveBlank: true, description: "", docChunkId: null, evidenceExcerpt: null,
        }));
      }
    } finally {
      // Each row commits independently. Refresh even if a later annotation fails.
      done();
    }
  });
  const options = (values: string[]) => values.map(value => ({ value, label: label(value) }));

  return <fieldset disabled={busy} className="honey-card honey-stage">
    <legend className="honey-card-title">{label(building ? "scripts" : "ledger")} · {name}</legend>
    {error && <div role="alert" className="honey-banner is-error">{error}</div>}
    {building && task.step4State === "pending" && <>
      <span className="honey-label">{label("practice")}</span>
      <input className="honey-input" placeholder={label("file")} aria-label={label("file")} value={target} onChange={e => setTarget(e.target.value)} />
      <button type="button" className="honey-btn" disabled={!target.trim()} onClick={() => run(async () => {
        const summary = unwrapHoneyResult(await commands.honeyTraverseAndIndexTree({ softwareId, taskId, targetPath: target.trim() }));
        setOutput(t("honey.catalog.summary", { count: summary.indexed, blocked: summary.blocked }) + (summary.truncated ? label("partial") : ""));
        done();
      })}>{label("traverse")}</button>
    </>}
    {scripts.map(s => <div className="honey-row" key={s.id}>
      <strong>{s.featurePath}</strong>
      <span className="honey-label" title={s.scriptSha256}>{s.primaryChannel} · v{s.revision} · {s.intent}</span>
      <button type="button" className="honey-btn" disabled={s.verificationState !== "live_verified"}
        onClick={() => run(async () => {
          setOutput("");
          const result = unwrapHoneyResult(await commands.honeyDispatchCapabilityScript(softwareId, s.featurePath, null));
          setOutput(label(result.status) + " · " + result.receipt);
        })}>{label(s.linkedWorkflowId ? "replay" : "dry")}</button>
    </div>)}
    {output && <div role="status" className="honey-banner honey-catalog-output">{output}</div>}
    <div className="honey-row">
      <input className="honey-input" placeholder={label("search")} aria-label={label("search")} value={search} onChange={e => setSearch(e.target.value)} />
      <AppSelect aria-label={label("status")} options={options(["all", "pending_human_calibration", "verified"])} value={status} onValueChange={setStatus} />
      <AppSelect aria-label={label("channel")} options={options(["all", "interface", "ui_uia", "ui_image", "unmapped"])} value={channel} onValueChange={setChannel} />
      <span className="honey-label">{t("honey.catalog.counts", { shown: visible.length, total: rows.length, pending })}</span>
      <button type="button" className="honey-btn" onClick={done}>{label("refresh")}</button>
      {reviewing && <button type="button" className="honey-btn"
        disabled={pending === 0 || busy || !visiblePending.length || !!error}
        onClick={approveVisibleBlanks}>{label("bulkBlank")}</button>}
    </div>
    <div className="honey-catalog-scroll">
      <table><thead><tr>{["path", "channel", "description", "status"].map(key => <th key={key}>{label(key)}</th>)}</tr></thead>
        <tbody>{visible.map(row => <tr key={row.id}>
          <td title={row.tooltip}>{row.entryPath}
            {row.riskLevel !== "safe" && <div className="honey-label">{label(row.riskLevel)}</div>}
          </td>
          <td>{label(row.implChannel)}</td>
          <td>{row.description}{row.reviewStatus === "verified" && <div className="honey-label">{label(row.annotationSource)} {row.citationRef} {row.evidenceExcerpt}</div>}</td>
          <td>{label(row.reviewStatus)}
            {(reviewing || (building && row.riskLevel === "safe" && row.traversalTaskId === taskId && task.step4State === "traversing")) &&
              <button type="button" className="honey-btn" onClick={() => setEdit(edit === row.id ? "" : row.id)}>
                {label(building ? "configure" : "review")}
              </button>}
            {edit === row.id && <EntryForm key={row.id} {...{ row, task, building, workflows, regions, run, done }} />}
          </td>
        </tr>)}</tbody>
      </table>
    </div>
    {building ? <button type="button" className="honey-btn honey-btn-primary"
      disabled={!scripts.some(s => s.approvedTaskId === taskId && s.verificationState === "live_verified") || task.step4State !== "traversing"}
      onClick={() => run(async () => {
        unwrapHoneyResult(await commands.honeyAdvanceOrPauseOnboarding(taskId, "review_ledger"));
        setOutput(""); done();
      })}>{label("next")}</button> : <div className="honey-row">
      {(["csv", "markdown"] as const).map(format => <button type="button" className="honey-btn" key={format} onClick={() => run(async () => {
        setOutput(unwrapHoneyResult(await commands.honeyExportCapabilityLedger(softwareId, format)));
      })}>{label(format)}</button>)}
      {reviewing && <button type="button" className="honey-btn honey-btn-primary" disabled={!rows.length || pending > 0 || !!error}
        onClick={() => run(async () => {
          unwrapHoneyResult(await commands.honeyAdvanceOrPauseOnboarding(taskId, "approve_ledger"));
        })}>{label("approve")}</button>}
    </div>}
  </fieldset>;
}

function EntryForm({ row, task, building, workflows, regions, run, done }: {
  row: CapabilityLedgerEntry; task: OnboardingQueueItem; building: boolean; workflows: WorkflowSummary[];
  regions: SavedRegion[]; run: StageProps["run"]; done: () => void;
}) {
  const { t } = useI18n();
  const label = (key: string) => t(`honey.catalog.${key}`);
  const { id: taskId, softwareId } = task;
  const [workflow, setWorkflow] = useState("");
  const [intent, setIntent] = useState("");
  const [description, setDescription] = useState(row.description);
  const [chunk, setChunk] = useState(row.docChunkId ?? "");
  const [excerpt, setExcerpt] = useState(row.evidenceExcerpt);
  const [adopted, setAdopted] = useState("");
  const [hits, setHits] = useState<DocSearchHit[]>([]);
  const [steps, setSteps] = useState(JSON.stringify([{
    kind: "uia", uia_automation_id: row.automationId, uia_role: row.role, uia_name: row.featureName, uia_path: row.entryPath,
  } satisfies ScriptChannelStep], null, 2));
  const annotate = (source: "human_annotated" | "doc_verified", approveBlank = false) => run(async () => {
    unwrapHoneyResult(await commands.honeyAnnotateLedgerEntry({
      softwareId, taskId, entryId: row.id, annotationSource: source, approveBlank,
      description: approveBlank ? "" : description, docChunkId: source === "doc_verified" ? chunk.trim() : null,
      evidenceExcerpt: source === "doc_verified" ? excerpt : null,
    }));
    done();
  });
  return <div className="honey-col honey-catalog-form">
    {building ? <>
      <input className="honey-input" aria-label={label("intent")} placeholder={label("intent")} value={intent} onChange={e => setIntent(e.target.value)} />
      <AppSelect aria-label={label("workflow")} value={workflow} onValueChange={setWorkflow}
        options={[{ value: "", label: label("dry") }, ...workflows.map(w => ({ value: w.id, label: w.name + " · v" + w.revision }))]} />
      <label className="honey-label">{label("steps")}
        <textarea className="honey-textarea" rows={7} value={steps} onChange={e => setSteps(e.target.value)} />
      </label>
      {regions.map(r => <button type="button" key={r.id} className="honey-btn" onClick={() => run(async () => {
        const stack: ScriptChannelStep[] = JSON.parse(steps);
        stack.push({ kind: "image_template", bound_region_id: r.id, bound_snapshot_sha256: r.snapshotCropSha256,
          template_crop_path: r.snapshotCropPath, threshold_bps: 9500 });
        setSteps(JSON.stringify(stack, null, 2));
      })}>{label("addImage")} · {r.region.regionName}</button>)}
      <button type="button" className="honey-btn honey-btn-primary" onClick={() => run(async () => {
        unwrapHoneyResult(await commands.honeySolidifyCapabilityScript({
          softwareId, taskId, capabilityNodeId: row.capabilityNodeId, intent: intent.trim() || null,
          steps: JSON.parse(steps), linkedWorkflowId: workflow || null, approveRevision: true,
        }));
        done();
      })}>{label("solidify")}</button>
    </> : <>
      <textarea className="honey-textarea" value={description} aria-label={label("description")} placeholder={label("description")} onChange={e => setDescription(e.target.value)} />
      <button type="button" className="honey-btn" disabled={!description.trim()} onClick={() => annotate("human_annotated")}>{label("note")}</button>
      <button type="button" className="honey-btn" disabled={!!description.trim()} onClick={() => annotate("human_annotated", true)}>{label("blank")}</button>
      <button type="button" className="honey-btn" onClick={() => run(async () => {
        setHits(unwrapHoneyResult(await commands.honeySearchDocChunks(softwareId, row.featureName, 5)));
      })}>{label("manual")}</button>
      {hits.map(h => <details key={h.chunkId}><summary>{h.sourceFile} · {h.sectionPath}</summary>
        <p>{h.content}</p>
        {!/^https?:/i.test(h.sourceFile) && <button type="button" className="honey-btn" disabled={adopted === h.chunkId}
          onClick={() => run(async () => {
            unwrapHoneyResult(await commands.honeyAdvanceOrPauseOnboarding(taskId, {
              adopt_local_manual: { chunk_id: h.chunkId, source_file: h.sourceFile, content: h.content },
            }));
            setAdopted(h.chunkId);
            setChunk(h.chunkId);
            setExcerpt("");
          })}>{label(adopted === h.chunkId ? "adopted" : "adoptLocal")}</button>}
        <button type="button" className="honey-btn" onClick={() => { setChunk(h.chunkId); setExcerpt(""); }}>{label("bind")}</button>
      </details>)}
      <input className="honey-input" aria-label={label("chunk")} placeholder={label("chunk")} value={chunk} onChange={e => setChunk(e.target.value)} />
      <textarea className="honey-textarea" aria-label={label("excerpt")} placeholder={label("excerpt")} value={excerpt} onChange={e => setExcerpt(e.target.value)} />
      <button type="button" className="honey-btn" disabled={!chunk.trim() || !excerpt.trim() || !description.trim()} onClick={() => annotate("doc_verified")}>{label("verify")}</button>
    </>}
  </div>;
}
