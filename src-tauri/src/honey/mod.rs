#![deny(clippy::unwrap_used)]

pub mod adapters;
pub mod asset_repo;
pub mod community_audit;
pub mod cua_gateway;
mod engines;
pub mod input_arbiter;
pub mod interface_probe;
mod router;
pub mod ui_structure;
use engines::{EngineInfo, Engines};
pub mod db;
pub mod doc_fetch;
pub mod doc_parser;
pub mod doc_scanner;
pub mod ecosystem_bridge;
pub mod embedder;
pub mod error;
pub mod harness;
pub mod hybrid_search;
pub mod ledger_repo;
pub mod onboarding_queue;
pub mod region;
pub mod region_picker;
pub mod replay_engine;
pub mod script_dispatcher;
pub mod script_repo;
pub mod sidecar;
mod software_bundle;
pub mod tree_traverser;
use ledger_repo::{AnnotateLedgerInput, CapabilityLedgerEntry, LedgerExportFormat, LedgerFilter};
use script_dispatcher::ScriptDispatchResult;
use script_repo::{CapabilityScript, SolidifyScriptInput};
use tree_traverser::{SafeTraversalInput, TraversalSummary};
pub mod software_scan;
pub mod stdio_shell;
pub mod uia_crawler;
pub mod workflow_graph;
pub mod workflow_repo;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use specta_typescript::{BigIntExportBehavior, Typescript};
use tauri_specta::{collect_commands, Builder};

use adapters::{AdapterConfig, AdapterHealthReport, AdapterRegistry, AdaptersPolicySummary};
use asset_repo::{
    AssetRepo, CapabilityNodeInput, CapabilitySearchHit, CoverageStats, InitStatus,
    RegisterSoftwareInput, SoftwareAsset, UpsertTreeStats,
};
use community_audit::{CommunityScript, CommunityScriptInput, ScriptAdoptionDecision};
use cua_gateway::CuaGateway;
use db::HoneyDb;
use doc_fetch::{fetch_web_doc_via_adapter, AdapterWebFetcher, WebDocFetchInput, WebFetchPort};
use doc_scanner::{scan_local_docs, secondary_doc_roots_for_asset, LocalDocEntry};
use ecosystem_bridge::{
    invoke_ecosystem_bridge, ChannelCoordinator, CircuitBreaker, EcosystemBridgePort,
    EcosystemBridgeReceipt, EcosystemBridgeRequest, ModalCheckPort, ProcessEcosystemBridgeExecutor,
    Win32ModalCheck,
};
use embedder::{Embedder, FastEmbedder};
use error::{Clock, HoneyError, HoneyResult};
use harness::{
    compute_action_digest, execute_guarded_action_with_ports, verify_bound_approval_for_action,
    BoundApproval, BoundApprovalLedger, GuardedActionReceipt, GuardedActionRequest,
    ImpulseConsentGrant, ImpulseConsentStore, Locked, RegionSession,
};
use hybrid_search::{ingest_local_docs, search_doc_chunks, DocSearchHit, IngestDocsStats};
use interface_probe::{AdoptionDecision, InterfaceProbe, LiveProbeDraftInput};
use onboarding_queue::{OnboardingQueueItem, OnboardingQueueOverview, QueueAction};
use region::{
    ActiveRegionLock, LogicalSelectionRect, ScreenRect, UiaElementSummary, WindowInspectorPort,
    WindowSnapshot,
};
use region_picker::{
    close_region_picker_overlay_only, close_region_picker_window, compute_region_lock,
    inspect_region_uia_via_gateway, open_region_picker_window, platform as region_platform,
    resolve_external_target_window, resolve_logical_selection_for_app,
    restore_main_window_after_confirm, REGION_LOCK_EVENT_NAME,
};
use replay_engine::{
    execute_solidified_workflow, ReplayEventKind, ReplayEventSink, ReplayManager, ReplayOptions,
    ReplayProgressEvent, ReplayResumeDecision, ReplayRunId, ReplayRuntimeContext,
    TauriReplayEventSink,
};
use sidecar::{SidecarHealthReport, SidecarManager, SidecarResolveInput};
use software_scan::{
    scan_installed_software, CrossScanJobs, CrossScanOptions, CuaGatewayAppDiscovery,
    InstalledSoftwareCandidate, ScanJobId,
};
use ui_structure::{
    LaunchConfirmation, SaveCalibratedRegionsInput, WindowStructure, WindowStructureDetail,
    WindowStructureProposal,
};
use uia_crawler::{crawl_window_capabilities, CrawlUiaSummary, CuaUiaTreeFetcher};
use workflow_graph::{Solidified, Workflow, WorkflowSnapshot, WorkflowStep, WorkflowSummary};
use workflow_repo::{
    AuditEventRecord, CreateWorkflowInput, ReplayRunDetail, ReplayRunRecord,
    ReplayStepJournalEntry, WorkflowRepo, WorkflowStepInput, WorkflowStepPatch,
};

/// Runtime summary returned to verify the Honey backend foundation and IPC bindings.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct HoneyFoundationInfo {
    pub product_name: String,
    pub data_dir: String,
    pub unix_ms: i64,
}

/// Decoupled application state for all Honey automation modules.
#[derive(Clone)]
pub struct HoneyState {
    data_dir: PathBuf,
    clock: Arc<dyn Clock>,
    db: HoneyDb,
    sidecar: SidecarManager,
    adapters: AdapterRegistry,
    assets: AssetRepo,
    embedder: Arc<dyn Embedder>,
    web_fetcher: Arc<dyn WebFetchPort>,
    active_region: Arc<Mutex<Option<RegionSession<Locked>>>>,
    consent_store: ImpulseConsentStore,
    approval_ledger: BoundApprovalLedger,
    engines: Arc<Engines>,
    cua_session_id: String,
    window_inspector: Arc<dyn WindowInspectorPort>,
    channel_coordinator: ChannelCoordinator,
    circuit_breaker: CircuitBreaker,
    modal_checker: Arc<dyn ModalCheckPort>,
    bridge_executor: Arc<dyn EcosystemBridgePort>,
    workflows: WorkflowRepo,
    replay: ReplayManager,
    cross_scans: CrossScanJobs,
    review: Arc<Mutex<Option<ui_structure::Review>>>,
}

impl HoneyState {
    pub fn onboarding(&self) -> onboarding_queue::OnboardingQueue {
        onboarding_queue::OnboardingQueue::new(self.db.clone(), Arc::clone(&self.clock))
    }

    /// Opens persistent Honey state anchored at the isolated app-data directory.
    ///
    /// Operational DB/captures/doc cache live under `<app_data_dir>/honey/`,
    /// while `adapters.toml` lives at `<app_data_dir>/adapters.toml`.
    pub fn open(
        app_data_dir: PathBuf,
        clock: Arc<dyn Clock>,
        resource_dir: Option<PathBuf>,
    ) -> HoneyResult<Self> {
        let honey_dir = app_data_dir.join("honey");
        let db = HoneyDb::open(&honey_dir, clock.as_ref())?;
        let adapters = AdapterRegistry::load_or_init(&app_data_dir)?;
        let sidecar = SidecarManager::from_app_paths(resource_dir.clone());
        let assets = AssetRepo::new(db.clone(), Arc::clone(&clock));
        let embedder = FastEmbedder::arc(&honey_dir);
        let web_fetcher = AdapterWebFetcher::arc();
        let workflows = WorkflowRepo::new(db.clone(), Arc::clone(&clock));
        let circuit_breaker = CircuitBreaker::with_clock(Arc::clone(&clock));
        let replay = ReplayManager::new();
        Ok(Self {
            engines: Engines::new(resource_dir.clone(), honey_dir.clone(), sidecar.clone()),
            data_dir: honey_dir,
            clock,
            db,
            sidecar,
            adapters,
            assets,
            embedder,
            web_fetcher,
            active_region: Arc::new(Mutex::new(None)),
            consent_store: ImpulseConsentStore::new(),
            approval_ledger: BoundApprovalLedger::new(),

            cua_session_id: format!("honey-{}", uuid::Uuid::new_v4()),
            window_inspector: region_platform::Win32WindowInspector::arc(),
            channel_coordinator: ChannelCoordinator::new(),
            circuit_breaker,
            modal_checker: Win32ModalCheck::arc(),
            bridge_executor: ProcessEcosystemBridgeExecutor::with_resource_dir(resource_dir),
            workflows,
            replay,
            cross_scans: CrossScanJobs::default(),
            review: Default::default(),
        })
    }

