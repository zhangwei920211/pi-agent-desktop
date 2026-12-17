//! Step 2. The renderer can select a query, never supply shell text.
use super::{
    community_audit::{self, CommunityScript},
    error::{HoneyError, HoneyResult},
    onboarding_queue::{ActiveStep, Checkpoint, OnboardingQueue, OnboardingQueueItem},
    software_bundle, ui_structure, HoneyState,
};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub(super) fn invalid(message: &str) -> HoneyError {
    HoneyError::InvalidInput(message.into())
}
pub(super) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub(super) fn uid() -> String {
    uuid::Uuid::new_v4().to_string()
}
pub(super) fn write_new(path: &Path, bytes: &[u8]) -> HoneyResult<()> {
    let mut f = fs::File::create_new(path)?;
    if let Err(e) = f.write_all(bytes).and_then(|_| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(path);
        return Err(e.into());
    }
    Ok(())
}

pub(super) fn cache(q: &OnboardingQueue, software: &str, part: &str) -> HoneyResult<PathBuf> {
    let dir = software_bundle::prepare(q.base()?, software)?
        .join("docs_cache")
        .join(part);
    software_bundle::checked_dir(&dir, true)?;
    Ok(dir)
}

pub(super) fn audit(
    c: &Connection,
    task: &str,
    id: &str,
    action: &str,
    outcome: &str,
    now: i64,
) -> HoneyResult<()> {
    c.execute(
        "INSERT INTO audit_events(id,event_kind,lock_id,action_kind,outcome,reason,created_at_ms)
    VALUES(?1,'onboarding',?2,?3,?4,?5,?6)",
        params![uid(), task, action, outcome, id, now],
    )?;
    Ok(())
}

#[derive(Debug, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ResearchOverview {
    pub task_id: String,
    pub doc_count: i64,
    pub probes: Vec<InterfaceProbe>,
    pub scripts: Vec<CommunityScript>,
}

#[derive(Debug, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct InterfaceProbe {
    pub id: String,
    pub software_id: String,
    pub interface_kind: String,
    pub identifier: String,
    pub probe_stage: String,
    pub probe_command_json: String,
    pub command_sha256: String,
    pub human_approved_probe: bool,
    pub approved_command_sha256: Option<String>,
    pub verification_status: String,
    pub evidence_exit_code: Option<i32>,
    pub evidence_excerpt: Option<String>,
    pub evidence_sha256: Option<String>,
    pub evidence_file_path: Option<String>,
    pub adoption_status: String,
    pub adoption_note: Option<String>,
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<InterfaceProbe> {
    let json: String = r.get("probe_command_json")?;
    Ok(InterfaceProbe {
        id: r.get("id")?,
        software_id: r.get("software_id")?,
        interface_kind: r.get("interface_kind")?,
        identifier: r.get("identifier")?,
        probe_stage: r.get("probe_stage")?,
        command_sha256: digest(json.as_bytes()),
        probe_command_json: json,
        human_approved_probe: r.get("human_approved_probe")?,
        approved_command_sha256: r.get("approved_command_sha256")?,
        verification_status: r.get("verification_status")?,
        evidence_exit_code: r.get("evidence_exit_code")?,
        evidence_excerpt: r.get("evidence_excerpt")?,
        evidence_sha256: r.get("evidence_sha256")?,
        evidence_file_path: r.get("evidence_file_path")?,
        adoption_status: r.get("adoption_status")?,
        adoption_note: r.get("adoption_note")?,
    })
}

pub(super) fn probe(c: &Connection, id: &str) -> HoneyResult<InterfaceProbe> {
    Ok(c.query_row("SELECT * FROM interface_probes WHERE id=?1", [id], row)?)
}

pub(super) fn intact(q: &OnboardingQueue, p: &InterfaceProbe) -> HoneyResult<bool> {
    if p.probe_stage != "agent_live_readonly"
        || p.verification_status != "verified_ok"
        || !p.human_approved_probe
        || p.approved_command_sha256.as_ref() != Some(&p.command_sha256)
        || p.evidence_exit_code != Some(0)
    {
        return Ok(false);
    }
    let id = uuid::Uuid::parse_str(&p.id).map_err(|e| invalid(&e.to_string()))?;
    let log = cache(q, &p.software_id, "probes")?.join(format!("{id}.log"));
    if p.evidence_file_path.as_deref().map(Path::new) != Some(&log)
        || !fs::symlink_metadata(&log)
            .is_ok_and(|m| m.is_file() && !software_bundle::linked(&m) && m.len() <= 4096)
    {
        return Ok(false);
    }
    let bytes = fs::read(log)?;
    let data = String::from_utf8_lossy(&bytes);
    Ok(!data.trim().is_empty()
        && p.evidence_excerpt.as_deref() == Some(data.trim())
        && p.evidence_sha256.as_ref() == Some(&digest(&bytes)))
}

