//! Gate 4. Only the main window can submit a human decision.
use super::{
    interface_probe::{audit, invalid, uid, write_new},
    onboarding_queue::{ActiveStep, Checkpoint, OnboardingQueue, OnboardingQueueItem},
    software_bundle, HoneyResult,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::fs;

#[derive(Default, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LedgerFilter {
    pub review_status: Option<String>,
    pub search: Option<String>,
    pub impl_channel: Option<String>,
}

#[derive(serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityLedgerEntry {
    pub id: String,
    pub software_id: String,
    pub capability_node_id: String,
    pub feature_name: String,
    pub entry_path: String,
    pub description: String,
    pub impl_channel: String,
    pub annotation_source: String,
    pub doc_chunk_id: Option<String>,
    pub citation_ref: String,
    pub evidence_excerpt: String,
    pub review_status: String,
    pub risk_level: String,
    pub automation_id: String,
    pub role: String,
    pub tooltip: String,
    pub traversal_task_id: Option<String>,
}

#[derive(serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationSource {
    DocVerified,
    HumanAnnotated,
}

#[derive(serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AnnotateLedgerInput {
    pub task_id: String,
    pub software_id: String,
    pub entry_id: String,
    pub annotation_source: AnnotationSource,
    pub description: String,
    pub doc_chunk_id: Option<String>,
    pub evidence_excerpt: Option<String>,
    pub approve_blank: bool,
}

#[derive(serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum LedgerExportFormat {
    Csv,
    Markdown,
}

