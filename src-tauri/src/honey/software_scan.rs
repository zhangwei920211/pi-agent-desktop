use std::collections::HashMap;

use crate::honey::error::{HoneyError, HoneyResult};

/// Discovery source for an installed Windows application candidate.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type,
)]
#[serde(rename_all = "snake_case")]
pub enum SoftwareSource {
    Registry,
    CuaListApps,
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

    let registry_apps = scan_windows_uninstall_registry();
    let cua_apps = cua_port.list_cua_apps()?;
    Ok(merge_and_deduplicate_candidates(registry_apps, cua_apps))
}

/// Merges Windows Uninstall registry rows with `cua-driver list_apps` items without losing versions.
pub fn merge_and_deduplicate_candidates(
    registry: Vec<InstalledSoftwareCandidate>,
    cua_apps: Vec<InstalledSoftwareCandidate>,
) -> Vec<InstalledSoftwareCandidate> {
    let mut merged: Vec<InstalledSoftwareCandidate> = Vec::new();
    let mut key_to_idx: HashMap<(String, String), usize> = HashMap::new();
    let mut name_to_indices: HashMap<String, Vec<usize>> = HashMap::new();

    for mut item in registry {
        item.display_name = item.display_name.trim().to_owned();
        if item.display_name.is_empty() {
            continue;
        }
        item.version = normalize_version_string(&item.version);
        let name_key = item.display_name.to_lowercase();
        let ver_key = item.version.to_lowercase();
        let full_key = (name_key.clone(), ver_key);

        if let Some(&idx) = key_to_idx.get(&full_key) {
            merge_candidate_fields(&mut merged[idx], item, false);
        } else {
            let idx = merged.len();
            merged.push(item);
            key_to_idx.insert(full_key, idx);
            name_to_indices.entry(name_key).or_default().push(idx);
        }
    }

    for mut cua_item in cua_apps {
        cua_item.display_name = cua_item.display_name.trim().to_owned();
        if cua_item.display_name.is_empty() {
            continue;
        }
        cua_item.version = normalize_version_string(&cua_item.version);
        let name_key = cua_item.display_name.to_lowercase();
        let ver_key = cua_item.version.to_lowercase();
        let full_key = (name_key.clone(), ver_key.clone());

        if let Some(&idx) = key_to_idx.get(&full_key) {
            merge_candidate_fields(&mut merged[idx], cua_item, true);
            continue;
        }

        // If `list_apps` did not report a version (Start Menu `.lnk`), merge when the name is unambiguous.
        if ver_key == "unknown" {
            if let Some(indices) = name_to_indices.get(&name_key) {
                if indices.len() == 1 {
                    merge_candidate_fields(&mut merged[indices[0]], cua_item, true);
                    continue;
                }
            }
        }

        let idx = merged.len();
        merged.push(cua_item);
        key_to_idx.insert(full_key, idx);
        name_to_indices.entry(name_key).or_default().push(idx);
    }

    merged.sort_by(|a, b| {
        a.display_name
            .to_lowercase()
            .cmp(&b.display_name.to_lowercase())
            .then_with(|| a.version.to_lowercase().cmp(&b.version.to_lowercase()))
    });
    merged
}

fn normalize_version_string(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "unknown".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn merge_candidate_fields(
    target: &mut InstalledSoftwareCandidate,
    incoming: InstalledSoftwareCandidate,
    from_cua: bool,
) {
    if target.publisher.is_none() {
        target.publisher = incoming.publisher;
    }
    if target.install_dir.is_none() {
        target.install_dir = incoming.install_dir;
    }
    if target.executable_path.is_none() {
        target.executable_path = incoming.executable_path;
    }
    if from_cua && target.source == SoftwareSource::Registry {
        target.source = SoftwareSource::Merged;
    }
}

#[cfg(windows)]
fn scan_windows_uninstall_registry() -> Vec<InstalledSoftwareCandidate> {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    use winreg::{HKEY, RegKey};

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
fn scan_windows_uninstall_registry() -> Vec<InstalledSoftwareCandidate> {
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
            },
            InstalledSoftwareCandidate {
                display_name: "AutoCAD".to_owned(),
                version: "2024.1".to_owned(),
                publisher: Some("Autodesk".to_owned()),
                install_dir: Some(r"C:\Program Files\Autodesk\AutoCAD 2024".to_owned()),
                executable_path: None,
                source: SoftwareSource::Registry,
            },
            InstalledSoftwareCandidate {
                display_name: "AutoCAD".to_owned(),
                version: "2020.1".to_owned(),
                publisher: Some("Autodesk".to_owned()),
                install_dir: Some(r"C:\Program Files\Autodesk\AutoCAD 2020".to_owned()),
                executable_path: None,
                source: SoftwareSource::Registry,
            },
        ];

        let cua_apps = vec![InstalledSoftwareCandidate {
            display_name: "AutoCAD 2020".to_owned(),
            version: "unknown".to_owned(),
            publisher: None,
            install_dir: None,
            executable_path: Some(r"C:\Program Files\Autodesk\AutoCAD 2020\acad.exe".to_owned()),
            source: SoftwareSource::CuaListApps,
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
        assert!(!result.is_empty(), "expected at least one Uninstall registry entry on Windows");
    }
}
