use std::collections::HashSet;
use std::sync::Arc;

use rusqlite::OptionalExtension;

use crate::honey::asset_repo::{query_capability_node_by_id, query_software_by_id};
use crate::honey::db::HoneyDb;
use crate::honey::error::{Clock, HoneyError, HoneyResult};
use crate::honey::workflow_graph::{
    validate_action_payload_json, validate_region_lock_json, validate_workflow_dag, Draft,
    Solidified, Workflow, WorkflowActionKind, WorkflowSnapshot, WorkflowStatus, WorkflowStep,
    WorkflowSummary,
};

/// Input payload representing one step when creating a workflow draft (`SPEC-M3` 3.3).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowStepInput {
    pub step_index: u32,
    pub summary_title: String,
    pub capability_node_id: Option<String>,
    pub action_kind: WorkflowActionKind,
    pub action_payload_json: String,
    pub before_screenshot: Option<String>,
    pub after_screenshot: Option<String>,
    pub confirm_required: bool,
}

/// Request payload for `honey_create_workflow_draft`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CreateWorkflowInput {
    pub software_id: String,
    pub name: String,
    pub description: Option<String>,
    pub region_lock_json: String,
    pub steps: Vec<WorkflowStepInput>,
}

/// Partial update payload for `honey_update_workflow_step` (used by `思维大爆炸` editor).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowStepPatch {
    pub step_index: Option<u32>,
    pub summary_title: Option<String>,
    pub capability_node_id: Option<String>,
    pub clear_capability_node: Option<bool>,
    pub action_kind: Option<WorkflowActionKind>,
    pub action_payload_json: Option<String>,
    pub before_screenshot: Option<String>,
    pub after_screenshot: Option<String>,
    pub confirm_required: Option<bool>,
}

/// Repository managing `workflows` and `workflow_steps` snapshots in `honey.db`.
#[derive(Clone)]
pub struct WorkflowRepo {
    db: HoneyDb,
    clock: Arc<dyn Clock>,
}

impl WorkflowRepo {
    pub fn new(db: HoneyDb, clock: Arc<dyn Clock>) -> Self {
        Self { db, clock }
    }

    /// Creates a new `draft` workflow snapshot bound to a software asset and `ActiveRegionLock`.
    pub fn create_workflow_draft(&self, input: CreateWorkflowInput) -> HoneyResult<WorkflowSnapshot> {
        let software_id = input.software_id.trim().to_owned();
        let name = input.name.trim().to_owned();
        if software_id.is_empty() || name.is_empty() {
            return Err(HoneyError::InvalidInput(
                "softwareId and workflow name must not be blank".to_owned(),
            ));
        }

        validate_region_lock_json(&input.region_lock_json)?;

        let mut seen_indices = HashSet::with_capacity(input.steps.len());
        let mut prepared_steps = Vec::with_capacity(input.steps.len());
        for step in input.steps {
            if step.step_index == 0 {
                return Err(HoneyError::InvalidInput(
                    "workflow stepIndex must be >= 1".to_owned(),
                ));
            }
            if !seen_indices.insert(step.step_index) {
                return Err(HoneyError::InvalidInput(format!(
                    "duplicate stepIndex `{}` in create_workflow_draft",
                    step.step_index
                )));
            }
            let summary_title = step.summary_title.trim().to_owned();
            if summary_title.is_empty() {
                return Err(HoneyError::InvalidInput(format!(
                    "step {} summaryTitle must not be blank",
                    step.step_index
                )));
            }
            validate_action_payload_json(&step.action_payload_json)?;
            let capability_node_id = step
                .capability_node_id
                .as_deref()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());

            prepared_steps.push((step, summary_title, capability_node_id));
        }
        prepared_steps.sort_by_key(|(step, _, _)| step.step_index);

        let description = input.description.unwrap_or_default().trim().to_owned();
        let workflow_id = uuid::Uuid::new_v4().to_string();
        let now_str = self.clock.now_unix_ms().to_string();

