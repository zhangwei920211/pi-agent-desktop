#![deny(clippy::unwrap_used)]

pub mod adapters;
pub mod asset_repo;
pub mod cua_gateway;
pub mod db;
pub mod doc_fetch;
pub mod doc_parser;
pub mod doc_scanner;
pub mod embedder;
pub mod error;
pub mod harness;
pub mod hybrid_search;
pub mod region;
pub mod sidecar;
pub mod software_scan;
pub mod uia_crawler;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use specta_typescript::{BigIntExportBehavior, Typescript};
use tauri_specta::{collect_commands, Builder};

use adapters::{AdapterConfig, AdapterHealthReport, AdapterRegistry, AdaptersPolicySummary};
use asset_repo::{
    AssetRepo, CapabilityNodeInput, CapabilitySearchHit, CoverageStats, RegisterSoftwareInput,
    SoftwareAsset, UpsertTreeStats,
};
use db::HoneyDb;
use doc_fetch::{fetch_web_doc_via_adapter, AdapterWebFetcher, WebDocFetchInput, WebFetchPort};
use doc_scanner::{scan_local_docs, secondary_doc_roots_for_asset, LocalDocEntry};
use embedder::{Embedder, FastEmbedder};
use error::{Clock, HoneyError, HoneyResult};
use hybrid_search::{ingest_local_docs, search_doc_chunks, DocSearchHit, IngestDocsStats};
use sidecar::{SidecarHealthReport, SidecarManager, SidecarResolveInput};
use software_scan::{scan_installed_software, InstalledSoftwareCandidate, NoopCuaAppDiscovery};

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
        Ok(Self {
            data_dir: honey_dir,
            clock,
            db,
            sidecar,
            adapters,
            assets,
            embedder,
            web_fetcher,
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
        Ok(Self {
            data_dir: honey_dir,
            clock,
            db,
            sidecar,
            adapters,
            assets,
            embedder,
            web_fetcher,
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

/// Builds the typed `tauri-specta` registry for all Honey commands.
pub fn specta_builder<R: tauri::Runtime>() -> Builder<R> {
    Builder::<R>::new().commands(collect_commands![
        honey_foundation_info,
        honey_sidecar_health,
        honey_list_adapters,
        honey_check_adapter_health,
        honey_update_adapter_config,
        honey_scan_installed_software,
        honey_register_software,
        honey_set_practice_dir,
        honey_scan_local_docs,
        honey_ingest_local_docs,
        honey_search_doc_chunks,
        honey_fetch_web_doc_via_adapter,
        honey_upsert_capability_tree,
        honey_query_capabilities,
        honey_get_software_coverage_stats,
    ])
}

/// Exports strongly typed TypeScript IPC bindings using the given Tauri runtime.
pub fn export_bindings_for<R: tauri::Runtime>(path: &Path) -> HoneyResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let formatter = Typescript::default()
        .bigint(BigIntExportBehavior::Number)
        .header("/* eslint-disable */\n// @generated by tauri-specta — do not edit manually.\n");

    specta_builder::<R>()
        .export(formatter, path)
        .map_err(|err| HoneyError::Internal(format!("failed to export Honey bindings: {err}")))
}

/// Exports strongly typed TypeScript IPC bindings to the specified path.
pub fn export_bindings(path: &Path) -> HoneyResult<()> {
    export_bindings_for::<tauri::Wry>(path)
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
        if let Err(err) = export_bindings_for::<tauri::test::MockRuntime>(&out_path) {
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
        assert!(content.contains("honeySetPracticeDir"));
        assert!(content.contains("honeyScanLocalDocs"));
        assert!(content.contains("honeyIngestLocalDocs"));
        assert!(content.contains("honeySearchDocChunks"));
        assert!(content.contains("honeyFetchWebDocViaAdapter"));
        assert!(content.contains("honeyUpsertCapabilityTree"));
        assert!(content.contains("honeyQueryCapabilities"));
        assert!(content.contains("honeyGetSoftwareCoverageStats"));
    }
}