    /// Creates Honey state backed by an isolated in-memory database and temp adapters registry.
    pub fn in_memory(app_data_dir: PathBuf, clock: Arc<dyn Clock>) -> HoneyResult<Self> {
        let honey_dir = app_data_dir.join("honey");
        let db = HoneyDb::open_in_memory(clock.as_ref())?;
        let adapters = AdapterRegistry::load_or_init(&app_data_dir)?;
        let resource_dir: Option<PathBuf> = None;
        let sidecar = SidecarManager::new(SidecarResolveInput::default());
        let assets = AssetRepo::new(db.clone(), Arc::clone(&clock));
        let embedder = FastEmbedder::arc(&honey_dir);
        let web_fetcher = AdapterWebFetcher::arc();
        let workflows = WorkflowRepo::new(db.clone(), Arc::clone(&clock));
        let circuit_breaker = CircuitBreaker::with_clock(Arc::clone(&clock));
        let replay = ReplayManager::new();
        Ok(Self {
            engines: Engines::new(resource_dir, honey_dir.clone(), sidecar.clone()),
            data_dir: honey_dir,
            clock,
            db,
            sidecar,
            adapters,
            assets,
            embedder,
            web_fetcher,
            active_region: Arc::new(Mutex::new(None)),
            consent_store: ImpulseConsentStore::new(),
            approval_ledger: BoundApprovalLedger::new(),

            cua_session_id: format!("honey-{}", uuid::Uuid::new_v4()),
            window_inspector: region_platform::Win32WindowInspector::arc(),
            channel_coordinator: ChannelCoordinator::new(),
            circuit_breaker,
            modal_checker: Win32ModalCheck::arc(),
            bridge_executor: ProcessEcosystemBridgeExecutor::arc(),
            workflows,
            replay,
            cross_scans: CrossScanJobs::default(),
            review: Default::default(),
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn clock(&self) -> &dyn Clock {
        self.clock.as_ref()
    }

    pub fn db(&self) -> &HoneyDb {
        &self.db
    }

    pub fn sidecar(&self) -> &SidecarManager {
        &self.sidecar
    }

    pub fn adapters(&self) -> &AdapterRegistry {
        &self.adapters
    }

    pub fn assets(&self) -> &AssetRepo {
        &self.assets
    }

    pub fn embedder(&self) -> &Arc<dyn Embedder> {
        &self.embedder
    }

    pub fn web_fetcher(&self) -> &Arc<dyn WebFetchPort> {
        &self.web_fetcher
    }

    pub fn cua_session_id(&self) -> &str {
        &self.cua_session_id
    }

    pub fn window_inspector(&self) -> &Arc<dyn WindowInspectorPort> {
        &self.window_inspector
    }

    pub fn active_region_slot(&self) -> &Arc<Mutex<Option<RegionSession<Locked>>>> {
        &self.active_region
    }

    pub fn consent_store(&self) -> &ImpulseConsentStore {
        &self.consent_store
    }

    pub fn active_region_lock(&self) -> HoneyResult<Option<ActiveRegionLock>> {
        let guard = self.active_region.lock().map_err(|err| {
            HoneyError::Internal(format!("active region lock mutex poisoned: {err}"))
        })?;
        Ok(guard.as_ref().map(|session| session.lock_ref().clone()))
    }

    pub fn confirm_region_lock_with_window(
        &self,
        rect: ScreenRect,
        window: &WindowSnapshot,
    ) -> HoneyResult<ActiveRegionLock> {
        let lock = compute_region_lock(rect, window, self.clock())?;
        let session = RegionSession::new().lock(lock.clone())?;
        let mut guard = self.active_region.lock().map_err(|err| {
            HoneyError::Internal(format!("active region lock mutex poisoned: {err}"))
        })?;
        *guard = Some(session);
        Ok(lock)
    }

    pub fn clear_region_lock(&self) -> HoneyResult<()> {
        let mut guard = self.active_region.lock().map_err(|err| {
            HoneyError::Internal(format!("active region lock mutex poisoned: {err}"))
        })?;
        *guard = None;
        Ok(())
    }

    pub fn update_active_region_snapshot_path(
        &self,
        lock_id: &str,
        snapshot_path: Option<String>,
    ) -> HoneyResult<ActiveRegionLock> {
        let mut guard = self.active_region.lock().map_err(|err| {
            HoneyError::Internal(format!("active region lock mutex poisoned: {err}"))
        })?;
        let session = guard.as_mut().ok_or_else(|| {
            HoneyError::OutOfRegion("no active region lock is currently bound".to_owned())
        })?;
        if session.lock_ref().lock_id != lock_id {
            return Err(HoneyError::InvalidInput(format!(
                "lock_id `{lock_id}` does not match active region lock"
            )));
        }
        session.set_snapshot_file_path(snapshot_path);
        Ok(session.lock_ref().clone())
    }

    /// Re-anchors the active region lock against the live window and captures a cropped PNG snapshot.
    pub fn capture_active_region_snapshot(&self) -> HoneyResult<ActiveRegionLock> {
        let (lock, live_win) = {
            let mut guard = self.active_region.lock().map_err(|err| {
                HoneyError::Internal(format!("active region lock mutex poisoned: {err}"))
            })?;
            let session = guard.as_mut().ok_or_else(|| {
                HoneyError::OutOfRegion("no active region lock is currently bound".to_owned())
            })?;
            let win = session.reanchor_and_validate_window(self.window_inspector().as_ref())?;
            (session.lock_ref().clone(), win)
        };

        let gateway = self.ensure_cua_gateway()?;
        let pack = gateway.capture_region_observation(
            self.cua_session_id(),
            live_win.pid,
            live_win.hwnd,
            live_win.bounds.to_crop_region(),
            lock.allowed_rect.to_crop_region(),
            "lock",
        );
        match pack {
            Ok(obs) => self.update_active_region_snapshot_path(&lock.lock_id, Some(obs.file_path)),
            Err(err) => {
                if matches!(err, HoneyError::SidecarUnavailable(_)) {
                    self.reset_cua_gateway();
                }
                Err(err)
            }
        }
    }

    pub fn ensure_cua_gateway(&self) -> HoneyResult<CuaGateway> {
        let captures_dir = self.data_dir.join("captures");
        Ok(CuaGateway::new(
            Arc::new(router::Router::new(
                self.engines.clone(),
                captures_dir.clone(),
            )),
            captures_dir,
            self.clock.clone(),
        ))
    }

    // Workers are evicted individually by Engines::request.
    pub fn reset_cua_gateway(&self) {}

    pub fn channel_coordinator(&self) -> &ChannelCoordinator {
        &self.channel_coordinator
    }

    pub fn circuit_breaker(&self) -> &CircuitBreaker {
        &self.circuit_breaker
    }

    pub fn modal_checker(&self) -> &Arc<dyn ModalCheckPort> {
        &self.modal_checker
    }

    pub fn bridge_executor(&self) -> &Arc<dyn EcosystemBridgePort> {
        &self.bridge_executor
    }

    pub fn workflows(&self) -> &WorkflowRepo {
        &self.workflows
    }

    pub fn replay(&self) -> &ReplayManager {
        &self.replay
    }

    pub fn approval_ledger(&self) -> &BoundApprovalLedger {
        &self.approval_ledger
    }

    pub fn foundation_info(&self) -> HoneyFoundationInfo {
        HoneyFoundationInfo {
            product_name: "Honey".to_owned(),
            data_dir: self.data_dir.to_string_lossy().into_owned(),
            unix_ms: self.clock.now_unix_ms(),
        }
    }
}

/// Returns Honey foundation metadata and current injected clock timestamp.
#[tauri::command]
#[specta::specta]
pub fn honey_foundation_info(
    state: tauri::State<'_, HoneyState>,
) -> HoneyResult<HoneyFoundationInfo> {
    Ok(state.foundation_info())
}

/// Resolves `cua-driver` without searching `PATH` and probes version + `CONTRACT_VERSION`.
#[tauri::command]
#[specta::specta]
pub async fn honey_sidecar_health(
    state: tauri::State<'_, HoneyState>,
) -> HoneyResult<SidecarHealthReport> {
    let sidecar = state.sidecar().clone();
    tokio::task::spawn_blocking(move || sidecar.probe_health())
        .await
        .map_err(|err| HoneyError::Internal(format!("sidecar health worker failed: {err}")))?
}

/// Lists Tier-1 locked domains and Tier-2 adapter configs loaded from `adapters.toml`.
#[tauri::command]
#[specta::specta]
pub fn honey_list_adapters(
    state: tauri::State<'_, HoneyState>,
) -> HoneyResult<AdaptersPolicySummary> {
    state.adapters().list_adapters()
}

/// Probes availability of an individual configured Tier-2 adapter executable.
#[tauri::command]
#[specta::specta]
pub fn honey_check_adapter_health(
    state: tauri::State<'_, HoneyState>,
    adapter_id: String,
) -> HoneyResult<AdapterHealthReport> {
    state.adapters().check_adapter_health(&adapter_id)
}

/// Validates Harness policy invariants and updates an adapter entry in `adapters.toml`.
#[tauri::command]
#[specta::specta]
pub fn honey_update_adapter_config(
    state: tauri::State<'_, HoneyState>,
    config: AdapterConfig,
) -> HoneyResult<AdaptersPolicySummary> {
    state.adapters().update_adapter_config(config)
}

// The region picker shares the desktop capability but must never approve onboarding.
fn require_main(label: &str) -> HoneyResult<()> {
    if label != "main" {
        return Err(HoneyError::ConsentRequired("main window required".into()));
    }
    Ok(())
}

async fn onboarding_io<T: Send + 'static>(
    operation: impl FnOnce() -> HoneyResult<T> + Send + 'static,
) -> HoneyResult<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|err| HoneyError::Internal(format!("onboarding worker failed: {err}")))?
}

/// Confirm the selected software IDs as one atomic Gate 1 batch.
#[tauri::command]
#[specta::specta]
pub async fn honey_enqueue_onboarding_software(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    software_ids: Vec<String>,
) -> HoneyResult<Vec<OnboardingQueueItem>> {
    require_main(window.label())?;
    let queue = state.onboarding();
    let scans = state.cross_scans.clone();
    onboarding_io(move || queue.enqueue_with_evidence(&software_ids, &scans.evidence()?)).await
}

/// Read the durable queue in FIFO order without claiming any work.
#[tauri::command]
#[specta::specta]
pub async fn honey_get_onboarding_state(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
) -> HoneyResult<OnboardingQueueOverview> {
    require_main(window.label())?;
    let queue = state.onboarding();
    onboarding_io(move || queue.overview()).await
}

/// Apply a lifecycle action to this task generation, never a stage transition.
#[tauri::command]
#[specta::specta]
pub async fn honey_advance_or_pause_onboarding(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    task_id: String,
    action: QueueAction,
) -> HoneyResult<OnboardingQueueItem> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || ui_structure::apply(&honey, &task_id, action)).await
}

/// Discover static interfaces without executing the target.
#[tauri::command]
#[specta::specta]
pub async fn honey_run_builtin_interface_probes(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    software_id: String,
) -> HoneyResult<Vec<InterfaceProbe>> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || interface_probe::builtin(&honey, &software_id)).await
}

/// Prepare a task-bound read-only probe for human review.
#[tauri::command]
#[specta::specta]
pub async fn honey_submit_live_probe_draft(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    input: LiveProbeDraftInput,
) -> HoneyResult<InterfaceProbe> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || interface_probe::submit(&honey, input)).await
}

/// Approve and run one unchanged read-only query.
#[tauri::command]
#[specta::specta]
pub async fn honey_execute_approved_live_probe(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    probe_id: String,
    approved_command_sha256: String,
) -> HoneyResult<InterfaceProbe> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || interface_probe::execute(&honey, &probe_id, &approved_command_sha256))
        .await
}

/// Record the operator's adoption decision for a probe.
#[tauri::command]
#[specta::specta]
pub async fn honey_decide_interface_adoption(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    probe_id: String,
    decision: AdoptionDecision,
    note: Option<String>,
) -> HoneyResult<InterfaceProbe> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || interface_probe::decide(&honey.onboarding(), &probe_id, decision, note))
        .await
}

/// Snapshot and statically audit community source.
#[tauri::command]
#[specta::specta]
pub async fn honey_register_community_script(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    input: CommunityScriptInput,
) -> HoneyResult<CommunityScript> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || community_audit::register(&honey.onboarding(), input)).await
}

/// Record script adoption and optional separate hash pin authorization.
#[tauri::command]
#[specta::specta]
pub async fn honey_decide_community_script_adoption(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    script_id: String,
    decision: ScriptAdoptionDecision,
    direct_exec_confirm: bool,
) -> HoneyResult<CommunityScript> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || {
        community_audit::decide(
            &honey.onboarding(),
            &script_id,
            decision,
            direct_exec_confirm,
        )
    })
    .await
}

/// Confirm manual launch instructions independently of probe approval.
#[tauri::command]
#[specta::specta]
pub async fn honey_confirm_launch_instruction(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    software_id: String,
    window_key: String,
    instruction: String,
) -> HoneyResult<LaunchConfirmation> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || ui_structure::confirm(&honey, &software_id, window_key, instruction))
        .await
}

/// Capture a temporary proposal for a confirmed window.
#[tauri::command]
#[specta::specta]
pub async fn honey_preregister_window_regions(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    software_id: String,
    hwnd: u64,
) -> HoneyResult<WindowStructureProposal> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || ui_structure::preregister(&honey, &software_id, hwnd)).await
}

/// Commit reviewed regions and their baseline and crop checksums.
#[tauri::command]
#[specta::specta]
pub async fn honey_save_calibrated_regions(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    input: SaveCalibratedRegionsInput,
) -> HoneyResult<WindowStructure> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || ui_structure::save(&honey, input)).await
}

/// Read calibrated windows belonging to one software account.
#[tauri::command]
#[specta::specta]
pub async fn honey_list_window_structures(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    software_id: String,
) -> HoneyResult<Vec<WindowStructureDetail>> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || ui_structure::list(&honey.onboarding(), &software_id)).await
}

#[tauri::command]
#[specta::specta]
pub async fn honey_traverse_and_index_tree(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    input: SafeTraversalInput,
) -> HoneyResult<TraversalSummary> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || tree_traverser::traverse(&honey, input)).await
}

#[tauri::command]
#[specta::specta]
pub async fn honey_solidify_capability_script(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    input: SolidifyScriptInput,
) -> HoneyResult<CapabilityScript> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || script_repo::solidify(&honey.onboarding(), input)).await
}

#[tauri::command]
#[specta::specta]
pub async fn honey_list_capability_scripts(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    software_id: String,
) -> HoneyResult<Vec<CapabilityScript>> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || script_repo::list(&honey.onboarding(), &software_id)).await
}

