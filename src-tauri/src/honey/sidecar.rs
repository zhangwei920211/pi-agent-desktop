use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::honey::error::{HoneyError, HoneyResult};

#[cfg(windows)]
use std::os::windows::process::CommandExt as _;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Expected `cua-driver` legacy wire contract version (`cua-driver-contract`).
pub const EXPECTED_CONTRACT_VERSION: &str = "0.9.0";
/// Expected `cua-driver manifest` schema version.
pub const EXPECTED_MANIFEST_SCHEMA_VERSION: &str = "1";
/// Expected MCP protocol version negotiated during stdio initialize.
pub const EXPECTED_MCP_PROTOCOL_VERSION: &str = "2025-06-18";
/// Expected MCP `serverInfo.name` reported by `cua-driver`.
pub const EXPECTED_MCP_SERVER_NAME: &str = "cua-driver";
/// Required MCP tool names verified during `SidecarManager::probe_health()`.
pub const REQUIRED_MCP_TOOLS: &[&str] = &[
    "list_apps",
    "list_windows",
    "get_window_state",
    "click",
    "drag",
    "scroll",
    "type_text",
    "hotkey",
    "verify_state",
];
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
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
        let resources = resource_dir.join("resources");
        let bundled = if resources.join("bin").is_dir() {
            resources.as_path()
        } else {
            resource_dir.as_path()
        }
        .join("bin")
        .join(driver_executable_name());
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

/// Live MCP `initialize` + `tools/list` probe result used by [`validate_sidecar_probe_with_mcp`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpProbeOutcome {
    pub protocol_version: String,
    pub server_name: String,
    pub server_version: Option<String>,
    pub tool_names: Vec<String>,
}

/// Validates manifest/version output from a resolved `cua-driver` binary without an MCP handshake.
///
/// Without a verified [`McpProbeOutcome`], `contract_matched` is strictly `false` (never false-green).
pub fn validate_sidecar_probe_output(
    resolution: &SidecarResolution,
    manifest_stdout: Option<&str>,
    version_stdout: Option<&str>,
    active_children: u32,
) -> HoneyResult<SidecarHealthReport> {
    validate_sidecar_probe_with_mcp(
        resolution,
        manifest_stdout,
        version_stdout,
        None,
        active_children,
    )
}

