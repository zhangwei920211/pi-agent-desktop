use std::collections::{HashMap, HashSet};
use std::marker::PhantomData;

use petgraph::algo::toposort;
use petgraph::graph::DiGraph;

use crate::honey::error::{HoneyError, HoneyResult};
use crate::honey::region::ActiveRegionLock;

/// Strongly-typed workflow step payload contract (`O2`), exported via `tauri-specta`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepPayload {
    Pointer {
        rx: Option<i32>,
        ry: Option<i32>,
        button: Option<String>,
        count: Option<u32>,
        uia_name: Option<String>,
        uia_role: Option<String>,
        uia_automation_id: Option<String>,
    },
    Text {
        text: String,
    },
    Hotkey {
        keys: Vec<String>,
    },
    Bridge {
        bridge_adapter_id: String,
        bridge_operation: String,
        bridge_params_json: String,
        audited_at: String,
    },
    Wait {
        wait_ms: u64,
    },
}

/// Lifecycle state of a Honey workflow snapshot (`SPEC-M3` 3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStatus {
    Draft,
    Solidified,
    Archived,
}

impl WorkflowStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Solidified => "solidified",
            Self::Archived => "archived",
        }
    }

    pub fn parse(raw: &str) -> HoneyResult<Self> {
        match raw.trim() {
            "draft" => Ok(Self::Draft),
            "solidified" => Ok(Self::Solidified),
            "archived" => Ok(Self::Archived),
            other => Err(HoneyError::InvalidInput(format!(
                "unknown workflow status `{other}` (expected draft, solidified, or archived)"
            ))),
        }
    }
}

/// Supported deterministic action kinds inside a workflow step (`SPEC-M3` 3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowActionKind {
    Click,
    DoubleClick,
    RightClick,
    TypeText,
    Hotkey,
    InvokeMenu,
    Wait,
}

impl WorkflowActionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::DoubleClick => "double_click",
            Self::RightClick => "right_click",
            Self::TypeText => "type_text",
            Self::Hotkey => "hotkey",
            Self::InvokeMenu => "invoke_menu",
            Self::Wait => "wait",
        }
    }

    pub fn parse(raw: &str) -> HoneyResult<Self> {
        match raw.trim() {
            "click" => Ok(Self::Click),
            "double_click" => Ok(Self::DoubleClick),
            "right_click" => Ok(Self::RightClick),
            "type_text" => Ok(Self::TypeText),
            "hotkey" => Ok(Self::Hotkey),
            "invoke_menu" => Ok(Self::InvokeMenu),
            "wait" => Ok(Self::Wait),
            other => Err(HoneyError::InvalidInput(format!(
                "unknown workflow action kind `{other}`"
            ))),
        }
    }
}

/// Ordered workflow step record (`workflow_steps` table).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowStep {
    pub id: String,
    pub workflow_id: String,
    pub step_index: u32,
    pub summary_title: String,
    pub capability_node_id: Option<String>,
    pub action_kind: WorkflowActionKind,
    pub action_payload_json: String,
    pub before_screenshot: Option<String>,
    pub after_screenshot: Option<String>,
    pub confirm_required: bool,
}

/// Lightweight list projection for a workflow snapshot.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowSummary {
    pub id: String,
    pub software_id: String,
    pub name: String,
    pub description: String,
    pub region_lock_json: String,
    pub revision: u32,
    pub status: WorkflowStatus,
    pub step_count: u32,
    pub created_at: String,
    pub updated_at: String,
}

/// Full hydrated workflow snapshot including ordered steps (`workflows` + `workflow_steps`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowSnapshot {
    pub id: String,
    pub software_id: String,
    pub name: String,
    pub description: String,
    pub region_lock_json: String,
    pub revision: u32,
    pub status: WorkflowStatus,
    pub steps: Vec<WorkflowStep>,
    pub created_at: String,
    pub updated_at: String,
}

/// Compile-time Typestate marker for an editable draft workflow (cannot replay).
#[derive(Debug, Clone, Copy)]
pub struct Draft;

/// Compile-time Typestate marker for a validated, solidified workflow (replayable).
#[derive(Debug, Clone, Copy)]
pub struct Solidified;

