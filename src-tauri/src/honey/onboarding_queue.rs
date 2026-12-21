//! Serial, durable onboarding. Only lifecycle controls cross the IPC boundary.
use super::{
    db::HoneyDb,
    error::{Clock, HoneyError, HoneyResult},
    software_bundle,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::{collections::HashSet, path::Path, sync::Arc};

#[derive(Debug, Clone, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct OnboardingQueueItem {
    pub id: String,
    pub software_id: String,
    pub queue_order: i64,
    pub generation: i64,
    pub queue_status: String,
    pub current_step: i64,
    pub step1_state: String,
    pub step2_state: String,
    pub step3_state: String,
    pub step4_state: String,
    pub step5_state: String,
    pub version_discrepancy_json: Option<String>,
    pub started_at_ms: Option<i64>,
    pub completed_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

#[derive(Debug, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct OnboardingQueueOverview {
    pub items: Vec<OnboardingQueueItem>,
    pub research: Option<super::interface_probe::ResearchOverview>,
}

#[derive(Debug, Clone, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum QueueAction {
    Start,
    Pause,
    Resume,
    Abort,
    Rebuild,
    CancelCalibration,
    ReviewLedger,
    AdoptLocalManual {
        chunk_id: String,
        source_file: String,
        content: String,
    },
    ApproveLedger,
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<OnboardingQueueItem> {
    Ok(OnboardingQueueItem {
        id: r.get("id")?,
        software_id: r.get("software_id")?,
        queue_order: r.get("queue_order")?,
        generation: r.get("generation")?,
        queue_status: r.get("queue_status")?,
        current_step: r.get("current_step")?,
        step1_state: r.get("step1_state")?,
        step2_state: r.get("step2_state")?,
        step3_state: r.get("step3_state")?,
        step4_state: r.get("step4_state")?,
        step5_state: r.get("step5_state")?,
        version_discrepancy_json: r.get("version_discrepancy_json")?,
        started_at_ms: r.get("started_at_ms")?,
        completed_at_ms: r.get("completed_at_ms")?,
        updated_at_ms: r.get("updated_at_ms")?,
    })
}

fn item(conn: &Connection, id: &str) -> HoneyResult<OnboardingQueueItem> {
    conn.query_row("SELECT * FROM onboarding_queue WHERE id=?1", [id], row)
        .optional()?
        .ok_or_else(|| HoneyError::InvalidInput("unknown or obsolete onboarding task".into()))
}

#[derive(Clone)]
pub struct OnboardingQueue {
    db: HoneyDb,
    clock: Arc<dyn Clock>,
}

impl OnboardingQueue {
    pub(super) fn now(&self) -> i64 {
        self.clock.now_unix_ms()
    }

    pub fn new(db: HoneyDb, clock: Arc<dyn Clock>) -> Self {
        Self { db, clock }
    }

    pub(super) fn base(&self) -> HoneyResult<&Path> {
        self.db
            .db_path()
            .and_then(Path::parent)
            .ok_or_else(|| HoneyError::Database("persistent Honey database required".into()))
    }