/// Validates manifest JSON (`schema_version == "1"`, `mcp_invocation.args` contains `"mcp"`,
/// optional `contract_version == EXPECTED_CONTRACT_VERSION`) AND optional live MCP `initialize`
/// + `tools/list` capabilities.
pub fn validate_sidecar_probe_with_mcp(
    resolution: &SidecarResolution,
    manifest_stdout: Option<&str>,
    version_stdout: Option<&str>,
    mcp_probe: Option<&McpProbeOutcome>,
    active_children: u32,
) -> HoneyResult<SidecarHealthReport> {
    let raw_manifest = manifest_stdout
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            HoneyError::ContractMismatch(
                "cua-driver manifest output is missing or empty".to_owned(),
            )
        })?;

    let manifest_json: serde_json::Value = serde_json::from_str(raw_manifest).map_err(|err| {
        HoneyError::ContractMismatch(format!("cua-driver manifest output is invalid JSON: {err}"))
    })?;

    let schema_version = manifest_json
        .get("schema_version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            HoneyError::ContractMismatch("cua-driver manifest missing `schema_version`".to_owned())
        })?;

    if schema_version != EXPECTED_MANIFEST_SCHEMA_VERSION {
        return Err(HoneyError::ContractMismatch(format!(
            "cua-driver manifest schema_version `{schema_version}` does not match expected `{EXPECTED_MANIFEST_SCHEMA_VERSION}`"
        )));
    }

    let has_mcp_arg = manifest_json
        .get("mcp_invocation")
        .and_then(|m| m.get("args"))
        .and_then(|a| a.as_array())
        .is_some_and(|args| args.iter().any(|item| item.as_str() == Some("mcp")));
    if !has_mcp_arg {
        return Err(HoneyError::ContractMismatch(
            "cua-driver manifest missing `mcp_invocation.args` containing `mcp`".to_owned(),
        ));
    }

    let mut driver_version = manifest_json
        .get("binary_version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if driver_version.is_none() {
        driver_version = mcp_probe
            .and_then(|m| m.server_version.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }

    if driver_version.is_none() {
        driver_version = version_stdout
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }

    let observed_contract = manifest_json
        .get("contract_version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Some(contract) = &observed_contract {
        if contract != EXPECTED_CONTRACT_VERSION {
            return Err(HoneyError::ContractMismatch(format!(
                "cua-driver contract version `{contract}` does not match expected `{EXPECTED_CONTRACT_VERSION}`"
            )));
        }
    }

    let (contract_version, contract_matched, message) = if let Some(mcp) = mcp_probe {
        let proto = mcp.protocol_version.trim();
        if proto != EXPECTED_MCP_PROTOCOL_VERSION {
            return Err(HoneyError::ContractMismatch(format!(
                "cua-driver MCP protocolVersion `{proto}` does not match expected `{EXPECTED_MCP_PROTOCOL_VERSION}`"
            )));
        }
        let server_name = mcp.server_name.trim();
        if server_name != EXPECTED_MCP_SERVER_NAME {
            return Err(HoneyError::ContractMismatch(format!(
                "cua-driver MCP serverInfo.name `{server_name}` does not match expected `{EXPECTED_MCP_SERVER_NAME}`"
            )));
        }
        let missing_tools: Vec<&str> = REQUIRED_MCP_TOOLS
            .iter()
            .copied()
            .filter(|req| !mcp.tool_names.iter().any(|name| name == req))
            .collect();
        if !missing_tools.is_empty() {
            return Err(HoneyError::ContractMismatch(format!(
                "cua-driver MCP tools/list missing required tool(s): {}",
                missing_tools.join(", ")
            )));
        }

        let resolved_contract =
            observed_contract.unwrap_or_else(|| format!("mcp-schema-v{schema_version}/{proto}"));
        (
            resolved_contract,
            true,
            "cua-driver manifest and MCP capabilities verified".to_owned(),
        )
    } else {
        let unverified_contract = observed_contract.unwrap_or_else(|| "unverified-mcp".to_owned());
        (
            unverified_contract,
            false,
            "cua-driver manifest validated; MCP initialize/tools probe not run".to_owned(),
        )
    };

    Ok(SidecarHealthReport {
        available: true,
        binary_path: Some(resolution.driver_exe.to_string_lossy().into_owned()),
        uia_helper_path: resolution
            .uia_helper_exe
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        source: Some(resolution.source),
        driver_version,
        contract_version,
        expected_mcp_protocol: EXPECTED_MCP_PROTOCOL_VERSION.to_owned(),
        contract_matched,
        active_children,
        message,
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
}

impl SidecarManager {
    /// Builds a [`SidecarManager`] with explicit search roots and tracked child registry.
    pub fn new(resolve_input: SidecarResolveInput) -> Self {
        Self {
            resolve_input: Arc::new(Mutex::new(resolve_input)),
            children: Arc::new(Mutex::new(Vec::new())),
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
        let guard = self.resolve_input.lock().map_err(|err| {
            HoneyError::Internal(format!("sidecar resolver mutex poisoned: {err}"))
        })?;
        resolve_cua_driver_binary(&guard)
    }

    /// Tracks a spawned sidecar child process so it is killed and reaped on host exit.
    pub fn register_child(&self, child: Child) -> HoneyResult<()> {
        let mut guard = self.children.lock().map_err(|err| {
            HoneyError::Internal(format!("sidecar children mutex poisoned: {err}"))
        })?;
        prune_finished_children(&mut guard);
        guard.push(child);
        Ok(())
    }

    /// Returns the number of currently live tracked sidecar child processes.
    pub fn active_child_count(&self) -> HoneyResult<u32> {
        let mut guard = self.children.lock().map_err(|err| {
            HoneyError::Internal(format!("sidecar children mutex poisoned: {err}"))
        })?;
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

        Ok(terminated)
    }

    /// Probes the resolved sidecar executable (`manifest`, `--version`, and live MCP `initialize` + `tools/list`)
    /// and verifies manifest + MCP contract compatibility.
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

        let mcp_probe = probe_mcp_capabilities(&resolution.driver_exe)?;

        let report = validate_sidecar_probe_with_mcp(
            &resolution,
            manifest_out.as_deref(),
            version_out.as_deref(),
            Some(&mcp_probe),
            active_children,
        )?;

        Ok(report)
    }
}

struct ProbeChildGuard {
    child: Option<Child>,
}

impl ProbeChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }
}