fn query(
    c: &Connection,
    sid: &str,
    f: LedgerFilter,
    id: Option<&str>,
) -> HoneyResult<Vec<CapabilityLedgerEntry>> {
    let mut stmt = c.prepare(
        "SELECT l.*, n.risk_level, coalesce(n.uia_automation_id,'') automation,
            coalesce(n.uia_control_type,'') role, n.tooltip, n.traversal_task_id  FROM
            capability_ledger_entries l JOIN capability_nodes n ON
            n.id=l.capability_node_id AND n.software_id=l.software_id  WHERE
            l.software_id=?1 AND (?2 IS NULL OR l.review_status=?2) AND (?3 IS NULL OR
            l.impl_channel=?3)  AND (?4 IS NULL OR instr(lower(l.entry_path||'
            '||l.feature_name||' '||l.description||' '||n.tooltip), lower(?4))>0)  AND (?5
            IS NULL OR l.id=?5) ORDER BY l.entry_path, l.id",
    )?;
    let rows = stmt.query_map(
        params![sid, f.review_status, f.impl_channel, f.search, id],
        |r| {
            Ok(CapabilityLedgerEntry {
                id: r.get("id")?,
                software_id: r.get("software_id")?,
                capability_node_id: r.get("capability_node_id")?,
                feature_name: r.get("feature_name")?,
                entry_path: r.get("entry_path")?,
                description: r.get("description")?,
                impl_channel: r.get("impl_channel")?,
                annotation_source: r.get("annotation_source")?,
                doc_chunk_id: r.get("doc_chunk_id")?,
                citation_ref: r.get("citation_ref")?,
                evidence_excerpt: r.get("evidence_excerpt")?,
                review_status: r.get("review_status")?,
                risk_level: r.get("risk_level")?,
                automation_id: r.get("automation")?,
                role: r.get("role")?,
                tooltip: r.get("tooltip")?,
                traversal_task_id: r.get("traversal_task_id")?,
            })
        },
    )?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn list(
    q: &OnboardingQueue,
    sid: &str,
    f: Option<LedgerFilter>,
) -> HoneyResult<Vec<CapabilityLedgerEntry>> {
    q.write(|c, _| query(c, sid, f.unwrap_or_default(), None))
}

fn review(
    q: &OnboardingQueue,
    task: &str,
) -> HoneyResult<super::onboarding_queue::OnboardingStep<super::onboarding_queue::S4Solidified>> {
    let ActiveStep::Review(step) = q.cursor(task)? else {
        return Err(invalid("expected ledger review"));
    };
    if step.task().step5_state == "pending" {
        q.checkpoint(task, Checkpoint::AwaitCalibration, |_, _| Ok(()))?;
    }
    Ok(step)
}

/// A pending import has no trustworthy per-chunk tier. Require operator review and
/// reproduce its exact text from a manual in the registered installation.
pub(super) fn adopt_local(
    q: &OnboardingQueue,
    task: &str,
    chunk: &str,
    source: &str,
    content: &str,
) -> HoneyResult<OnboardingQueueItem> {
    let ActiveStep::Review(step) = q.cursor(task)? else {
        return Err(invalid("expected ledger review"));
    };
    let sid = &step.task().software_id;
    let (install, hash): (String, String) = q.write(|c, _| {
        c.query_row(
            "SELECT a.install_dir,d.content_hash FROM doc_chunks d
             JOIN software_assets a ON a.id=d.software_id
             WHERE d.id=?1 AND d.software_id=?2 AND d.source_file=?3 AND d.content=?4
             AND d.source_tier IN ('unknown','local') AND d.doc_category='manual'
             AND d.adoption_status='pending' AND length(a.install_dir)>0",
            (chunk, sid, source, content),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| invalid("expected a pending local manual"))
    })?;
    #[cfg(windows)]
    let local = |s: &str| {
        std::path::Path::new(s).is_absolute()
            && !s.starts_with(['\\', '/'])
            && !s[2..].contains(':')
    };
    #[cfg(not(windows))]
    let local = |s: &str| std::path::Path::new(s).is_absolute();
    if !local(&install) || !local(source) {
        return Err(invalid("expected a local installation and document path"));
    }
    let path = dunce::canonicalize(source)?;
    let root = dunce::canonicalize(&install)?;
    if !root.is_dir()
        || !path.starts_with(&root)
        || !path.is_file()
        || !super::doc_parser::parse_document_file(&path)?
            .iter()
            .any(|part| part.content_hash == hash && part.content == content)
    {
        return Err(invalid(
            "manual outside installation or changed since indexing",
        ));
    }
    q.write(|c, now| {
        let changed = c.execute(
            "UPDATE doc_chunks SET source_tier='local', adoption_status='adopted'
             WHERE id=?1 AND software_id=?2 AND source_file=?3 AND content_hash=?4 AND content=?5
             AND source_tier IN ('unknown','local') AND adoption_status='pending'
             AND doc_category='manual' AND EXISTS(
               SELECT 1 FROM onboarding_queue q JOIN software_assets a ON q.software_id=a.id
               WHERE q.id=?6 AND a.id=?2 AND a.install_dir=?7
               AND q.current_step=5 AND q.queue_status='active')",
            params![chunk, sid, source, hash, content, task, install],
        )?;
        if changed != 1 {
            return Err(invalid("stale manual review"));
        }
        audit(c, task, chunk, "local_manual_adoption", &hash, now)?;
        Ok(step.task().clone())
    })
}

pub fn annotate(
    q: &OnboardingQueue,
    input: AnnotateLedgerInput,
) -> HoneyResult<CapabilityLedgerEntry> {
    let sid = &input.software_id;
    let task = &input.task_id;
    q.write(|c, now| {
        // The first annotation also restores the review checkpoint after an interruption.
        // Invalid evidence must roll back that checkpoint along with the annotation.
        let active = c.execute(
            "UPDATE onboarding_queue SET step5_state='awaiting_calibration'
             WHERE id=?1 AND software_id=?2 AND queue_status='active' AND current_step=5
             AND step5_state IN ('pending','awaiting_calibration')",
            (task, sid),
        )?;
        if active != 1 {
            return Err(invalid("stale ledger task"));
        }
        let description = input.description.trim();
        let (source, chunk, citation, excerpt) = match input.annotation_source {
            AnnotationSource::DocVerified => {
                let id = input
                    .doc_chunk_id
                    .as_deref()
                    .ok_or_else(|| invalid("manual chunk required"))?;
                let evidence = input.evidence_excerpt.as_deref().unwrap_or_default().trim();
                if description.is_empty() || evidence.is_empty() || input.approve_blank {
                    return Err(invalid("description and exact excerpt required"));
                }
                let citation: String = c
                    .query_row(
                        "SELECT coalesce(nullif(citation_ref,''), source_file) FROM doc_chunks
                     WHERE id=?1 AND software_id=?2 AND source_tier IN ('local','official')
                     AND doc_category='manual' AND adoption_status='adopted'
                     AND instr(content, ?3)>0",
                        (id, sid, evidence),
                        |r| r.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| invalid("expected an adopted manual excerpt"))?;
                ("doc_verified", Some(id), citation, evidence)
            }
            AnnotationSource::HumanAnnotated => {
                if input.approve_blank != description.is_empty() {
                    return Err(invalid(
                        "explicitly approve a blank or enter a human description",
                    ));
                }
                ("human_annotated", None, String::new(), "")
            }
        };
        let id = &input.entry_id;
        let updated = c.execute(
            "UPDATE capability_ledger_entries SET description=?3, annotation_source=?4,
             doc_chunk_id=?5, citation_ref=?6, evidence_excerpt=?7, review_status='verified',
             updated_at_ms=?8 WHERE id=?1 AND software_id=?2",
            params![id, sid, description, source, chunk, citation, excerpt, now],
        )?;
        if updated != 1 {
            return Err(invalid("unknown ledger entry"));
        }
        let decision = if input.approve_blank {
            "approved_blank"
        } else {
            source
        };
        audit(c, task, id, "ledger_annotation", decision, now)?;
        query(c, sid, LedgerFilter::default(), Some(id))?
            .pop()
            .ok_or_else(|| invalid("ledger row missing"))
    })
}

pub(super) fn approve(q: &OnboardingQueue, task: &str) -> HoneyResult<OnboardingQueueItem> {
    let step = review(q, task)?;
    let approved = q.approved(step, |c, t| {
        let (total, pending): (i64, i64) = c.query_row(
            "SELECT count(*), count(*) FILTER (WHERE review_status<>'verified') FROM
            capability_ledger_entries WHERE software_id=?1",
            [&t.software_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if total == 0 || pending != 0 {
            return Err(invalid("review every ledger entry before approval"));
        }
        super::script_repo::verify_approvals(q, c, t)?;
        audit(
            c,
            task,
            &t.software_id,
            "ledger_signoff",
            "approved",
            q.now(),
        )
    })?;
    Ok(approved.task().clone())
}

fn cell(value: &str, csv: bool) -> String {
    if csv {
        let guard = if value.trim_start().starts_with(['=', '+', '-', '@']) {
            "'"
        } else {
            ""
        };
        format!("\"{guard}{}\"", value.replace('"', "\"\""))
    } else {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('\\', "\\\\")
            .replace('|', "\\|")
            .replace("\r\n", "\n")
            .replace(['\r', '\n'], "<br>")
    }
}

pub fn export(q: &OnboardingQueue, sid: &str, format: LedgerExportFormat) -> HoneyResult<String> {
    q.write(|c, _| {
        c.query_row("SELECT 1 FROM software_assets WHERE id=?1", [sid], |_| {
            Ok(())
        })?;
        let dir = software_bundle::prepare(q.base()?, sid)?.join("ledger");
        let csv = matches!(format, LedgerExportFormat::Csv);
        let path = dir.join(if csv { "ledger.csv" } else { "ledger.md" });
        if fs::symlink_metadata(&path).is_ok_and(|m| software_bundle::linked(&m) || !m.is_file()) {
            return Err(invalid("unsafe ledger destination"));
        }
        let columns = [
            "id",
            "software_id",
            "capability_node_id",
            "feature_name",
            "entry_path",
            "description",
            "impl_channel",
            "annotation_source",
            "doc_chunk_id",
            "citation_ref",
            "evidence_excerpt",
            "review_status",
            "risk_level",
        ];
        let line = |fields: &[&str]| {
            if csv {
                format!("{}\r\n", fields.join(","))
            } else {
                format!("| {} |\n", fields.join(" | "))
            }
        };
        let mut out = line(&columns);
        if !csv {
            out.push_str(&line(&["---"; 13]));
        }
        for row in query(c, sid, LedgerFilter::default(), None)? {
            let values = [
                row.id,
                row.software_id,
                row.capability_node_id,
                row.feature_name,
                row.entry_path,
                row.description,
                row.impl_channel,
                row.annotation_source,
                row.doc_chunk_id.unwrap_or_default(),
                row.citation_ref,
                row.evidence_excerpt,
                row.review_status,
                row.risk_level,
            ]
            .map(|s| cell(&s, csv));
            out.push_str(&line(&values.each_ref().map(String::as_str)));
        }
        let temp = dir.join(format!(".{}.tmp", uid()));
        write_new(&temp, out.as_bytes())?;
        if let Err(e) = fs::rename(&temp, &path) {
            let _ = fs::remove_file(temp);
            return Err(e.into());
        }
        Ok(dunce::canonicalize(path)?.display().to_string())
    })
}