pub(super) fn overview(c: &Connection, t: &OnboardingQueueItem) -> HoneyResult<ResearchOverview> {
    let mut stmt = c.prepare(
        "SELECT * FROM interface_probes WHERE software_id=?1 AND
        json_extract(probe_command_json,'$.taskId')=?2 ORDER BY rowid",
    )?;
    let probes = stmt
        .query_map((&t.software_id, &t.id), row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ResearchOverview {
        task_id: t.id.clone(),
        doc_count: c.query_row(
            "SELECT count(*) FROM doc_chunks WHERE software_id=?1 AND doc_category='manual'",
            [&t.software_id],
            |r| r.get(0),
        )?,
        probes,
        scripts: community_audit::list(c, &t.software_id, &t.id)?,
    })
}

pub(super) fn require_review(c: &Connection, software: &str, task: &str) -> HoneyResult<()> {
    if !c.query_row::<bool, _, _>(
        "SELECT EXISTS(SELECT 1 FROM onboarding_queue WHERE id=?1 AND software_id=?2
        AND current_step=2 AND step2_state='awaiting_adoption' AND queue_status='active')",
        (task, software),
        |r| r.get(0),
    )? {
        return Err(HoneyError::WorkflowState(
            "inactive or expired research".into(),
        ));
    }
    Ok(())
}

pub(super) fn finish_if_ready(q: &OnboardingQueue, task: &str) -> HoneyResult<()> {
    let ActiveStep::Research(step) = q.cursor(task)? else {
        return Ok(());
    };
    let ready = q.write(|c, _| {
        let result = overview(c, step.task())?;
        Ok(!result.probes.is_empty()
            && result.probes.iter().all(|p| p.adoption_status != "pending")
            && result
                .scripts
                .iter()
                .all(|p| p.adoption_status != "pending"))
    })?;
    if ready {
        q.researched(step, |c, t| {
            let rows = overview(c, t)?;
            if !rows
                .probes
                .iter()
                .any(|p| p.probe_stage == "builtin_static")
            {
                return Err(invalid("missing static research"));
            }
            Ok(())
        })?;
    }
    Ok(())
}

pub(super) fn active(
    q: &OnboardingQueue,
    sid: &str,
    step: i64,
) -> HoneyResult<OnboardingQueueItem> {
    q.overview()?
        .items
        .into_iter()
        .find(|t| t.software_id == sid && t.queue_status == "active" && t.current_step == step)
        .ok_or_else(|| HoneyError::WorkflowState("wrong onboarding task or step".into()))
}

type Discovery = (&'static str, String, bool);
fn progids(name: &str) -> Vec<&'static str> {
    let lower = name.to_ascii_lowercase();
    let mut ids = vec![];
    if lower.contains("autocad") || lower.contains("acad.exe") {
        ids.extend(["AutoCAD.Application", "AutoCAD.Application.23"]);
    }
    if lower.contains("excel") || lower.contains("office") {
        ids.push("Excel.Application");
    }
    if lower.contains("word") || lower.contains("office") {
        ids.push("Word.Application");
    }
    ids
}

#[cfg(windows)]
fn registry(id: &str) -> Option<String> {
    use winreg::{enums::HKEY_CLASSES_ROOT, RegKey};
    let root = RegKey::predef(HKEY_CLASSES_ROOT);
    let clsid: String = root
        .open_subkey(format!(r"{id}\CLSID"))
        .ok()?
        .get_value("")
        .ok()?;
    let guid = uuid::Uuid::parse_str(&clsid).ok()?;
    let typelib = root
        .open_subkey(format!(r"CLSID\{}\TypeLib", guid.braced()))
        .ok()
        .and_then(|k| k.get_value::<String, _>("").ok())
        .and_then(|s| uuid::Uuid::parse_str(&s).ok())
        .filter(|g| root.open_subkey(format!(r"TypeLib\{}", g.braced())).is_ok());
    Some(typelib.map_or_else(|| id.into(), |g| format!("{id} · TypeLib {g}")))
}
#[cfg(not(windows))]
fn registry(_: &str) -> Option<String> {
    None
}