#[tauri::command]
#[specta::specta]
pub async fn honey_dispatch_capability_script(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    software_id: String,
    feature_path_or_intent: String,
    approval: Option<BoundApproval>,
) -> HoneyResult<ScriptDispatchResult> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || {
        script_dispatcher::dispatch(app, honey, &software_id, &feature_path_or_intent, approval)
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn honey_get_capability_ledger(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    software_id: String,
    filter: Option<LedgerFilter>,
) -> HoneyResult<Vec<CapabilityLedgerEntry>> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || ledger_repo::list(&honey.onboarding(), &software_id, filter)).await
}

#[tauri::command]
#[specta::specta]
pub async fn honey_annotate_ledger_entry(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    input: AnnotateLedgerInput,
) -> HoneyResult<CapabilityLedgerEntry> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || ledger_repo::annotate(&honey.onboarding(), input)).await
}

#[tauri::command]
#[specta::specta]
pub async fn honey_export_capability_ledger(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    software_id: String,
    format: LedgerExportFormat,
) -> HoneyResult<String> {
    require_main(window.label())?;
    let honey = state.inner().clone();
    onboarding_io(move || ledger_repo::export(&honey.onboarding(), &software_id, format)).await
}

/// Clear one confirmed inactive software account and its private files.
#[tauri::command]
#[specta::specta]
pub async fn honey_clear_software_bundle(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    software_id: String,
) -> HoneyResult<()> {
    require_main(window.label())?;
    let assets = state.assets().clone();
    onboarding_io(move || assets.delete_software(&software_id)).await
}

/// Export a single software account into a new directory outside Honey.
#[tauri::command]
#[specta::specta]
pub async fn honey_export_software_bundle(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    software_id: String,
    dest_dir: String,
) -> HoneyResult<String> {
    require_main(window.label())?;
    let queue = state.onboarding();
    onboarding_io(move || {
        let path = queue.export(&software_id, Path::new(&dest_dir))?;
        Ok(path.to_string_lossy().into_owned())
    })
    .await
}

/// Start authorized discovery and report batches on honey://cross-scan-progress.
#[tauri::command]
#[specta::specta]
pub async fn honey_start_cross_scan(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    opts: CrossScanOptions,
) -> HoneyResult<ScanJobId> {
    require_main(window.label())?;
    state.cross_scans.start(window, state.inner().clone(), opts)
}

/// Cooperatively stop only the specified discovery job.
#[tauri::command]
#[specta::specta]
pub fn honey_cancel_cross_scan(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, HoneyState>,
    job_id: String,
) -> HoneyResult<()> {
    require_main(window.label())?;
    state.cross_scans.cancel(&job_id)
}

/// Scans installed Windows desktop software only when explicit user consent is granted.
#[tauri::command]
#[specta::specta]
pub async fn honey_scan_installed_software(
    state: tauri::State<'_, HoneyState>,
    authorized: bool,
) -> HoneyResult<Vec<InstalledSoftwareCandidate>> {
    if !authorized {
        return Err(HoneyError::ConsentRequired(
            "explicit user authorization is required before scanning installed software".to_owned(),
        ));
    }
    let honey = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let gateway = honey.ensure_cua_gateway()?;
        let discovery = CuaGatewayAppDiscovery::new(&gateway);
        let res = scan_installed_software(authorized, &discovery);
        if matches!(res, Err(HoneyError::SidecarUnavailable(_))) {
            honey.reset_cua_gateway();
        }
        res
    })
    .await
    .map_err(|err| HoneyError::Internal(format!("software scan worker failed: {err}")))?
}

/// Crawls live UIA controls inside the active region lock's target window and upserts discovered nodes.
#[tauri::command]
#[specta::specta]
pub async fn honey_crawl_software_uia(
    state: tauri::State<'_, HoneyState>,
    software_id: String,
    lock_id: Option<String>,
) -> HoneyResult<CrawlUiaSummary> {
    let sid = software_id.trim().to_owned();
    if sid.is_empty() {
        return Err(HoneyError::InvalidInput(
            "softwareId must not be blank".to_owned(),
        ));
    }
    let honey = state.inner().clone();
    let sid_for_crawl = sid.clone();
    let crawl = tokio::task::spawn_blocking(move || {
        let _asset = honey.assets().get_software(&sid_for_crawl)?;
        let lock = {
            let mut guard = honey.active_region_slot().lock().map_err(|err| {
                HoneyError::Internal(format!("active region lock mutex poisoned: {err}"))
            })?;
            let session = guard.as_mut().ok_or_else(|| {
                HoneyError::OutOfRegion("no active region lock is currently bound".to_owned())
            })?;
            if let Some(expected_lock_id) = lock_id.as_deref() {
                let trimmed = expected_lock_id.trim();
                if trimmed.is_empty() || session.lock_ref().lock_id != trimmed {
                    return Err(HoneyError::InvalidInput(format!(
                        "lock_id `{expected_lock_id}` does not match active region lock"
                    )));
                }
            }
            session.reanchor_and_validate_window(honey.window_inspector().as_ref())?;
            session.lock_ref().clone()
        };

        let gateway = honey.ensure_cua_gateway()?;
        let fetcher = CuaUiaTreeFetcher::new(&gateway, honey.cua_session_id(), lock.target_pid);
        let res = crawl_window_capabilities(&fetcher, lock.target_hwnd);
        if matches!(res, Err(HoneyError::SidecarUnavailable(_))) {
            honey.reset_cua_gateway();
        }
        res
    })
    .await
    .map_err(|err| HoneyError::Internal(format!("crawl software UIA worker failed: {err}")))??;

    let discovered_count = u32::try_from(crawl.nodes.len()).unwrap_or(u32::MAX);
    let upserted_count = if crawl.nodes.is_empty() {
        0
    } else {
        state
            .assets()
            .upsert_capability_tree(Arc::clone(state.embedder()), &sid, crawl.nodes)
            .await?
            .upserted_count
    };

    Ok(CrawlUiaSummary {
        status: crawl.status,
        attempts: crawl.attempts,
        final_max_elements: crawl.final_max_elements,
        reason: crawl.reason,
        discovered_count,
        upserted_count,
    })
}

/// Registers or updates a target software version in `software_assets`.
#[tauri::command]
#[specta::specta]
pub async fn honey_register_software(
    state: tauri::State<'_, HoneyState>,
    input: RegisterSoftwareInput,
) -> HoneyResult<SoftwareAsset> {
    let assets = state.assets().clone();
    onboarding_io(move || assets.register_software(input)).await
}

/// Lists all registered target software assets and their onboarding readiness status.
#[tauri::command]
#[specta::specta]
pub async fn honey_list_software(
    state: tauri::State<'_, HoneyState>,
) -> HoneyResult<Vec<SoftwareAsset>> {
    let assets = state.assets().clone();
    onboarding_io(move || assets.list_software()).await
}

/// Marks a target software asset `ready` after `practiceDir` (`可实操目录`) has been locked.
#[tauri::command]
#[specta::specta]
pub fn honey_complete_software_init(
    state: tauri::State<'_, HoneyState>,
    software_id: String,
) -> HoneyResult<SoftwareAsset> {
    let asset = state.assets().get_software(&software_id)?;
    let has_practice_dir = asset
        .practice_dir
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if !has_practice_dir {
        return Err(HoneyError::ConsentRequired(
            "practiceDir (可实操目录) must be set before unlocking Honey modes".to_owned(),
        ));
    }
    state
        .assets()
        .set_init_status(&software_id, InitStatus::Ready)
}

/// Validates and stores the user-authorized `practiceDir` (`可实操目录`) for a software asset.
#[tauri::command]
#[specta::specta]
pub fn honey_set_practice_dir(
    state: tauri::State<'_, HoneyState>,
    software_id: String,
    dir_path: String,
) -> HoneyResult<SoftwareAsset> {
    state.assets().set_practice_dir(&software_id, &dir_path)
}

/// Discovers documentation files prioritizing the software's `install_dir` ahead of fallback folders.
#[tauri::command]
#[specta::specta]
pub async fn honey_scan_local_docs(
    state: tauri::State<'_, HoneyState>,
    software_id: String,
) -> HoneyResult<Vec<LocalDocEntry>> {
    let honey = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let asset = honey.assets().get_software(&software_id)?;
        let install_dir = asset.install_dir.as_deref().map(Path::new);
        let extra_roots = secondary_doc_roots_for_asset(&asset, honey.data_dir());
        scan_local_docs(install_dir, &extra_roots)
    })
    .await
    .map_err(|err| HoneyError::Internal(format!("scan local docs worker failed: {err}")))?
}

/// Parses, embeds, and indexes local documentation files for a registered software asset.
#[tauri::command]
#[specta::specta]
pub async fn honey_ingest_local_docs(
    state: tauri::State<'_, HoneyState>,
    software_id: String,
    file_paths: Vec<String>,
) -> HoneyResult<IngestDocsStats> {
    ingest_local_docs(
        state.db(),
        Arc::clone(state.embedder()),
        &software_id,
        &file_paths,
    )
    .await
}

/// Queries a software version's indexed docs via FTS5 BM25 + `sqlite-vec` KNN + RRF (`k = 60`).
#[tauri::command]
#[specta::specta]
pub async fn honey_search_doc_chunks(
    state: tauri::State<'_, HoneyState>,
    software_id: String,
    query: String,
    top_k: u32,
) -> HoneyResult<Vec<DocSearchHit>> {
    search_doc_chunks(
        state.db(),
        Arc::clone(state.embedder()),
        &software_id,
        &query,
        top_k,
    )
    .await
}

/// Fetches web documentation via a policy-guarded Tier-2 adapter and indexes extracted chunks.
#[tauri::command]
#[specta::specta]
pub async fn honey_fetch_web_doc_via_adapter(
    state: tauri::State<'_, HoneyState>,
    input: WebDocFetchInput,
) -> HoneyResult<IngestDocsStats> {
    fetch_web_doc_via_adapter(
        state.db(),
        state.adapters(),
        Arc::clone(state.embedder()),
        Arc::clone(state.web_fetcher()),
        input,
    )
    .await
}

/// Upserts a hierarchical capability tree and keeps FTS5 + `sqlite-vec` indices synchronized.
#[tauri::command]
#[specta::specta]
pub async fn honey_upsert_capability_tree(
    state: tauri::State<'_, HoneyState>,
    software_id: String,
    nodes: Vec<CapabilityNodeInput>,
) -> HoneyResult<UpsertTreeStats> {
    state
        .assets()
        .upsert_capability_tree(Arc::clone(state.embedder()), &software_id, nodes)
        .await
}

/// Queries software capability nodes by parent filter and/or hybrid RRF search.
#[tauri::command]
#[specta::specta]
pub async fn honey_query_capabilities(
    state: tauri::State<'_, HoneyState>,
    software_id: String,
    query: Option<String>,
    parent_id: Option<String>,
    top_k: Option<u32>,
) -> HoneyResult<Vec<CapabilitySearchHit>> {
    state
        .assets()
        .query_capabilities(
            Arc::clone(state.embedder()),
            &software_id,
            query.as_deref(),
            parent_id.as_deref(),
            top_k.unwrap_or(20),
        )
        .await
}

/// Returns hierarchy coverage and documentation completion statistics for a software version.
#[tauri::command]
#[specta::specta]
pub fn honey_get_software_coverage_stats(
    state: tauri::State<'_, HoneyState>,
    software_id: String,
) -> HoneyResult<CoverageStats> {
    state.assets().get_software_coverage_stats(&software_id)
}

