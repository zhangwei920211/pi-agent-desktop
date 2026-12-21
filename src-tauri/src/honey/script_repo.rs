//! Approval pins all channel arguments, software, task and workflow revision.
use super::{
    interface_probe::{self, audit, digest, invalid, uid, write_new},
    onboarding_queue::{ActiveStep, OnboardingQueue, OnboardingQueueItem},
    software_bundle,
    tree_traverser::destructive,
    HoneyResult,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize, Deserialize, specta::Type)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ScriptChannelStep {
    OfficialApi {
        probe_id: String,
        operation: String,
        params_json: String,
    },
    Cli {
        probe_id: String,
        executable_rel_or_abs: String,
        args_template: Vec<String>,
        timeout_ms: u32,
    },
    Macro {
        probe_id: String,
        macro_entry: String,
        params_json: String,
    },
    Uia {
        uia_automation_id: String,
        uia_role: String,
        uia_name: String,
        uia_path: String,
    },
    ImageTemplate {
        bound_region_id: String,
        bound_snapshot_sha256: String,
        template_crop_path: String,
        threshold_bps: u32,
    },
}

impl ScriptChannelStep {
    fn channel(&self) -> &'static str {
        match self {
            Self::OfficialApi { .. } => "official_api",
            Self::Cli { .. } => "cli",
            Self::Macro { .. } => "macro",
            Self::Uia { .. } => "uia",
            Self::ImageTemplate { .. } => "image_template",
        }
    }
    fn rank(&self) -> u8 {
        match self {
            Self::Uia { .. } => 1,
            Self::ImageTemplate { .. } => 2,
            _ => 0,
        }
    }
}

#[derive(Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SolidifyScriptInput {
    pub task_id: String,
    pub software_id: String,
    pub capability_node_id: String,
    pub intent: Option<String>,
    pub steps: Vec<ScriptChannelStep>,
    pub linked_workflow_id: Option<String>,
    pub approve_revision: bool,
}

#[derive(Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityScript {
    pub id: String,
    pub software_id: String,
    pub capability_node_id: String,
    pub feature_path: String,
    pub intent: Option<String>,
    pub primary_channel: String,
    pub steps: Vec<ScriptChannelStep>,
    pub linked_workflow_id: Option<String>,
    pub workflow_revision: Option<u32>,
    pub revision: i64,
    pub risk_level: String,
    pub verification_state: String,
    pub approved_task_id: String,
    pub bound_region_id: Option<String>,
    pub bound_snapshot_sha256: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub script_sha256: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub script_json_path: String,
}

fn json<T: Serialize>(value: &T) -> HoneyResult<String> {
    serde_json::to_string(value).map_err(|e| invalid(&e.to_string()))
}

fn path(q: &OnboardingQueue, s: &CapabilityScript) -> HoneyResult<PathBuf> {
    let id = uuid::Uuid::parse_str(&s.id).map_err(|_| invalid("invalid script id"))?;
    Ok(software_bundle::prepare(q.base()?, &s.software_id)?
        .join("scripts")
        .join(format!("{id}-{}.json", s.revision)))
}

fn image_binding(steps: &[ScriptChannelStep]) -> (Option<String>, Option<String>) {
    steps
        .iter()
        .find_map(|s| {
            if let ScriptChannelStep::ImageTemplate {
                bound_region_id,
                bound_snapshot_sha256,
                ..
            } = s
            {
                Some((
                    Some(bound_region_id.clone()),
                    Some(bound_snapshot_sha256.clone()),
                ))
            } else {
                None
            }
        })
        .unwrap_or_default()
}

fn workflow_revision(c: &Connection, sid: &str, wid: Option<&str>) -> HoneyResult<Option<u32>> {
    let Some(wid) = wid else { return Ok(None) };
    let revision = c
        .query_row(
            "SELECT revision FROM workflows WHERE software_id=?1 AND id=?2 AND
            status='solidified'  AND NOT EXISTS(SELECT 1 FROM workflow_steps s JOIN
            capability_nodes n ON n.id=s.capability_node_id  WHERE s.workflow_id=?2 AND
            (n.software_id<>?1 OR n.risk_level='destructive_blocked'))",
            (sid, wid),
            |r| r.get::<_, u32>(0),
        )
        .optional()?
        .ok_or_else(|| invalid("expected a safe solidified workflow for this software"))?;
    Ok(Some(revision))
}

