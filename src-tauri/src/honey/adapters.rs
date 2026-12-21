use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::honey::error::{HoneyError, HoneyResult};

/// Enforced execution boundary classification from SPEC-M0 / capability-map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum HarnessTier {
    FixedRustOnly,
    ScriptAllowedWithGuard,
    AgentReasoningOnly,
}

/// Supported Tier-2 adapter classes configured in `adapters.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum AdapterKind {
    ScraperAdapter,
    BrowserAdapter,
    McpScriptHost,
    EcosystemBridge,
}

/// Individual configurable Tier-2 adapter entry stored in `%APPDATA%\Honey\adapters.toml`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AdapterConfig {
    pub id: String,
    pub kind: AdapterKind,
    pub enabled: bool,
    pub executable: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub require_user_audit: bool,
    #[serde(default)]
    pub notes: String,
}

fn default_true() -> bool {
    true
}

fn default_tier1_fixed_domains() -> Vec<String> {
    vec![
        "desktop_capture_input_bounds".to_owned(),
        "local_software_and_doc_scan".to_owned(),
        "rust_doc_parsing".to_owned(),
        "asset_and_vector_storage".to_owned(),
        "solidified_workflow_replay".to_owned(),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct AdaptersFile {
    schema_version: u32,
    #[serde(default = "default_tier1_fixed_domains")]
    tier1_fixed_domains: Vec<String>,
    #[serde(default)]
    adapters: Vec<AdapterConfig>,
}

/// Typed policy + adapters snapshot exposed to Honey settings UI.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AdaptersPolicySummary {
    pub config_path: String,
    pub schema_version: u32,
    pub tier1_fixed_domains: Vec<String>,
    pub adapters: Vec<AdapterConfig>,
}

/// Runtime probe report for an individual Tier-2 adapter executable.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AdapterHealthReport {
    pub id: String,
    pub kind: AdapterKind,
    pub enabled: bool,
    pub executable: String,
    pub resolved_path: Option<String>,
    pub healthy: bool,
    pub message: String,
}

/// Default `adapters.toml` configuration generated on first Honey launch.
pub fn default_adapters() -> Vec<AdapterConfig> {
    let mut scrapling_env = BTreeMap::new();
    scrapling_env.insert("SCRAPLING_INTERNAL_REQUESTS".to_owned(), "0".to_owned());

    vec![
        AdapterConfig {
            id: "scrapling-default".to_owned(),
            kind: AdapterKind::ScraperAdapter,
            enabled: true,
            executable: "scrapling".to_owned(),
            args: vec!["extract".to_owned(), "--ai-targeted".to_owned()],
            env: scrapling_env,
            require_user_audit: false,
            notes: "Tier-2 web scraper gated by --ai-targeted and SCRAPLING_INTERNAL_REQUESTS=0"
                .to_owned(),
        },
        AdapterConfig {
            id: "ego-browser".to_owned(),
            kind: AdapterKind::BrowserAdapter,
            enabled: true,
            executable: "ego-browser".to_owned(),
            args: vec![],
            env: BTreeMap::new(),
            require_user_audit: false,
            notes: "Collaborative authenticated browser adapter".to_owned(),
        },
        AdapterConfig {
            id: "pi-mcp-host".to_owned(),
            kind: AdapterKind::McpScriptHost,
            enabled: true,
            executable: "node".to_owned(),
            args: vec![],
            env: BTreeMap::new(),
            require_user_audit: false,
            notes: "Glue script runtime for authorized Pi Agent MCP workflows".to_owned(),
        },
        AdapterConfig {
            id: "autocad-com".to_owned(),
            kind: AdapterKind::EcosystemBridge,
            enabled: false,
            executable: "cscript".to_owned(),
            args: vec![
                "//Nologo".to_owned(),
                "resources/com/autocad-com-bridge.js".to_owned(),
            ],
            env: BTreeMap::new(),
            require_user_audit: true,
            notes: "Whitelist-only AutoCAD COM bridge subject to Single-Writer lock and audit"
                .to_owned(),
        },
        AdapterConfig {
            id: "office-com".to_owned(),
            kind: AdapterKind::EcosystemBridge,
            enabled: false,
            executable: "cscript".to_owned(),
            args: vec![
                "//Nologo".to_owned(),
                "resources/com/office-com-bridge.js".to_owned(),
            ],
            env: BTreeMap::new(),
            require_user_audit: true,
            notes: "Whitelist-only Office (Excel/Word) COM bridge subject to Single-Writer lock and audit"
                .to_owned(),
        },
    ]
}