fn files(path: &Path) -> Vec<Discovery> {
    let mut found = vec![];
    let mut kinds = std::collections::HashSet::new();
    for entry in walkdir::WalkDir::new(path)
        .max_depth(3)
        .follow_root_links(false)
        .into_iter()
        .filter_entry(|e| {
            fs::symlink_metadata(e.path()).is_ok_and(|m| !software_bundle::linked(&m))
        })
        .take(4096)
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let kind = if name.contains("sdk") || name.ends_with(".tlb") || name.ends_with(".h") {
            "sdk"
        } else if name.contains("cli.") || name.ends_with(".com") || name.ends_with("console.exe") {
            "cli"
        } else if name.contains("macro")
            || name.ends_with(".vba")
            || name.ends_with(".lsp")
            || name.ends_with(".dvb")
        {
            "macro"
        } else if name.contains("plugin")
            || name.ends_with(".arx")
            || name.ends_with(".xll")
            || name.ends_with(".addin")
        {
            "plugin"
        } else {
            continue;
        };
        if kinds.insert(kind) {
            found.push((kind, entry.path().display().to_string(), true));
        }
    }
    for kind in ["sdk", "cli", "macro", "plugin"] {
        if !kinds.contains(kind) {
            found.push((kind, kind.into(), false));
        }
    }
    found
}

pub fn builtin(state: &HoneyState, sid: &str) -> HoneyResult<Vec<InterfaceProbe>> {
    let q = state.onboarding();
    let t = active(&q, sid, 2)?;
    if t.step2_state == "awaiting_adoption" {
        let rows = q.write(|c, _| {
            require_review(c, sid, &t.id)?;
            Ok(overview(c, &t)?.probes)
        })?;
        finish_if_ready(&q, &t.id)?;
        return Ok(rows);
    }
    if t.step2_state == "pending" {
        q.checkpoint(&t.id, Checkpoint::ResearchStarted, |_, _| Ok(()))?;
    }
    // Recovery resets the checkpoint. Restore this task's review without duplicating
    // static rows or running any previously submitted commands.
    let existing = q.write(|c, _| Ok(overview(c, &t)?.probes))?;
    if existing
        .iter()
        .any(|row| row.probe_stage == "builtin_static")
    {
        q.checkpoint(&t.id, Checkpoint::AwaitAdoption, |_, _| Ok(()))?;
        finish_if_ready(&q, &t.id)?;
        return Ok(existing);
    }
    let asset = state.assets().get_software(sid)?;
    let dir = asset.install_dir.as_deref().map(Path::new).or_else(|| {
        asset
            .executable_path
            .as_deref()
            .and_then(|p| Path::new(p).parent())
    });
    let mut rows = dir
        .filter(|p| p.is_absolute())
        .map(files)
        .unwrap_or_default();
    let name = format!(
        "{} {:?} {:?}",
        asset.display_name, asset.install_dir, asset.executable_path
    );
    for id in progids(&name) {
        let info = registry(id);
        rows.push((
            "com",
            info.clone().unwrap_or_else(|| id.into()),
            info.is_some(),
        ));
    }
    let windows = ui_structure::windows_for(state, &asset)?;
    if windows.is_empty() {
        rows.push(("uia", "UIA".into(), false));
    }
    for w in windows.into_iter().take(12) {
        let (_, level) = ui_structure::containers(&w);
        rows.push((
            "uia",
            format!("HWND {} · {level}", w.hwnd),
            level != "degraded",
        ));
    }
    persist_static(&q, &t, rows)
}