fn validate(q: &OnboardingQueue, c: &Connection, s: &CapabilityScript) -> HoneyResult<()> {
    let sid = &s.software_id;
    if s.verification_state != "live_verified"
        || s.risk_level != "safe"
        || destructive(&s.feature_path)
        || s.intent.as_deref().is_some_and(destructive)
        || s.steps.is_empty()
        || s.steps.len() > 16
        || s.steps[0].channel() != s.primary_channel
        || s.steps.windows(2).any(|w| w[0].rank() > w[1].rank())
        || image_binding(&s.steps) != (s.bound_region_id.clone(), s.bound_snapshot_sha256.clone())
    {
        return Err(invalid("unsafe, unverified or inconsistent channel stack"));
    }
    let (automation, role, name): (String, String, String) = c
        .query_row(
            "SELECT n.uia_automation_id, n.uia_control_type, n.name FROM capability_nodes n
            JOIN onboarding_queue q ON q.software_id=n.software_id  WHERE n.id=?1 AND
            n.software_id=?2 AND n.traversal_task_id=?3 AND q.id=?3 AND q.queue_status IN
            ('active','completed')  AND n.verified_live=1 AND n.risk_level='safe' AND
            n.uia_path=?4",
            params![
                s.capability_node_id,
                sid,
                s.approved_task_id,
                s.feature_path
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or_else(|| invalid("missing safe node for this task"))?;
    if workflow_revision(c, sid, s.linked_workflow_id.as_deref())? != s.workflow_revision {
        return Err(invalid("workflow revision changed"));
    }
    for step in &s.steps {
        use ScriptChannelStep::*;
        let (probe_id, kinds): (&str, &[&str]) = match step {
            Uia {
                uia_automation_id,
                uia_role,
                uia_name,
                uia_path,
            } => {
                if uia_automation_id != &automation
                    || uia_role != &role
                    || uia_name != &name
                    || uia_path != &s.feature_path
                {
                    return Err(invalid("UIA anchor changed"));
                }
                continue;
            }
            ImageTemplate {
                bound_region_id,
                bound_snapshot_sha256,
                template_crop_path,
                threshold_bps,
            } => {
                let reviewed: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM semantic_regions WHERE id=?1
                     AND software_id=?2 AND snapshot_crop_sha256=?3
                     AND snapshot_crop_path=?4 AND human_verified=1)",
                    params![
                        bound_region_id,
                        sid,
                        bound_snapshot_sha256,
                        template_crop_path
                    ],
                    |r| r.get(0),
                )?;
                if !reviewed
                    || !(1..=10000).contains(threshold_bps)
                    || bound_snapshot_sha256.len() != 64
                {
                    return Err(invalid("expected a reviewed crop and matching SHA-256"));
                }
                let crop = Path::new(template_crop_path);
                let dir = software_bundle::prepare(q.base()?, sid)?.join("snapshots");
                if crop.parent() != Some(dir.as_path())
                    || !fs::symlink_metadata(crop)
                        .is_ok_and(|m| m.is_file() && !software_bundle::linked(&m))
                    || digest(&fs::read(crop)?) != *bound_snapshot_sha256
                {
                    return Err(invalid("snapshot file changed"));
                }
                continue;
            }
            OfficialApi {
                probe_id,
                operation,
                params_json,
            }
            | Macro {
                probe_id,
                macro_entry: operation,
                params_json,
            } => {
                if operation.trim().is_empty()
                    || destructive(operation)
                    || serde_json::from_str::<serde_json::Value>(params_json).is_err()
                {
                    return Err(invalid("invalid operation or parameters"));
                }
                if matches!(step, Macro { .. }) {
                    (probe_id, &["macro"])
                } else {
                    (probe_id, &["rest", "sdk", "com", "plugin"])
                }
            }
            Cli {
                probe_id,
                executable_rel_or_abs,
                args_template,
                timeout_ms,
            } => {
                if executable_rel_or_abs.trim().is_empty()
                    || !(1..=15000).contains(timeout_ms)
                    || destructive(executable_rel_or_abs)
                    || args_template.iter().any(|a| destructive(a))
                {
                    return Err(invalid("invalid CLI step"));
                }
                (probe_id, &["cli"])
            }
        };
        let p = interface_probe::probe(c, probe_id)?;
        let command: serde_json::Value = serde_json::from_str(&p.probe_command_json)
            .map_err(|_| invalid("bad probe command"))?;
        if &p.software_id != sid
            || command["taskId"].as_str() != Some(&s.approved_task_id)
            || !kinds.contains(&p.interface_kind.as_str())
            || p.adoption_status != "adopted"
            || !interface_probe::intact(q, &p)?
        {
            return Err(invalid("probe unverified, revoked or changed"));
        }
    }
    Ok(())
}

