//! Private stdio workers. No unfiltered MCP dispatch is exposed to the webview.
use super::{
    cua_gateway::{extract_mcp_tool_payload, CuaRpcTransport, StdioCuaTransport},
    error::{HoneyError, HoneyResult},
    input_arbiter,
    sidecar::{SidecarManager, SidecarResolveInput},
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub const CUA: &str = "cua";
pub const AD: &str = "agent-desktop";
pub const WIN: &str = "windows-mcp";
pub const IDS: [&str; 3] = [CUA, AD, WIN];
const ALLOWED: &str = "ControlStatus,Screenshot,Click,Scroll,Shortcut,Move,Type";
#[derive(Clone, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EngineInfo {
    pub id: String,
    pub enabled: bool,
    pub installed: bool,
    pub ready: bool,
    pub failures: u32,
    pub last_route: String,
}
struct Worker {
    rpc: StdioCuaTransport,
    tools: Vec<String>,
    used: Instant,
}
#[derive(Default)]
struct Slot {
    worker: Option<Worker>,
    failures: u32,
    until: Option<Instant>,
}
#[derive(Default)]
struct Stats {
    ok: u32,
    total: u32,
    ms: f64,
}
pub struct Engines {
    root: PathBuf,
    config: PathBuf,
    cua: SidecarManager,
    slots: BTreeMap<&'static str, Mutex<Slot>>,
    live: Mutex<HashMap<String, SidecarManager>>,
    disabled: Mutex<Vec<String>>,
    stats: Mutex<HashMap<String, Stats>>,
    last: Mutex<String>,
}
fn unavailable(msg: impl Into<String>) -> HoneyError {
    HoneyError::AdapterUnavailable(msg.into())
}

