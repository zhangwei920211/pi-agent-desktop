use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use crate::honey::error::{HoneyError, HoneyResult};

#[cfg(windows)]
use std::os::windows::process::CommandExt as _;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Expected `cua-driver` wire contract version (`cua-driver-contract`).
pub const EXPECTED_CONTRACT_VERSION: &str = "0.9.0";
/// Expected MCP protocol version negotiated during stdio initialize.
pub const EXPECTED_MCP_PROTOCOL_VERSION: &str = "2025-06-18";
/// Explicit environment override pointing directly to `cua-driver.exe`.
pub const HONEY_CUA_DRIVER_PATH_ENV: &str = "HONEY_CUA_DRIVER_PATH";

/// Inputs for deterministic sidecar binary resolution (never reads `PATH`).
#[derive(Debug, Clone, Default)]
pub struct SidecarResolveInput {
    pub env_override: Option<PathBuf>,
    pub resource_dir: Option<PathBuf>,
    pub workspace_cua_root: Option<PathBuf>,
    pub local_install_dir: Option<PathBuf>,
}

/// Source tier that produced a resolved `cua-driver` binary path.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type,
)]
#[serde(rename_all = "snake_case")]
pub enum SidecarSource {
    EnvOverride,
    BundledResource,
    WorkspaceRelease,
    WorkspaceDebug,
    InstalledLocalAppData,
}

/// Resolved `cua-driver` binary and optional elevated UIA helper sibling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarResolution {
    pub driver_exe: PathBuf,
    pub uia_helper_exe: Option<PathBuf>,
    pub source: SidecarSource,
}

/// Bounded internal telemetry events emitted by [`SidecarManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarEvent {
    HealthProbed {
        binary_path: String,
        driver_version: Option<String>,
    },
    ChildRegistered {
        pid: u32,
    },
    ShutdownCompleted {
        terminated_count: usize,
    },
}

/// IPC-safe health summary returned by `honey_sidecar_health`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SidecarHealthReport {
    pub available: bool,
    pub binary_path: Option<String>,
    pub uia_helper_path: Option<String>,
    pub source: Option<SidecarSource>,
    pub driver_version: Option<String>,
    pub contract_version: String,
    pub expected_mcp_protocol: String,
    pub contract_matched: bool,
    pub active_children: u32,
    pub message: String,
}

fn driver_executable_name() -> &'static str {
    if cfg!(windows) {
        "cua-driver.exe"
    } else {
        "cua-driver"
    }
}

fn uia_helper_executable_name() -> &'static str {
    if cfg!(windows) {
        "cua-driver-uia.exe"
    } else {
        "cua-driver-uia"
    }
}

fn sibling_uia_helper(driver_exe: &Path) -> Option<PathBuf> {
    driver_exe
        .parent()
        .map(|parent| parent.join(uia_helper_executable_name()))
        .filter(|candidate| candidate.is_file())
}

