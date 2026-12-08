#![deny(clippy::unwrap_used)]

pub mod adapters;
pub mod db;
pub mod error;
pub mod sidecar;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use specta_typescript::{BigIntExportBehavior, Typescript};
use tauri_specta::{collect_commands, Builder};

use adapters::{AdapterConfig, AdapterHealthReport, AdapterRegistry, AdaptersPolicySummary};
use db::HoneyDb;
use error::{Clock, HoneyError, HoneyResult};
use sidecar::{SidecarHealthReport, SidecarManager, SidecarResolveInput};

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
        Ok(Self {
            data_dir: honey_dir,
            clock,
            db,
            sidecar,
            adapters,
        })
    }

    /// Creates Honey state backed by an isolated in-memory database and temp adapters registry.
    pub fn in_memory(app_data_dir: PathBuf, clock: Arc<dyn Clock>) -> HoneyResult<Self> {
        let db = HoneyDb::open_in_memory(clock.as_ref())?;
        let adapters = AdapterRegistry::load_or_init(&app_data_dir)?;
        let sidecar = SidecarManager::new(SidecarResolveInput::default());
        Ok(Self {
            data_dir: app_data_dir.join("honey"),
            clock,
            db,
            sidecar,
            adapters,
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

/// Builds the typed `tauri-specta` registry for all Honey commands.
pub fn specta_builder<R: tauri::Runtime>() -> Builder<R> {
    Builder::<R>::new().commands(collect_commands![
        honey_foundation_info,
        honey_sidecar_health,
        honey_list_adapters,
        honey_check_adapter_health,
        honey_update_adapter_config,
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
    }
}