        self.db.with_conn_sync(|conn| {
            let tx = conn.unchecked_transaction()?;
            query_software_by_id(&tx, &software_id)?;

            tx.execute(
                "INSERT INTO workflows (
                     id, software_id, name, description, region_lock_json,
                     revision, status, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, ?8)",
                rusqlite::params![
                    workflow_id,
                    software_id,
                    name,
                    description,
                    input.region_lock_json,
                    WorkflowStatus::Draft.as_str(),
                    now_str,
                    now_str,
                ],
            )?;

            for (step, summary_title, capability_node_id) in &prepared_steps {
                if let Some(ref cap_id) = capability_node_id {
                    let exists = query_capability_node_by_id(&tx, &software_id, cap_id)?;
                    if exists.is_none() {
                        return Err(HoneyError::InvalidInput(format!(
                            "capabilityNodeId `{cap_id}` does not exist for software `{software_id}`"
                        )));
                    }
                }
                let step_id = uuid::Uuid::new_v4().to_string();
                let step_index_i64 = i64::from(step.step_index);
                let confirm_i64 = i64::from(u8::from(step.confirm_required));
                tx.execute(
                    "INSERT INTO workflow_steps (
                         id, workflow_id, step_index, summary_title, capability_node_id,
                         action_kind, action_payload_json, before_screenshot,
                         after_screenshot, confirm_required
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    rusqlite::params![
                        step_id,
                        workflow_id,
                        step_index_i64,
                        summary_title,
                        capability_node_id,
                        step.action_kind.as_str(),
                        step.action_payload_json,
                        step.before_screenshot,
                        step.after_screenshot,
                        confirm_i64,
                    ],
                )?;
            }

            let snapshot = query_workflow_snapshot_tx(&tx, &workflow_id)?;
            tx.commit()?;
            Ok(snapshot)
        })
    }

    /// Updates a single workflow step and atomically increments the parent workflow's `revision`.
    pub fn update_workflow_step(
        &self,
        step_id: &str,
        patch: WorkflowStepPatch,
    ) -> HoneyResult<WorkflowStep> {
        let sid = step_id.trim().to_owned();
        if sid.is_empty() {
            return Err(HoneyError::InvalidInput(
                "stepId must not be blank".to_owned(),
            ));
        }

        let now_str = self.clock.now_unix_ms().to_string();
        self.db.with_conn_sync(|conn| {
            let tx = conn.unchecked_transaction()?;
            let (existing, software_id, wf_status) = query_step_with_workflow(&tx, &sid)?;
            if wf_status == WorkflowStatus::Archived {
                return Err(HoneyError::WorkflowState(format!(
                    "cannot edit step `{sid}` on archived workflow `{}`",
                    existing.workflow_id
                )));
            }

            let new_step_index = patch.step_index.unwrap_or(existing.step_index);
            if new_step_index == 0 {
                return Err(HoneyError::InvalidInput(
                    "stepIndex must be >= 1".to_owned(),
                ));
            }
            if new_step_index != existing.step_index {
                let conflict: Option<String> = tx
                    .query_row(
                        "SELECT id FROM workflow_steps
                         WHERE workflow_id = ?1 AND step_index = ?2 AND id != ?3",
                        rusqlite::params![existing.workflow_id, i64::from(new_step_index), sid],
                        |row| row.get(0),
                    )
                    .optional()?;
                if conflict.is_some() {
                    return Err(HoneyError::InvalidInput(format!(
                        "stepIndex `{new_step_index}` already exists in workflow `{}`",
                        existing.workflow_id
                    )));
                }
            }

            let new_summary_title = match patch.summary_title {
                Some(title) => {
                    let trimmed = title.trim().to_owned();
                    if trimmed.is_empty() {
                        return Err(HoneyError::InvalidInput(
                            "summaryTitle must not be blank".to_owned(),
                        ));
                    }
                    trimmed
                }
                None => existing.summary_title.clone(),
            };

            let new_capability_node_id = if patch.clear_capability_node == Some(true) {
                None
            } else if let Some(cap_raw) = patch.capability_node_id {
                let trimmed = cap_raw.trim().to_owned();
                if trimmed.is_empty() {
                    None
                } else {
                    let node = query_capability_node_by_id(&tx, &software_id, &trimmed)?;
                    if node.is_none() {
                        return Err(HoneyError::InvalidInput(format!(
                            "capabilityNodeId `{trimmed}` does not exist for software `{software_id}`"
                        )));
                    }
                    Some(trimmed)
                }
            } else {
                existing.capability_node_id.clone()
            };

            let new_action_kind = patch.action_kind.unwrap_or(existing.action_kind);
            let new_action_payload_json = match patch.action_payload_json {
                Some(payload) => {
                    validate_action_payload_json(&payload)?;
                    payload
                }
                None => existing.action_payload_json.clone(),
            };
            let new_before_screenshot = patch
                .before_screenshot
                .or_else(|| existing.before_screenshot.clone());
            let new_after_screenshot = patch
                .after_screenshot
                .or_else(|| existing.after_screenshot.clone());
            let new_confirm_required = patch.confirm_required.unwrap_or(existing.confirm_required);

            tx.execute(
                "UPDATE workflow_steps
                 SET step_index = ?1,
                     summary_title = ?2,
                     capability_node_id = ?3,
                     action_kind = ?4,
                     action_payload_json = ?5,
                     before_screenshot = ?6,
                     after_screenshot = ?7,
                     confirm_required = ?8
                 WHERE id = ?9",
                rusqlite::params![
                    i64::from(new_step_index),
                    new_summary_title,
                    new_capability_node_id,
                    new_action_kind.as_str(),
                    new_action_payload_json,
                    new_before_screenshot,
                    new_after_screenshot,
                    i64::from(u8::from(new_confirm_required)),
                    sid,
                ],
            )?;

            tx.execute(
                "UPDATE workflows
                 SET revision = revision + 1,
                     updated_at = ?1
                 WHERE id = ?2",
                rusqlite::params![now_str, existing.workflow_id],
            )?;

            // If parent workflow is already solidified, re-validate DAG invariants before commit.
            if wf_status == WorkflowStatus::Solidified {
                let snapshot = query_workflow_snapshot_tx(&tx, &existing.workflow_id)?;
                validate_workflow_dag(&snapshot.steps, &[])?;
            }

            let updated_step = query_step_by_id_tx(&tx, &sid)?;
            tx.commit()?;
            Ok(updated_step)
        })
    }

    /// Transitions a `draft` workflow through [`Workflow<Draft>::solidify`] (`petgraph` DAG check)
    /// and persists `status = 'solidified'`.
    pub fn solidify_workflow(&self, workflow_id: &str) -> HoneyResult<WorkflowSnapshot> {
        let wid = workflow_id.trim().to_owned();
        if wid.is_empty() {
            return Err(HoneyError::InvalidInput(
                "workflowId must not be blank".to_owned(),
            ));
        }

        let now_str = self.clock.now_unix_ms().to_string();
        self.db.with_conn_sync(|conn| {
            let tx = conn.unchecked_transaction()?;
            let snapshot = query_workflow_snapshot_tx(&tx, &wid)?;
            let draft = Workflow::<Draft>::from_snapshot(snapshot)?;
            let _solidified = draft.solidify(&[])?;

            tx.execute(
                "UPDATE workflows SET status = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![WorkflowStatus::Solidified.as_str(), now_str, wid],
            )?;

            let persisted = query_workflow_snapshot_tx(&tx, &wid)?;
            tx.commit()?;
            Ok(persisted)
        })
    }

    /// Lists workflow summaries filtered by optional `software_id` and `status`.
    pub fn list_workflows(
        &self,
        software_id: Option<&str>,
        status: Option<&str>,
    ) -> HoneyResult<Vec<WorkflowSummary>> {
        let software_filter = software_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let status_filter = match status {
            Some(raw) if !raw.trim().is_empty() => {
                Some(WorkflowStatus::parse(raw)?.as_str().to_owned())
            }
            _ => None,
        };

        self.db.with_conn_sync(|conn| {
            let mut stmt = conn.prepare(
                "SELECT w.id, w.software_id, w.name, w.description, w.region_lock_json,
                        w.revision, w.status, COUNT(ws.id) AS step_count,
                        w.created_at, w.updated_at
                 FROM workflows w
                 LEFT JOIN workflow_steps ws ON ws.workflow_id = w.id
                 WHERE (?1 IS NULL OR w.software_id = ?1)
                   AND (?2 IS NULL OR w.status = ?2)
                 GROUP BY w.id
                 ORDER BY w.updated_at DESC, w.name ASC",
            )?;
            let rows = stmt.query_map(
                rusqlite::params![software_filter, status_filter],
                map_workflow_summary_row,
            )?;
            let mut summaries = Vec::new();
            for row in rows {
                summaries.push(row?);
            }
            Ok(summaries)
        })
    }

    /// Retrieves a complete [`WorkflowSnapshot`] including ordered steps.
    pub fn get_workflow_detail(&self, workflow_id: &str) -> HoneyResult<WorkflowSnapshot> {
        let wid = workflow_id.trim().to_owned();
        if wid.is_empty() {
            return Err(HoneyError::InvalidInput(
                "workflowId must not be blank".to_owned(),
            ));
        }

        self.db
            .with_conn_sync(|conn| query_workflow_snapshot_tx(conn, &wid))
    }

    /// Loads a persisted `solidified` workflow as Typestate `Workflow<Solidified>` for deterministic replay.
    pub fn load_solidified_workflow(&self, workflow_id: &str) -> HoneyResult<Workflow<Solidified>> {
        let snapshot = self.get_workflow_detail(workflow_id)?;
        Workflow::<Solidified>::from_snapshot(snapshot)
    }

    /// Deletes a workflow snapshot (`workflow_steps` rows cascade-delete via FK `ON DELETE CASCADE`).
    pub fn delete_workflow(&self, workflow_id: &str) -> HoneyResult<()> {
        let wid = workflow_id.trim().to_owned();
        if wid.is_empty() {
            return Err(HoneyError::InvalidInput(
                "workflowId must not be blank".to_owned(),
            ));
        }

        self.db.with_conn_sync(|conn| {
            let deleted = conn.execute("DELETE FROM workflows WHERE id = ?1", [&wid])?;
            if deleted == 0 {
                return Err(HoneyError::InvalidInput(format!(
                    "workflow `{wid}` not found"
                )));
            }
            Ok(())
        })
    }
}