/// Resolves `cua-driver` deterministically across explicit locations; blind `PATH` lookup is forbidden.
pub fn resolve_cua_driver_binary(input: &SidecarResolveInput) -> HoneyResult<SidecarResolution> {
    let mut checked = Vec::new();

    if let Some(override_path) = input
        .env_override
        .as_ref()
        .filter(|path| !path.as_os_str().is_empty())
    {
        if override_path.is_file() {
            return Ok(SidecarResolution {
                uia_helper_exe: sibling_uia_helper(override_path),
                driver_exe: override_path.clone(),
                source: SidecarSource::EnvOverride,
            });
        }
        return Err(HoneyError::SidecarUnavailable(format!(
            "{HONEY_CUA_DRIVER_PATH_ENV} points to missing binary: {}",
            override_path.display()
        )));
    }

    if let Some(resource_dir) = &input.resource_dir {
        let bundled = resource_dir.join("bin").join(driver_executable_name());
        if bundled.is_file() {
            return Ok(SidecarResolution {
                uia_helper_exe: sibling_uia_helper(&bundled),
                driver_exe: bundled,
                source: SidecarSource::BundledResource,
            });
        }
        checked.push(bundled);
    }

    if let Some(workspace_root) = &input.workspace_cua_root {
        let release = workspace_root
            .join("rust")
            .join("target")
            .join("release")
            .join(driver_executable_name());
        if release.is_file() {
            return Ok(SidecarResolution {
                uia_helper_exe: sibling_uia_helper(&release),
                driver_exe: release,
                source: SidecarSource::WorkspaceRelease,
            });
        }
        checked.push(release);

        let debug = workspace_root
            .join("rust")
            .join("target")
            .join("debug")
            .join(driver_executable_name());
        if debug.is_file() {
            return Ok(SidecarResolution {
                uia_helper_exe: sibling_uia_helper(&debug),
                driver_exe: debug,
                source: SidecarSource::WorkspaceDebug,
            });
        }
        checked.push(debug);
    }

    if let Some(local_dir) = &input.local_install_dir {
        let installed = local_dir.join(driver_executable_name());
        if installed.is_file() {
            return Ok(SidecarResolution {
                uia_helper_exe: sibling_uia_helper(&installed),
                driver_exe: installed,
                source: SidecarSource::InstalledLocalAppData,
            });
        }
        checked.push(installed);
    }

    let searched = if checked.is_empty() {
        "<no explicit sidecar roots configured>".to_owned()
    } else {
        checked
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    Err(HoneyError::SidecarUnavailable(format!(
        "cua-driver binary not found in explicit locations (PATH lookup forbidden): {searched}"
    )))
}

/// Validates manifest/version output from a resolved `cua-driver` binary.
pub fn validate_sidecar_probe_output(
    resolution: &SidecarResolution,
    manifest_stdout: Option<&str>,
    version_stdout: Option<&str>,
    active_children: u32,
) -> HoneyResult<SidecarHealthReport> {
    let mut driver_version: Option<String> = None;
    let mut observed_contract: Option<String> = None;

    if let Some(raw_manifest) = manifest_stdout.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw_manifest) {
            if let Some(ver) = value.get("binary_version").and_then(|v| v.as_str()) {
                driver_version = Some(ver.to_owned());
            }
            if let Some(contract) = value.get("contract_version").and_then(|v| v.as_str()) {
                observed_contract = Some(contract.to_owned());
            }
        }
    }

    if driver_version.is_none() {
        driver_version = version_stdout
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }

    if let Some(contract) = &observed_contract {
        if contract != EXPECTED_CONTRACT_VERSION {
            return Err(HoneyError::ContractMismatch(format!(
                "cua-driver contract version `{contract}` does not match expected `{EXPECTED_CONTRACT_VERSION}`"
            )));
        }
    }

    Ok(SidecarHealthReport {
        available: true,
        binary_path: Some(resolution.driver_exe.to_string_lossy().into_owned()),
        uia_helper_path: resolution
            .uia_helper_exe
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        source: Some(resolution.source),
        driver_version,
        contract_version: EXPECTED_CONTRACT_VERSION.to_owned(),
        expected_mcp_protocol: EXPECTED_MCP_PROTOCOL_VERSION.to_owned(),
        contract_matched: true,
        active_children,
        message: "cua-driver resolved explicitly and ready".to_owned(),
    })
}

fn hidden_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Manages explicit `cua-driver` sidecar resolution, child tracking, and host-exit cleanup.
#[derive(Clone)]
pub struct SidecarManager {
    resolve_input: Arc<Mutex<SidecarResolveInput>>,
    children: Arc<Mutex<Vec<Child>>>,
    event_tx: mpsc::Sender<SidecarEvent>,
    _event_rx: Arc<Mutex<mpsc::Receiver<SidecarEvent>>>,
}

impl SidecarManager {
    /// Builds a [`SidecarManager`] with explicit search roots and bounded internal event channel.
    pub fn new(resolve_input: SidecarResolveInput) -> Self {
        let (event_tx, event_rx) = mpsc::channel(32);
        Self {
            resolve_input: Arc::new(Mutex::new(resolve_input)),
            children: Arc::new(Mutex::new(Vec::new())),
            event_tx,
            _event_rx: Arc::new(Mutex::new(event_rx)),
        }
    }

