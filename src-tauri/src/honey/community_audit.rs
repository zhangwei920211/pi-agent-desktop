//! Read source only. Registration never evaluates or downloads the submitted script.
use super::{
    error::HoneyResult,
    interface_probe::{
        audit, cache, digest, finish_if_ready, invalid, require_review, uid, write_new,
    },
    onboarding_queue::OnboardingQueue,
    software_bundle,
};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

#[derive(Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CommunityScriptInput {
    pub software_id: String,
    pub task_id: String,
    pub title: String,
    pub source_url: String,
    pub source_platform: String,
    pub source: String,
    pub license: Option<String>,
    pub coverage_summary: Option<String>,
    pub maintenance_status: Option<String>,
    pub trust_rating: Option<String>,
}

#[derive(Debug, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CommunityScript {
    pub id: String,
    pub software_id: String,
    pub title: String,
    pub source_url: String,
    pub source_platform: String,
    pub static_audit_json: String,
    pub local_snapshot_path: String,
    pub pinned_sha256: Option<String>,
    pub adoption_status: String,
    pub direct_exec_authorized: bool,
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CommunityScript> {
    Ok(CommunityScript {
        id: r.get("id")?,
        software_id: r.get("software_id")?,
        title: r.get("title")?,
        source_url: r.get("source_url")?,
        source_platform: r.get("source_platform")?,
        static_audit_json: r.get("static_audit_json")?,
        local_snapshot_path: r.get("local_snapshot_path")?,
        pinned_sha256: r.get("pinned_sha256")?,
        adoption_status: r.get("adoption_status")?,
        direct_exec_authorized: r.get("direct_exec_authorized")?,
    })
}

pub(super) fn list(c: &Connection, sid: &str, task: &str) -> HoneyResult<Vec<CommunityScript>> {
    let mut stmt = c.prepare("SELECT * FROM community_scripts WHERE software_id=?1 AND json_extract(static_audit_json,'$.taskId')=?2 ORDER BY rowid")?;
    let rows = stmt
        .query_map((sid, task), row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn get(c: &Connection, id: &str) -> HoneyResult<CommunityScript> {
    Ok(c.query_row("SELECT * FROM community_scripts WHERE id=?1", [id], row)?)
}

fn risks(source: &str) -> Vec<&'static str> {
    let lower = source.to_ascii_lowercase();
    let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
    let rules: &[(&str, &[&str])] = &[
        (
            "file_write",
            &[
                "writefile",
                "writetext",
                "write_text(",
                "write_bytes(",
                "writeall",
                "appendfile",
                "fileappend",
                "createtextfile",
                "set-content",
                "add-content",
                "out-file",
                "copy-item",
                "move-item",
                "new-item",
                "fwrite(",
                ",\"w",
                ",'w",
                ",\"a\"",
                ",'a'",
                ".write(",
            ],
        ),
        (
            "file_delete",
            &[
                "remove-item",
                "deletefile",
                "filedelete",
                "unlink",
                "rmtree",
                "os.remove(",
                "fs.rm",
                "rmdir",
                "file.delete(",
                "deletefolder",
                "removefile",
            ],
        ),
        (
            "registry_write",
            &[
                "regwrite",
                "regdelete",
                "regsetvalue",
                "regcreatekey",
                "regadd",
                "winreg.set",
                "set-itemproperty",
                "new-itemproperty",
                "registrykey.setvalue",
            ],
        ),
        (
            "network",
            &[
                "invoke-webrequest",
                "invoke-restmethod",
                "curl",
                "wget",
                "download",
                "upload",
                "webclient",
                "httpclient",
                "xmlhttp",
                "requests.",
                "urllib",
                "fetch(",
                "http.get(",
                "http.post(",
                "sendasync(",
                "iwr ",
            ],
        ),
        (
            "process_spawn",
            &[
                "wscript.shell",
                "shell.application",
                "start-process",
                "process.start",
                "os.system",
                "subprocess",
                "child_process",
                "spawn(",
                "shellexecute",
                "exec(",
                "popen(",
                "runwait",
                "createprocess",
            ],
        ),
    ];
    rules
        .iter()
        .filter_map(|(category, patterns)| {
            patterns
                .iter()
                .any(|p| match *p {
                    "move-item" => lower
                        .split(|ch: char| !ch.is_alphanumeric() && ch != '-')
                        .any(|word| word == *p),
                    _ => compact.contains(p) || lower.contains(p),
                })
                .then_some(*category)
        })
        .collect()
}

pub fn register(q: &OnboardingQueue, input: CommunityScriptInput) -> HoneyResult<CommunityScript> {
    if input.source.trim().is_empty()
        || input.source.len() > 1024 * 1024
        || input.title.trim().is_empty()
        || input.source_url.trim().is_empty()
    {
        return Err(invalid(
            "title, source URL and up to 1 MiB of source required",
        ));
    }
    let report = serde_json::json!({"taskId":input.task_id,"sha256":digest(input.source.as_bytes()),"risks":risks(&input.source)}).to_string();
    let id = uid();
    q.write(|c, now| {
        require_review(c, &input.software_id, &input.task_id)?;
        let path = cache(q, &input.software_id, "community")?.join(format!("{id}.txt"));
        c.execute(
            "INSERT INTO community_scripts(id,software_id,title,source_url,source_platform,static_audit_json,local_snapshot_path,
        license,coverage_summary,maintenance_status,trust_rating,created_at_ms,updated_at_ms)
        VALUES(?1,?2,?3,?4,?5,?6,?7,coalesce(?8,'unknown'),coalesce(?9,''),coalesce(?10,'unknown'),coalesce(?11,'unreviewed'),?12,?12)",
            params![
                id,
                input.software_id,
                input.title,
                input.source_url,
                input.source_platform,
                report,
                path.display().to_string(),
                input.license,
                input.coverage_summary,
                input.maintenance_status,
                input.trust_rating,
                now
            ],
        )?;
        write_new(&path, input.source.as_bytes())?;
        get(c, &id)
    })
}