#[tauri::command]
#[specta::specta]
pub async fn honey_list_engines(
    state: tauri::State<'_, HoneyState>,
) -> HoneyResult<Vec<EngineInfo>> {
    Ok(state.engines.info())
}

#[tauri::command]
#[specta::specta]
pub async fn honey_check_engine_health(
    state: tauri::State<'_, HoneyState>,
    engine_id: String,
) -> HoneyResult<Vec<EngineInfo>> {
    let pool = state.engines.clone();
    let generation = input_arbiter::epoch();
    tokio::task::spawn_blocking(move || {
        pool.request(&engine_id, "", serde_json::Value::Null, generation, false)?;
        Ok(pool.info())
    })
    .await
    .map_err(|e| HoneyError::Internal(e.to_string()))?
}

#[tauri::command]
#[specta::specta]
pub async fn honey_get_routing_settings(
    state: tauri::State<'_, HoneyState>,
) -> HoneyResult<Vec<String>> {
    Ok(state.engines.disabled())
}

#[tauri::command]
#[specta::specta]
pub async fn honey_update_routing_settings(
    state: tauri::State<'_, HoneyState>,
    engine_id: String,
    enabled: bool,
) -> HoneyResult<Vec<EngineInfo>> {
    let pool = state.engines.clone();
    tokio::task::spawn_blocking(move || {
        pool.enable(&engine_id, enabled)?;
        Ok(pool.info())
    })
    .await
    .map_err(|e| HoneyError::Internal(e.to_string()))?
}

#[tauri::command]
#[specta::specta]
pub async fn honey_explain_route(
    state: tauri::State<'_, HoneyState>,
    operation: String,
) -> HoneyResult<Vec<String>> {
    Ok(router::routes(&state.engines, &operation))
}

#[tauri::command]
#[specta::specta]
pub async fn honey_get_input_status() -> HoneyResult<String> {
    Ok(input_arbiter::status().into())
}

#[tauri::command]
#[specta::specta]
pub async fn honey_emergency_stop<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> HoneyResult<()> {
    input_arbiter::stop(&app);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn honey_resume_input() -> HoneyResult<()> {
    input_arbiter::resume();
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn honey_picker_ready<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    generation: u32,
) -> HoneyResult<()> {
    region_picker::reveal(&app, generation)
}

/// Opens or focuses Honey's transparent multi-monitor Region Picker overlay (`WDA_EXCLUDEFROMCAPTURE`).
#[tauri::command]
#[specta::specta]
pub async fn honey_open_region_picker<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
) -> HoneyResult<()> {
    let _lease = input_arbiter::acquire(input_arbiter::epoch())?;
    open_region_picker_window(&app)
}

/// Binds a dragged physical screen region to the underlying external HWND/PID and closes the overlay.
#[tauri::command]
#[specta::specta]
pub async fn honey_confirm_region_selection<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, HoneyState>,
    rect: ScreenRect,
) -> HoneyResult<ActiveRegionLock> {
    confirm_picker_selection(&app, state.inner(), Ok(rect), None).await
}

/// Converts CSS/logical picker coordinates into physical pixels, binds the external window, and closes the overlay.
#[tauri::command]
#[specta::specta]
pub async fn honey_confirm_logical_region_selection<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, HoneyState>,
    selection: LogicalSelectionRect,
    target_hwnd: Option<u64>,
) -> HoneyResult<ActiveRegionLock> {
    // The overlay's origin and DPI must be read before it is destroyed.
    let rect = resolve_logical_selection_for_app(&app, &selection);
    confirm_picker_selection(&app, state.inner(), rect, target_hwnd).await
}

async fn confirm_picker_selection<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &HoneyState,
    rect: HoneyResult<ScreenRect>,
    target_hwnd: Option<u64>,
) -> HoneyResult<ActiveRegionLock> {
    if state.replay().active_count() > 0 {
        close_region_picker_window(app);
        return Err(HoneyError::ChannelConflict(
            "cannot modify active region lock while a workflow replay is running".to_owned(),
        ));
    }
    let rect = rect.inspect_err(|_| close_region_picker_window(app))?;
    close_region_picker_overlay_only(app);
    tokio::time::sleep(Duration::from_millis(35)).await;
    let honey = state.clone();
    let worker = tokio::task::spawn_blocking(move || {
        // Explicit HWND pins use the same external-window checks as manual picks.
        let target = if let Some(hwnd) = target_hwnd {
            resolve_external_target_window(
                honey.window_inspector().as_ref(),
                None,
                Some(hwnd),
                None,
            )?
        } else {
            let (cx, cy) = rect.center();
            region_platform::hit_test_target_window(cx, cy, std::process::id())?
        };
        let lock = honey.confirm_region_lock_with_window(rect, &target)?;
        // Keep a bound lock available for manual refresh if capture alone failed.
        // Never resurrect a cleared or replaced lock from a late worker.
        honey.capture_active_region_snapshot().or_else(|err| {
            honey
                .active_region_lock()?
                .filter(|current| current.lock_id == lock.lock_id)
                .ok_or(err)
        })
    })
    .await;
    restore_main_window_after_confirm(app);
    let result = worker
        .map_err(|err| HoneyError::Internal(format!("confirm region worker failed: {err}")))?;
    if let Ok(ref lock) = result {
        use tauri::Emitter as _;
        let _ = app.emit(REGION_LOCK_EVENT_NAME, Some(lock));
    }
    result
}

/// Closes Honey's transparent Region Picker overlay window without clearing the active region lock.
#[tauri::command]
#[specta::specta]
pub async fn honey_close_region_picker<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
) -> HoneyResult<()> {
    close_region_picker_window(&app);
    Ok(())
}

/// Clears the active hardware region lock and dismisses the transparent overlay if open.
#[tauri::command]
#[specta::specta]
pub async fn honey_clear_region_lock<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, HoneyState>,
) -> HoneyResult<()> {
    close_region_picker_window(&app);
    let res = state.clear_region_lock();
    if res.is_ok() {
        use tauri::Emitter as _;
        let _ = app.emit(REGION_LOCK_EVENT_NAME, Option::<ActiveRegionLock>::None);
    }
    res
}

/// Returns the active hardware region lock metadata, if a region is currently bound.
#[tauri::command]
#[specta::specta]
pub fn honey_get_active_region_lock(
    state: tauri::State<'_, HoneyState>,
) -> HoneyResult<Option<ActiveRegionLock>> {
    state.active_region_lock()
}

/// Re-anchors the active region lock against the live window and refreshes its cropped PNG snapshot.
#[tauri::command]
#[specta::specta]
pub async fn honey_capture_region_snapshot<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, HoneyState>,
) -> HoneyResult<ActiveRegionLock> {
    let honey = state.inner().clone();
    let result = tokio::task::spawn_blocking(move || honey.capture_active_region_snapshot())
        .await
        .map_err(|err| {
            HoneyError::Internal(format!("capture region snapshot worker failed: {err}"))
        })?;
    if let Ok(ref lock) = result {
        use tauri::Emitter as _;
        let _ = app.emit(REGION_LOCK_EVENT_NAME, Some(lock));
    }
    result
}

/// Inspects live UIA elements strictly within the bound `allowed_rect` for a given `lock_id`.
#[tauri::command]
#[specta::specta]
pub async fn honey_inspect_region_uia(
    state: tauri::State<'_, HoneyState>,
    lock_id: String,
) -> HoneyResult<Vec<UiaElementSummary>> {
    let honey = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let lock = {
            let mut guard = honey.active_region_slot().lock().map_err(|err| {
                HoneyError::Internal(format!("active region lock mutex poisoned: {err}"))
            })?;
            let session = guard.as_mut().ok_or_else(|| {
                HoneyError::OutOfRegion("no active region lock is currently bound".to_owned())
            })?;
            if session.lock_ref().lock_id != lock_id.trim() {
                return Err(HoneyError::InvalidInput(format!(
                    "lock_id `{lock_id}` does not match active region lock"
                )));
            }
            session.reanchor_and_validate_window(honey.window_inspector().as_ref())?;
            session.lock_ref().clone()
        };

        let gateway = honey.ensure_cua_gateway()?;
        let res = inspect_region_uia_via_gateway(&gateway, honey.cua_session_id(), &lock);
        if matches!(res, Err(HoneyError::SidecarUnavailable(_))) {
            honey.reset_cua_gateway();
        }
        res
    })
    .await
    .map_err(|err| HoneyError::Internal(format!("inspect region UIA worker failed: {err}")))?
}

/// Issues a short-lived, single-use consent grant authorizing lockless Impulse Mode execution.
#[tauri::command]
#[specta::specta]
pub async fn honey_issue_impulse_consent_token(
    state: tauri::State<'_, HoneyState>,
    task_summary: String,
    target_hwnd: Option<u64>,
) -> HoneyResult<ImpulseConsentGrant> {
    let honey = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let target_pid = if let Some(hwnd) = target_hwnd {
            if hwnd == 0 {
                return Err(HoneyError::InvalidInput(
                    "targetHwnd must be non-zero when specified".to_owned(),
                ));
            }
            match honey.window_inspector().inspect_window(hwnd)? {
                Some(snap) => {
                    if snap.pid == std::process::id() {
                        return Err(HoneyError::ConsentRequired(
                            "refusing to issue Impulse consent token for Honey's own window"
                                .to_owned(),
                        ));
                    }
                    Some(snap.pid)
                }
                None => None,
            }
        } else {
            None
        };

        let grant = honey.consent_store().issue_grant(
            &task_summary,
            target_hwnd,
            target_pid,
            honey.clock(),
        )?;
        let _ = honey.workflows().record_audit_event(&AuditEventRecord {
            id: uuid::Uuid::new_v4().to_string(),
            event_kind: "impulse_consent_issued".to_owned(),
            lock_id: None,
            target_hwnd: grant.target_hwnd,
            action_kind: "issue_impulse_consent_token".to_owned(),
            outcome: "allowed".to_owned(),
            reason: Some(grant.task_summary.clone()),
            pre_sha256: None,
            post_sha256: None,
            created_at_ms: grant.issued_at_ms,
        });
        Ok(grant)
    })
    .await
    .map_err(|err| HoneyError::Internal(format!("issue impulse consent worker failed: {err}")))?
}

/// Executes a single desktop action through Honey's 4-step hard bounds interceptor,
/// Single-Writer Mutex, and 3-failure circuit breaker (`SPEC-M2` 3.2 & 3.3),
/// or via a validated single-use Impulse consent token against a non-self external window.
#[tauri::command]
#[specta::specta]
pub async fn honey_execute_guarded_action<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, HoneyState>,
    request: GuardedActionRequest,
) -> HoneyResult<GuardedActionReceipt> {
    let lock_id = request.lock_id.trim().to_owned();
    let hide_guard = region_picker::MainWindowHideGuard::acquire(&app);
    if hide_guard.did_hide() {
        tokio::time::sleep(Duration::from_millis(45)).await;
    }
    let honey = state.inner().clone();
    let outcome =
        tokio::task::spawn_blocking(move || execute_guarded_action_with_state(&honey, request))
            .await
            .map_err(|err| HoneyError::Internal(format!("guarded action worker failed: {err}")))?;
    drop(hide_guard);
    if outcome.is_ok() && !lock_id.is_empty() {
        if let Ok(Some(ref lock)) = state.active_region_lock() {
            use tauri::Emitter as _;
            let _ = app.emit(REGION_LOCK_EVENT_NAME, Some(lock));
        }
    }
    outcome
}