mod private {
    pub trait Sealed {}
    impl Sealed for super::Draft {}
    impl Sealed for super::Solidified {}
}

/// Sealed state trait enforced by [`Workflow<S>`] Typestate.
pub trait WorkflowPhase: private::Sealed {}
impl WorkflowPhase for Draft {}
impl WorkflowPhase for Solidified {}

/// Typestate wrapper separating editable `Workflow<Draft>` from replayable `Workflow<Solidified>`.
#[derive(Debug, Clone)]
pub struct Workflow<S: WorkflowPhase> {
    snapshot: WorkflowSnapshot,
    region_lock: ActiveRegionLock,
    ordered_steps: Vec<WorkflowStep>,
    _state: PhantomData<S>,
}

impl Workflow<Draft> {
    /// Wraps a `draft` [`WorkflowSnapshot`] after verifying snapshot metadata and region lock JSON.
    pub fn from_snapshot(snapshot: WorkflowSnapshot) -> HoneyResult<Self> {
        if snapshot.status != WorkflowStatus::Draft {
            return Err(HoneyError::WorkflowState(format!(
                "workflow `{}` is `{}` rather than `draft`",
                snapshot.id,
                snapshot.status.as_str()
            )));
        }
        let region_lock = validate_region_lock_json(&snapshot.region_lock_json)?;
        Ok(Self {
            ordered_steps: snapshot.steps.clone(),
            snapshot,
            region_lock,
            _state: PhantomData,
        })
    }

    /// Validates non-empty steps, payload schemas, and `petgraph` acyclic DAG topology before
    /// promoting `Workflow<Draft>` into `Workflow<Solidified>`.
    pub fn solidify(self, extra_edges: &[(u32, u32)]) -> HoneyResult<Workflow<Solidified>> {
        let region_lock = validate_region_lock_json(&self.snapshot.region_lock_json)?;
        let ordered_steps = validate_workflow_dag(&self.snapshot.steps, extra_edges)?;
        let mut snapshot = self.snapshot;
        snapshot.status = WorkflowStatus::Solidified;
        snapshot.steps = ordered_steps.clone();
        Ok(Workflow {
            snapshot,
            region_lock,
            ordered_steps,
            _state: PhantomData,
        })
    }

    pub fn snapshot(&self) -> &WorkflowSnapshot {
        &self.snapshot
    }
}

impl Workflow<Solidified> {
    /// Hydrates a persisted `solidified` [`WorkflowSnapshot`] and re-verifies DAG + region invariants.
    pub fn from_snapshot(snapshot: WorkflowSnapshot) -> HoneyResult<Self> {
        if snapshot.status != WorkflowStatus::Solidified {
            return Err(HoneyError::WorkflowState(format!(
                "workflow `{}` must have status `solidified` before replay (found `{}`)",
                snapshot.id,
                snapshot.status.as_str()
            )));
        }
        let region_lock = validate_region_lock_json(&snapshot.region_lock_json)?;
        let ordered_steps = validate_workflow_dag(&snapshot.steps, &[])?;
        let mut normalized = snapshot;
        normalized.steps = ordered_steps.clone();
        Ok(Self {
            snapshot: normalized,
            region_lock,
            ordered_steps,
            _state: PhantomData,
        })
    }

    pub fn snapshot(&self) -> &WorkflowSnapshot {
        &self.snapshot
    }

    pub fn ordered_steps(&self) -> &[WorkflowStep] {
        &self.ordered_steps
    }

    pub fn region_lock(&self) -> &ActiveRegionLock {
        &self.region_lock
    }

    pub fn into_snapshot(self) -> WorkflowSnapshot {
        self.snapshot
    }
}

/// Validates and parses the serialized [`ActiveRegionLock`] bound to a workflow snapshot.
pub fn validate_region_lock_json(raw: &str) -> HoneyResult<ActiveRegionLock> {
    let lock: ActiveRegionLock = serde_json::from_str(raw.trim()).map_err(|err| {
        HoneyError::WorkflowState(format!("invalid workflow regionLockJson: {err}"))
    })?;
    if lock.lock_id.trim().is_empty() {
        return Err(HoneyError::WorkflowState(
            "workflow regionLockJson missing lockId".to_owned(),
        ));
    }
    if !lock.allowed_rect.is_valid() || !lock.relative_rect.is_valid() {
        return Err(HoneyError::WorkflowState(
            "workflow regionLockJson rects must have positive dimensions".to_owned(),
        ));
    }
    Ok(lock)
}