    /// Reads default resolution roots for Honey on this host (`HONEY_CUA_DRIVER_PATH` -> resource -> workspace).
    pub fn from_app_paths(resource_dir: Option<PathBuf>) -> Self {
        let env_override = std::env::var_os(HONEY_CUA_DRIVER_PATH_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let workspace_cua_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../cua/libs/cua-driver")
            .canonicalize()
            .ok();
        #[cfg(windows)]
        let local_install_dir = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(|dir| PathBuf::from(dir).join("Programs/Cua/cua-driver/bin"));
        #[cfg(not(windows))]
        let local_install_dir = None;
        Self::new(SidecarResolveInput {
            env_override,
            resource_dir,
            workspace_cua_root,
            local_install_dir,
        })
    }

    /// Resolves the active `cua-driver` binary without touching `PATH`.
    pub fn resolve_binary(&self) -> HoneyResult<SidecarResolution> {
        let guard = self
            .resolve_input
            .lock()
            .map_err(|err| HoneyError::Internal(format!("sidecar resolver mutex poisoned: {err}")))?;
        resolve_cua_driver_binary(&guard)
    }

    /// Tracks a spawned sidecar child process so it is killed and reaped on host exit.
    pub fn register_child(&self, child: Child) -> HoneyResult<()> {
        let pid = child.id();
        let mut guard = self
            .children
            .lock()
            .map_err(|err| HoneyError::Internal(format!("sidecar children mutex poisoned: {err}")))?;
        prune_finished_children(&mut guard);
        guard.push(child);
        let _ = self.event_tx.try_send(SidecarEvent::ChildRegistered { pid });
        Ok(())
    }

    /// Returns the number of currently live tracked sidecar child processes.
    pub fn active_child_count(&self) -> HoneyResult<u32> {
        let mut guard = self
            .children
            .lock()
            .map_err(|err| HoneyError::Internal(format!("sidecar children mutex poisoned: {err}")))?;
        prune_finished_children(&mut guard);
        Ok(u32::try_from(guard.len()).unwrap_or(u32::MAX))
    }

    /// Terminates and reaps all tracked sidecar child processes (`RunEvent::Exit`).
    pub fn shutdown_all(&self) -> HoneyResult<usize> {
        let tracked = {
            let mut guard = self.children.lock().map_err(|err| {
                HoneyError::Internal(format!("sidecar children mutex poisoned: {err}"))
            })?;
            std::mem::take(&mut *guard)
        };

        let mut terminated = 0_usize;
        for mut child in tracked {
            match child.try_wait() {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    terminated += 1;
                }
            }
        }

        let _ = self.event_tx.try_send(SidecarEvent::ShutdownCompleted {
            terminated_count: terminated,
        });
        Ok(terminated)
    }

    /// Probes the resolved sidecar executable (`manifest` + `--version`) and verifies contract version.
    pub fn probe_health(&self) -> HoneyResult<SidecarHealthReport> {
        let resolution = self.resolve_binary()?;
        let active_children = self.active_child_count()?;

        let manifest_out = hidden_command(&resolution.driver_exe)
            .arg("manifest")
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned());

        let version_out = hidden_command(&resolution.driver_exe)
            .arg("--version")
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned());

        let report = validate_sidecar_probe_output(
            &resolution,
            manifest_out.as_deref(),
            version_out.as_deref(),
            active_children,
        )?;

        let _ = self.event_tx.try_send(SidecarEvent::HealthProbed {
            binary_path: resolution.driver_exe.to_string_lossy().into_owned(),
            driver_version: report.driver_version.clone(),
        });

        Ok(report)
    }
}