pub(super) fn persist_static(
    q: &OnboardingQueue,
    t: &OnboardingQueueItem,
    rows: Vec<Discovery>,
) -> HoneyResult<Vec<InterfaceProbe>> {
    let mut result = vec![];
    q.checkpoint(&t.id, Checkpoint::AwaitAdoption, |c, current| {
        if current.software_id != t.software_id || rows.is_empty() {
            return Err(invalid("missing software evidence"));
        }
        let now = q.now();
        for (kind, label, found) in rows {
            let id = uid();
            let meta = serde_json::json!({"taskId":t.id}).to_string();
            c.execute(
                "INSERT INTO interface_probes(id,software_id,interface_kind,identifier,probe_stage,
              probe_command_json,verification_status,created_at_ms,updated_at_ms) VALUES(?1,?2,?3,?4,'builtin_static',?5,?6,?7,?7)",
                params![id, t.software_id, kind, label, meta, if found { "doc_only" } else { "untested" }, now],
            )?;
            result.push(probe(c, &id)?);
        }
        Ok(())
    })?;
    Ok(result)
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LiveProbeDraftInput {
    pub task_id: String,
    pub software_id: String,
    pub identifier: String,
    pub hwnd: Option<u64>,
    pub timeout_ms: u32,
    pub doc_chunk_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Query {
    #[serde(flatten)]
    request: LiveProbeDraftInput,
    executable: String,
    args: Vec<String>,
    cwd: String,
    read_only_policy: String,
    doc_hash: Option<String>,
}

#[cfg(windows)]
fn system_shell() -> HoneyResult<PathBuf> {
    let mut buf = [0u16; 1024];
    // SAFETY: the API receives a valid writable buffer and its length via the slice.
    let n =
        unsafe { windows::Win32::System::SystemInformation::GetSystemDirectoryW(Some(&mut buf)) }
            as usize;
    if n == 0 || n >= buf.len() {
        return Err(invalid("system directory unavailable"));
    }
    Ok(PathBuf::from(String::from_utf16_lossy(&buf[..n]))
        .join(r"WindowsPowerShell\v1.0\powershell.exe"))
}
#[cfg(not(windows))]
fn system_shell() -> HoneyResult<PathBuf> {
    Err(HoneyError::AdapterDenied("Windows only".into()))
}

fn canonical(
    c: &Connection,
    input: LiveProbeDraftInput,
    shell: &Path,
) -> HoneyResult<(String, &'static str)> {
    require_review(c, &input.software_id, &input.task_id)?;
    let (root, name): (Option<String>, String) = c.query_row(
        "SELECT practice_dir,display_name||' '||coalesce(install_dir,'')||' '||coalesce(executable_path,'') FROM software_assets WHERE id=?1",
        [&input.software_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let dir = PathBuf::from(root.ok_or_else(|| invalid("practice_dir required"))?);
    if !dir.is_absolute()
        || !software_bundle::checked_dir(&dir, false)?
        || !(100..=15000).contains(&input.timeout_ms)
    {
        return Err(invalid("invalid practice directory or timeout"));
    }
    let cwd = dunce::canonicalize(dir)?.to_string_lossy().into_owned();
    let doc_hash = input
        .doc_chunk_id
        .as_ref()
        .map(|id| {
            c.query_row(
                "SELECT content FROM doc_chunks WHERE id=?1 AND software_id=?2 AND doc_category='manual' AND length(trim(content))>0 AND adoption_status<>'rejected'",
                (id, &input.software_id),
                |r| Ok(digest(r.get::<_, String>(0)?.as_bytes())),
            )
        })
        .transpose()?;
    // Closed templates only. No file arguments, profile, module search, caller shell text or environment.
    let (kind, script) = if let Some(hwnd) = input.hwnd {
        let control = match input.identifier.as_str() {
            "menu_bar" => "MenuBar",
            "toolbar" => "ToolBar",
            "nav_tree" => "Tree",
            "workspace" => "Pane",
            "status_bar" => "StatusBar",
            _ => return Err(invalid("unsupported UIA container")),
        };
        if hwnd == 0 || hwnd > i64::MAX as u64 {
            return Err(invalid("invalid HWND"));
        }
        ("uia",format!("$ErrorActionPreference='Stop';[void][Reflection.Assembly]::LoadWithPartialName('UIAutomationClient');$w=[Windows.Automation.AutomationElement]::FromHandle([IntPtr]{hwnd});$c=[Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ControlTypeProperty,[Windows.Automation.ControlType]::{control});$e=$w.FindFirst([Windows.Automation.TreeScope]::Descendants,$c);if($null -eq $e){{exit 2}};[Console]::WriteLine($e.Current.ControlType.ProgrammaticName)"))
    } else {
        let id = progids(&name)
            .into_iter()
            .find(|id| *id == input.identifier)
            .ok_or_else(|| invalid("unsupported COM query"))?;
        (
            "com",
            format!("$ErrorActionPreference='Stop';$o=[Runtime.InteropServices.Marshal]::GetActiveObject('{id}');if([Runtime.InteropServices.Marshal]::IsComObject($o)){{[Console]::WriteLine('{id}')}}else{{exit 2}}"),
        )
    };
    let query = Query {
        request: input,
        executable: shell.display().to_string(),
        args: vec![
            "-NoLogo".into(),
            "-NonInteractive".into(),
            "-NoProfile".into(),
            "-Command".into(),
            script,
        ],
        cwd,
        read_only_policy: format!("windows_{kind}_read_v1"),
        doc_hash,
    };
    Ok((
        serde_json::to_string(&query).map_err(|e| invalid(&e.to_string()))?,
        kind,
    ))
}

pub fn submit(state: &HoneyState, input: LiveProbeDraftInput) -> HoneyResult<InterfaceProbe> {
    if let Some(hwnd) = input.hwnd {
        ui_structure::target(state, &input.software_id, hwnd)?;
    }
    draft(&state.onboarding(), input, &system_shell()?)
}

pub(super) fn draft(
    q: &OnboardingQueue,
    input: LiveProbeDraftInput,
    shell: &Path,
) -> HoneyResult<InterfaceProbe> {
    q.write(|c, now| {
        let (json, kind) = canonical(c, input.clone(), shell)?;
        let id = uid();
        c.execute(
            "INSERT INTO interface_probes(id,software_id,interface_kind,identifier,probe_stage,probe_command_json,verification_status,created_at_ms,updated_at_ms)
        VALUES(?1,?2,?3,?4,'agent_live_readonly',?5,'untested',?6,?6)",
            params![id, input.software_id, kind, input.identifier, json, now],
        )?;
        probe(c, &id)
    })
}

struct Approved(Query);
pub(super) struct Output {
    pub code: Option<i32>,
    pub bytes: Vec<u8>,
}

fn run(Approved(query): Approved) -> HoneyResult<Output> {
    let mut cmd = Command::new(&query.executable);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let system = Path::new(&query.executable)
        .ancestors()
        .nth(3)
        .ok_or_else(|| invalid("system path"))?;
    let root = system.parent().ok_or_else(|| invalid("Windows path"))?;
    cmd.env_clear()
        .env("SystemRoot", root)
        .env("WINDIR", root)
        .env("PATH", system)
        .env("PSModulePath", "")
        .env("TEMP", &query.cwd)
        .env("TMP", &query.cwd);
    let mut child = cmd
        .current_dir(&query.cwd)
        .args(&query.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    // The only possible stdout is one short, fixed identifier.
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let output = child.wait_with_output()?;
                return Ok(Output {
                    code: output.status.code(),
                    bytes: output.stdout,
                });
            }
            Ok(None)
                if started.elapsed() < Duration::from_millis(query.request.timeout_ms.into()) =>
            {
                std::thread::sleep(Duration::from_millis(10))
            }
            status => {
                let _ = child.kill();
                child.wait()?;
                status?;
                return Ok(Output {
                    code: None,
                    bytes: b"timeout".to_vec(),
                });
            }
        }
    }
}

pub fn execute(state: &HoneyState, id: &str, hash: &str) -> HoneyResult<InterfaceProbe> {
    let q = state.onboarding();
    let p = q.write(|c, _| probe(c, id))?;
    let query: Query =
        serde_json::from_str(&p.probe_command_json).map_err(|e| invalid(&e.to_string()))?;
    if let Some(hwnd) = query.request.hwnd {
        ui_structure::target(state, &p.software_id, hwnd)?;
    }
    approve_and_run(&q, id, hash, &system_shell()?, run)
}

// Keep the queue writer through the bounded query: pause/rebuild cannot overtake authorization.
fn approve_and_run(
    q: &OnboardingQueue,
    id: &str,
    hash: &str,
    shell: &Path,
    runner: impl FnOnce(Approved) -> HoneyResult<Output>,
) -> HoneyResult<InterfaceProbe> {
    q.write(|c, now| {
        let p = probe(c, id)?;
        if p.probe_stage != "agent_live_readonly" || p.human_approved_probe || p.adoption_status != "pending" || p.command_sha256 != hash {
            return Err(HoneyError::ConsentRequired("fresh command approval required".into()));
        }
        let query: Query = serde_json::from_str(&p.probe_command_json).map_err(|e| invalid(&e.to_string()))?;
        let req = &query.request;
        let (json, kind) = canonical(c, req.clone(), shell)?;
        if json != p.probe_command_json || req.software_id != p.software_id || req.identifier != p.identifier || kind != p.interface_kind {
            return Err(invalid("command changed or outside policy"));
        }
        let task = req.task_id.clone();
        let path = cache(q, &p.software_id, "probes")?.join(format!("{}.log", uuid::Uuid::parse_str(id).map_err(|e| invalid(&e.to_string()))?));
        if path.try_exists()? {
            return Err(invalid("probe already run"));
        }
        if c.execute(
            "UPDATE interface_probes SET human_approved_probe=1,approved_command_sha256=?2 WHERE id=?1 AND
            human_approved_probe=0 AND verification_status='untested' AND probe_command_json=?3",
            (id, hash, &json),
        )? != 1
        {
            return Err(invalid("stale approval"));
        }
        audit(c, &task, id, "probe_approval", hash, now)?;
        let output = runner(Approved(query))?;
        write_new(&path, &output.bytes)?;
        let sha = digest(&output.bytes);
        let excerpt: String = String::from_utf8_lossy(&output.bytes).trim().chars().take(512).collect();
        let expected = match p.identifier.as_str() {
            "menu_bar" => "ControlType.MenuBar",
            "toolbar" => "ControlType.ToolBar",
            "workspace" => "ControlType.Pane",
            "nav_tree" => "ControlType.Tree",
            "status_bar" => "ControlType.StatusBar",
            id => id,
        };
        let ok = output.code == Some(0) && !excerpt.is_empty() && excerpt == expected && sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit());
        let status = if ok { "verified_ok" } else { "verified_failed" };
        c.execute(
            "UPDATE interface_probes SET verification_status=?2,evidence_exit_code=?3,evidence_excerpt=?4,
          evidence_sha256=?5,evidence_file_path=?6,updated_at_ms=?7 WHERE id=?1",
            params![id, status, output.code, excerpt, sha, path.display().to_string(), q.now()],
        )?;
        audit(c, &task, id, "probe_result", status, q.now())?;
        probe(c, id)
    })
}