struct WorkflowHeaderRow {
    id: String,
    software_id: String,
    name: String,
    description: String,
    region_lock_json: String,
    revision_i64: i64,
    status_raw: String,
    created_at: String,
    updated_at: String,
}

fn query_workflow_snapshot_tx(
    conn: &rusqlite::Connection,
    workflow_id: &str,
) -> HoneyResult<WorkflowSnapshot> {
    let header: Option<WorkflowHeaderRow> = conn
        .query_row(
            "SELECT id, software_id, name, description, region_lock_json,
                    revision, status, created_at, updated_at
             FROM workflows
             WHERE id = ?1",
            [workflow_id],
            |row| {
                Ok(WorkflowHeaderRow {
                    id: row.get(0)?,
                    software_id: row.get(1)?,
                    name: row.get(2)?,
                    description: row.get(3)?,
                    region_lock_json: row.get(4)?,
                    revision_i64: row.get(5)?,
                    status_raw: row.get(6)?,
                    created_at: row.get(7)?,
                    updated_at: row.get(8)?,
                })
            },
        )
        .optional()?;

    let Some(header) = header else {
        return Err(HoneyError::InvalidInput(format!(
            "workflow `{workflow_id}` not found"
        )));
    };

    let status = WorkflowStatus::parse(&header.status_raw)?;
    let revision = u32::try_from(header.revision_i64.max(1)).unwrap_or(u32::MAX);

    let mut stmt = conn.prepare(
        "SELECT id, workflow_id, step_index, summary_title, capability_node_id,
                action_kind, action_payload_json, before_screenshot,
                after_screenshot, confirm_required
         FROM workflow_steps
         WHERE workflow_id = ?1
         ORDER BY step_index ASC",
    )?;
    let rows = stmt.query_map([workflow_id], map_workflow_step_row)?;
    let mut steps = Vec::new();
    for row in rows {
        steps.push(row?);
    }

    Ok(WorkflowSnapshot {
        id: header.id,
        software_id: header.software_id,
        name: header.name,
        description: header.description,
        region_lock_json: header.region_lock_json,
        revision,
        status,
        steps,
        created_at: header.created_at,
        updated_at: header.updated_at,
    })
}