fn execute_guarded_action_with_state(
    honey: &HoneyState,
    request: GuardedActionRequest,
) -> HoneyResult<GuardedActionReceipt> {
    if let Some(ref approval) = request.approval {
        let target = if !request.lock_id.trim().is_empty() {
            request.lock_id.trim().to_owned()
        } else if let Some(raw_token) = request
            .consent_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            honey
                .consent_store()
                .validate_grant_peek(raw_token, honey.clock())?
                .target_hwnd
                .map(|hwnd| format!("hwnd:{hwnd}"))
                .unwrap_or_else(|| "impulse".to_owned())
        } else {
            return Err(HoneyError::ConsentRequired(
                "bound approval requires a lockId or valid consentToken".to_owned(),
            ));
        };
        verify_bound_approval_for_action(
            honey.approval_ledger(),
            approval,
            &request.action,
            &target,
            honey.clock(),
        )?;
    }
    let mut cached_gateway: Option<CuaGateway> = None;
    execute_guarded_action_with_ports(
        honey.active_region_slot(),
        honey.consent_store(),
        honey.clock(),
        honey.channel_coordinator(),
        honey.circuit_breaker(),
        honey.modal_checker().as_ref(),
        honey.window_inspector().as_ref(),
        || {
            if let Some(gw) = cached_gateway.as_ref() {
                return Ok(gw.clone());
            }
            let gw = honey.ensure_cua_gateway()?;
            cached_gateway = Some(gw.clone());
            Ok(gw)
        },
        &|| honey.reset_cua_gateway(),
        Some(honey.workflows()),
        honey.cua_session_id(),
        None,
        GuardedActionRequest {
            approval: None,
            ..request
        },
    )
}

const CAPTURE_PREVIEW_MAX_BYTES: usize = 16 * 1024 * 1024;
const PNG_MAGIC_BYTES: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn encode_base64_standard(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(triple >> 18) & 0x3f] as char);
        out.push(TABLE[(triple >> 12) & 0x3f] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(triple >> 6) & 0x3f] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[triple & 0x3f] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub(crate) fn read_capture_preview_from_root(
    captures_root: &Path,
    raw_file_path: &str,
) -> HoneyResult<String> {
    let trimmed = raw_file_path.trim();
    if trimmed.is_empty() {
        return Err(HoneyError::InvalidInput(
            "capture filePath must not be blank".to_owned(),
        ));
    }
    let canonical_root = dunce::canonicalize(captures_root).map_err(|err| {
        HoneyError::InvalidInput(format!(
            "captures directory `{}` is unavailable: {err}",
            captures_root.display()
        ))
    })?;
    let candidate = captures_root.join(trimmed);
    let canonical_target = dunce::canonicalize(&candidate).map_err(|err| {
        HoneyError::InvalidInput(format!(
            "capture file `{}` could not be resolved: {err}",
            candidate.display()
        ))
    })?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err(HoneyError::OutOfRegion(format!(
            "capture preview path `{trimmed}` escapes captures root"
        )));
    }
    let meta = std::fs::symlink_metadata(&canonical_target)?;
    if !meta.is_file() {
        return Err(HoneyError::InvalidInput(
            "capture preview target must be a regular file".to_owned(),
        ));
    }
    let is_png_ext = canonical_target
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"));
    if !is_png_ext {
        return Err(HoneyError::InvalidInput(
            "capture preview target must have a .png extension".to_owned(),
        ));
    }
    if meta.len() > u64::try_from(CAPTURE_PREVIEW_MAX_BYTES).unwrap_or(u64::MAX) {
        return Err(HoneyError::InvalidInput(format!(
            "capture preview exceeds 16 MiB limit ({} bytes)",
            meta.len()
        )));
    }
    let bytes = std::fs::read(&canonical_target)?;
    if bytes.len() > CAPTURE_PREVIEW_MAX_BYTES {
        return Err(HoneyError::InvalidInput(format!(
            "capture preview exceeds 16 MiB limit ({} bytes)",
            bytes.len()
        )));
    }
    if !bytes.starts_with(PNG_MAGIC_BYTES) {
        return Err(HoneyError::InvalidInput(
            "capture preview file does not start with valid PNG magic bytes".to_owned(),
        ));
    }
    Ok(format!(
        "data:image/png;base64,{}",
        encode_base64_standard(&bytes)
    ))
}

/// Reads a PNG capture screenshot jailed strictly inside `state.data_dir()/captures` as a data URL for UI `<img>` display.
#[tauri::command]
#[specta::specta]
pub async fn honey_read_capture_preview(
    state: tauri::State<'_, HoneyState>,
    file_path: String,
) -> HoneyResult<String> {
    let captures_root = state.data_dir().join("captures");
    tokio::task::spawn_blocking(move || read_capture_preview_from_root(&captures_root, &file_path))
        .await
        .map_err(|err| HoneyError::Internal(format!("read capture preview worker failed: {err}")))?
}

/// Invokes a whitelisted, user-audited closed-source native plugin/COM bridge command.
#[tauri::command]
#[specta::specta]
pub async fn honey_invoke_ecosystem_bridge(
    state: tauri::State<'_, HoneyState>,
    mut request: EcosystemBridgeRequest,
) -> HoneyResult<EcosystemBridgeReceipt> {
    let active_lock = state.active_region_lock()?.ok_or_else(|| {
        HoneyError::OutOfRegion(
            "EcosystemBridge requires an active hardware region lock before execution".to_owned(),
        )
    })?;
    request.target_hwnd = active_lock.target_hwnd;
    let honey = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        let _lease = input_arbiter::acquire(input_arbiter::epoch())?;
        let res = invoke_ecosystem_bridge(
            honey.channel_coordinator(),
            honey.circuit_breaker(),
            honey.modal_checker().as_ref(),
            honey.adapters(),
            honey.bridge_executor().as_ref(),
            honey.clock(),
            &request,
        );
        let (outcome, reason) = match &res {
            Ok(_) => ("allowed", None),
            Err(err) => ("denied", Some(err.to_string())),
        };
        let _ = honey.workflows().record_audit_event(&AuditEventRecord {
            id: uuid::Uuid::new_v4().to_string(),
            event_kind: "ecosystem_bridge".to_owned(),
            lock_id: Some(active_lock.lock_id),
            target_hwnd: Some(request.target_hwnd),
            action_kind: format!("{}:{}", request.adapter_id, request.operation),
            outcome: outcome.to_owned(),
            reason,
            pre_sha256: None,
            post_sha256: None,
            created_at_ms: honey.clock().now_unix_ms(),
        });
        res
    })
    .await
    .map_err(|err| HoneyError::Internal(format!("ecosystem bridge worker failed: {err}")))?
}

/// Creates a new `draft` workflow snapshot bound to a software asset and active region lock.
#[tauri::command]
#[specta::specta]
pub async fn honey_create_workflow_draft(
    state: tauri::State<'_, HoneyState>,
    input: CreateWorkflowInput,
) -> HoneyResult<WorkflowSnapshot> {
    let active_lock = state.active_region_lock()?.ok_or_else(|| {
        HoneyError::OutOfRegion(
            "cannot create workflow draft without an active Rust-verified region lock".to_owned(),
        )
    })?;
    if active_lock.lock_id.trim() != input.lock_id.trim() {
        return Err(HoneyError::OutOfRegion(format!(
            "lockId `{}` does not match active region lock `{}`",
            input.lock_id, active_lock.lock_id
        )));
    }
    let workflows = state.workflows().clone();
    tokio::task::spawn_blocking(move || workflows.create_workflow_draft(input, &active_lock))
        .await
        .map_err(|err| HoneyError::Internal(format!("create workflow worker failed: {err}")))?
}

/// Updates a workflow step and atomically increments the parent workflow's `revision`.
#[tauri::command]
#[specta::specta]
pub async fn honey_update_workflow_step(
    state: tauri::State<'_, HoneyState>,
    step_id: String,
    patch: WorkflowStepPatch,
) -> HoneyResult<WorkflowStep> {
    let workflows = state.workflows().clone();
    tokio::task::spawn_blocking(move || workflows.update_workflow_step(&step_id, patch))
        .await
        .map_err(|err| HoneyError::Internal(format!("update workflow step worker failed: {err}")))?
}

/// Inserts a new step at `step.step_index`, normalizes indices `1..=N`, increments `revision`, and re-validates DAG if `Solidified`.
#[tauri::command]
#[specta::specta]
pub async fn honey_add_workflow_step(
    state: tauri::State<'_, HoneyState>,
    workflow_id: String,
    step: WorkflowStepInput,
) -> HoneyResult<WorkflowSnapshot> {
    let workflows = state.workflows().clone();
    tokio::task::spawn_blocking(move || workflows.add_workflow_step(&workflow_id, step))
        .await
        .map_err(|err| HoneyError::Internal(format!("add workflow step worker failed: {err}")))?
}

/// Deletes a workflow step (blocking 0-step solidified workflows), re-numbers `1..=N`, increments `revision`, and re-validates DAG if `Solidified`.
#[tauri::command]
#[specta::specta]
pub async fn honey_delete_workflow_step(
    state: tauri::State<'_, HoneyState>,
    step_id: String,
) -> HoneyResult<WorkflowSnapshot> {
    let workflows = state.workflows().clone();
    tokio::task::spawn_blocking(move || workflows.delete_workflow_step(&step_id))
        .await
        .map_err(|err| HoneyError::Internal(format!("delete workflow step worker failed: {err}")))?
}

/// Reorders all workflow steps using an exact bijection of step IDs, increments `revision`, and re-validates DAG if `Solidified`.
#[tauri::command]
#[specta::specta]
pub async fn honey_reorder_workflow_steps(
    state: tauri::State<'_, HoneyState>,
    workflow_id: String,
    ordered_step_ids: Vec<String>,
) -> HoneyResult<WorkflowSnapshot> {
    let workflows = state.workflows().clone();
    tokio::task::spawn_blocking(move || {
        workflows.reorder_workflow_steps(&workflow_id, ordered_step_ids)
    })
    .await
    .map_err(|err| HoneyError::Internal(format!("reorder workflow steps worker failed: {err}")))?
}

/// Validates DAG topology (`petgraph`) and transitions a `draft` workflow into `solidified`.
#[tauri::command]
#[specta::specta]
pub async fn honey_solidify_workflow(
    state: tauri::State<'_, HoneyState>,
    workflow_id: String,
) -> HoneyResult<WorkflowSnapshot> {
    let workflows = state.workflows().clone();
    tokio::task::spawn_blocking(move || workflows.solidify_workflow(&workflow_id))
        .await
        .map_err(|err| HoneyError::Internal(format!("solidify workflow worker failed: {err}")))?
}

/// Lists workflow summaries optionally filtered by `softwareId` and `status`.
#[tauri::command]
#[specta::specta]
pub async fn honey_list_workflows(
    state: tauri::State<'_, HoneyState>,
    software_id: Option<String>,
    status: Option<String>,
) -> HoneyResult<Vec<WorkflowSummary>> {
    let workflows = state.workflows().clone();
    tokio::task::spawn_blocking(move || {
        workflows.list_workflows(software_id.as_deref(), status.as_deref())
    })
    .await
    .map_err(|err| HoneyError::Internal(format!("list workflows worker failed: {err}")))?
}

/// Fetches a full workflow snapshot including ordered steps and locked region metadata.
#[tauri::command]
#[specta::specta]
pub async fn honey_get_workflow_detail(
    state: tauri::State<'_, HoneyState>,
    workflow_id: String,
) -> HoneyResult<WorkflowSnapshot> {
    let workflows = state.workflows().clone();
    tokio::task::spawn_blocking(move || workflows.get_workflow_detail(&workflow_id))
        .await
        .map_err(|err| HoneyError::Internal(format!("get workflow detail worker failed: {err}")))?
}

