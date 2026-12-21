//! A miss is explicit. Validation errors never enter the discovery path.
use super::{
    input_arbiter,
    interface_probe::{audit, invalid},
    onboarding_queue::OnboardingQueue,
    script_repo, HoneyResult, HoneyState, Solidified, Workflow,
};

#[derive(serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ScriptDispatchResult {
    pub matched: bool,
    pub script_id: Option<String>,
    pub script_sha256: Option<String>,
    pub revision: Option<i64>,
    pub channel_used: Option<String>,
    pub used_llm: bool,
    pub status: String,
    pub receipt: String,
}

pub(super) struct Plan {
    pub result: ScriptDispatchResult,
    workflow: Option<(String, u32)>,
}

pub(super) fn resolve(q: &OnboardingQueue, sid: &str, key: &str) -> HoneyResult<Plan> {
    let generation = input_arbiter::epoch();
    q.write(|c, now| {
        let s = match script_repo::lookup_outcome(q, c, sid, key)? {
            script_repo::LookupOutcome::Miss => {
                return Ok(Plan {
                    workflow: None,
                    result: ScriptDispatchResult {
                        matched: false,
                        script_id: None,
                        script_sha256: None,
                        revision: None,
                        channel_used: None,
                        used_llm: false,
                        status: "no_match".into(),
                        receipt: String::new(),
                    },
                });
            }
            script_repo::LookupOutcome::Ambiguous(candidates) => {
                return Ok(Plan {
                    workflow: None,
                    result: ScriptDispatchResult {
                        matched: false,
                        script_id: None,
                        script_sha256: None,
                        revision: None,
                        channel_used: None,
                        used_llm: false,
                        status: "ambiguous".into(),
                        receipt: serde_json::json!({ "candidates": candidates }).to_string(),
                    },
                });
            }
            script_repo::LookupOutcome::Matched(s) => *s,
        };
        input_arbiter::check(generation)?;
        let workflow = s.linked_workflow_id.zip(s.workflow_revision);
        // A channel-only recipe produces a verified dry receipt. Never interpret raw CLI strings.
        let (status, channel) = if workflow.is_some() {
            ("workflow_validated", "workflow".into())
        } else {
            ("verified_dry_run", s.primary_channel)
        };
        audit(
            c,
            &s.approved_task_id,
            &s.id,
            "script_dispatch",
            status,
            now,
        )?;
        let receipt = serde_json::json!({
            "verifiedSteps": s.steps.len(),
            "sha256": s.script_sha256,
            "inputSent": false
        })
        .to_string();
        Ok(Plan {
            workflow,
            result: ScriptDispatchResult {
                matched: true,
                script_id: Some(s.id),
                script_sha256: Some(s.script_sha256),
                revision: Some(s.revision),
                channel_used: Some(channel),
                used_llm: false,
                status: status.into(),
                receipt,
            },
        })
    })
}

pub(super) fn dispatch<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: HoneyState,
    sid: &str,
    key: &str,
    approval: Option<super::harness::BoundApproval>,
) -> HoneyResult<ScriptDispatchResult> {
    let q = state.onboarding();
    let Plan {
        mut result,
        workflow,
    } = resolve(&q, sid, key)?;
    if let Some(ref appr) = approval {
        let expected_digest = result.script_sha256.as_deref().unwrap_or("");
        let expected_rev = result
            .revision
            .and_then(|r| u32::try_from(r).ok())
            .unwrap_or(0);
        if result.matched {
            state.approval_ledger().verify_and_consume(
                appr,
                expected_digest,
                expected_rev,
                sid,
                state.clock(),
            )?;
        }
    }
    if let Some((id, revision)) = workflow {
        let workflow: Workflow<Solidified> = state.workflows().load_solidified_workflow(&id)?;
        let snapshot = workflow.snapshot();
        if snapshot.software_id != sid || snapshot.revision != revision {
            return Err(invalid("workflow changed before replay"));
        }
        // Re-check after loading the immutable workflow, then pass that exact snapshot to M4.
        let current = resolve(&q, sid, key)?;
        if current.result.script_sha256 != result.script_sha256 {
            return Err(invalid("approval changed before replay"));
        }
        let run = super::start_replay(app, &state, workflow, Default::default())?;
        result.status = "replay_started".into();
        result.receipt = run.run_id;
    }
    Ok(result)
}