    pub(super) fn write<T>(
        &self,
        op: impl FnOnce(&Transaction<'_>, i64) -> HoneyResult<T>,
    ) -> HoneyResult<T> {
        self.db.with_conn_sync(|conn| {
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let result = op(&tx, self.clock.now_unix_ms())?;
            tx.commit()?;
            Ok(result)
        })
    }

    pub fn overview(&self) -> HoneyResult<OnboardingQueueOverview> {
        self.db.with_conn_sync(|conn| {
            let mut stmt = conn.prepare("SELECT * FROM onboarding_queue ORDER BY queue_order")?;
            let items = stmt.query_map([], row)?.collect::<Result<Vec<_>, _>>()?;
            let research = items
                .iter()
                .find(|t| t.queue_status == "active" && t.current_step == 2)
                .map(|task| super::interface_probe::overview(conn, task))
                .transpose()?;
            Ok(OnboardingQueueOverview { items, research })
        })
    }

    /// Gate 1 has already been confirmed by the operator. Validate the whole selection first.
    pub fn enqueue(&self, ids: &[String]) -> HoneyResult<Vec<OnboardingQueueItem>> {
        self.enqueue_with_evidence(ids, &Default::default())
    }

    pub(super) fn enqueue_with_evidence(
        &self,
        ids: &[String],
        evidence: &super::software_scan::ScanEvidence,
    ) -> HoneyResult<Vec<OnboardingQueueItem>> {
        let base = self.base()?;
        let mut seen = HashSet::new();
        let ids: Vec<_> = ids.iter().filter(|s| seen.insert(s.as_str())).collect();
        if ids.is_empty() {
            return Err(HoneyError::InvalidInput("empty software selection".into()));
        }
        self.write(|tx, now| {
            let mut batch = Vec::with_capacity(ids.len());
            for id in ids {
                let (name, version, dir, exe): (String, String, Option<String>, Option<String>) = tx.query_row(
                    "SELECT display_name,version,install_dir,executable_path FROM software_assets WHERE id=?1",
                    [id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
                ).optional()?.ok_or_else(|| HoneyError::InvalidInput("unknown software".into()))?;
                let discrepancy = super::software_scan::install_key(dir.as_deref(), exe.as_deref())
                    .and_then(|key| evidence.get(&(name, version, key)));
                batch.push((id, discrepancy));
            }
            let mut tasks = Vec::with_capacity(batch.len());
            for (id, discrepancy) in batch {
                software_bundle::prepare(base, id)?;
                tx.execute(
                    "INSERT INTO onboarding_queue(id,software_id,queue_order,queue_status,updated_at_ms,version_discrepancy_json)
                     VALUES(?1,?2,(SELECT coalesce(max(queue_order),0)+1 FROM onboarding_queue),'queued',?3,?4)
                     ON CONFLICT(software_id) DO NOTHING",
                    (uuid::Uuid::new_v4().to_string(), id, now, discrepancy),
                )?;
                tasks.push(tx.query_row(
                    "SELECT * FROM onboarding_queue WHERE software_id=?1", [id], row,
                )?);
            }
            Ok(tasks)
        })
    }

    pub fn apply(&self, id: &str, action: QueueAction) -> HoneyResult<OnboardingQueueItem> {
        use QueueAction::*;
        match action {
            ReviewLedger => return super::script_repo::finish(self, id),
            ApproveLedger => return super::ledger_repo::approve(self, id),
            AdoptLocalManual {
                chunk_id,
                source_file,
                content,
            } => {
                return super::ledger_repo::adopt_local(
                    self,
                    id,
                    &chunk_id,
                    &source_file,
                    &content,
                );
            }
            _ => {}
        }
        self.write(|tx, now| {
            let task = item(tx, id)?;
            match (task.queue_status.as_str(), &action) {
                ("queued", Start) | ("paused", Resume) => {
                    let busy: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM onboarding_queue WHERE queue_status='active'
                         OR (?1 AND queue_status='queued' AND queue_order<?2))",
                        (matches!(action, Start), task.queue_order), |r| r.get(0),
                    )?;
                    if busy {
                        return Err(HoneyError::ChannelConflict(
                            "another onboarding task has priority".into(),
                        ));
                    }
                    software_bundle::prepare(self.base()?, &task.software_id)?;
                    tx.execute(
                        "UPDATE onboarding_queue SET queue_status='active',
                         started_at_ms=coalesce(started_at_ms,?2),updated_at_ms=?2 WHERE id=?1",
                        (id, now),
                    )?;
                }
                ("active", CancelCalibration) if task.current_step == 3 => {
                    tx.execute("UPDATE onboarding_queue SET step3_state='awaiting_launch_confirm',updated_at_ms=?2 WHERE id=?1",(id,now))?;
                }
                ("active", Pause) | ("active" | "paused" | "queued", Abort) => {
                    let next = if matches!(action, Pause) { "paused" } else { "aborted" };
                    tx.execute(
                        "UPDATE onboarding_queue SET queue_status=?2,updated_at_ms=?3 WHERE id=?1",
                        (id, next, now),
                    )?;
                }
                ("completed" | "aborted", Rebuild) => {
                    // Preserve the evidence files, but a previous task cannot grant execution rights.
                    for reset in [
                        "UPDATE interface_probes SET human_approved_probe=0,approved_command_sha256=NULL,
                         verification_status='untested',adoption_status='rejected',updated_at_ms=?2 WHERE software_id=?1",
                        "UPDATE community_scripts SET direct_exec_authorized=0,pinned_sha256=NULL,
                         reviewed_by_human_at_ms=NULL,adoption_status='rejected',updated_at_ms=?2 WHERE software_id=?1",
                        "UPDATE capability_scripts SET verification_state='unverified',updated_at_ms=?2 WHERE software_id=?1",
                    ] {
                        tx.execute(reset, (&task.software_id, now))?;
                    }
                    let new_id = uuid::Uuid::new_v4().to_string();
                    tx.execute(
                        "UPDATE onboarding_queue SET id=?2,generation=generation+1,queue_status='queued',
                         queue_order=(SELECT max(queue_order)+1 FROM onboarding_queue),current_step=2,
                         step2_state='pending',step3_state='pending',step4_state='pending',step5_state='pending',
                         started_at_ms=NULL,completed_at_ms=NULL,version_discrepancy_json=NULL,updated_at_ms=?3 WHERE id=?1",
                        (id, &new_id, now),
                    )?;
                    return item(tx, &new_id);
                }
                _ => return Err(HoneyError::WorkflowState("illegal onboarding transition".into())),
            }
            item(tx, id)
        })
    }