/// Validates JSON payload syntax, rejects persisted screen-absolute `x/y` coordinates (`R1`),
/// and extracts optional V2-ready dependency indices.
pub fn validate_action_payload_json(raw: &str) -> HoneyResult<serde_json::Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HoneyError::InvalidInput(
            "actionPayloadJson must not be blank".to_owned(),
        ));
    }
    let val = serde_json::from_str::<serde_json::Value>(trimmed).map_err(|err| {
        HoneyError::InvalidInput(format!("actionPayloadJson must be valid JSON: {err}"))
    })?;
    if let Some(obj) = val.as_object() {
        if obj.contains_key("x") || obj.contains_key("y") {
            return Err(HoneyError::InvalidInput(
                "persisted workflow steps must use relative `rx`/`ry` and UIA anchors, not absolute screen `x`/`y`"
                    .to_owned(),
            ));
        }
    }
    Ok(val)
}

fn extract_dependency_indices(payload: &serde_json::Value) -> HoneyResult<Vec<u32>> {
    let Some(obj) = payload.as_object() else {
        return Ok(Vec::new());
    };
    let deps_val = obj
        .get("dependsOnStepIndices")
        .or_else(|| obj.get("dependsOn"));
    let Some(val) = deps_val else {
        return Ok(Vec::new());
    };
    let arr = val.as_array().ok_or_else(|| {
        HoneyError::WorkflowState(
            "dependsOnStepIndices in actionPayloadJson must be an array of integers".to_owned(),
        )
    })?;

    let mut deps = Vec::with_capacity(arr.len());
    for item in arr {
        let idx = item.as_u64().ok_or_else(|| {
            HoneyError::WorkflowState(
                "dependsOnStepIndices entries must be positive integers".to_owned(),
            )
        })?;
        let idx_u32 = u32::try_from(idx).map_err(|_| {
            HoneyError::WorkflowState("dependsOnStepIndices integer out of u32 range".to_owned())
        })?;
        if idx_u32 == 0 {
            return Err(HoneyError::WorkflowState(
                "dependsOnStepIndices step index must be >= 1".to_owned(),
            ));
        }
        deps.push(idx_u32);
    }
    Ok(deps)
}

