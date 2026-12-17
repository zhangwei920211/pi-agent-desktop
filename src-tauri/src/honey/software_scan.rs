use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

mod cross_scan;
pub use cross_scan::{CrossScanJobs, CrossScanOptions, ScanJobId};
#[cfg(windows)]
mod windows_scan;

use crate::honey::cua_gateway::CuaGateway;
use crate::honey::error::{HoneyError, HoneyResult};

/// Discovery source for an installed Windows application candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum SoftwareSource {
    Registry,
    CuaListApps,
    ShortcutStartMenu,
    ShortcutDesktop,
    FixedDriveHeuristic,
    Manual,
    Merged,
}

/// Discovered Windows application candidate before user selection and persistence.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct InstalledSoftwareCandidate {
    pub display_name: String,
    pub version: String,
    pub publisher: Option<String>,
    pub install_dir: Option<String>,
    pub executable_path: Option<String>,
    pub source: SoftwareSource,
    pub candidate_id: String,
    pub normalized_name_hint: String,
    pub version_discrepancy_json: Option<String>,
}

/// Port wrapping `cua-driver list_apps` discovery so M1 tests remain deterministic offline.
pub trait SoftwareDiscoveryPort: Send + Sync {
    fn list_cua_apps(&self) -> HoneyResult<Vec<InstalledSoftwareCandidate>>;
}

/// Default offline fallback used when no live CUA `list_apps` channel is attached yet.
#[derive(Debug, Default)]
pub struct NoopCuaAppDiscovery;

impl SoftwareDiscoveryPort for NoopCuaAppDiscovery {
    fn list_cua_apps(&self) -> HoneyResult<Vec<InstalledSoftwareCandidate>> {
        Ok(Vec::new())
    }
}

/// Live `cua-driver list_apps` discovery adapter backed by [`CuaGateway`].
pub struct CuaGatewayAppDiscovery<'a> {
    gateway: &'a CuaGateway,
}

impl<'a> CuaGatewayAppDiscovery<'a> {
    pub fn new(gateway: &'a CuaGateway) -> Self {
        Self { gateway }
    }
}

impl SoftwareDiscoveryPort for CuaGatewayAppDiscovery<'_> {
    fn list_cua_apps(&self) -> HoneyResult<Vec<InstalledSoftwareCandidate>> {
        let payload = self.gateway.call_tool("list_apps", serde_json::json!({}))?;
        Ok(parse_cua_list_apps_payload(&payload))
    }
}

/// Parses `cua-driver list_apps` `structuredContent` into [`InstalledSoftwareCandidate`] rows.
pub fn parse_cua_list_apps_payload(payload: &serde_json::Value) -> Vec<InstalledSoftwareCandidate> {
    let Some(apps) = payload.get("apps").and_then(|v| v.as_array()) else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(apps.len());
    for app in apps {
        let Some(name) = app
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "<unknown>")
        else {
            continue;
        };

        let kind = app.get("kind").and_then(|v| v.as_str()).map(str::trim);
        let launch_path = app
            .get("launch_path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let (executable_path, install_dir) = launch_path
            .map(|lp| extract_exe_and_install_dir(lp, kind))
            .unwrap_or((None, None));

        let version = app
            .get("version")
            .and_then(|v| v.as_str())
            .map(normalize_version_string)
            .unwrap_or_else(|| "unknown".to_owned());

        let publisher = app
            .get("publisher")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        out.push(InstalledSoftwareCandidate {
            display_name: name.to_owned(),
            version,
            publisher,
            install_dir,
            executable_path,
            source: SoftwareSource::CuaListApps,
            candidate_id: uuid::Uuid::new_v4().to_string(),
            normalized_name_hint: String::new(),
            version_discrepancy_json: None,
        });
    }
    out
}

fn extract_exe_and_install_dir(
    launch_path: &str,
    kind: Option<&str>,
) -> (Option<String>, Option<String>) {
    let trimmed = launch_path.trim();
    if trimmed.is_empty()
        || kind.is_some_and(|k| k.eq_ignore_ascii_case("uwp"))
        || trimmed.to_ascii_lowercase().starts_with("shell:")
    {
        return (None, None);
    }

    let exe_candidate = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next().map(str::trim).unwrap_or("")
    } else {
        let lower = trimmed.to_ascii_lowercase();
        if let Some(pos) = lower.find(".exe") {
            let end = pos + 4;
            let next_ok = trimmed[end..]
                .chars()
                .next()
                .is_none_or(|ch| ch.is_whitespace());
            if next_ok {
                trimmed[..end].trim()
            } else {
                trimmed
            }
        } else {
            trimmed
        }
    };

    if !exe_candidate.to_ascii_lowercase().ends_with(".exe") {
        return (None, None);
    }

    let exe_path = exe_candidate.to_owned();
    let install_dir = Path::new(&exe_path)
        .parent()
        .map(|p| p.to_string_lossy().trim_end_matches(['\\', '/']).to_owned())
        .filter(|s| !s.is_empty());

    (Some(exe_path), install_dir)
}