fn default_adapters_file() -> AdaptersFile {
    AdaptersFile {
        schema_version: 1,
        tier1_fixed_domains: default_tier1_fixed_domains(),
        adapters: default_adapters(),
    }
}

/// Enforces non-bypassable Tier-2 guard invariants before saving any adapter update.
pub fn validate_adapter_config(config: &AdapterConfig) -> HoneyResult<()> {
    if config.id.trim().is_empty() {
        return Err(HoneyError::InvalidInput(
            "adapter id must not be blank".to_owned(),
        ));
    }
    if config.executable.trim().is_empty() {
        return Err(HoneyError::InvalidInput(format!(
            "adapter `{}` executable must not be blank",
            config.id
        )));
    }

    match config.kind {
        AdapterKind::ScraperAdapter => {
            if !config.args.iter().any(|arg| arg == "--ai-targeted") {
                return Err(HoneyError::AdapterDenied(format!(
                    "ScraperAdapter `{}` must include `--ai-targeted` in args",
                    config.id
                )));
            }
            if config
                .env
                .get("SCRAPLING_INTERNAL_REQUESTS")
                .map(String::as_str)
                != Some("0")
            {
                return Err(HoneyError::AdapterDenied(format!(
                    "ScraperAdapter `{}` must pin SCRAPLING_INTERNAL_REQUESTS=0",
                    config.id
                )));
            }
        }
        AdapterKind::EcosystemBridge => {
            if !config.require_user_audit {
                return Err(HoneyError::AdapterDenied(format!(
                    "EcosystemBridge `{}` cannot disable `requireUserAudit`",
                    config.id
                )));
            }
        }
        AdapterKind::BrowserAdapter | AdapterKind::McpScriptHost => {}
    }

    Ok(())
}