/// Rebinds a workflow's persisted region lock to the currently active Rust-verified lock (`C1`).
#[tauri::command]
#[specta::specta]
pub async fn honey_rebind_workflow_region(
    state: tauri::State<'_, HoneyState>,
    workflow_id: String,
    lock_id: String,
) -> HoneyResult<WorkflowSnapshot> {
    let active_lock = state.active_region_lock()?.ok_or_else(|| {
        HoneyError::OutOfRegion(
            "cannot rebind workflow region without an active Rust-verified region lock".to_owned(),
        )
    })?;
    if active_lock.lock_id.trim() != lock_id.trim() {
        return Err(HoneyError::OutOfRegion(format!(
            "lockId `{lock_id}` does not match active region lock `{}`",
            active_lock.lock_id
        )));
    }
    let workflows = state.workflows().clone();
    tokio::task::spawn_blocking(move || {
        workflows.rebind_workflow_region(&workflow_id, &active_lock)
    })
    .await
    .map_err(|err| HoneyError::Internal(format!("rebind workflow region worker failed: {err}")))?
}

/// `opts_json` stores this checkpoint for paused runs. Old option-only rows
/// have no stable step or revision and cannot authorize a resume.
#[derive(serde::Serialize, serde::Deserialize)]
struct ReplayPauseCheckpoint {
    revision: u32,
    step_id: String,
    kind: ReplayEventKind,
    dry_run: Option<bool>,
    stop_at_step: Option<u32>,
}

fn plan_replay_resume(
    record: &ReplayRunRecord,
    workflow_id: &str,
    revision: u32,
    steps: &[WorkflowStep],
    decision: ReplayResumeDecision,
) -> HoneyResult<Option<(ReplayOptions, Option<String>)>> {
    let restart = || {
        HoneyError::WorkflowState(
            "replay pause no longer matches this workflow revision and step; start a new replay"
                .to_owned(),
        )
    };
    if record.status != "paused" || record.workflow_id != workflow_id {
        return Err(restart());
    }
    let checkpoint: ReplayPauseCheckpoint =
        serde_json::from_str(&record.opts_json).map_err(|_| restart())?;
    if checkpoint.revision != revision || !checkpoint.kind.is_pause() {
        return Err(restart());
    }
    let step = steps
        .iter()
        .find(|step| step.id == checkpoint.step_id && step.step_index == record.current_step_index)
        .ok_or_else(restart)?;

    let (start_at, confirmed) = match decision {
        ReplayResumeDecision::Confirm
            if checkpoint.kind == ReplayEventKind::PausedConfirm && step.confirm_required =>
        {
            (step.step_index, Some(step.id.clone()))
        }
        ReplayResumeDecision::Skip => {
            let next = steps.iter().find(|candidate| {
                candidate.step_index > step.step_index
                    && checkpoint
                        .stop_at_step
                        .is_none_or(|stop| candidate.step_index <= stop)
            });
            let Some(next) = next else { return Ok(None) };
            (next.step_index, None)
        }
        ReplayResumeDecision::RetryFromStep { step_index } if step_index == step.step_index => {
            (step.step_index, None)
        }
        _ => {
            return Err(HoneyError::InvalidInput(
                "decision does not match the paused step".to_owned(),
            ));
        }
    };
    Ok(Some((
        ReplayOptions {
            dry_run: checkpoint.dry_run,
            stop_at_step: checkpoint.stop_at_step,
            start_at_step: Some(start_at),
            ..Default::default()
        },
        confirmed,
    )))
}

fn spawn_replay_execution<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    honey: HoneyState,
    solidified: Workflow<Solidified>,
    run_id: String,
    opts: ReplayOptions,
    confirmed_step_id: Option<String>,
    cancel_flag: Arc<std::sync::atomic::AtomicBool>,
) {
    let snapshot = solidified.snapshot();
    let total_steps = u32::try_from(solidified.ordered_steps().len()).unwrap_or(u32::MAX);
    let wid_bg = snapshot.id.clone();
    let revision = snapshot.revision;
    let default_lock_json = snapshot.region_lock_json.clone();
    let opts_json = serde_json::to_string(&opts).unwrap_or_else(|_| "{}".to_owned());

    tokio::task::spawn_blocking(move || {
        let sink = TauriReplayEventSink::new(app);
        let gateway = match honey.ensure_cua_gateway() {
            Ok(gw) => gw,
            Err(err) => {
                sink.emit(ReplayProgressEvent {
                    run_id: run_id.clone(),
                    workflow_id: wid_bg.clone(),
                    step_id: None,
                    step_index: None,
                    total_steps,
                    event_kind: ReplayEventKind::Failed,
                    message: format!("failed to initialize cua-driver sidecar: {err}"),
                    before_screenshot: None,
                    after_screenshot: None,
                    recovery_options: Vec::new(),
                    unix_ms: honey.clock().now_unix_ms(),
                });
                let _ = honey.workflows().upsert_replay_run(&ReplayRunRecord {
                    run_id: run_id.clone(),
                    workflow_id: wid_bg,
                    status: "failed".to_owned(),
                    current_step_index: opts.start_at_step.unwrap_or(1),
                    executed_steps: 0,
                    paused_reason: Some(err.to_string()),
                    latest_screenshot: None,
                    region_lock_json: default_lock_json,
                    opts_json,
                    created_at: String::new(),
                    updated_at: String::new(),
                });
                let _ = honey.clear_region_lock();
                honey.replay().finish_run(&run_id);
                if let Some(event) = sink.take_pending_terminal() {
                    sink.publish(event);
                }
                return;
            }
        };

        let ctx = ReplayRuntimeContext {
            gateway: &gateway,
            inspector: honey.window_inspector().as_ref(),
            coordinator: honey.channel_coordinator(),
            breaker: honey.circuit_breaker(),
            modal_checker: honey.modal_checker().as_ref(),
            adapters: honey.adapters(),
            bridge_executor: honey.bridge_executor().as_ref(),
            clock: honey.clock(),
            session_id: honey.cua_session_id(),
        };

        match execute_solidified_workflow(
            &solidified,
            &ctx,
            &sink,
            &cancel_flag,
            &run_id,
            &opts,
            confirmed_step_id.as_deref(),
        ) {
            Ok(outcome) => {
                let status =
                    replay_engine::classify_replay_lifecycle(&outcome, opts.dry_run == Some(true));
                let is_paused = outcome.final_event_kind.is_pause()
                    || (outcome.final_event_kind == ReplayEventKind::Completed
                        && status == "paused");
                let lock_json = outcome
                    .rebound_lock
                    .as_ref()
                    .and_then(|l| serde_json::to_string(l).ok())
                    .unwrap_or(default_lock_json);
                let terminal = sink.take_pending_terminal();
                let saved = (|| {
                    let opts_json = if is_paused {
                        let step_id = terminal
                            .as_ref()
                            .and_then(|event| event.step_id.clone())
                            .ok_or_else(|| {
                                HoneyError::Internal(
                                    "replay pause has no stable step ID".to_owned(),
                                )
                            })?;
                        serde_json::to_string(&ReplayPauseCheckpoint {
                            revision,
                            step_id,
                            kind: outcome.final_event_kind,
                            dry_run: opts.dry_run,
                            stop_at_step: opts.stop_at_step,
                        })
                        .map_err(|err| {
                            HoneyError::Internal(format!("serialize replay pause: {err}"))
                        })?
                    } else {
                        opts_json
                    };
                    honey.workflows().upsert_replay_run(&ReplayRunRecord {
                        run_id: run_id.clone(),
                        workflow_id: wid_bg.clone(),
                        status: status.to_owned(),
                        current_step_index: outcome.paused_step_index.unwrap_or(1),
                        executed_steps: outcome.executed_steps,
                        paused_reason: outcome.paused_reason.clone(),
                        latest_screenshot: outcome.latest_screenshot.clone(),
                        region_lock_json: lock_json,
                        opts_json,
                        created_at: String::new(),
                        updated_at: String::new(),
                    })?;
                    honey.workflows().update_replay_evidence(
                        &run_id,
                        revision,
                        outcome.before_evidence.as_deref(),
                        outcome.after_evidence.as_deref(),
                        &outcome.step_journal,
                        Some(status),
                    )
                })();
                if is_paused && saved.is_ok() {
                    if let Some(lock) = outcome.rebound_lock {
                        if let Ok(session) = RegionSession::new().lock(lock) {
                            if let Ok(mut guard) = honey.active_region_slot().lock() {
                                *guard = Some(session);
                            }
                        }
                    }
                } else {
                    let _ = honey.clear_region_lock();
                }
                honey.replay().finish_run(&run_id);
                if is_paused {
                    match saved {
                        Ok(()) => {
                            if let Some(event) = terminal {
                                sink.publish(event);
                            }
                        }
                        Err(err) => sink.publish(ReplayProgressEvent {
                            run_id,
                            workflow_id: wid_bg,
                            step_id: None,
                            step_index: outcome.paused_step_index,
                            total_steps,
                            event_kind: ReplayEventKind::Failed,
                            message: format!(
                                "could not persist replay pause; start a new replay: {err}"
                            ),
                            before_screenshot: None,
                            after_screenshot: outcome.latest_screenshot,
                            recovery_options: Vec::new(),
                            unix_ms: honey.clock().now_unix_ms(),
                        }),
                    }
                } else if let Some(event) = terminal {
                    sink.publish(event);
                }
            }
            Err(err) => {
                sink.emit(ReplayProgressEvent {
                    run_id: run_id.clone(),
                    workflow_id: wid_bg.clone(),
                    step_id: None,
                    step_index: None,
                    total_steps,
                    event_kind: ReplayEventKind::Failed,
                    message: format!("deterministic replay aborted with error: {err}"),
                    before_screenshot: None,
                    after_screenshot: None,
                    recovery_options: Vec::new(),
                    unix_ms: honey.clock().now_unix_ms(),
                });
                let _ = honey.workflows().upsert_replay_run(&ReplayRunRecord {
                    run_id: run_id.clone(),
                    workflow_id: wid_bg,
                    status: "failed".to_owned(),
                    current_step_index: opts.start_at_step.unwrap_or(1),
                    executed_steps: 0,
                    paused_reason: Some(err.to_string()),
                    latest_screenshot: None,
                    region_lock_json: default_lock_json,
                    opts_json,
                    created_at: String::new(),
                    updated_at: String::new(),
                });
                let _ = honey.clear_region_lock();
                honey.replay().finish_run(&run_id);
                if let Some(event) = sink.take_pending_terminal() {
                    sink.publish(event);
                }
            }
        }
    });
}

/// Runs a `solidified` workflow deterministically (0 LLM calls) under M2 region bounds
/// and streams step progress updates via Tauri Event `honey://replay-progress`.
#[tauri::command]
#[specta::specta]
pub async fn honey_replay_workflow<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, HoneyState>,
    workflow_id: String,
    opts: ReplayOptions,
) -> HoneyResult<ReplayRunId> {
    opts.validate_initial()?;
    let workflows = state.workflows().clone();
    let wid = workflow_id.clone();
    let solidified = tokio::task::spawn_blocking(move || workflows.load_solidified_workflow(&wid))
        .await
        .map_err(|err| HoneyError::Internal(format!("load solidified workflow failed: {err}")))??;

    if let Some(ref approval) = opts.approval {
        let snapshot = solidified.snapshot();
        let digest = compute_action_digest(
            "replay_workflow",
            &format!("{}:{}", snapshot.id, snapshot.revision),
        );
        state.approval_ledger().verify_and_consume(
            approval,
            &digest,
            snapshot.revision,
            &snapshot.id,
            state.clock(),
        )?;
    }

    start_replay(app, state.inner(), solidified, opts)
}