/// Scans installed desktop applications only when explicit user consent is granted.
pub fn scan_installed_software(
    authorized: bool,
    cua_port: &dyn SoftwareDiscoveryPort,
) -> HoneyResult<Vec<InstalledSoftwareCandidate>> {
    if !authorized {
        return Err(HoneyError::ConsentRequired(
            "explicit user authorization is required before scanning installed software".to_owned(),
        ));
    }

    let registry_apps = scan_windows_uninstall_registry(&AtomicBool::new(false));
    let cua_apps = cua_port.list_cua_apps()?;
    Ok(merge_and_deduplicate_candidates(registry_apps, cua_apps))
}

/// Lexical Windows keys work on replay hosts too. Missing paths never prove identity.
pub(super) fn install_key(dir: Option<&str>, exe: Option<&str>) -> Option<String> {
    let directory = dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| exe?.rsplit_once(['\\', '/']).map(|(parent, _)| parent))?;
    let path = directory
        .trim_matches('"')
        .replace('/', "\\")
        .to_lowercase();
    let path = path
        .strip_prefix(r"\\?\")
        .unwrap_or(&path)
        .trim_end_matches('\\');
    (!path.is_empty()).then(|| path.to_owned())
}

impl InstalledSoftwareCandidate {
    fn directory(&self) -> Option<String> {
        install_key(self.install_dir.as_deref(), self.executable_path.as_deref())
    }
}

pub(super) type ScanEvidence = HashMap<(String, String, String), String>;

/// Only an unambiguous installation may adjudicate conflicting version observations.
pub fn merge_and_deduplicate_candidates(
    registry: Vec<InstalledSoftwareCandidate>,
    observations: Vec<InstalledSoftwareCandidate>,
) -> Vec<InstalledSoftwareCandidate> {
    let mut rows: Vec<InstalledSoftwareCandidate> = Vec::new();
    let mut by_dir: HashMap<String, Vec<usize>> = HashMap::new();
    let mut conflicts: HashMap<usize, Vec<serde_json::Value>> = HashMap::new();
    // A missing DisplayVersion cannot make the first observed file authoritative.
    let mut has_display_version = std::collections::HashSet::new();
    for mut item in registry.into_iter().chain(observations) {
        item.display_name = item.display_name.trim().to_owned();
        if item.display_name.is_empty() {
            continue;
        }
        item.normalized_name_hint = item.display_name.to_lowercase();
        item.version = normalize_version_string(&item.version);
        let Some(key) = item.directory() else {
            rows.push(item);
            continue;
        };
        let indices = by_dir.entry(key).or_default();
        let mut best = None;
        let mut best_score = 0;
        for &i in indices.iter() {
            let other = &rows[i];
            let same_name = other.normalized_name_hint == item.normalized_name_hint;
            let same_version = other.version.eq_ignore_ascii_case(&item.version);
            let same_exe = match (&other.executable_path, &item.executable_path) {
                (Some(a), Some(b)) => a
                    .replace('/', "\\")
                    .eq_ignore_ascii_case(&b.replace('/', "\\")),
                _ => false,
            };
            let authoritative = item.source != SoftwareSource::Registry
                && (has_display_version.contains(&i)
                    || other.source == SoftwareSource::Registry && other.version == "unknown");
            if !(authoritative || same_version && (same_name || same_exe)) {
                continue;
            }
            if !same_exe
                && !same_name
                && other.executable_path.is_some()
                && item.executable_path.is_some()
            {
                continue;
            }
            let score = 1
                + 8 * u8::from(authoritative)
                + 4 * u8::from(same_exe)
                + 2 * u8::from(same_name)
                + u8::from(same_version);
            if score > best_score {
                best = Some(i);
                best_score = score;
            } else if score == best_score {
                best = None;
            }
        }
        let Some(i) = best else {
            if item.source == SoftwareSource::Registry && item.version != "unknown" {
                has_display_version.insert(rows.len());
            }
            indices.push(rows.len());
            rows.push(item);
            continue;
        };
        let target = &mut rows[i];
        if item.source != SoftwareSource::Registry
            && matches!(
                target.source,
                SoftwareSource::Registry | SoftwareSource::Merged
            )
        {
            if target.version == "unknown" {
                target.version.clone_from(&item.version);
            } else if item.version != "unknown"
                && !target.version.eq_ignore_ascii_case(&item.version)
            {
                let entry = serde_json::json!({"source": item.source, "version": item.version});
                let list = conflicts.entry(i).or_default();
                if !list.contains(&entry) {
                    list.push(entry);
                }
            }
            target.source = SoftwareSource::Merged;
        }
        target.publisher = target.publisher.take().or(item.publisher);
        target.install_dir = target.install_dir.take().or(item.install_dir);
        target.executable_path = target.executable_path.take().or(item.executable_path);
    }
    for (i, observations) in conflicts {
        rows[i].version_discrepancy_json = Some(serde_json::Value::Array(observations).to_string());
    }
    rows.sort_by(|a, b| {
        a.normalized_name_hint
            .cmp(&b.normalized_name_hint)
            .then_with(|| a.version.cmp(&b.version))
            .then_with(|| a.install_dir.cmp(&b.install_dir))
    });
    rows
}