/// Thread-safe registry reading and persisting `%APPDATA%\Honey\adapters.toml`.
#[derive(Clone)]
pub struct AdapterRegistry {
    config_path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl AdapterRegistry {
    /// Loads `app_data_dir/adapters.toml`, writing defaults atomically if missing.
    pub fn load_or_init(app_data_dir: &Path) -> HoneyResult<Self> {
        std::fs::create_dir_all(app_data_dir)?;
        let config_path = app_data_dir.join("adapters.toml");
        if !config_path.exists() {
            write_toml_atomic(&config_path, &default_adapters_file())?;
        } else {
            let parsed = read_adapters_file(&config_path)?;
            for adapter in &parsed.adapters {
                validate_adapter_config(adapter)?;
            }
        }

        Ok(Self {
            config_path,
            lock: Arc::new(Mutex::new(())),
        })
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Returns the full persisted adapter configuration and Tier-1 locked domains.
    pub fn list_adapters(&self) -> HoneyResult<AdaptersPolicySummary> {
        let _guard = self.lock.lock().map_err(|err| {
            HoneyError::Internal(format!("adapter registry mutex poisoned: {err}"))
        })?;
        let file = read_adapters_file(&self.config_path)?;
        Ok(to_summary(&self.config_path, file))
    }

    /// Validates guard rules and atomically updates or inserts an adapter entry.
    pub fn update_adapter_config(
        &self,
        config: AdapterConfig,
    ) -> HoneyResult<AdaptersPolicySummary> {
        validate_adapter_config(&config)?;
        let _guard = self.lock.lock().map_err(|err| {
            HoneyError::Internal(format!("adapter registry mutex poisoned: {err}"))
        })?;

        let mut file = read_adapters_file(&self.config_path)?;
        if let Some(existing) = file.adapters.iter_mut().find(|entry| entry.id == config.id) {
            *existing = config;
        } else {
            file.adapters.push(config);
        }

        write_toml_atomic(&self.config_path, &file)?;
        Ok(to_summary(&self.config_path, file))
    }

    /// Checks whether a configured adapter's executable exists on disk or `PATH`.
    pub fn check_adapter_health(&self, adapter_id: &str) -> HoneyResult<AdapterHealthReport> {
        let summary = self.list_adapters()?;
        let adapter = summary
            .adapters
            .into_iter()
            .find(|entry| entry.id == adapter_id)
            .ok_or_else(|| HoneyError::InvalidInput(format!("unknown adapter `{adapter_id}`")))?;

        let resolved = resolve_executable_candidate(&adapter.executable);
        let healthy = adapter.enabled && resolved.is_some();
        let message = match (&resolved, adapter.enabled) {
            (Some(_), true) => "adapter executable available".to_owned(),
            (Some(_), false) => "adapter executable available (disabled by policy)".to_owned(),
            (None, _) => format!("executable `{}` was not found", adapter.executable),
        };

        Ok(AdapterHealthReport {
            id: adapter.id,
            kind: adapter.kind,
            enabled: adapter.enabled,
            executable: adapter.executable,
            resolved_path: resolved.map(|p| p.to_string_lossy().into_owned()),
            healthy,
            message,
        })
    }
}

fn to_summary(config_path: &Path, file: AdaptersFile) -> AdaptersPolicySummary {
    AdaptersPolicySummary {
        config_path: config_path.to_string_lossy().into_owned(),
        schema_version: file.schema_version,
        tier1_fixed_domains: file.tier1_fixed_domains,
        adapters: file.adapters,
    }
}

fn read_adapters_file(path: &Path) -> HoneyResult<AdaptersFile> {
    let raw = std::fs::read_to_string(path)?;
    toml::from_str::<AdaptersFile>(&raw)
        .map_err(|err| HoneyError::InvalidInput(format!("invalid {}: {err}", path.display())))
}

fn write_toml_atomic(path: &Path, file: &AdaptersFile) -> HoneyResult<()> {
    let serialized = toml::to_string_pretty(file)
        .map_err(|err| HoneyError::Internal(format!("failed to serialize adapters.toml: {err}")))?;
    let parent = path
        .parent()
        .ok_or_else(|| HoneyError::Io("adapters.toml has no parent directory".to_owned()))?;
    let tmp = parent.join(format!(".adapters.{}.tmp", uuid::Uuid::new_v4()));
    std::fs::write(&tmp, serialized)?;
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(HoneyError::Io(format!(
            "failed to replace {}: {err}",
            path.display()
        )));
    }
    Ok(())
}

pub(crate) fn resolve_executable_candidate(executable: &str) -> Option<PathBuf> {
    let candidate = Path::new(executable);
    if candidate.components().count() > 1 || candidate.is_absolute() {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }

    let path_var = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let extensions: Vec<String> = if candidate.extension().is_some() {
        vec![String::new()]
    } else {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_owned())
            .split(';')
            .filter(|ext| !ext.trim().is_empty())
            .map(str::to_owned)
            .collect()
    };