fn start_replay<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: &HoneyState,
    solidified: Workflow<Solidified>,
    opts: ReplayOptions,
) -> HoneyResult<ReplayRunId> {
    let snapshot = solidified.snapshot();
    let total_steps = u32::try_from(solidified.ordered_steps().len()).unwrap_or(u32::MAX);
    let revision = snapshot.revision;
    let resolved_workflow_id = snapshot.id.clone();
    let run_id = uuid::Uuid::new_v4().to_string();

    {
        let session = RegionSession::new().lock(solidified.region_lock().clone())?;
        let mut guard = state.active_region_slot().lock().map_err(|err| {
            HoneyError::Internal(format!("active region lock mutex poisoned: {err}"))
        })?;
        *guard = Some(session);
    }

    let cancel_flag = state
        .replay()
        .register_run(&run_id, &resolved_workflow_id)?;
    let _ = state.workflows().upsert_replay_run(&ReplayRunRecord {
        run_id: run_id.clone(),
        workflow_id: resolved_workflow_id.clone(),
        status: "started".to_owned(),
        current_step_index: 1,
        executed_steps: 0,
        paused_reason: None,
        latest_screenshot: None,
        region_lock_json: snapshot.region_lock_json.clone(),
        opts_json: serde_json::to_string(&opts).unwrap_or_else(|_| "{}".to_owned()),
        created_at: String::new(),
        updated_at: String::new(),
    });
    let _ = state.workflows().update_replay_evidence(
        &run_id,
        revision,
        None,
        None,
        &Vec::<ReplayStepJournalEntry>::new(),
        Some("started"),
    );
    spawn_replay_execution(
        app,
        state.clone(),
        solidified,
        run_id.clone(),
        opts,
        None,
        cancel_flag,
    );

    Ok(ReplayRunId {
        run_id,
        workflow_id: resolved_workflow_id,
        revision,
        total_steps,
    })
}

/// Resumes a paused `蓄势待发` replay run (`Confirm`, `Skip`, or `RetryFromStep`) (`C2`).
#[tauri::command]
#[specta::specta]
pub async fn honey_resume_replay<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, HoneyState>,
    run_id: String,
    decision: ReplayResumeDecision,
) -> HoneyResult<ReplayRunId> {
    let workflows = state.workflows().clone();
    let rid = run_id.trim().to_owned();
    // Each pause is consumed once; a later pause must never accept the old handle.
    let run_id = uuid::Uuid::new_v4().to_string();
    let next_id = run_id.clone();
    let (solidified, plan) = tokio::task::spawn_blocking(move || {
        let record = workflows.get_replay_run(&rid)?;
        let wf = workflows
            .load_solidified_workflow(&record.workflow_id)
            .map_err(|err| {
                HoneyError::WorkflowState(format!(
                    "paused workflow could not be loaded; start a new replay: {err}"
                ))
            })?;
        let snapshot = wf.snapshot();
        let plan = plan_replay_resume(
            &record,
            &snapshot.id,
            snapshot.revision,
            wf.ordered_steps(),
            decision,
        )?;
        workflows.claim_replay_pause(&record, snapshot.revision)?;
        if plan.is_none() {
            workflows.upsert_replay_run(&ReplayRunRecord {
                run_id: next_id,
                status: "completed".to_owned(),
                paused_reason: None,
                created_at: String::new(),
                ..record
            })?;
        }
        Ok::<_, HoneyError>((wf, plan))
    })
    .await
    .map_err(|err| HoneyError::Internal(format!("load paused replay run failed: {err}")))??;

    let snapshot = solidified.snapshot();
    let total_steps = u32::try_from(solidified.ordered_steps().len()).unwrap_or(u32::MAX);
    let revision = snapshot.revision;
    let resolved_workflow_id = snapshot.id.clone();
    if let Some((opts, confirmed)) = plan {
        let cancel_flag = state
            .replay()
            .register_run(&run_id, &resolved_workflow_id)?;
        spawn_replay_execution(
            app,
            state.inner().clone(),
            solidified,
            run_id.clone(),
            opts,
            confirmed,
            cancel_flag,
        );
    } else {
        // Skipping the last eligible step never starts the driver or rebinds a window.
        TauriReplayEventSink::new(app).publish(ReplayProgressEvent {
            run_id: run_id.clone(),
            workflow_id: resolved_workflow_id.clone(),
            step_id: None,
            step_index: None,
            total_steps,
            event_kind: ReplayEventKind::Completed,
            message: "no eligible steps remain after the skipped step".to_owned(),
            before_screenshot: None,
            after_screenshot: None,
            recovery_options: Vec::new(),
            unix_ms: state.clock().now_unix_ms(),
        });
    }

    Ok(ReplayRunId {
        run_id,
        workflow_id: resolved_workflow_id,
        revision,
        total_steps,
    })
}

/// Lists recent append-only Honey audit events (`R7`).
#[tauri::command]
#[specta::specta]
pub async fn honey_list_audit_events(
    state: tauri::State<'_, HoneyState>,
    limit: Option<u32>,
) -> HoneyResult<Vec<AuditEventRecord>> {
    let workflows = state.workflows().clone();
    tokio::task::spawn_blocking(move || workflows.list_audit_events(limit.unwrap_or(50)))
        .await
        .map_err(|err| HoneyError::Internal(format!("list audit events worker failed: {err}")))?
}

/// Manually resets the per-target circuit breaker (`R11`).
#[tauri::command]
#[specta::specta]
pub fn honey_reset_circuit(
    state: tauri::State<'_, HoneyState>,
    target_hwnd: u64,
) -> HoneyResult<()> {
    let target_key = format!("hwnd:{target_hwnd}");
    state.circuit_breaker().reset(&target_key, None);
    Ok(())
}

/// Reads the live or persisted replay status without exposing lock data or screenshots.
#[tauri::command]
#[specta::specta]
pub fn honey_replay_status(
    state: tauri::State<'_, HoneyState>,
    run_id: String,
) -> HoneyResult<String> {
    let id = run_id.trim();
    if state.replay().is_active(id)? {
        return Ok("started".into());
    }
    Ok(state.workflows().get_replay_run(id)?.status)
}

/// Queries a full replay run record by `runId`, including revision, before/after evidence, and step journal (`M5-2`).
#[tauri::command]
#[specta::specta]
pub fn honey_get_replay_run(
    state: tauri::State<'_, HoneyState>,
    run_id: String,
) -> HoneyResult<ReplayRunDetail> {
    state.workflows().get_replay_run_detail(&run_id)
}

/// Cancels an active `蓄势待发` replay run cleanly; the background runner releases the lock on exit (`R12`).
#[tauri::command]
#[specta::specta]
pub fn honey_cancel_replay(state: tauri::State<'_, HoneyState>, run_id: String) -> HoneyResult<()> {
    let _workflow_id = state.replay().request_cancel(&run_id)?;
    Ok(())
}

/// Builds the typed `tauri-specta` registry for all Honey commands.
pub fn specta_builder() -> Builder<tauri::Wry> {
    Builder::<tauri::Wry>::new().commands(collect_commands![
        honey_foundation_info,
        honey_sidecar_health,
        honey_list_adapters,
        honey_check_adapter_health,
        honey_update_adapter_config,
        honey_scan_installed_software,
        honey_enqueue_onboarding_software,
        honey_get_onboarding_state,
        honey_advance_or_pause_onboarding,
        honey_run_builtin_interface_probes,
        honey_submit_live_probe_draft,
        honey_execute_approved_live_probe,
        honey_decide_interface_adoption,
        honey_register_community_script,
        honey_decide_community_script_adoption,
        honey_confirm_launch_instruction,
        honey_preregister_window_regions,
        honey_save_calibrated_regions,
        honey_list_window_structures,
        honey_traverse_and_index_tree,
        honey_solidify_capability_script,
        honey_list_capability_scripts,
        honey_dispatch_capability_script,
        honey_get_capability_ledger,
        honey_annotate_ledger_entry,
        honey_export_capability_ledger,
        honey_clear_software_bundle,
        honey_export_software_bundle,
        honey_start_cross_scan,
        honey_cancel_cross_scan,
        honey_crawl_software_uia,
        honey_register_software,
        honey_list_software,
        honey_set_practice_dir,
        honey_complete_software_init,
        honey_scan_local_docs,
        honey_ingest_local_docs,
        honey_search_doc_chunks,
        honey_fetch_web_doc_via_adapter,
        honey_upsert_capability_tree,
        honey_query_capabilities,
        honey_get_software_coverage_stats,
        honey_list_engines,
        honey_check_engine_health,
        honey_get_routing_settings,
        honey_update_routing_settings,
        honey_explain_route,
        honey_get_input_status,
        honey_emergency_stop::<tauri::Wry>,
        honey_resume_input,
        honey_picker_ready::<tauri::Wry>,
        honey_open_region_picker::<tauri::Wry>,
        honey_confirm_region_selection::<tauri::Wry>,
        honey_confirm_logical_region_selection::<tauri::Wry>,
        honey_close_region_picker::<tauri::Wry>,
        honey_clear_region_lock::<tauri::Wry>,
        honey_get_active_region_lock,
        honey_capture_region_snapshot::<tauri::Wry>,
        honey_inspect_region_uia,
        honey_issue_impulse_consent_token,
        honey_execute_guarded_action::<tauri::Wry>,
        honey_read_capture_preview,
        honey_invoke_ecosystem_bridge,
        honey_create_workflow_draft,
        honey_update_workflow_step,
        honey_add_workflow_step,
        honey_delete_workflow_step,
        honey_reorder_workflow_steps,
        honey_solidify_workflow,
        honey_list_workflows,
        honey_get_workflow_detail,
        honey_rebind_workflow_region,
        honey_replay_workflow::<tauri::Wry>,
        honey_resume_replay::<tauri::Wry>,
        honey_replay_status,
        honey_get_replay_run,
        honey_cancel_replay,
        honey_reset_circuit,
        honey_list_audit_events,
    ])
}