fn normalize_version_string(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "unknown".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(windows)]
fn scan_windows_uninstall_registry(cancel: &AtomicBool) -> Vec<InstalledSoftwareCandidate> {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    use winreg::{RegKey, HKEY};

    const ROOTS: &[(HKEY, &str)] = &[
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
        (
            HKEY_CURRENT_USER,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
    ];

    let mut out = Vec::new();
    for &(hive, subkey_path) in ROOTS {
        let root = RegKey::predef(hive);
        let Ok(uninstall_key) = root.open_subkey(subkey_path) else {
            continue;
        };

        for entry_name in uninstall_key.enum_keys().flatten() {
            if cancel.load(Ordering::Relaxed) {
                return out;
            }
            let Ok(subkey) = uninstall_key.open_subkey(&entry_name) else {
                continue;
            };
            if subkey.get_value::<u32, _>("SystemComponent").unwrap_or(0) == 1 {
                continue;
            }
            let Ok(display_name) = subkey.get_value::<String, _>("DisplayName") else {
                continue;
            };
            let display_name = display_name.trim().to_owned();
            if display_name.is_empty() {
                continue;
            }

            let version = subkey
                .get_value::<String, _>("DisplayVersion")
                .map(|v| normalize_version_string(&v))
                .unwrap_or_else(|_| "unknown".to_owned());
            let publisher = read_non_empty_string(&subkey, "Publisher");
            let install_dir = read_non_empty_string(&subkey, "InstallLocation")
                .map(|p| p.trim_end_matches(['\\', '/']).to_owned())
                .filter(|p| !p.is_empty());
            let executable_path = read_non_empty_string(&subkey, "DisplayIcon")
                .and_then(|raw| extract_exe_from_icon(&raw));

            out.push(InstalledSoftwareCandidate {
                display_name,
                version,
                publisher,
                install_dir,
                executable_path,
                source: SoftwareSource::Registry,
                candidate_id: uuid::Uuid::new_v4().to_string(),
                normalized_name_hint: String::new(),
                version_discrepancy_json: None,
            });
        }
    }
    out
}

#[cfg(windows)]
fn read_non_empty_string(key: &winreg::RegKey, field: &str) -> Option<String> {
    key.get_value::<String, _>(field)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

#[cfg(windows)]
fn extract_exe_from_icon(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let without_index = trimmed
        .rsplit_once(',')
        .map(|(head, _)| head.trim())
        .unwrap_or(trimmed);
    let cleaned = without_index.trim_matches('"').trim();
    if cleaned.to_lowercase().ends_with(".exe") {
        Some(cleaned.to_owned())
    } else {
        None
    }
}

#[cfg(not(windows))]
fn scan_windows_uninstall_registry(_: &AtomicBool) -> Vec<InstalledSoftwareCandidate> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingCuaPort {
        calls: AtomicUsize,
        items: Vec<InstalledSoftwareCandidate>,
    }

    impl SoftwareDiscoveryPort for CountingCuaPort {
        fn list_cua_apps(&self) -> HoneyResult<Vec<InstalledSoftwareCandidate>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.items.clone())
        }
    }

    #[test]
    fn adjudication_is_per_installation_and_preserves_ambiguous_versions() {
        use SoftwareSource::*;
        let row = |dir: &str, version: &str, source| InstalledSoftwareCandidate {
            display_name: "CAD".into(),
            version: version.into(),
            source,
            publisher: None,
            executable_path: None,
            install_dir: Some(dir.into()),
            candidate_id: uuid::Uuid::new_v4().to_string(),
            normalized_name_hint: String::new(),
            version_discrepancy_json: None,
        };
        let rows = merge_and_deduplicate_candidates(
            vec![
                row(r"C:\Apps\CAD\", "23.1.47.0", Registry),
                row("D:/CAD", "23.1.47.0", Registry),
            ],
            vec![
                row("c:/apps/cad", "23.1.0.0", ShortcutStartMenu),
                row("C:/Apps/CAD", "23.1.0.0", FixedDriveHeuristic),
                row("D:/CAD", "23.1.47.0", ShortcutDesktop),
                row("E:/CAD", "23.1.47.0", ShortcutDesktop),
                row("E:/CAD", "24", FixedDriveHeuristic),
            ],
        );
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].version, "23.1.47.0");
        assert_eq!(rows[0].source, Merged);
        assert_eq!(
            rows[0].version_discrepancy_json,
            Some(
                serde_json::json!([
                    {"source":"shortcut_start_menu","version":"23.1.0.0"},
                    {"source":"fixed_drive_heuristic","version":"23.1.0.0"}
                ])
                .to_string()
            )
        );
        assert!(rows[1..]
            .iter()
            .all(|r| r.version_discrepancy_json.is_none()));
        let ambiguous = merge_and_deduplicate_candidates(
            vec![row("C:/CAD", "1", Registry), row("C:/CAD", "2", Registry)],
            vec![row("C:/CAD", "3", ShortcutDesktop)],
        );
        assert_eq!(ambiguous.len(), 3);
        let missing_version = merge_and_deduplicate_candidates(
            vec![row("C:/CAD", "unknown", Registry)],
            vec![
                row("C:/CAD", "1", ShortcutDesktop),
                row("C:/CAD", "2", FixedDriveHeuristic),
            ],
        );
        assert_eq!(missing_version.len(), 2);
        assert!(missing_version
            .iter()
            .all(|row| row.version_discrepancy_json.is_none()));
    }

    #[test]
    fn consent_denial_blocks_registry_and_cua_discovery() {
        let port = CountingCuaPort {
            calls: AtomicUsize::new(0),
            items: vec![InstalledSoftwareCandidate {
                display_name: "AutoCAD 2020".to_owned(),
                version: "23.1".to_owned(),
                publisher: Some("Autodesk".to_owned()),
                install_dir: None,
                executable_path: None,
                source: SoftwareSource::CuaListApps,
                candidate_id: uuid::Uuid::new_v4().to_string(),
                normalized_name_hint: String::new(),
                version_discrepancy_json: None,
            }],
        };

        let result = scan_installed_software(false, &port);
        assert!(matches!(result, Err(HoneyError::ConsentRequired(_))));
        assert_eq!(port.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn merges_registry_and_cua_entries_preserving_distinct_versions() {
        let registry = vec![
            InstalledSoftwareCandidate {
                display_name: "AutoCAD 2020".to_owned(),
                version: "23.1.47.0".to_owned(),
                publisher: Some("Autodesk".to_owned()),
                install_dir: Some(r"C:\Program Files\Autodesk\AutoCAD 2020".to_owned()),
                executable_path: None,
                source: SoftwareSource::Registry,
                candidate_id: uuid::Uuid::new_v4().to_string(),
                normalized_name_hint: String::new(),
                version_discrepancy_json: None,
            },
            InstalledSoftwareCandidate {
                display_name: "AutoCAD".to_owned(),
                version: "2024.1".to_owned(),
                publisher: Some("Autodesk".to_owned()),
                install_dir: Some(r"C:\Program Files\Autodesk\AutoCAD 2024".to_owned()),
                executable_path: None,
                source: SoftwareSource::Registry,
                candidate_id: uuid::Uuid::new_v4().to_string(),
                normalized_name_hint: String::new(),
                version_discrepancy_json: None,
            },
            InstalledSoftwareCandidate {
                display_name: "AutoCAD".to_owned(),
                version: "2020.1".to_owned(),
                publisher: Some("Autodesk".to_owned()),
                install_dir: Some(r"C:\Program Files\Autodesk\AutoCAD 2020".to_owned()),
                executable_path: None,
                source: SoftwareSource::Registry,
                candidate_id: uuid::Uuid::new_v4().to_string(),
                normalized_name_hint: String::new(),
                version_discrepancy_json: None,
            },
        ];

        let cua_apps = vec![InstalledSoftwareCandidate {
            display_name: "AutoCAD 2020".to_owned(),
            version: "unknown".to_owned(),
            publisher: None,
            install_dir: None,
            executable_path: Some(r"C:\Program Files\Autodesk\AutoCAD 2020\acad.exe".to_owned()),
            source: SoftwareSource::CuaListApps,
            candidate_id: uuid::Uuid::new_v4().to_string(),
            normalized_name_hint: String::new(),
            version_discrepancy_json: None,
        }];

        let merged = merge_and_deduplicate_candidates(registry, cua_apps);
        assert_eq!(merged.len(), 3);

        let cad2020 = merged
            .iter()
            .find(|item| item.display_name == "AutoCAD 2020");
        assert!(matches!(
            cad2020,
            Some(c) if c.source == SoftwareSource::Merged
                && c.executable_path.as_deref() == Some(r"C:\Program Files\Autodesk\AutoCAD 2020\acad.exe")
                && c.install_dir.as_deref() == Some(r"C:\Program Files\Autodesk\AutoCAD 2020")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn authorized_windows_scan_discovers_installed_entries() {
        let port = NoopCuaAppDiscovery;
        let result = match scan_installed_software(true, &port) {
            Ok(list) => list,
            Err(err) => panic!("expected authorized Windows scan to succeed: {err}"),
        };
        assert!(
            !result.is_empty(),
            "expected at least one Uninstall registry entry on Windows"
        );
    }

    #[test]
    fn cua_gateway_app_discovery_parses_live_073_list_apps_shape_and_derives_install_dir() {
        use std::sync::Arc;

        use crate::honey::cua_gateway::{CuaGateway, CuaRpcTransport};
        use crate::honey::error::FixedClock;

        struct MockListAppsTransport {
            calls: AtomicUsize,
        }
        impl CuaRpcTransport for MockListAppsTransport {
            fn send_request(
                &self,
                method: &str,
                params: serde_json::Value,
            ) -> HoneyResult<serde_json::Value> {
                assert_eq!(method, "tools/call");
                assert_eq!(params["name"], "list_apps");
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(serde_json::json!({
                    "structuredContent": {
                        "apps": [
                            {
                                "pid": 4120,
                                "bundle_id": "acad.exe",
                                "name": "AutoCAD 2020",
                                "running": true,
                                "active": false,
                                "kind": "desktop",
                                "launch_path": "\"C:\\Program Files\\Autodesk\\AutoCAD 2020\\acad.exe\" /product ACAD",
                                "last_used": "2026-01-10T12:00:00Z",
                                "windows": []
                            },
                            {
                                "pid": 0,
                                "bundle_id": "Microsoft.WindowsCalculator_8wekyb3d8bbwe",
                                "name": "Calculator",
                                "running": false,
                                "active": false,
                                "kind": "uwp",
                                "launch_path": "shell:appsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App",
                                "last_used": null,
                                "windows": []
                            },
                            {
                                "pid": 8888,
                                "bundle_id": null,
                                "name": "notepad.exe",
                                "running": true,
                                "active": true,
                                "kind": "desktop",
                                "launch_path": null,
                                "last_used": null,
                                "windows": []
                            }
                        ]
                    }
                }))
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let transport = Arc::new(MockListAppsTransport {
            calls: AtomicUsize::new(0),
        });
        let gateway = CuaGateway::new(
            transport.clone(),
            dir.path().to_path_buf(),
            Arc::new(FixedClock::new(100)),
        );
        let discovery = CuaGatewayAppDiscovery::new(&gateway);

        let apps = discovery.list_cua_apps().expect("list_cua_apps");
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert_eq!(apps.len(), 3);

        assert_eq!(apps[0].display_name, "AutoCAD 2020");
        assert_eq!(apps[0].source, SoftwareSource::CuaListApps);
        assert_eq!(
            apps[0].executable_path.as_deref(),
            Some(r"C:\Program Files\Autodesk\AutoCAD 2020\acad.exe")
        );
        assert_eq!(
            apps[0].install_dir.as_deref(),
            Some(r"C:\Program Files\Autodesk\AutoCAD 2020")
        );

        assert_eq!(apps[1].display_name, "Calculator");
        assert!(apps[1].executable_path.is_none());
        assert!(apps[1].install_dir.is_none());

        assert_eq!(apps[2].display_name, "notepad.exe");
        assert!(apps[2].executable_path.is_none());
    }
}