impl Engines {
    pub fn new(root: Option<PathBuf>, data: PathBuf, cua: SidecarManager) -> Arc<Self> {
        let root = root.unwrap_or_default();
        let bin = if root.join("resources/bin").is_dir() {
            root.join("resources/bin")
        } else {
            root.join("bin")
        };
        let config = data.join("disabled-engines.json");
        let disabled = match std::fs::read(&config) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|_| IDS.map(String::from).to_vec()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(_) => IDS.map(String::from).to_vec(),
        };
        let this = Arc::new(Self {
            root: bin,
            config,
            cua,
            slots: IDS
                .into_iter()
                .map(|k| (k, Mutex::new(Slot::default())))
                .collect(),
            live: Mutex::default(),
            disabled: Mutex::new(disabled),
            stats: Mutex::default(),
            last: Mutex::default(),
        });
        let weak = Arc::downgrade(&this);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(15));
            let Some(s) = weak.upgrade() else { break };
            for slot in s.slots.values() {
                if let Ok(mut guard) = slot.try_lock() {
                    if guard
                        .worker
                        .as_ref()
                        .is_some_and(|w| w.used.elapsed().as_secs() >= 300)
                    {
                        guard.worker = None;
                    }
                }
            }
        });
        this
    }
    fn path(&self, id: &str) -> HoneyResult<PathBuf> {
        match id {
            CUA => Ok(self.cua.resolve_binary()?.driver_exe),
            AD => Ok(self.root.join("agent-desktop/agent-desktop.exe")),
            WIN => Ok(self.root.join("windows-mcp/python.exe")),
            _ => Err(unavailable("unknown engine")),
        }
    }
    pub fn disabled(&self) -> Vec<String> {
        self.disabled
            .lock()
            .map(|v| v.clone())
            .unwrap_or_else(|_| IDS.map(String::from).to_vec())
    }
    pub fn enable(&self, id: &str, enabled: bool) -> HoneyResult<()> {
        let slot = self
            .slots
            .get(id)
            .ok_or_else(|| unavailable("unknown engine"))?;
        let mut guard = slot
            .lock()
            .map_err(|err| unavailable(format!("engine slot mutex poisoned ({id}): {err}")))?;
        let mut current = self
            .disabled
            .lock()
            .map_err(|err| unavailable(format!("engine settings mutex poisoned: {err}")))?;
        let mut next = current.clone();
        next.retain(|s| s != id);
        if !enabled {
            next.push(id.into());
        }
        let bytes = serde_json::to_vec(&next)
            .map_err(|err| unavailable(format!("failed to serialize engine settings: {err}")))?;
        std::fs::write(&self.config, bytes)?;
        *current = next;
        *guard = Slot::default();
        Ok(())
    }
    pub fn info(&self) -> Vec<EngineInfo> {
        let disabled = self.disabled();
        IDS.iter()
            .map(|&id| {
                let s = self.slots[id].try_lock().ok();
                EngineInfo {
                    id: id.into(),
                    enabled: !disabled.iter().any(|k| k == id),
                    installed: self.path(id).is_ok_and(|p| p.is_file()),
                    ready: s.as_ref().is_some_and(|g| g.worker.is_some()),
                    failures: s.map_or(0, |g| g.failures),
                    last_route: self.last.lock().map(|s| s.clone()).unwrap_or_default(),
                }
            })
            .collect()
    }
    pub fn stop(&self) {
        if let Ok(mut live) = self.live.lock() {
            for (_, manager) in live.drain() {
                let _ = manager.shutdown_all();
            }
        }
        for slot in self.slots.values() {
            if let Ok(mut g) = slot.try_lock() {
                g.worker = None;
            }
        }
    }
    fn launch(&self, id: &str) -> HoneyResult<Worker> {
        let path = self.path(id)?;
        if !path.is_absolute() || !path.is_file() {
            return Err(unavailable(id));
        }
        let mut cmd = Command::new(&path);
        match id {
            CUA => {
                cmd.args(["mcp", "--direct"]);
            }
            WIN => {
                if !self
                    .root
                    .join("windows-mcp/Lib/site-packages/windows_mcp-0.9.1.dist-info")
                    .is_dir()
                {
                    return Err(unavailable("windows-mcp version mismatch"));
                }
                cmd.args([
                    "-B",
                    "-m",
                    "windows_mcp",
                    "serve",
                    "--transport",
                    "stdio",
                    "--no-control",
                    "--tools",
                    ALLOWED,
                ])
                .env("ANONYMIZED_TELEMETRY", "false")
                .env("WINDOWS_MCP_DISABLE_FLASH", "1");
            }
            AD => {
                cmd.arg("mcp");
            }
            _ => return Err(unavailable(id)),
        }
        let owner = SidecarManager::new(SidecarResolveInput::default());
        let rpc = StdioCuaTransport::launch(
            cmd,
            owner.clone(),
            match id {
                AD => "agent-desktop",
                WIN => "windows-mcp",
                _ => super::sidecar::EXPECTED_MCP_SERVER_NAME,
            },
        )?;
        self.live
            .lock()
            .map_err(|err| unavailable(format!("engine process registry poisoned ({id}): {err}")))?
            .insert(id.into(), owner);
        let raw = rpc.send_request("tools/list", json!({}))?;
        let tools: Vec<_> = raw["tools"]
            .as_array()
            .ok_or_else(|| unavailable("missing tools"))?
            .iter()
            .filter_map(|t| t["name"].as_str().map(String::from))
            .collect();
        let required = match id {
            CUA => "get_window_state",
            AD => "desktop_snapshot",
            _ => "Screenshot",
        };
        if !tools.iter().any(|k| k == required) {
            return Err(unavailable("missing required MCP tool"));
        }
        if id == WIN {
            if tools.iter().any(|k| !ALLOWED.split(',').any(|a| a == k)) {
                return Err(unavailable("unexpected Windows MCP tools"));
            }
            let status = extract_mcp_tool_payload(
                "ControlStatus",
                rpc.send_request("tools/call", json!({"name":"ControlStatus","arguments":{}}))?,
            )?;
            if status["enabled"] != false || status["state"] != "disabled" {
                return Err(unavailable("unsafe Windows control mode"));
            }
        }
        Ok(Worker {
            rpc,
            tools,
            used: Instant::now(),
        })
    }
    pub fn request(
        &self,
        id: &str,
        tool: &str,
        args: Value,
        generation: u64,
        writing: bool,
    ) -> HoneyResult<Value> {
        let mut s = self
            .slots
            .get(id)
            .ok_or_else(|| unavailable(id))?
            .lock()
            .map_err(|err| unavailable(format!("engine slot mutex poisoned ({id}): {err}")))?;
        if self.disabled().iter().any(|v| v == id)
            || s.until.is_some_and(|until| until > Instant::now())
        {
            return Err(unavailable(id));
        }
        let result = (|| {
            input_arbiter::check(generation)?;
            if s.worker.is_none() {
                s.worker = Some(self.launch(id)?);
            }
            let w = s.worker.as_mut().ok_or_else(|| unavailable(id))?;
            w.used = Instant::now();
            input_arbiter::check(generation)?;
            if tool.is_empty() {
                return Ok(json!(w.tools));
            }
            if !w.tools.iter().any(|v| v == tool) {
                return Err(unavailable("tool unavailable"));
            }
            let result = w
                .rpc
                .send_request("tools/call", json!({"name":tool,"arguments":args}))
                .and_then(|raw| extract_mcp_tool_payload(tool, raw));
            if writing {
                result.map_err(|err| {
                    HoneyError::ToolFailed(format!(
                        "{id}: delivery uncertain, verify before retry ({err})"
                    ))
                })
            } else {
                result
            }
        })();
        if result.is_err() {
            s.worker = None;
            s.failures = s.failures.saturating_add(1);
            if s.failures >= 3 {
                s.until = Some(Instant::now() + Duration::from_secs(60));
            }
        } else if !tool.is_empty() {
            // A cached tool list is not proof that a failing operation recovered.
            s.failures = 0;
            s.until = None;
        }
        result
    }
    pub fn note(&self, key: &str, id: &str, ok: bool, elapsed: Duration) {
        if let Ok(mut stats) = self.stats.lock() {
            let s = stats.entry(format!("{key}/{id}")).or_default();
            s.total += 1;
            s.ok += u32::from(ok);
            s.ms = s.ms * 0.75 + elapsed.as_secs_f64() * 250.;
        }
        if key == "screenshot" {
            return;
        }
        if let Ok(mut last) = self.last.lock() {
            *last = format!(
                "{key} → {id} · {} ms · {}",
                elapsed.as_millis(),
                if ok { "ok" } else { "failed" }
            );
        }
    }
    pub fn rank(&self, key: &str, ids: &mut [&str]) {
        if let Ok(stats) = self.stats.lock() {
            let scores: HashMap<_, _> = ids
                .iter()
                .enumerate()
                .map(|(i, &id)| {
                    let s = stats.get(&format!("{key}/{id}"));
                    let reliability =
                        s.map_or(0.5, |v| f64::from(v.ok + 1) / f64::from(v.total + 2));
                    let speed = 1000. / (1000. + s.map_or(0., |v| v.ms));
                    let semantic = if id == AD { 1. } else { 0. };
                    (
                        id,
                        35. * (1. - i as f64 * 0.3)
                            + 25. * reliability
                            + 20. * semantic
                            + 10. * semantic
                            + 10. * speed,
                    )
                })
                .collect();
            ids.sort_by(|a, b| scores[b].total_cmp(&scores[a]));
        }
    }
}