fn query_step_with_workflow(
    conn: &rusqlite::Connection,
    step_id: &str,
) -> HoneyResult<(WorkflowStep, String, WorkflowStatus)> {
    let row: Option<(WorkflowStep, String, String)> = conn
        .query_row(
            "SELECT ws.id, ws.workflow_id, ws.step_index, ws.summary_title,
                    ws.capability_node_id, ws.action_kind, ws.action_payload_json,
                    ws.before_screenshot, ws.after_screenshot, ws.confirm_required,
                    w.software_id, w.status
             FROM workflow_steps ws
             JOIN workflows w ON w.id = ws.workflow_id
             WHERE ws.id = ?1",
            [step_id],
            |r| {
                let step = map_workflow_step_row(r)?;
                let software_id: String = r.get(10)?;
                let status_raw: String = r.get(11)?;
                Ok((step, software_id, status_raw))
            },
        )
        .optional()?;

    let Some((step, software_id, status_raw)) = row else {
        return Err(HoneyError::InvalidInput(format!(
            "workflow step `{step_id}` not found"
        )));
    };
    let status = WorkflowStatus::parse(&status_raw)?;
    Ok((step, software_id, status))
}

fn query_step_by_id_tx(conn: &rusqlite::Connection, step_id: &str) -> HoneyResult<WorkflowStep> {
    conn.query_row(
        "SELECT id, workflow_id, step_index, summary_title, capability_node_id,
                action_kind, action_payload_json, before_screenshot,
                after_screenshot, confirm_required
         FROM workflow_steps
         WHERE id = ?1",
        [step_id],
        map_workflow_step_row,
    )
    .optional()?
    .ok_or_else(|| HoneyError::InvalidInput(format!("workflow step `{step_id}` not found")))
}

