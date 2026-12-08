#![deny(clippy::unwrap_used)]

pub mod adapters;
pub mod asset_repo;
pub mod cua_gateway;
pub mod db;
pub mod doc_fetch;
pub mod doc_parser;
pub mod doc_scanner;
pub mod ecosystem_bridge;
pub mod embedder;
pub mod error;
pub mod harness;
pub mod hybrid_search;
pub mod region;
pub mod region_picker;
pub mod replay_engine;
pub mod sidecar;
pub mod software_scan;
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
use cua_gateway::{CuaGateway, StdioCuaTransport};
use db::HoneyDb;
use doc_fetch::{fetch_web_doc_via_adapter, AdapterWebFetcher, WebDocFetchInput, WebFetchPort};
use doc_scanner::{scan_local_docs, secondary_doc_roots_for_asset, LocalDocEntry};
use ecosystem_bridge::{
    invoke_ecosystem_bridge, ChannelCoordinator, CircuitBreaker, EcosystemBridgePort,
    EcosystemBridgeReceipt, EcosystemBridgeRequest, ModalCheckPort,
    ProcessEcosystemBridgeExecutor, Win32ModalCheck,
};
use embedder::{Embedder, FastEmbedder};
use error::{Clock, HoneyError, HoneyResult};
use harness::{GuardedActionKind, GuardedActionReceipt, GuardedActionRequest, Locked, RegionSession};
use hybrid_search::{ingest_local_docs, search_doc_chunks, DocSearchHit, IngestDocsStats};
use region::{ActiveRegionLock, ScreenRect, UiaElementSummary, WindowInspectorPort, WindowSnapshot};
use region_picker::{
    close_region_picker_window, compute_region_lock, inspect_region_uia_via_gateway,
    open_region_picker_window, platform as region_platform,
};
use replay_engine::{
    execute_solidified_workflow, ReplayEventKind, ReplayManager, ReplayOptions,
    ReplayProgressEvent, ReplayRunId, ReplayRuntimeContext, ReplayEventSink,
    TauriReplayEventSink,
};
use sidecar::{SidecarHealthReport, SidecarManager, SidecarResolveInput};
use software_scan::{scan_installed_software, InstalledSoftwareCandidate, NoopCuaAppDiscovery};
use workflow_graph::{WorkflowSnapshot, WorkflowStep, WorkflowSummary};
use workflow_repo::{CreateWorkflowInput, WorkflowRepo, WorkflowStepPatch};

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
    cua_gateway: Arc<Mutex<Option<CuaGateway>>>,
    cua_session_id: String,
    window_inspector: Arc<dyn WindowInspectorPort>,
    channel_coordinator: ChannelCoordinator,
    circuit_breaker: CircuitBreaker,
    modal_checker: Arc<dyn ModalCheckPort>,
    bridge_executor: Arc<dyn EcosystemBridgePort>,
    workflows: WorkflowRepo,
    replay: ReplayManager,
}