/// Exports strongly typed TypeScript IPC bindings to the specified path.
pub fn export_bindings(path: &Path) -> HoneyResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let formatter = Typescript::default()
        .bigint(BigIntExportBehavior::Number)
        .header("/* eslint-disable */\n// @generated by tauri-specta — do not edit manually.\n");

    specta_builder()
        .export(formatter, path)
        .map_err(|err| HoneyError::Internal(format!("failed to export Honey bindings: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::honey::error::FixedClock;

    #[test]
    fn replay_resume_requires_current_revision_and_stable_step() {
        let checkpoint = ReplayPauseCheckpoint {
            revision: 2,
            step_id: "step-a".to_owned(),
            kind: ReplayEventKind::PausedConfirm,
            dry_run: Some(true),
            stop_at_step: None,
        };
        let mut record = ReplayRunRecord {
            run_id: "run-a".to_owned(),
            workflow_id: "workflow-a".to_owned(),
            status: "paused".to_owned(),
            current_step_index: 1,
            executed_steps: 0,
            paused_reason: None,
            latest_screenshot: None,
            region_lock_json: String::new(),
            opts_json: serde_json::to_string(&checkpoint).expect("serialize replay checkpoint"),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let mut steps = [WorkflowStep {
            id: "step-a".to_owned(),
            workflow_id: "workflow-a".to_owned(),
            step_index: 1,
            summary_title: "Review settings".to_owned(),
            capability_node_id: None,
            action_kind: workflow_graph::WorkflowActionKind::Click,
            action_payload_json: "{}".to_owned(),
            before_screenshot: None,
            after_screenshot: None,
            confirm_required: true,
        }];
        let (opts, approval) = plan_replay_resume(
            &record,
            "workflow-a",
            2,
            &steps,
            ReplayResumeDecision::Confirm,
        )
        .expect("confirm resume should plan")
        .expect("confirm resume should yield options");
        assert_eq!(approval.as_deref(), Some("step-a"));
        assert_eq!(opts.dry_run, Some(true));
        let (_, approval) = plan_replay_resume(
            &record,
            "workflow-a",
            2,
            &steps,
            ReplayResumeDecision::RetryFromStep { step_index: 1 },
        )
        .expect("retry resume should plan")
        .expect("retry resume should yield options");
        assert!(approval.is_none());

        let mut next = steps[0].clone();
        next.id = "step-max".to_owned();
        next.step_index = u32::MAX;
        let sparse = [steps[0].clone(), next];
        let (opts, approval) = plan_replay_resume(
            &record,
            "workflow-a",
            2,
            &sparse,
            ReplayResumeDecision::Skip,
        )
        .expect("skip resume should plan")
        .expect("skip resume should advance to next step");
        assert_eq!(opts.start_at_step, Some(u32::MAX));
        assert!(approval.is_none());
        assert!(
            plan_replay_resume(&record, "workflow-a", 2, &steps, ReplayResumeDecision::Skip)
                .expect("skip on final step should succeed")
                .is_none()
        );
        let mut bounded = checkpoint;
        bounded.stop_at_step = Some(1);
        let bounded_record = ReplayRunRecord {
            opts_json: serde_json::to_string(&bounded).expect("serialize bounded checkpoint"),
            ..record.clone()
        };
        assert!(plan_replay_resume(
            &bounded_record,
            "workflow-a",
            2,
            &sparse,
            ReplayResumeDecision::Skip
        )
        .expect("bounded skip should succeed")
        .is_none());
        bounded.stop_at_step = None;
        bounded.step_id = sparse[1].id.clone();
        let max_record = ReplayRunRecord {
            current_step_index: u32::MAX,
            opts_json: serde_json::to_string(&bounded).expect("serialize max-step checkpoint"),
            ..record.clone()
        };
        assert!(plan_replay_resume(
            &max_record,
            "workflow-a",
            2,
            &sparse,
            ReplayResumeDecision::Skip
        )
        .expect("skip at u32::MAX should succeed")
        .is_none());

        assert!(plan_replay_resume(
            &record,
            "workflow-a",
            3,
            &steps,
            ReplayResumeDecision::Confirm
        )
        .is_err());
        assert!(plan_replay_resume(
            &record,
            "workflow-b",
            2,
            &steps,
            ReplayResumeDecision::Confirm
        )
        .is_err());
        steps[0].id = "step-b".to_owned();
        assert!(plan_replay_resume(
            &record,
            "workflow-a",
            2,
            &steps,
            ReplayResumeDecision::Confirm
        )
        .is_err());
        steps[0].id = "step-a".to_owned();
        record.opts_json = "{}".to_owned();
        assert!(plan_replay_resume(
            &record,
            "workflow-a",
            2,
            &steps,
            ReplayResumeDecision::Confirm
        )
        .is_err());
    }

    #[test]
    fn clock_injection_produces_deterministic_timestamps() {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let state = match HoneyState::in_memory(dir.path().to_path_buf(), clock.clone()) {
            Ok(state) => state,
            Err(err) => panic!("expected in-memory HoneyState to initialize: {err}"),
        };

        let first = state.foundation_info();
        assert_eq!(first.product_name, "Honey");
        assert_eq!(first.unix_ms, 1_700_000_000_000);

        clock.advance_ms(500);
        let second = state.foundation_info();
        assert_eq!(second.unix_ms, 1_700_000_000_500);
    }

    #[test]
    fn honey_error_serializes_tagged_json() {
        let err = HoneyError::OutOfRegion("outside locked rect".to_owned());
        let json = match serde_json::to_value(&err) {
            Ok(value) => value,
            Err(encode_err) => panic!("expected error serialization to succeed: {encode_err}"),
        };
        assert_eq!(json["code"], "OutOfRegion");
        assert_eq!(json["details"], "outside locked rect");
    }

    #[test]
    fn export_honey_typescript_bindings() {
        let out_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../lib/honey-bindings.ts");
        if let Err(err) = export_bindings(&out_path) {
            panic!("failed to export Honey TypeScript bindings: {err}");
        }

        let content = match std::fs::read_to_string(&out_path) {
            Ok(text) => text,
            Err(err) => panic!("failed to read exported bindings file: {err}"),
        };
        assert!(content.contains("HoneyError"));
        assert!(content.contains("HoneyFoundationInfo"));
        assert!(content.contains("honeyFoundationInfo"));
        assert!(content.contains("honeySidecarHealth"));
        assert!(content.contains("honeyListAdapters"));
        assert!(content.contains("honeyCheckAdapterHealth"));
        assert!(content.contains("honeyUpdateAdapterConfig"));
        assert!(content.contains("honeyScanInstalledSoftware"));
        assert!(content.contains("honeyCrawlSoftwareUia"));
        assert!(content.contains("honeyRegisterSoftware"));
        assert!(content.contains("honeyListSoftware"));
        assert!(content.contains("honeySetPracticeDir"));
        assert!(content.contains("honeyCompleteSoftwareInit"));
        assert!(content.contains("honeyScanLocalDocs"));
        assert!(content.contains("honeyIngestLocalDocs"));
        assert!(content.contains("honeySearchDocChunks"));
        assert!(content.contains("honeyFetchWebDocViaAdapter"));
        assert!(content.contains("honeyUpsertCapabilityTree"));
        assert!(content.contains("honeyQueryCapabilities"));
        assert!(content.contains("honeyGetSoftwareCoverageStats"));
        assert!(content.contains("honeyOpenRegionPicker"));
        assert!(content.contains("honeyConfirmRegionSelection"));
        assert!(content.contains("honeyConfirmLogicalRegionSelection"));
        assert!(content.contains("honeyCloseRegionPicker"));
        assert!(content.contains("honeyClearRegionLock"));
        assert!(content.contains("honeyGetActiveRegionLock"));
        assert!(content.contains("honeyCaptureRegionSnapshot"));
        assert!(content.contains("honeyInspectRegionUia"));
        assert!(content.contains("honeyIssueImpulseConsentToken"));
        assert!(content.contains("honeyExecuteGuardedAction"));
        assert!(content.contains("click_and_type"));
        assert!(content.contains("honeyReadCapturePreview"));
        assert!(content.contains("honeyInvokeEcosystemBridge"));
        assert!(content.contains("honeyCreateWorkflowDraft"));
        assert!(content.contains("honeyUpdateWorkflowStep"));
        assert!(content.contains("honeyAddWorkflowStep"));
        assert!(content.contains("honeyDeleteWorkflowStep"));
        assert!(content.contains("honeyReorderWorkflowSteps"));
        assert!(content.contains("honeySolidifyWorkflow"));
        assert!(content.contains("honeyListWorkflows"));
        assert!(content.contains("honeyGetWorkflowDetail"));
        assert!(content.contains("honeyReplayWorkflow"));
        assert!(content.contains("honeyCancelReplay"));
    }

    #[test]
    fn capture_preview_jail_rejects_traversal_and_non_png_and_reads_valid_png() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let captures_dir = dir.path().join("captures");
        std::fs::create_dir_all(&captures_dir).expect("create captures dir");

        let outside_png = dir.path().join("outside.png");
        let mut valid_png_bytes = PNG_MAGIC_BYTES.to_vec();
        valid_png_bytes.extend_from_slice(&[0_u8, 0, 0, 13, b'I', b'H', b'D', b'R']);
        std::fs::write(&outside_png, &valid_png_bytes).expect("write outside png");

        // 1. Traversal outside captures_dir (both relative and absolute) is rejected.
        let rel_err = read_capture_preview_from_root(&captures_dir, "../outside.png")
            .expect_err("relative traversal must fail");
        assert!(
            matches!(rel_err, HoneyError::OutOfRegion(_)),
            "got {rel_err:?}"
        );

        let abs_err = read_capture_preview_from_root(&captures_dir, &outside_png.to_string_lossy())
            .expect_err("absolute outside path must fail");
        assert!(
            matches!(abs_err, HoneyError::OutOfRegion(_)),
            "got {abs_err:?}"
        );

        // 2. Non-PNG extension and bogus magic bytes inside captures_dir are rejected.
        let txt_file = captures_dir.join("notes.txt");
        std::fs::write(&txt_file, &valid_png_bytes).expect("write txt file");
        let ext_err = read_capture_preview_from_root(&captures_dir, &txt_file.to_string_lossy())
            .expect_err("non-png extension must fail");
        assert!(
            matches!(ext_err, HoneyError::InvalidInput(_)),
            "got {ext_err:?}"
        );

        let fake_png = captures_dir.join("fake.png");
        std::fs::write(&fake_png, b"NOT_A_PNG_HEADER").expect("write fake png");
        let magic_err = read_capture_preview_from_root(&captures_dir, &fake_png.to_string_lossy())
            .expect_err("invalid PNG magic bytes must fail");
        assert!(
            matches!(magic_err, HoneyError::InvalidInput(_)),
            "got {magic_err:?}"
        );

        // 3. Valid PNG inside captures_dir succeeds and returns a base64 data URL.
        let valid_png = captures_dir.join("shot.png");
        std::fs::write(&valid_png, &valid_png_bytes).expect("write valid png");
        let data_url = read_capture_preview_from_root(&captures_dir, &valid_png.to_string_lossy())
            .expect("valid PNG inside captures should load");
        assert!(data_url.starts_with("data:image/png;base64,"));
        let expected_b64 = encode_base64_standard(&valid_png_bytes);
        assert_eq!(data_url, format!("data:image/png;base64,{expected_b64}"));
        assert_eq!(encode_base64_standard(b"Man"), "TWFu");
        assert_eq!(encode_base64_standard(b"Ma"), "TWE=");
        assert_eq!(encode_base64_standard(b"M"), "TQ==");
    }

    #[test]
    fn capture_active_region_snapshot_rejects_missing_lock_and_update_validates_lock_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = Arc::new(FixedClock::new(1_700_000_000_000));
        let state = HoneyState::in_memory(dir.path().to_path_buf(), clock).expect("state");

        // 1. Unlocked state must reject snapshot capture cleanly.
        let unlocked_err = state
            .capture_active_region_snapshot()
            .expect_err("unlocked snapshot capture must fail");
        assert!(matches!(unlocked_err, HoneyError::OutOfRegion(_)));

        // 2. Bind a region lock and verify mismatched lock_id is rejected while matching updates.
        let window = WindowSnapshot {
            hwnd: 0x3333,
            pid: 7777,
            process_name: "notepad.exe".to_owned(),
            window_title: "Demo".to_owned(),
            bounds: ScreenRect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            minimized: false,
            dpi_scale: 1.0,
        };
        let lock = state
            .confirm_region_lock_with_window(
                ScreenRect {
                    x: 100,
                    y: 100,
                    width: 200,
                    height: 150,
                },
                &window,
            )
            .expect("confirm lock");

        let wrong_err = state
            .update_active_region_snapshot_path("wrong-lock-id", Some("captures/a.png".to_owned()))
            .expect_err("mismatched lock_id must fail");
        assert!(matches!(wrong_err, HoneyError::InvalidInput(_)));

        let updated = state
            .update_active_region_snapshot_path(&lock.lock_id, Some("captures/a.png".to_owned()))
            .expect("matching lock_id should update snapshot path");
        assert_eq!(
            updated.snapshot_file_path.as_deref(),
            Some("captures/a.png")
        );
        assert_eq!(
            state
                .active_region_lock()
                .expect("read lock")
                .and_then(|l| l.snapshot_file_path),
            Some("captures/a.png".to_owned())
        );
    }
}