    /// Called once by the single-instance desktop owner, never on a CLI/reader open.
    pub fn recover(&self) -> HoneyResult<()> {
        let base = self.base()?;
        self.write(|tx, now| {
            tx.execute(
                "UPDATE onboarding_queue SET queue_status='paused',updated_at_ms=?1,
                step2_state=CASE WHEN current_step=2 THEN 'pending' ELSE step2_state END,
                step3_state=CASE WHEN current_step=3 THEN 'pending' ELSE step3_state END,
                step4_state=CASE WHEN current_step=4 THEN 'pending' ELSE step4_state END,
                step5_state='pending' WHERE queue_status='active'",
                [now],
            )?;
            Ok(())
        })?;
        self.db
            .with_conn_sync(|conn| software_bundle::retry_cleanup(conn, base))
    }

    pub fn export(&self, id: &str, dest: &Path) -> HoneyResult<std::path::PathBuf> {
        let base = self.base()?;
        self.db
            .with_conn_sync(|conn| software_bundle::export(conn, base, id, dest))
    }
}

// Each backend step receives its predecessor only after checking the durable cursor.
// Its transaction must persist and verify the gate evidence before returning the next state.
pub struct OnboardingStep<S> {
    task: OnboardingQueueItem,
    state: std::marker::PhantomData<S>,
}

pub struct S1Scanned;
pub struct S2Researched;
pub struct S3Calibrated;
pub struct S4Solidified;
pub struct S5LedgerApproved;

pub enum ActiveStep {
    Research(OnboardingStep<S1Scanned>),
    Calibrate(OnboardingStep<S2Researched>),
    Solidify(OnboardingStep<S3Calibrated>),
    Review(OnboardingStep<S4Solidified>),
}

#[derive(Clone, Copy)]
pub enum Checkpoint {
    ResearchStarted,
    AwaitAdoption,
    AwaitLaunch,
    AwaitReview,
    Traversing,
    AwaitCalibration,
}

impl<S> OnboardingStep<S> {
    fn restore(task: OnboardingQueueItem) -> Self {
        Self {
            task,
            state: std::marker::PhantomData,
        }
    }
    pub fn task(&self) -> &OnboardingQueueItem {
        &self.task
    }
}

impl OnboardingQueue {
    /// Restore a typed cursor after restart without trusting a caller's claimed step.
    pub fn cursor(&self, id: &str) -> HoneyResult<ActiveStep> {
        let task = self.db.with_conn_sync(|c| item(c, id))?;
        if task.queue_status != "active" {
            return Err(HoneyError::WorkflowState(
                "expected active onboarding".into(),
            ));
        }
        match task.current_step {
            2 => Ok(ActiveStep::Research(OnboardingStep::restore(task))),
            3 => Ok(ActiveStep::Calibrate(OnboardingStep::restore(task))),
            4 => Ok(ActiveStep::Solidify(OnboardingStep::restore(task))),
            5 => Ok(ActiveStep::Review(OnboardingStep::restore(task))),
            _ => Err(HoneyError::WorkflowState(
                "invalid onboarding cursor".into(),
            )),
        }
    }