pub fn solidify(q: &OnboardingQueue, input: SolidifyScriptInput) -> HoneyResult<CapabilityScript> {
    if !input.approve_revision {
        return Err(invalid("explicit revision approval required"));
    }
    let sid = &input.software_id;
    let mut created = None;
    let result = q.write(|c, now| {
        let feature: String = c
            .query_row(
                "SELECT n.uia_path FROM capability_nodes n JOIN onboarding_queue q ON
            n.software_id=q.software_id WHERE n.software_id=?1 AND n.id=?2  AND q.id=?3 AND
            q.queue_status='active' AND q.current_step=4 AND q.step4_state='traversing'",
                params![sid, input.capability_node_id, input.task_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| invalid("expected traversed node for active software"))?;
        let intent = input
            .intent
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        if c.query_row(
            "SELECT EXISTS(SELECT 1 FROM capability_scripts WHERE software_id=?1 AND
            feature_path<>?2  AND (feature_path COLLATE NOCASE IN (?2, ?3) OR intent
            COLLATE NOCASE IN (?2, ?3)))",
            params![sid, feature, intent],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(invalid("ambiguous feature or intent"));
        }
        let (id, revision) = c
            .query_row(
                "SELECT id, revision+1 FROM capability_scripts WHERE software_id=?1 AND
            feature_path=?2",
                (sid, &feature),
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?
            .unwrap_or_else(|| (uid(), 1));
        let (bound_region_id, bound_snapshot_sha256) = image_binding(&input.steps);
        let mut s = CapabilityScript {
            id,
            revision,
            feature_path: feature,
            intent,
            software_id: sid.clone(),
            capability_node_id: input.capability_node_id,
            primary_channel: input
                .steps
                .first()
                .ok_or_else(|| invalid("channel step required"))?
                .channel()
                .into(),
            steps: input.steps,
            workflow_revision: workflow_revision(c, sid, input.linked_workflow_id.as_deref())?,
            linked_workflow_id: input.linked_workflow_id,
            risk_level: "safe".into(),
            verification_state: "live_verified".into(),
            approved_task_id: input.task_id,
            bound_region_id,
            bound_snapshot_sha256,
            script_sha256: String::new(),
            script_json_path: String::new(),
        };
        validate(q, c, &s)?;
        let body = json(&s)?;
        let file = path(q, &s)?;
        s.script_sha256 = digest(body.as_bytes());
        s.script_json_path = file.display().to_string();
        c.execute(
            "INSERT INTO capability_scripts(id, software_id, capability_node_id,
            feature_path, intent, primary_channel, fallback_stack_json, bound_region_id,
            bound_snapshot_sha256,  risk_level, verification_state, script_json_path,
            script_sha256, linked_workflow_id, revision, created_at_ms, updated_at_ms,
            approved_task_id, workflow_revision)  VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
            ?9,'safe','live_verified', ?10, ?11, ?12, ?13, ?14, ?14, ?15, ?16)  ON
            CONFLICT(software_id, feature_path) DO UPDATE SET capability_node_id=?3,
            intent=?5, primary_channel=?6, fallback_stack_json=?7, bound_region_id=?8,
            bound_snapshot_sha256=?9,  risk_level='safe',
            verification_state='live_verified', script_json_path=?10, script_sha256=?11,
            linked_workflow_id=?12, revision=?13, updated_at_ms=?14, approved_task_id=?15,
            workflow_revision=?16",
            params![
                s.id,
                sid,
                s.capability_node_id,
                s.feature_path,
                s.intent,
                s.primary_channel,
                json(&s.steps)?,
                s.bound_region_id,
                s.bound_snapshot_sha256,
                s.script_json_path,
                s.script_sha256,
                s.linked_workflow_id,
                s.revision,
                now,
                s.approved_task_id,
                s.workflow_revision
            ],
        )?;
        c.execute(
            "UPDATE capability_ledger_entries SET impl_channel=?1, updated_at_ms=?2 WHERE
            capability_node_id=?3 AND software_id=?4",
            params![
                match s.steps[0].rank() {
                    1 => "ui_uia",
                    2 => "ui_image",
                    _ => "interface",
                },
                now,
                s.capability_node_id,
                sid
            ],
        )?;
        audit(
            c,
            &s.approved_task_id,
            &s.id,
            "script_approval",
            &s.script_sha256,
            now,
        )?;
        write_new(&file, body.as_bytes())?;
        created = Some(file);
        Ok(s)
    });
    if result.is_err() {
        if let Some(file) = created {
            let _ = fs::remove_file(file);
        }
    }
    result
}