#[derive(Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum ScriptAdoptionDecision {
    ReferenceOnly,
    RecipeOnly,
    DirectExecAuthorized,
    Rejected,
}

pub fn decide(
    q: &OnboardingQueue,
    id: &str,
    decision: ScriptAdoptionDecision,
    confirm: bool,
) -> HoneyResult<CommunityScript> {
    let decision = match decision {
        ScriptAdoptionDecision::ReferenceOnly => "reference_only",
        ScriptAdoptionDecision::RecipeOnly => "recipe_only",
        ScriptAdoptionDecision::Rejected => "rejected",
        ScriptAdoptionDecision::DirectExecAuthorized => "direct_exec_authorized",
    };
    let direct = decision == "direct_exec_authorized";
    if direct && !confirm {
        return Err(invalid("second authorization required"));
    }
    let (script, task) = q.write(|c, now| {
        let script = get(c, id)?;
        let report: serde_json::Value = serde_json::from_str(&script.static_audit_json).map_err(|e| invalid(&e.to_string()))?;
        let task = report["taskId"].as_str().ok_or_else(|| invalid("missing task"))?;
        require_review(c, &script.software_id, task)?;
        let pin = if direct {
            let key = uuid::Uuid::parse_str(id).map_err(|e| invalid(&e.to_string()))?;
            let path = cache(q, &script.software_id, "community")?.join(format!("{key}.txt"));
            let meta = fs::symlink_metadata(&path)?;
            if path != Path::new(&script.local_snapshot_path) || software_bundle::linked(&meta) || !meta.is_file() || meta.len() > 1024 * 1024 {
                return Err(invalid("invalid local snapshot"));
            }
            let sha = digest(&fs::read(path)?);
            if report["sha256"] != sha {
                return Err(invalid("audited snapshot changed"));
            }
            Some(sha)
        } else {
            None
        };
        c.execute(
            "UPDATE community_scripts SET adoption_status=?2,direct_exec_authorized=?3,pinned_sha256=?4,
        reviewed_by_human_at_ms=?5,updated_at_ms=?5 WHERE id=?1",
            params![id, decision, direct, pin, now],
        )?;
        audit(c, task, id, "script_adoption", decision, now)?;
        Ok((get(c, id)?, task.to_owned()))
    })?;
    finish_if_ready(q, &task)?;
    Ok(script)
}

#[test]
fn distinguish_side_effects_from_read_only() {
    assert_eq!(
        risks("Remove-Item $x; RegWrite(); Invoke-WebRequest $url; os.system('x')"),
        ["file_delete", "registry_write", "network", "process_spawn"]
    );
    assert_eq!(
        risks("fs.writeFile(path, data); unlink(x); curl x; subprocess.run(x)"),
        ["file_write", "file_delete", "network", "process_spawn"]
    );
    assert!(risks("print(open('file', 'r').read())").is_empty());
}