    /// Only phase workers call this. The verifier records any required confirmation
    /// or other evidence inside the same transaction as the checkpoint.
    pub fn checkpoint(
        &self,
        id: &str,
        next: Checkpoint,
        verify: impl FnOnce(&Transaction<'_>, &OnboardingQueueItem) -> HoneyResult<()>,
    ) -> HoneyResult<()> {
        let (step, column, from, to) = match next {
            Checkpoint::ResearchStarted => (2, "step2_state", "pending", "running"),
            Checkpoint::AwaitAdoption => (2, "step2_state", "running", "awaiting_adoption"),
            Checkpoint::AwaitLaunch => (3, "step3_state", "pending", "awaiting_launch_confirm"),
            Checkpoint::AwaitReview => (
                3,
                "step3_state",
                "awaiting_launch_confirm",
                "awaiting_review",
            ),
            Checkpoint::Traversing => (4, "step4_state", "pending", "traversing"),
            Checkpoint::AwaitCalibration => (5, "step5_state", "pending", "awaiting_calibration"),
        };
        self.write(|tx, now| {
            let task = item(tx, id)?;
            let changed = tx.execute(
                &format!(
                    "UPDATE onboarding_queue SET {column}=?2,updated_at_ms=?3
                WHERE id=?1 AND queue_status='active' AND current_step=?4 AND {column}=?5"
                ),
                (id, to, now, step, from),
            )?;
            if changed != 1 {
                return Err(HoneyError::WorkflowState(
                    "illegal onboarding checkpoint".into(),
                ));
            }
            verify(tx, &task)
        })
    }

    // No user-supplied step number, SQL or approval flag. The step-specific handler
    // verifies the current task's evidence on this same connection, or rolls back.
    fn transition<S, N>(
        &self,
        step: OnboardingStep<S>,
        expected: &str,
        sql: &str,
        verify: impl FnOnce(&Transaction<'_>, &OnboardingQueueItem) -> HoneyResult<()>,
    ) -> HoneyResult<OnboardingStep<N>> {
        self.write(|tx, now| {
            let current = item(tx, &step.task.id)?;
            if current.queue_status != "active" || current.current_step != step.task.current_step {
                return Err(HoneyError::WorkflowState("stale onboarding step".into()));
            }
            let checkpoint = match current.current_step {
                2 => &current.step2_state,
                3 => &current.step3_state,
                4 => &current.step4_state,
                5 => &current.step5_state,
                _ => {
                    return Err(HoneyError::WorkflowState(
                        "invalid onboarding cursor".into(),
                    ))
                }
            };
            if checkpoint != expected {
                return Err(HoneyError::WorkflowState(
                    "missing onboarding checkpoint".into(),
                ));
            }
            verify(tx, &current)?;
            let changed = tx.execute(sql, (&current.id, now))?;
            if changed != 1 {
                return Err(HoneyError::WorkflowState(
                    "missing onboarding checkpoint".into(),
                ));
            }
            Ok(OnboardingStep {
                task: item(tx, &current.id)?,
                state: std::marker::PhantomData,
            })
        })
    }

    pub fn researched(
        &self,
        step: OnboardingStep<S1Scanned>,
        verify: impl FnOnce(&Transaction<'_>, &OnboardingQueueItem) -> HoneyResult<()>,
    ) -> HoneyResult<OnboardingStep<S2Researched>> {
        self.transition(step,"awaiting_adoption","UPDATE onboarding_queue SET step2_state='approved',current_step=3,updated_at_ms=?2
            WHERE id=?1 AND queue_status='active' AND current_step=2 AND step2_state='awaiting_adoption'
            AND NOT EXISTS(SELECT 1 FROM interface_probes p WHERE p.software_id=onboarding_queue.software_id AND p.adoption_status='pending')
            AND NOT EXISTS(SELECT 1 FROM community_scripts s WHERE s.software_id=onboarding_queue.software_id AND s.adoption_status='pending')",verify)
    }

    pub fn calibrated(
        &self,
        step: OnboardingStep<S2Researched>,
        verify: impl FnOnce(&Transaction<'_>, &OnboardingQueueItem) -> HoneyResult<()>,
    ) -> HoneyResult<OnboardingStep<S3Calibrated>> {
        self.transition(step,"awaiting_review","UPDATE onboarding_queue SET step3_state='approved',current_step=4,updated_at_ms=?2
            WHERE id=?1 AND queue_status='active' AND current_step=3 AND step3_state='awaiting_review'
            AND EXISTS(SELECT 1 FROM window_structures w WHERE w.software_id=onboarding_queue.software_id AND w.launch_confirmed=1 AND w.reviewed_at_ms IS NOT NULL)",verify)
    }

    pub fn solidified(
        &self,
        step: OnboardingStep<S3Calibrated>,
        verify: impl FnOnce(&Transaction<'_>, &OnboardingQueueItem) -> HoneyResult<()>,
    ) -> HoneyResult<OnboardingStep<S4Solidified>> {
        self.transition(
            step,
            "traversing",
            "UPDATE onboarding_queue SET step4_state='completed',current_step=5,updated_at_ms=?2
            WHERE id=?1 AND queue_status='active' AND current_step=4 AND step4_state='traversing'",
            verify,
        )
    }

    pub fn approved(
        &self,
        step: OnboardingStep<S4Solidified>,
        verify: impl FnOnce(&Transaction<'_>, &OnboardingQueueItem) -> HoneyResult<()>,
    ) -> HoneyResult<OnboardingStep<S5LedgerApproved>> {
        self.transition(step,"awaiting_calibration","UPDATE onboarding_queue SET step5_state='approved',queue_status='completed',completed_at_ms=?2,updated_at_ms=?2
            WHERE id=?1 AND queue_status='active' AND current_step=5 AND step5_state='awaiting_calibration'
            AND NOT EXISTS(SELECT 1 FROM capability_ledger_entries l WHERE l.software_id=onboarding_queue.software_id AND l.review_status<>'verified')",verify)
    }
}

#[cfg(test)]
#[path = "onboarding_tests.rs"]
mod tests;