fn map_workflow_step_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkflowStep> {
    let step_index_i64: i64 = row.get(2)?;
    let kind_raw: String = row.get(5)?;
    let confirm_i64: i64 = row.get(9)?;
    let action_kind = WorkflowActionKind::parse(&kind_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let step_index = u32::try_from(step_index_i64.max(0)).unwrap_or(u32::MAX);

    Ok(WorkflowStep {
        id: row.get(0)?,
        workflow_id: row.get(1)?,
        step_index,
        summary_title: row.get(3)?,
        capability_node_id: row.get(4)?,
        action_kind,
        action_payload_json: row.get(6)?,
        before_screenshot: row.get(7)?,
        after_screenshot: row.get(8)?,
        confirm_required: confirm_i64 != 0,
    })
}

fn map_workflow_summary_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkflowSummary> {
    let revision_i64: i64 = row.get(5)?;
    let status_raw: String = row.get(6)?;
    let step_count_i64: i64 = row.get(7)?;
    let status = WorkflowStatus::parse(&status_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(err))
    })?;

    Ok(WorkflowSummary {
        id: row.get(0)?,
        software_id: row.get(1)?,
        name: row.get(2)?,
        description: row.get(3)?,
        region_lock_json: row.get(4)?,
        revision: u32::try_from(revision_i64.max(1)).unwrap_or(u32::MAX),
        status,
        step_count: u32::try_from(step_count_i64.max(0)).unwrap_or(u32::MAX),
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::honey::asset_repo::{
        AssetRepo, CapabilityNodeInput, CapabilitySourceKind, DocSourceTier, NodeKind,
        RegisterSoftwareInput,
    };
    use crate::honey::embedder::{DeterministicMockEmbedder, Embedder};
    use crate::honey::error::FixedClock;
    use crate::honey::region::{ActiveRegionLock, ScreenRect};

    fn sample_region_lock_json() -> String {
        serde_json::to_string(&ActiveRegionLock {
            lock_id: "lock-repo-1".to_owned(),
            target_hwnd: 42,
            target_pid: 4242,
            process_name: "acad.exe".to_owned(),
            window_title: "Test.dwg".to_owned(),
            allowed_rect: ScreenRect {
                x: 10,
                y: 20,
                width: 600,
                height: 400,
            },
            relative_rect: ScreenRect {
                x: 10,
                y: 20,
                width: 600,
                height: 400,
            },
            dpi_scale: 1.0,
            locked_at: "1700000000000".to_owned(),
        })
        .expect("serialize region lock")
    }

    async fn setup_software_and_capability(
        db: &HoneyDb,
        clock: Arc<FixedClock>,
    ) -> (String, String) {
        let assets = AssetRepo::new(db.clone(), clock);
        let sw = assets
            .register_software(RegisterSoftwareInput {
                display_name: "AutoCAD".to_owned(),
                version: "2024".to_owned(),
                publisher: Some("Autodesk".to_owned()),
                install_dir: None,
                executable_path: None,
                doc_source_tier: Some(DocSourceTier::Local),
                doc_source_ref: None,
            })
            .expect("register software");

        let embedder: Arc<dyn Embedder> = Arc::new(DeterministicMockEmbedder);
        assets
            .upsert_capability_tree(
                embedder,
                &sw.id,
                vec![CapabilityNodeInput {
                    id: Some("cap-draw-pline".to_owned()),
                    parent_id: None,
                    node_kind: NodeKind::Command,
                    name: "Polyline".to_owned(),
                    uia_automation_id: Some("BtnPline".to_owned()),
                    uia_control_type: Some("Button".to_owned()),
                    uia_path: Some("Ribbon/Draw/Polyline".to_owned()),
                    shortcut: Some("PLINE".to_owned()),
                    description: "Draws a 2D polyline".to_owned(),
                    source_kind: CapabilitySourceKind::Doc,
                    verified_live: true,
                    sort_order: 1,
                }],
            )
            .await
            .expect("upsert capability");

        (sw.id, "cap-draw-pline".to_owned())
    }

    #[tokio::test]
    async fn create_solidify_update_bumps_revision_and_preserves_traceability() {
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let db = HoneyDb::open_in_memory(clock.as_ref()).expect("open db");
        let (software_id, cap_id) = setup_software_and_capability(&db, clock.clone()).await;
        let repo = WorkflowRepo::new(db.clone(), clock.clone());
        let region_json = sample_region_lock_json();

        let draft = repo
            .create_workflow_draft(CreateWorkflowInput {
                software_id: software_id.clone(),
                name: "Draw Branch Main".to_owned(),
                description: Some("Draft flow".to_owned()),
                region_lock_json: region_json.clone(),
                steps: vec![
                    WorkflowStepInput {
                        step_index: 1,
                        summary_title: "Click Polyline".to_owned(),
                        capability_node_id: Some(cap_id.clone()),
                        action_kind: WorkflowActionKind::Click,
                        action_payload_json: r#"{"uiaName":"Polyline","rx":50,"ry":40}"#.to_owned(),
                        before_screenshot: Some("before_1.png".to_owned()),
                        after_screenshot: Some("after_1.png".to_owned()),
                        confirm_required: true,
                    },
                    WorkflowStepInput {
                        step_index: 2,
                        summary_title: "Type PLINE".to_owned(),
                        capability_node_id: None,
                        action_kind: WorkflowActionKind::TypeText,
                        action_payload_json: r#"{"text":"PLINE\n"}"#.to_owned(),
                        before_screenshot: None,
                        after_screenshot: Some("after_2.png".to_owned()),
                        confirm_required: false,
                    },
                ],
            })
            .expect("create draft");

        assert_eq!(draft.status, WorkflowStatus::Draft);
        assert_eq!(draft.revision, 1);
        assert_eq!(draft.steps.len(), 2);

        clock.advance_ms(1_000);
        let solidified = repo.solidify_workflow(&draft.id).expect("solidify workflow");
        assert_eq!(solidified.status, WorkflowStatus::Solidified);
        assert_eq!(solidified.revision, 1);

        // Editing step 1 in `思维大爆炸` increments revision atomically and preserves capability + lock.
        clock.advance_ms(1_000);
        let step_1_id = solidified.steps[0].id.clone();
        let updated_step = repo
            .update_workflow_step(
                &step_1_id,
                WorkflowStepPatch {
                    summary_title: Some("Click Ribbon Polyline".to_owned()),
                    action_payload_json: Some(r#"{"uiaName":"Polyline","rx":55,"ry":44}"#.to_owned()),
                    ..Default::default()
                },
            )
            .expect("update step");

        assert_eq!(updated_step.summary_title, "Click Ribbon Polyline");
        assert_eq!(updated_step.capability_node_id.as_deref(), Some(cap_id.as_str()));

        let reloaded = repo.get_workflow_detail(&draft.id).expect("reload detail");
        assert_eq!(reloaded.revision, 2);
        assert_eq!(reloaded.region_lock_json, region_json);
        assert_eq!(reloaded.steps[0].summary_title, "Click Ribbon Polyline");
        assert_eq!(
            reloaded.steps[0].capability_node_id.as_deref(),
            Some(cap_id.as_str())
        );

        let typed_solid = repo
            .load_solidified_workflow(&draft.id)
            .expect("load Typestate solidified");
        assert_eq!(typed_solid.ordered_steps().len(), 2);

        let listed = repo
            .list_workflows(Some(&software_id), Some("solidified"))
            .expect("list workflows");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].step_count, 2);
        assert_eq!(listed[0].revision, 2);
    }

    #[tokio::test]
    async fn delete_workflow_cascades_steps_without_touching_external_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let external_dwg = dir.path().join("project.dwg");
        std::fs::write(&external_dwg, b"DWG_PROTECTED_BYTES").expect("write mock dwg");

        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let db = HoneyDb::open_in_memory(clock.as_ref()).expect("open db");
        let (software_id, cap_id) = setup_software_and_capability(&db, clock.clone()).await;
        let repo = WorkflowRepo::new(db.clone(), clock);

        let draft = repo
            .create_workflow_draft(CreateWorkflowInput {
                software_id,
                name: "Cascade Test".to_owned(),
                description: None,
                region_lock_json: sample_region_lock_json(),
                steps: vec![WorkflowStepInput {
                    step_index: 1,
                    summary_title: "Step A".to_owned(),
                    capability_node_id: Some(cap_id),
                    action_kind: WorkflowActionKind::Click,
                    action_payload_json: r#"{}"#.to_owned(),
                    before_screenshot: None,
                    after_screenshot: None,
                    confirm_required: false,
                }],
            })
            .expect("create draft");

        repo.delete_workflow(&draft.id).expect("delete workflow");

        let remaining_steps: i64 = db
            .with_conn_sync(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM workflow_steps WHERE workflow_id = ?1",
                    [&draft.id],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .expect("count steps");
        assert_eq!(remaining_steps, 0);
        assert_eq!(
            std::fs::read(&external_dwg).expect("read dwg"),
            b"DWG_PROTECTED_BYTES"
        );
    }

    #[tokio::test]
    async fn solidify_workflow_rejects_empty_and_cyclic_drafts_cleanly() {
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let db = HoneyDb::open_in_memory(clock.as_ref()).expect("open db");
        let (software_id, _) = setup_software_and_capability(&db, clock.clone()).await;
        let repo = WorkflowRepo::new(db, clock);

        let empty_draft = repo
            .create_workflow_draft(CreateWorkflowInput {
                software_id: software_id.clone(),
                name: "Empty Draft".to_owned(),
                description: None,
                region_lock_json: sample_region_lock_json(),
                steps: Vec::new(),
            })
            .expect("create empty draft");
        let empty_err = repo
            .solidify_workflow(&empty_draft.id)
            .expect_err("empty draft cannot solidify");
        assert!(matches!(empty_err, HoneyError::WorkflowState(_)));
        assert_eq!(
            repo.get_workflow_detail(&empty_draft.id)
                .expect("reload empty")
                .status,
            WorkflowStatus::Draft
        );

        let cyclic_draft = repo
            .create_workflow_draft(CreateWorkflowInput {
                software_id,
                name: "Cyclic Draft".to_owned(),
                description: None,
                region_lock_json: sample_region_lock_json(),
                steps: vec![
                    WorkflowStepInput {
                        step_index: 1,
                        summary_title: "Cycle A".to_owned(),
                        capability_node_id: None,
                        action_kind: WorkflowActionKind::Click,
                        action_payload_json: r#"{"dependsOnStepIndices":[2]}"#.to_owned(),
                        before_screenshot: None,
                        after_screenshot: None,
                        confirm_required: false,
                    },
                    WorkflowStepInput {
                        step_index: 2,
                        summary_title: "Cycle B".to_owned(),
                        capability_node_id: None,
                        action_kind: WorkflowActionKind::Click,
                        action_payload_json: r#"{}"#.to_owned(),
                        before_screenshot: None,
                        after_screenshot: None,
                        confirm_required: false,
                    },
                ],
            })
            .expect("create cyclic draft");
        let cyc_err = repo
            .solidify_workflow(&cyclic_draft.id)
            .expect_err("cyclic draft cannot solidify");
        assert!(matches!(cyc_err, HoneyError::WorkflowState(_)));
    }
}