impl HoneyState {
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
        let sidecar = SidecarManager::from_app_paths(resource_dir);
        let assets = AssetRepo::new(db.clone(), Arc::clone(&clock));
        let embedder = FastEmbedder::arc(&honey_dir);
        let web_fetcher = AdapterWebFetcher::arc();
        let workflows = WorkflowRepo::new(db.clone(), Arc::clone(&clock));
        let replay = ReplayManager::new();
        Ok(Self {
            data_dir: honey_dir,
            clock,
            db,
            sidecar,
            adapters,
            assets,
            embedder,
            web_fetcher,
            active_region: Arc::new(Mutex::new(None)),
            cua_gateway: Arc::new(Mutex::new(None)),
            cua_session_id: format!("honey-{}", uuid::Uuid::new_v4()),
            window_inspector: region_platform::Win32WindowInspector::arc(),
            channel_coordinator: ChannelCoordinator::new(),
            circuit_breaker: CircuitBreaker::new(),
            modal_checker: Win32ModalCheck::arc(),
            bridge_executor: ProcessEcosystemBridgeExecutor::arc(),
            workflows,
            replay,
        })
    }

    /// Creates Honey state backed by an isolated in-memory database and temp adapters registry.
    pub fn in_memory(app_data_dir: PathBuf, clock: Arc<dyn Clock>) -> HoneyResult<Self> {
        let honey_dir = app_data_dir.join("honey");
        let db = HoneyDb::open_in_memory(clock.as_ref())?;
        let adapters = AdapterRegistry::load_or_init(&app_data_dir)?;
        let sidecar = SidecarManager::new(SidecarResolveInput::default());
        let assets = AssetRepo::new(db.clone(), Arc::clone(&clock));
        let embedder = FastEmbedder::arc(&honey_dir);
        let web_fetcher = AdapterWebFetcher::arc();
        let workflows = WorkflowRepo::new(db.clone(), Arc::clone(&clock));
        let replay = ReplayManager::new();
        Ok(Self {
            data_dir: honey_dir,
            clock,
            db,
            sidecar,
            adapters,
            assets,
            embedder,
            web_fetcher,
            active_region: Arc::new(Mutex::new(None)),
            cua_gateway: Arc::new(Mutex::new(None)),
            cua_session_id: format!("honey-{}", uuid::Uuid::new_v4()),
            window_inspector: region_platform::Win32WindowInspector::arc(),
            channel_coordinator: ChannelCoordinator::new(),
            circuit_breaker: CircuitBreaker::new(),
            modal_checker: Win32ModalCheck::arc(),
            bridge_executor: ProcessEcosystemBridgeExecutor::arc(),
            workflows,
            replay,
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

    pub fn ensure_cua_gateway(&self) -> HoneyResult<CuaGateway> {
        let mut guard = self.cua_gateway.lock().map_err(|err| {
            HoneyError::Internal(format!("cua gateway mutex poisoned: {err}"))
        })?;
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }
        let transport = StdioCuaTransport::spawn(&self.sidecar)?;
        let gateway = CuaGateway::new(
            Arc::new(transport),
            self.data_dir.join("captures"),
            Arc::clone(&self.clock),
        );
        *guard = Some(gateway.clone());
        Ok(gateway)
    }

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
pub fn honey_foundation_info(state: tauri::State<'_, HoneyState>) -> HoneyResult<HoneyFoundationInfo> {
    Ok(state.foundation_info())
}

/// Resolves `cua-driver` without searching `PATH` and probes version + `CONTRACT_VERSION`.
#[tauri::command]
#[specta::specta]
pub fn honey_sidecar_health(state: tauri::State<'_, HoneyState>) -> HoneyResult<SidecarHealthReport> {
    state.sidecar().probe_health()
}

/// Lists Tier-1 locked domains and Tier-2 adapter configs loaded from `adapters.toml`.
#[tauri::command]
#[specta::specta]
pub fn honey_list_adapters(state: tauri::State<'_, HoneyState>) -> HoneyResult<AdaptersPolicySummary> {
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

/// Scans installed Windows desktop software only when explicit user consent is granted.
#[tauri::command]
#[specta::specta]
pub fn honey_scan_installed_software(
    authorized: bool,
) -> HoneyResult<Vec<InstalledSoftwareCandidate>> {
    scan_installed_software(authorized, &NoopCuaAppDiscovery)
}

/// Registers or updates a target software version in `software_assets`.
#[tauri::command]
#[specta::specta]
pub fn honey_register_software(
    state: tauri::State<'_, HoneyState>,
    input: RegisterSoftwareInput,
) -> HoneyResult<SoftwareAsset> {
    state.assets().register_software(input)
}

/// Lists all registered target software assets and their onboarding readiness status.
#[tauri::command]
#[specta::specta]
pub fn honey_list_software(state: tauri::State<'_, HoneyState>) -> HoneyResult<Vec<SoftwareAsset>> {
    state.assets().list_software()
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
pub fn honey_scan_local_docs(
    state: tauri::State<'_, HoneyState>,
    software_id: String,
) -> HoneyResult<Vec<LocalDocEntry>> {
    let asset = state.assets().get_software(&software_id)?;
    let install_dir = asset.install_dir.as_deref().map(Path::new);
    let extra_roots = secondary_doc_roots_for_asset(&asset, state.data_dir());
    scan_local_docs(install_dir, &extra_roots)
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

/// Opens or focuses Honey's transparent multi-monitor Region Picker overlay (`WDA_EXCLUDEFROMCAPTURE`).
#[tauri::command]
#[specta::specta]
pub fn honey_open_region_picker<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> HoneyResult<()> {
    open_region_picker_window(&app)
}

/// Binds a dragged physical screen region to the underlying external HWND/PID and closes the overlay.
#[tauri::command]
#[specta::specta]
pub fn honey_confirm_region_selection<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, HoneyState>,
    rect: ScreenRect,
) -> HoneyResult<ActiveRegionLock> {
    close_region_picker_window(&app);
    std::thread::sleep(Duration::from_millis(35));
    let (cx, cy) = rect.center();
    let target = region_platform::hit_test_target_window(cx, cy, std::process::id())?;
    state.confirm_region_lock_with_window(rect, &target)
}

/// Clears the active hardware region lock and dismisses the transparent overlay if open.
#[tauri::command]
#[specta::specta]
pub fn honey_clear_region_lock<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, HoneyState>,
) -> HoneyResult<()> {
    close_region_picker_window(&app);
    state.clear_region_lock()
}

/// Returns the active hardware region lock metadata, if a region is currently bound.
#[tauri::command]
#[specta::specta]
pub fn honey_get_active_region_lock(
    state: tauri::State<'_, HoneyState>,
) -> HoneyResult<Option<ActiveRegionLock>> {
    state.active_region_lock()
}

/// Inspects live UIA elements strictly within the bound `allowed_rect` for a given `lock_id`.
#[tauri::command]
#[specta::specta]
pub fn honey_inspect_region_uia(
    state: tauri::State<'_, HoneyState>,
    lock_id: String,
) -> HoneyResult<Vec<UiaElementSummary>> {
    let lock = {
        let mut guard = state.active_region_slot().lock().map_err(|err| {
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
        session.reanchor_and_validate_window(state.window_inspector().as_ref())?;
        session.lock_ref().clone()
    };

    let gateway = state.ensure_cua_gateway()?;
    inspect_region_uia_via_gateway(&gateway, state.cua_session_id(), &lock)
}

/// Executes a single desktop action through Honey's 4-step hard bounds interceptor,
/// Single-Writer Mutex, and 3-failure circuit breaker (`SPEC-M2` 3.2 & 3.3).
#[tauri::command]
#[specta::specta]
pub async fn honey_execute_guarded_action(
    state: tauri::State<'_, HoneyState>,
    request: GuardedActionRequest,
) -> HoneyResult<GuardedActionReceipt> {
    let honey = state.inner().clone();
    tokio::task::spawn_blocking(move || execute_guarded_action_with_state(&honey, request))
        .await
        .map_err(|err| HoneyError::Internal(format!("guarded action worker failed: {err}")))?
}

fn execute_guarded_action_with_state(
    honey: &HoneyState,
    request: GuardedActionRequest,
) -> HoneyResult<GuardedActionReceipt> {
    let lock_snapshot = {
        let guard = honey.active_region_slot().lock().map_err(|err| {
            HoneyError::Internal(format!("active region lock mutex poisoned: {err}"))
        })?;
        let active = guard.as_ref().ok_or_else(|| {
            HoneyError::OutOfRegion("no active region lock is currently bound".to_owned())
        })?;
        active.lock_ref().clone()
    };

    if request.lock_id.trim() != lock_snapshot.lock_id {
        return Err(HoneyError::InvalidInput(format!(
            "lock_id `{}` does not match active region lock `{}`",
            request.lock_id, lock_snapshot.lock_id
        )));
    }

    let mut session = RegionSession::new().lock(lock_snapshot.clone())?;
    let gateway = honey.ensure_cua_gateway()?;

    let matched_uia_element = match &request.action {
        GuardedActionKind::InvokeElement { element_token } => {
            let trimmed = element_token.trim();
            if trimmed.is_empty() {
                None
            } else {
                let in_region = inspect_region_uia_via_gateway(
                    &gateway,
                    honey.cua_session_id(),
                    &lock_snapshot,
                )?;
                in_region.into_iter().find(|el| el.element_token == trimmed)
            }
        }
        _ => None,
    };

    let receipt = session.execute_coordinated_action(
        honey.channel_coordinator(),
        honey.circuit_breaker(),
        honey.modal_checker().as_ref(),
        &gateway,
        honey.window_inspector().as_ref(),
        honey.cua_session_id(),
        &request,
        matched_uia_element.as_ref(),
    )?;

    if let Ok(mut guard) = honey.active_region_slot().lock() {
        if guard
            .as_ref()
            .is_some_and(|current| current.lock_ref().lock_id == session.lock_ref().lock_id)
        {
            *guard = Some(session);
        }
    }

    Ok(receipt)
}

/// Invokes a whitelisted, user-audited closed-source native plugin/COM bridge command.
#[tauri::command]
#[specta::specta]
pub async fn honey_invoke_ecosystem_bridge(
    state: tauri::State<'_, HoneyState>,
    request: EcosystemBridgeRequest,
) -> HoneyResult<EcosystemBridgeReceipt> {
    let honey = state.inner().clone();
    tokio::task::spawn_blocking(move || {
        invoke_ecosystem_bridge(
            honey.channel_coordinator(),
            honey.circuit_breaker(),
            honey.modal_checker().as_ref(),
            honey.adapters(),
            honey.bridge_executor().as_ref(),
            honey.clock(),
            &request,
        )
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
    let workflows = state.workflows().clone();
    tokio::task::spawn_blocking(move || workflows.create_workflow_draft(input))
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
    let workflows = state.workflows().clone();
    let wid = workflow_id.clone();
    let solidified = tokio::task::spawn_blocking(move || workflows.load_solidified_workflow(&wid))
        .await
        .map_err(|err| HoneyError::Internal(format!("load solidified workflow failed: {err}")))??;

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

    let cancel_flag = state.replay().register_run(&run_id, &resolved_workflow_id)?;
    let honey = state.inner().clone();
    let run_id_bg = run_id.clone();
    let wid_bg = resolved_workflow_id.clone();

    tokio::task::spawn_blocking(move || {
        let sink = TauriReplayEventSink::new(app);
        let gateway = match honey.ensure_cua_gateway() {
            Ok(gw) => gw,
            Err(err) => {
                sink.emit(ReplayProgressEvent {
                    run_id: run_id_bg.clone(),
                    workflow_id: wid_bg,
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
                honey.replay().finish_run(&run_id_bg);
                let _ = honey.clear_region_lock();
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

        if let Err(err) = execute_solidified_workflow(
            &solidified,
            &ctx,
            &sink,
            &cancel_flag,
            &run_id_bg,
            &opts,
        ) {
            sink.emit(ReplayProgressEvent {
                run_id: run_id_bg.clone(),
                workflow_id: wid_bg,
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
        }

        honey.replay().finish_run(&run_id_bg);
        let _ = honey.clear_region_lock();
    });

    Ok(ReplayRunId {
        run_id,
        workflow_id: resolved_workflow_id,
        revision,
        total_steps,
    })
}

/// Cancels an active `蓄势待发` replay run cleanly and unlocks the bound target region.
#[tauri::command]
#[specta::specta]
pub fn honey_cancel_replay(
    state: tauri::State<'_, HoneyState>,
    run_id: String,
) -> HoneyResult<()> {
    let _workflow_id = state.replay().request_cancel(&run_id)?;
    state.clear_region_lock()?;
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
        honey_open_region_picker::<tauri::Wry>,
        honey_confirm_region_selection::<tauri::Wry>,
        honey_clear_region_lock::<tauri::Wry>,
        honey_get_active_region_lock,
        honey_inspect_region_uia,
        honey_execute_guarded_action,
        honey_invoke_ecosystem_bridge,
        honey_create_workflow_draft,
        honey_update_workflow_step,
        honey_solidify_workflow,
        honey_list_workflows,
        honey_get_workflow_detail,
        honey_replay_workflow::<tauri::Wry>,
        honey_cancel_replay,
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
        assert!(content.contains("honeyClearRegionLock"));
        assert!(content.contains("honeyGetActiveRegionLock"));
        assert!(content.contains("honeyInspectRegionUia"));
        assert!(content.contains("honeyExecuteGuardedAction"));
        assert!(content.contains("honeyInvokeEcosystemBridge"));
        assert!(content.contains("honeyCreateWorkflowDraft"));
        assert!(content.contains("honeyUpdateWorkflowStep"));
        assert!(content.contains("honeySolidifyWorkflow"));
        assert!(content.contains("honeyListWorkflows"));
        assert!(content.contains("honeyGetWorkflowDetail"));
        assert!(content.contains("honeyReplayWorkflow"));
        assert!(content.contains("honeyCancelReplay"));
    }
}