    for dir in std::env::split_paths(&path_var) {
        #[cfg(windows)]
        {
            for ext in &extensions {
                let with_ext = if ext.is_empty() {
                    dir.join(executable)
                } else {
                    dir.join(format!("{executable}{ext}"))
                };
                if with_ext.is_file() {
                    return Some(with_ext);
                }
            }
        }
        #[cfg(not(windows))]
        {
            let full = dir.join(executable);
            if full.is_file() {
                return Some(full);
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_defaults_and_persists_valid_update() {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let registry = match AdapterRegistry::load_or_init(dir.path()) {
            Ok(registry) => registry,
            Err(err) => panic!("load_or_init failed: {err}"),
        };
        assert!(dir.path().join("adapters.toml").is_file());

        let initial = match registry.list_adapters() {
            Ok(summary) => summary,
            Err(err) => panic!("list_adapters failed: {err}"),
        };
        assert!(initial.adapters.iter().any(|a| a.id == "scrapling-default"));
        let autocad = initial
            .adapters
            .iter()
            .find(|a| a.id == "autocad-com")
            .expect("missing autocad-com default adapter");
        assert_eq!(autocad.kind, AdapterKind::EcosystemBridge);
        assert!(!autocad.enabled);
        assert!(autocad.require_user_audit);
        assert_eq!(autocad.executable, "cscript");
        assert_eq!(
            autocad.args,
            vec![
                "//Nologo".to_owned(),
                "resources/com/autocad-com-bridge.js".to_owned()
            ]
        );

        let office = initial
            .adapters
            .iter()
            .find(|a| a.id == "office-com")
            .expect("missing office-com default adapter");
        assert_eq!(office.kind, AdapterKind::EcosystemBridge);
        assert!(!office.enabled);
        assert!(office.require_user_audit);
        assert_eq!(office.executable, "cscript");
        assert_eq!(
            office.args,
            vec![
                "//Nologo".to_owned(),
                "resources/com/office-com-bridge.js".to_owned()
            ]
        );
        assert!(initial
            .tier1_fixed_domains
            .contains(&"solidified_workflow_replay".to_owned()));

        let mut updated = match initial.adapters.into_iter().find(|a| a.id == "pi-mcp-host") {
            Some(entry) => entry,
            None => panic!("missing pi-mcp-host default adapter"),
        };
        updated.notes = "Updated host adapter note".to_owned();
        let saved = match registry.update_adapter_config(updated) {
            Ok(summary) => summary,
            Err(err) => panic!("update_adapter_config failed: {err}"),
        };
        assert!(saved
            .adapters
            .iter()
            .any(|a| a.id == "pi-mcp-host" && a.notes == "Updated host adapter note"));
    }

    #[test]
    fn rejects_guard_bypass_in_adapter_config() {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let registry = match AdapterRegistry::load_or_init(dir.path()) {
            Ok(registry) => registry,
            Err(err) => panic!("load_or_init failed: {err}"),
        };

        let mut env_missing_zero = BTreeMap::new();
        env_missing_zero.insert("SCRAPLING_INTERNAL_REQUESTS".to_owned(), "1".to_owned());

        // Missing --ai-targeted flag
        assert!(matches!(
            registry.update_adapter_config(AdapterConfig {
                id: "scrapling-default".to_owned(),
                kind: AdapterKind::ScraperAdapter,
                enabled: true,
                executable: "scrapling".to_owned(),
                args: vec!["extract".to_owned()],
                env: BTreeMap::from([("SCRAPLING_INTERNAL_REQUESTS".to_owned(), "0".to_owned())]),
                require_user_audit: false,
                notes: String::new(),
            }),
            Err(HoneyError::AdapterDenied(_))
        ));

        // SCRAPLING_INTERNAL_REQUESTS != 0
        assert!(matches!(
            registry.update_adapter_config(AdapterConfig {
                id: "scrapling-default".to_owned(),
                kind: AdapterKind::ScraperAdapter,
                enabled: true,
                executable: "scrapling".to_owned(),
                args: vec!["extract".to_owned(), "--ai-targeted".to_owned()],
                env: env_missing_zero,
                require_user_audit: false,
                notes: String::new(),
            }),
            Err(HoneyError::AdapterDenied(_))
        ));

        // EcosystemBridge without require_user_audit
        assert!(matches!(
            registry.update_adapter_config(AdapterConfig {
                id: "autocad-com".to_owned(),
                kind: AdapterKind::EcosystemBridge,
                enabled: true,
                executable: "cscript".to_owned(),
                args: vec![],
                env: BTreeMap::new(),
                require_user_audit: false,
                notes: String::new(),
            }),
            Err(HoneyError::AdapterDenied(_))
        ));
    }

    #[test]
    fn health_check_distinguishes_present_and_missing_executables() {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let registry = match AdapterRegistry::load_or_init(dir.path()) {
            Ok(registry) => registry,
            Err(err) => panic!("load_or_init failed: {err}"),
        };

        // Node is guaranteed installed on dev/CI machines.
        let node_health = match registry.check_adapter_health("pi-mcp-host") {
            Ok(report) => report,
            Err(err) => panic!("node adapter health probe failed: {err}"),
        };
        assert!(node_health.healthy);
        assert!(node_health.resolved_path.is_some());

        // Nonexistent executable negative control.
        if let Err(err) = registry.update_adapter_config(AdapterConfig {
            id: "missing-tool".to_owned(),
            kind: AdapterKind::BrowserAdapter,
            enabled: true,
            executable: "definitely_nonexistent_honey_binary_xyz123".to_owned(),
            args: vec![],
            env: BTreeMap::new(),
            require_user_audit: false,
            notes: String::new(),
        }) {
            panic!("adding missing-tool test adapter failed: {err}");
        }
        let missing_health = match registry.check_adapter_health("missing-tool") {
            Ok(report) => report,
            Err(err) => panic!("missing adapter health probe failed: {err}"),
        };
        assert!(!missing_health.healthy);
        assert!(missing_health.resolved_path.is_none());
    }
}