fn prune_finished_children(children: &mut Vec<Child>) {
    children.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolver_honors_explicit_priority_and_rejects_missing_override() {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let exe_name = driver_executable_name();
        let uia_name = uia_helper_executable_name();

        let env_bin = dir.path().join("override").join(exe_name);
        let res_bin = dir.path().join("resources").join("bin").join(exe_name);
        let rel_bin = dir
            .path()
            .join("workspace/rust/target/release")
            .join(exe_name);
        let dbg_bin = dir
            .path()
            .join("workspace/rust/target/debug")
            .join(exe_name);

        for file in [&env_bin, &res_bin, &rel_bin, &dbg_bin] {
            if let Some(parent) = file.parent() {
                if let Err(err) = std::fs::create_dir_all(parent) {
                    panic!("create_dir_all failed: {err}");
                }
            }
            if let Err(err) = std::fs::write(file, b"stub") {
                panic!("write stub failed: {err}");
            }
        }
        if let Some(parent) = res_bin.parent() {
            if let Err(err) = std::fs::write(parent.join(uia_name), b"uia") {
                panic!("write uia stub failed: {err}");
            }
        }

        // Priority 1: env override wins over resource & workspace.
        let r1 = resolve_cua_driver_binary(&SidecarResolveInput {
            env_override: Some(env_bin.clone()),
            resource_dir: Some(dir.path().join("resources")),
            workspace_cua_root: Some(dir.path().join("workspace")),
            local_install_dir: None,
        });
        assert!(matches!(r1, Ok(ref r) if r.driver_exe == env_bin && r.source == SidecarSource::EnvOverride));

        // Fail closed if explicit override path is missing (must NOT fall back).
        let r_bad_override = resolve_cua_driver_binary(&SidecarResolveInput {
            env_override: Some(dir.path().join("does-not-exist").join(exe_name)),
            resource_dir: Some(dir.path().join("resources")),
            workspace_cua_root: Some(dir.path().join("workspace")),
            local_install_dir: None,
        });
        assert!(matches!(r_bad_override, Err(HoneyError::SidecarUnavailable(_))));

        // Priority 2: bundled resource_dir/bin + sibling UIA helper.
        let r2 = resolve_cua_driver_binary(&SidecarResolveInput {
            env_override: None,
            resource_dir: Some(dir.path().join("resources")),
            workspace_cua_root: Some(dir.path().join("workspace")),
            local_install_dir: None,
        });
        assert!(matches!(
            r2,
            Ok(ref r) if r.driver_exe == res_bin
                && r.source == SidecarSource::BundledResource
                && r.uia_helper_exe.is_some()
        ));

        // Priority 3: workspace release over workspace debug.
        let r3 = resolve_cua_driver_binary(&SidecarResolveInput {
            env_override: None,
            resource_dir: Some(dir.path().join("empty-resources")),
            workspace_cua_root: Some(dir.path().join("workspace")),
            local_install_dir: None,
        });
        assert!(matches!(r3, Ok(ref r) if r.driver_exe == rel_bin && r.source == SidecarSource::WorkspaceRelease));

        // Priority 5: explicit LOCALAPPDATA Programs\Cua\cua-driver\bin fallback.
        let local_bin_dir = dir.path().join("localappdata-bin");
        let local_bin = local_bin_dir.join(exe_name);
        if let Err(err) = std::fs::create_dir_all(&local_bin_dir) {
            panic!("create_dir_all failed: {err}");
        }
        if let Err(err) = std::fs::write(&local_bin, b"stub") {
            panic!("write local stub failed: {err}");
        }
        let r5 = resolve_cua_driver_binary(&SidecarResolveInput {
            env_override: None,
            resource_dir: Some(dir.path().join("empty-resources")),
            workspace_cua_root: Some(dir.path().join("empty-workspace")),
            local_install_dir: Some(local_bin_dir),
        });
        assert!(matches!(r5, Ok(ref r) if r.driver_exe == local_bin && r.source == SidecarSource::InstalledLocalAppData));

        // Negative control: empty explicit locations return SidecarUnavailable (never falls back to PATH).
        let r_none = resolve_cua_driver_binary(&SidecarResolveInput {
            env_override: None,
            resource_dir: Some(dir.path().join("empty-resources")),
            workspace_cua_root: Some(dir.path().join("empty-workspace")),
            local_install_dir: Some(dir.path().join("empty-localappdata")),
        });
        assert!(matches!(r_none, Err(HoneyError::SidecarUnavailable(_))));
    }

    #[test]
    fn manifest_probe_rejects_contract_mismatch_and_parses_valid_report() {
        let resolution = SidecarResolution {
            driver_exe: PathBuf::from(r"C:\Honey\resources\bin\cua-driver.exe"),
            uia_helper_exe: None,
            source: SidecarSource::BundledResource,
        };

        let mismatch = validate_sidecar_probe_output(
            &resolution,
            Some(r#"{"binary_version":"0.41.1","contract_version":"0.5.0"}"#),
            None,
            0,
        );
        assert!(matches!(mismatch, Err(HoneyError::ContractMismatch(_))));

        let valid = validate_sidecar_probe_output(
            &resolution,
            Some(r#"{"binary_version":"0.55.0","contract_version":"0.9.0"}"#),
            Some("cua-driver 0.55.0"),
            1,
        );
        match valid {
            Ok(report) => {
                assert!(report.available);
                assert!(report.contract_matched);
                assert_eq!(report.driver_version.as_deref(), Some("0.55.0"));
                assert_eq!(report.contract_version, EXPECTED_CONTRACT_VERSION);
                assert_eq!(report.active_children, 1);
            }
            Err(err) => panic!("expected valid probe report, got {err}"),
        }
    }

    #[test]
    fn sidecar_shutdown_terminates_spawned_child_process() {
        let manager = SidecarManager::new(SidecarResolveInput::default());
        let mut cmd = Command::new("node");
        cmd.args(["-e", "setTimeout(() => {}, 30000)"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => panic!("failed to spawn node sleep child for cleanup test: {err}"),
        };
        if let Err(err) = manager.register_child(child) {
            panic!("register_child failed: {err}");
        }

        assert_eq!(manager.active_child_count(), Ok(1));
        assert_eq!(manager.shutdown_all(), Ok(1));
        assert_eq!(manager.active_child_count(), Ok(0));
    }
}