/// Builds a `petgraph::graph::DiGraph` over workflow steps, checks completeness + acyclic
/// topology via `petgraph::algo::toposort`, and returns steps in deterministic execution order.
pub fn validate_workflow_dag(
    steps: &[WorkflowStep],
    extra_edges: &[(u32, u32)],
) -> HoneyResult<Vec<WorkflowStep>> {
    if steps.is_empty() {
        return Err(HoneyError::WorkflowState(
            "workflow must contain at least one step before solidification".to_owned(),
        ));
    }

    let mut seen_indices = HashSet::with_capacity(steps.len());
    let mut parsed_deps = HashMap::with_capacity(steps.len());

    for step in steps {
        if step.step_index == 0 {
            return Err(HoneyError::WorkflowState(
                "workflow step_index must start at 1".to_owned(),
            ));
        }
        if step.summary_title.trim().is_empty() {
            return Err(HoneyError::WorkflowState(format!(
                "workflow step {} summary_title must not be blank",
                step.step_index
            )));
        }
        if !seen_indices.insert(step.step_index) {
            return Err(HoneyError::WorkflowState(format!(
                "duplicate workflow step_index `{}`",
                step.step_index
            )));
        }
        let payload = validate_action_payload_json(&step.action_payload_json)?;
        let deps = extract_dependency_indices(&payload)?;
        parsed_deps.insert(step.step_index, deps);
    }

    let mut sorted = steps.to_vec();
    sorted.sort_by_key(|step| step.step_index);

    let mut graph = DiGraph::<usize, ()>::with_capacity(sorted.len(), sorted.len() * 2);
    let mut node_map = HashMap::with_capacity(sorted.len());
    for (pos, step) in sorted.iter().enumerate() {
        let node_idx = graph.add_node(pos);
        node_map.insert(step.step_index, node_idx);
    }

    // Sequential linear precedence edges (`step[i] -> step[i+1]`).
    for pair in sorted.windows(2) {
        let from_idx = node_map
            .get(&pair[0].step_index)
            .copied()
            .ok_or_else(|| HoneyError::Internal("missing graph node for step".to_owned()))?;
        let to_idx = node_map
            .get(&pair[1].step_index)
            .copied()
            .ok_or_else(|| HoneyError::Internal("missing graph node for next step".to_owned()))?;
        graph.add_edge(from_idx, to_idx, ());
    }

    // Optional explicit V2 dependency edges stored in step payload JSON.
    for step in &sorted {
        let Some(deps) = parsed_deps.get(&step.step_index) else {
            continue;
        };
        let to_idx = node_map
            .get(&step.step_index)
            .copied()
            .ok_or_else(|| HoneyError::Internal("missing target node".to_owned()))?;
        for &dep_step_idx in deps {
            let from_idx = node_map.get(&dep_step_idx).copied().ok_or_else(|| {
                HoneyError::WorkflowState(format!(
                    "step {} depends on missing step_index {}",
                    step.step_index, dep_step_idx
                ))
            })?;
            graph.add_edge(from_idx, to_idx, ());
        }
    }

    // Caller-supplied additional dependency edges `(prereq_step_index, dependent_step_index)`.
    for &(from_step, to_step) in extra_edges {
        let from_idx = node_map.get(&from_step).copied().ok_or_else(|| {
            HoneyError::WorkflowState(format!(
                "workflow DAG edge references missing source step_index {from_step}"
            ))
        })?;
        let to_idx = node_map.get(&to_step).copied().ok_or_else(|| {
            HoneyError::WorkflowState(format!(
                "workflow DAG edge references missing target step_index {to_step}"
            ))
        })?;
        graph.add_edge(from_idx, to_idx, ());
    }

    let ordered_nodes = toposort(&graph, None).map_err(|cycle| {
        let cycle_pos = graph[cycle.node_id()];
        let cycle_step = sorted
            .get(cycle_pos)
            .map(|step| step.step_index)
            .unwrap_or(0);
        HoneyError::WorkflowState(format!(
            "workflow step DAG contains a cycle involving step_index {cycle_step}"
        ))
    })?;

    let mut result = Vec::with_capacity(ordered_nodes.len());
    for node_idx in ordered_nodes {
        let pos = graph[node_idx];
        let step = sorted
            .get(pos)
            .ok_or_else(|| HoneyError::Internal("toposort index out of bounds".to_owned()))?;
        result.push(step.clone());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::honey::region::ScreenRect;

    fn sample_region_lock_json() -> String {
        let lock = ActiveRegionLock {
            lock_id: "lock-m3".to_owned(),
            target_hwnd: 1001,
            target_pid: 2002,
            process_name: "acad.exe".to_owned(),
            window_title: "Drawing1.dwg".to_owned(),
            allowed_rect: ScreenRect {
                x: 100,
                y: 80,
                width: 400,
                height: 300,
            },
            relative_rect: ScreenRect {
                x: 20,
                y: 40,
                width: 400,
                height: 300,
            },
            dpi_scale: 1.0,
            locked_at: "1700000000000".to_owned(),
            snapshot_file_path: None,
        };
        serde_json::to_string(&lock).expect("serialize sample lock")
    }

    fn make_step(step_index: u32, title: &str, payload: &str) -> WorkflowStep {
        WorkflowStep {
            id: format!("step-{step_index}"),
            workflow_id: "wf-1".to_owned(),
            step_index,
            summary_title: title.to_owned(),
            capability_node_id: Some("cap-pline".to_owned()),
            action_kind: WorkflowActionKind::Click,
            action_payload_json: payload.to_owned(),
            before_screenshot: Some("captures/before.png".to_owned()),
            after_screenshot: Some("captures/after.png".to_owned()),
            confirm_required: false,
        }
    }

    fn sample_snapshot(steps: Vec<WorkflowStep>) -> WorkflowSnapshot {
        WorkflowSnapshot {
            id: "wf-1".to_owned(),
            software_id: "sw-cad".to_owned(),
            name: "Draw Polyline".to_owned(),
            description: "Simple 2-step polyline flow".to_owned(),
            region_lock_json: sample_region_lock_json(),
            revision: 1,
            status: WorkflowStatus::Draft,
            steps,
            created_at: "1700000000000".to_owned(),
            updated_at: "1700000000000".to_owned(),
        }
    }

    fn _requires_solidified(wf: &Workflow<Solidified>) -> usize {
        wf.ordered_steps().len()
    }

    #[test]
    fn valid_linear_draft_solidifies_with_toposort_order() {
        // Intentionally insert step 2 before step 1 to verify deterministic topological sorting.
        let snapshot = sample_snapshot(vec![
            make_step(2, "Click canvas", r#"{"rx":220,"ry":180}"#),
            make_step(1, "Click Polyline", r#"{"rx":140,"ry":120}"#),
        ]);
        let draft = Workflow::<Draft>::from_snapshot(snapshot).expect("valid draft");
        let solidified = draft.solidify(&[]).expect("solidify valid DAG");

        assert_eq!(solidified.snapshot().status, WorkflowStatus::Solidified);
        assert_eq!(_requires_solidified(&solidified), 2);
        let order: Vec<u32> = solidified
            .ordered_steps()
            .iter()
            .map(|s| s.step_index)
            .collect();
        assert_eq!(order, vec![1, 2]);
    }

    #[test]
    fn petgraph_rejects_cycles_and_missing_dependency_references() {
        let cyclic = sample_snapshot(vec![
            make_step(1, "Step 1", r#"{"dependsOnStepIndices":[2]}"#),
            make_step(2, "Step 2", r#"{}"#),
        ]);
        let err = Workflow::<Draft>::from_snapshot(cyclic)
            .expect("draft wraps")
            .solidify(&[])
            .expect_err("back-edge 2 -> 1 must form a cycle with sequential 1 -> 2");
        assert!(matches!(err, HoneyError::WorkflowState(_)), "got {err:?}");

        let explicit_edge_cycle = sample_snapshot(vec![
            make_step(1, "Step 1", r#"{}"#),
            make_step(2, "Step 2", r#"{}"#),
        ]);
        let edge_err = Workflow::<Draft>::from_snapshot(explicit_edge_cycle)
            .expect("draft wraps")
            .solidify(&[(2, 1)])
            .expect_err("extra edge 2 -> 1 must fail toposort");
        assert!(matches!(edge_err, HoneyError::WorkflowState(_)));

        let dangling = sample_snapshot(vec![make_step(
            1,
            "Step 1",
            r#"{"dependsOnStepIndices":[99]}"#,
        )]);
        let missing_err = Workflow::<Draft>::from_snapshot(dangling)
            .expect("draft wraps")
            .solidify(&[])
            .expect_err("dangling dependency must fail");
        assert!(matches!(missing_err, HoneyError::WorkflowState(_)));
    }

    #[test]
    fn rejects_empty_steps_duplicate_indices_and_invalid_region_lock() {
        let empty = Workflow::<Draft>::from_snapshot(sample_snapshot(Vec::new()))
            .expect("draft wraps")
            .solidify(&[])
            .expect_err("empty workflow cannot solidify");
        assert!(matches!(empty, HoneyError::WorkflowState(_)));

        let dup = sample_snapshot(vec![make_step(1, "A", r#"{}"#), make_step(1, "B", r#"{}"#)]);
        let dup_err = Workflow::<Draft>::from_snapshot(dup)
            .expect("draft wraps")
            .solidify(&[])
            .expect_err("duplicate step_index must fail");
        assert!(matches!(dup_err, HoneyError::WorkflowState(_)));

        let mut bad_lock = sample_snapshot(vec![make_step(1, "A", r#"{}"#)]);
        bad_lock.region_lock_json = "not json".to_owned();
        let lock_err =
            Workflow::<Draft>::from_snapshot(bad_lock).expect_err("invalid lock must fail");
        assert!(matches!(lock_err, HoneyError::WorkflowState(_)));
    }
}