#[derive(Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum AdoptionDecision {
    Adopted,
    ReferenceOnly,
    Rejected,
}

pub fn decide(
    q: &OnboardingQueue,
    id: &str,
    decision: AdoptionDecision,
    note: Option<String>,
) -> HoneyResult<InterfaceProbe> {
    let decision = match decision {
        AdoptionDecision::Adopted => "adopted",
        AdoptionDecision::ReferenceOnly => "reference_only",
        AdoptionDecision::Rejected => "rejected",
    };
    let (p, task) = q.write(|c, now| {
        let p = probe(c, id)?;
        let meta: serde_json::Value = serde_json::from_str(&p.probe_command_json).map_err(|e| invalid(&e.to_string()))?;
        let task = meta["taskId"].as_str().ok_or_else(|| invalid("missing task"))?;
        require_review(c, &p.software_id, task)?;
        if decision == "adopted" && p.probe_stage == "agent_live_readonly" && !intact(q, &p)? {
            return Err(invalid("no successful live evidence"));
        }
        c.execute("UPDATE interface_probes SET adoption_status=?2,adoption_note=?3,updated_at_ms=?4 WHERE id=?1", params![id, decision, note, now])?;
        audit(c, task, id, "interface_adoption", decision, now)?;
        Ok((probe(c, id)?, task.to_owned()))
    })?;
    finish_if_ready(q, &task)?;
    Ok(p)
}

#[cfg(test)]
pub(super) fn simulate(
    q: &OnboardingQueue,
    id: &str,
    hash: &str,
    shell: &Path,
    runner: impl FnOnce() -> Output,
) -> HoneyResult<InterfaceProbe> {
    approve_and_run(q, id, hash, shell, |_| Ok(runner()))
}

#[test]
fn install_scan_obeys_depth_and_never_runs_candidates() -> HoneyResult<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::create_dir_all(root.join("a/b/c"))?;
    for rel in ["sample-cli.exe", "cad.lsp", "sample.arx", "a/b/c/sdk.h"] {
        fs::write(root.join(rel), "inert fixture")?;
    }
    let rows = files(root);
    assert_eq!(rows.len(), 4);
    assert!(rows
        .iter()
        .all(|(kind, _, found)| *found == (*kind != "sdk")));
    assert_eq!(
        progids("AutoCAD 2020"),
        ["AutoCAD.Application", "AutoCAD.Application.23"]
    );
    assert_eq!(
        progids("Microsoft Office"),
        ["Excel.Application", "Word.Application"]
    );
    Ok(())
}