impl Drop for ProbeChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if !matches!(child.try_wait(), Ok(Some(_))) {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

fn probe_mcp_capabilities(driver_exe: &Path) -> HoneyResult<McpProbeOutcome> {
    let mut cmd = Command::new(driver_exe);
    cmd.args(["mcp", "--direct"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn().map_err(|err| {
        HoneyError::SidecarUnavailable(format!(
            "failed to spawn cua-driver MCP probe {}: {err}",
            driver_exe.display()
        ))
    })?;

    let mut stdin = child.stdin.take().ok_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        HoneyError::SidecarUnavailable("cua-driver MCP probe missing piped stdin".to_owned())
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        HoneyError::SidecarUnavailable("cua-driver MCP probe missing piped stdout".to_owned())
    })?;

    let _guard = ProbeChildGuard::new(child);

    let (line_tx, line_rx) = std::sync::mpsc::sync_channel::<HoneyResult<String>>(16);
    std::thread::Builder::new()
        .name("honey-cua-probe".to_owned())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = line_tx.send(Err(HoneyError::SidecarUnavailable(
                            "cua-driver MCP probe closed stdout unexpectedly".to_owned(),
                        )));
                        break;
                    }
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if line_tx.send(Ok(trimmed.to_owned())).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = line_tx.send(Err(HoneyError::SidecarUnavailable(format!(
                            "cua-driver MCP probe stdout read failed: {err}"
                        ))));
                        break;
                    }
                }
            }
        })
        .map_err(|err| {
            HoneyError::Internal(format!("failed to start cua probe reader thread: {err}"))
        })?;

    let init_res = send_and_wait_probe_rpc(
        &mut stdin,
        &line_rx,
        1,
        "initialize",
        &serde_json::json!({
            "protocolVersion": EXPECTED_MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "honey-desktop-probe",
                "version": env!("CARGO_PKG_VERSION")
            }
        }),
    )?;

    let protocol_version = init_res
        .get("protocolVersion")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    let server_info = init_res.get("serverInfo");
    let server_name = server_info
        .and_then(|s| s.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    let server_version = server_info
        .and_then(|s| s.get("version"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let notif = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
        "params": {}
    });
    let notif_line = serde_json::to_string(&notif).map_err(|err| {
        HoneyError::Internal(format!(
            "failed to encode MCP initialized notification: {err}"
        ))
    })?;
    writeln!(stdin, "{notif_line}").map_err(|err| {
        HoneyError::SidecarUnavailable(format!("cua-driver MCP probe stdin write failed: {err}"))
    })?;
    stdin.flush().map_err(|err| {
        HoneyError::SidecarUnavailable(format!("cua-driver MCP probe stdin flush failed: {err}"))
    })?;

    let tools_res = send_and_wait_probe_rpc(
        &mut stdin,
        &line_rx,
        2,
        "tools/list",
        &serde_json::json!({}),
    )?;

    let tool_names = tools_res
        .get("tools")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.get("name").and_then(|n| n.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Ok(McpProbeOutcome {
        protocol_version,
        server_name,
        server_version,
        tool_names,
    })
}

fn send_and_wait_probe_rpc(
    stdin: &mut std::process::ChildStdin,
    line_rx: &std::sync::mpsc::Receiver<HoneyResult<String>>,
    id: u64,
    method: &str,
    params: &serde_json::Value,
) -> HoneyResult<serde_json::Value> {
    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params
    });
    let encoded = serde_json::to_string(&payload).map_err(|err| {
        HoneyError::Internal(format!("failed to encode MCP probe JSON-RPC: {err}"))
    })?;
    writeln!(stdin, "{encoded}").map_err(|err| {
        HoneyError::SidecarUnavailable(format!("cua-driver MCP probe stdin write failed: {err}"))
    })?;
    stdin.flush().map_err(|err| {
        HoneyError::SidecarUnavailable(format!("cua-driver MCP probe stdin flush failed: {err}"))
    })?;

    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    loop {
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .unwrap_or(Duration::ZERO);
        if remaining.is_zero() {
            return Err(HoneyError::SidecarUnavailable(format!(
                "cua-driver MCP probe `{method}` timed out after 8s"
            )));
        }
        let line = line_rx.recv_timeout(remaining).map_err(|err| {
            HoneyError::SidecarUnavailable(format!(
                "cua-driver MCP probe `{method}` timed out or closed: {err}"
            ))
        })??;
        let msg: serde_json::Value = serde_json::from_str(&line).map_err(|err| {
            HoneyError::ContractMismatch(format!(
                "cua-driver MCP probe returned invalid JSON: {err}"
            ))
        })?;
        if msg.get("id").and_then(|v| v.as_u64()) != Some(id) {
            continue;
        }
        if let Some(err_obj) = msg.get("error") {
            let err_msg = err_obj
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown MCP error");
            return Err(HoneyError::ContractMismatch(format!(
                "cua-driver MCP probe `{method}` failed: {err_msg}"
            )));
        }
        return Ok(msg
            .get("result")
            .cloned()
            .unwrap_or(serde_json::Value::Null));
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
        assert!(
            matches!(r1, Ok(ref r) if r.driver_exe == env_bin && r.source == SidecarSource::EnvOverride)
        );

        // Fail closed if explicit override path is missing (must NOT fall back).
        let r_bad_override = resolve_cua_driver_binary(&SidecarResolveInput {
            env_override: Some(dir.path().join("does-not-exist").join(exe_name)),
            resource_dir: Some(dir.path().join("resources")),
            workspace_cua_root: Some(dir.path().join("workspace")),
            local_install_dir: None,
        });
        assert!(matches!(
            r_bad_override,
            Err(HoneyError::SidecarUnavailable(_))
        ));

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
        assert!(
            matches!(r3, Ok(ref r) if r.driver_exe == rel_bin && r.source == SidecarSource::WorkspaceRelease)
        );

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
        assert!(
            matches!(r5, Ok(ref r) if r.driver_exe == local_bin && r.source == SidecarSource::InstalledLocalAppData)
        );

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

        let valid_mcp = McpProbeOutcome {
            protocol_version: EXPECTED_MCP_PROTOCOL_VERSION.to_owned(),
            server_name: EXPECTED_MCP_SERVER_NAME.to_owned(),
            server_version: Some("0.73.3".to_owned()),
            tool_names: REQUIRED_MCP_TOOLS.iter().map(|s| (*s).to_owned()).collect(),
        };

        // 1. Missing/invalid manifest fails closed with ContractMismatch.
        assert!(matches!(
            validate_sidecar_probe_output(&resolution, None, None, 0),
            Err(HoneyError::ContractMismatch(_))
        ));
        assert!(matches!(
            validate_sidecar_probe_output(&resolution, Some("not-json"), None, 0),
            Err(HoneyError::ContractMismatch(_))
        ));

        // 2. Wrong schema_version or missing mcp_invocation.args "mcp" fails closed.
        assert!(matches!(
            validate_sidecar_probe_output(
                &resolution,
                Some(
                    r#"{"schema_version":"2","binary_version":"0.73.3","mcp_invocation":{"args":["mcp"]}}"#
                ),
                None,
                0,
            ),
            Err(HoneyError::ContractMismatch(_))
        ));
        assert!(matches!(
            validate_sidecar_probe_output(
                &resolution,
                Some(
                    r#"{"schema_version":"1","binary_version":"0.73.3","mcp_invocation":{"args":["serve"]}}"#
                ),
                None,
                0,
            ),
            Err(HoneyError::ContractMismatch(_))
        ));

        // 3. Explicit contract_version mismatch fails closed.
        let mismatch = validate_sidecar_probe_output(
            &resolution,
            Some(
                r#"{"schema_version":"1","binary_version":"0.41.1","contract_version":"0.5.0","mcp_invocation":{"args":["mcp"]}}"#,
            ),
            None,
            0,
        );
        assert!(matches!(mismatch, Err(HoneyError::ContractMismatch(_))));

        // 4. Without MCP probe, missing contract_version MUST NOT report false-green contract_matched=true.
        let manifest_only = validate_sidecar_probe_output(
            &resolution,
            Some(r#"{"schema_version":"1","binary_version":"0.73.3","mcp_invocation":{"command":"cua-driver.exe","args":["mcp"]}}"#),
            None,
            0,
        )
        .expect("manifest-only report");
        assert!(!manifest_only.contract_matched);

        // 5. Live 0.73.3 schema (no contract_version) + valid MCP initialize/tools/list -> contract_matched=true with "mcp-schema-v1/2025-06-18".
        let live_073 = validate_sidecar_probe_with_mcp(
            &resolution,
            Some(r#"{"schema_version":"1","binary_version":"0.73.3","mcp_invocation":{"command":"cua-driver.exe","args":["mcp"]}}"#),
            None,
            Some(&valid_mcp),
            1,
        )
        .expect("valid 0.73.3 probe");
        assert!(live_073.available);
        assert!(live_073.contract_matched);
        assert_eq!(live_073.driver_version.as_deref(), Some("0.73.3"));
        assert_eq!(live_073.contract_version, "mcp-schema-v1/2025-06-18");
        assert_eq!(live_073.active_children, 1);

        // 6. Legacy manifest with matching contract_version="0.9.0" + valid MCP -> preserves "0.9.0".
        let legacy_ok = validate_sidecar_probe_with_mcp(
            &resolution,
            Some(r#"{"schema_version":"1","binary_version":"0.55.0","contract_version":"0.9.0","mcp_invocation":{"args":["mcp"]}}"#),
            Some("cua-driver 0.55.0"),
            Some(&valid_mcp),
            1,
        )
        .expect("valid legacy probe");
        assert!(legacy_ok.contract_matched);
        assert_eq!(legacy_ok.contract_version, EXPECTED_CONTRACT_VERSION);

        // 7. MCP protocolVersion, serverInfo.name, and missing required tool negative controls.
        let bad_proto = McpProbeOutcome {
            protocol_version: "2024-11-05".to_owned(),
            ..valid_mcp.clone()
        };
        assert!(matches!(
            validate_sidecar_probe_with_mcp(
                &resolution,
                Some(
                    r#"{"schema_version":"1","binary_version":"0.73.3","mcp_invocation":{"args":["mcp"]}}"#
                ),
                None,
                Some(&bad_proto),
                0,
            ),
            Err(HoneyError::ContractMismatch(_))
        ));

        let bad_server = McpProbeOutcome {
            server_name: "other-driver".to_owned(),
            ..valid_mcp.clone()
        };
        assert!(matches!(
            validate_sidecar_probe_with_mcp(
                &resolution,
                Some(
                    r#"{"schema_version":"1","binary_version":"0.73.3","mcp_invocation":{"args":["mcp"]}}"#
                ),
                None,
                Some(&bad_server),
                0,
            ),
            Err(HoneyError::ContractMismatch(_))
        ));

        let mut missing_tool = valid_mcp;
        missing_tool.tool_names.retain(|t| t != "verify_state");
        assert!(matches!(
            validate_sidecar_probe_with_mcp(
                &resolution,
                Some(
                    r#"{"schema_version":"1","binary_version":"0.73.3","mcp_invocation":{"args":["mcp"]}}"#
                ),
                None,
                Some(&missing_tool),
                0,
            ),
            Err(HoneyError::ContractMismatch(_))
        ));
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