fn rows(c: &Connection, sid: &str, key: Option<&str>) -> HoneyResult<Vec<CapabilityScript>> {
    let mut stmt = c.prepare(
        "SELECT * FROM capability_scripts WHERE software_id=?1 AND (?2 IS NULL OR
            feature_path=?2 COLLATE NOCASE OR intent=?2 COLLATE NOCASE) ORDER BY
            feature_path",
    )?;
    let mut cursor = stmt.query((sid, key))?;
    let mut out = Vec::new();
    while let Some(r) = cursor.next()? {
        out.push(CapabilityScript {
            id: r.get("id")?,
            software_id: r.get("software_id")?,
            capability_node_id: r.get("capability_node_id")?,
            feature_path: r.get("feature_path")?,
            intent: r.get("intent")?,
            primary_channel: r.get("primary_channel")?,
            steps: serde_json::from_str(&r.get::<_, String>("fallback_stack_json")?)
                .map_err(|_| invalid("invalid step JSON"))?,
            linked_workflow_id: r.get("linked_workflow_id")?,
            workflow_revision: r.get("workflow_revision")?,
            revision: r.get("revision")?,
            risk_level: r.get("risk_level")?,
            verification_state: r.get("verification_state")?,
            approved_task_id: r.get("approved_task_id")?,
            bound_region_id: r.get("bound_region_id")?,
            bound_snapshot_sha256: r.get("bound_snapshot_sha256")?,
            script_sha256: r.get("script_sha256")?,
            script_json_path: r.get("script_json_path")?,
        });
    }
    Ok(out)
}

pub fn list(q: &OnboardingQueue, sid: &str) -> HoneyResult<Vec<CapabilityScript>> {
    q.write(|c, _| rows(c, sid, None))
}

pub(super) enum LookupOutcome {
    Matched(Box<CapabilityScript>),
    Miss,
    Ambiguous(Vec<String>),
}

pub(super) fn lookup_outcome(
    q: &OnboardingQueue,
    c: &Connection,
    sid: &str,
    key: &str,
) -> HoneyResult<LookupOutcome> {
    if key.trim().is_empty() {
        return Err(invalid("feature path or intent required"));
    }
    let mut found = rows(c, sid, Some(key.trim()))?;
    if found.len() > 1 {
        let candidates = found.into_iter().map(|item| item.id).collect();
        return Ok(LookupOutcome::Ambiguous(candidates));
    }
    let Some(mut s) = found.pop() else {
        return Ok(LookupOutcome::Miss);
    };
    validate(q, c, &s)?;
    let file = path(q, &s)?;
    let expected = std::mem::take(&mut s.script_sha256);
    let stored = std::mem::take(&mut s.script_json_path);
    let body = json(&s)?;
    let approved: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM audit_events WHERE lock_id=?1 AND reason=?2
         AND action_kind='script_approval' AND outcome=?3)",
        (&s.approved_task_id, &s.id, &expected),
        |r| r.get(0),
    )?;
    if !approved
        || Path::new(&stored) != file
        || !fs::symlink_metadata(&file).is_ok_and(|m| {
            m.is_file() && !software_bundle::linked(&m) && m.len() == body.len() as u64
        })
        || digest(body.as_bytes()) != expected
        || digest(&fs::read(file)?) != expected
    {
        return Err(invalid("script file or approved recipe SHA-256 mismatch"));
    }
    s.script_sha256 = expected;
    s.script_json_path = stored;
    Ok(LookupOutcome::Matched(Box::new(s)))
}

pub(super) fn lookup(
    q: &OnboardingQueue,
    c: &Connection,
    sid: &str,
    key: &str,
) -> HoneyResult<Option<CapabilityScript>> {
    match lookup_outcome(q, c, sid, key)? {
        LookupOutcome::Matched(s) => Ok(Some(*s)),
        LookupOutcome::Miss => Ok(None),
        LookupOutcome::Ambiguous(_) => Err(invalid("ambiguous feature match")),
    }
}

pub(super) fn finish(q: &OnboardingQueue, id: &str) -> HoneyResult<OnboardingQueueItem> {
    let ActiveStep::Solidify(step) = q.cursor(id)? else {
        return Err(invalid("expected step 4"));
    };
    let review = q.solidified(step, |c, t| verify_approvals(q, c, t))?;
    Ok(review.task().clone())
}

pub(super) fn verify_approvals(
    q: &OnboardingQueue,
    c: &Connection,
    task: &OnboardingQueueItem,
) -> HoneyResult<()> {
    let mut count = 0;
    for s in rows(c, &task.software_id, None)? {
        if s.approved_task_id == task.id {
            lookup(q, c, &task.software_id, &s.feature_path)?
                .ok_or_else(|| invalid("missing script"))?;
            count += 1;
        }
    }
    if count == 0 {
        return Err(invalid("approve at least one script before review"));
    }
    Ok(())
}
