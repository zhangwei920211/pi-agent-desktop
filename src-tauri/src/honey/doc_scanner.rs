use std::collections::HashSet;
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use crate::honey::asset_repo::SoftwareAsset;
use crate::honey::error::{HoneyError, HoneyResult};

const MAX_SCAN_DEPTH: usize = 6;
const HELP_DIR_NAMES: &[&str] = &[
    "help",
    "docs",
    "doc",
    "documentation",
    "manual",
    "manuals",
    "support",
];
const SUPPORTED_DOC_EXTENSIONS: &[&str] = &[
    "pdf", "docx", "xlsx", "pptx", "chm", "html", "htm", "md", "txt",
];

/// Local documentation candidate discovered with install-directory-first ranking.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LocalDocEntry {
    pub file_path: String,
    pub file_name: String,
    pub extension: String,
    pub size_bytes: u64,
    pub priority_rank: u32,
    pub source_group: String,
}

/// Checks whether a file extension is handled by Honey's local document parsers.
pub fn is_supported_doc_extension(ext: &str) -> bool {
    let lower = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    SUPPORTED_DOC_EXTENSIONS.contains(&lower.as_str())
}

/// Discovers documentation files, prioritizing `<install_dir>` help subfolders before fallback roots.
pub fn scan_local_docs(
    install_dir: Option<&Path>,
    extra_roots: &[PathBuf],
) -> HoneyResult<Vec<LocalDocEntry>> {
    let mut entries = Vec::new();
    let mut seen_paths = HashSet::new();

    if let Some(root) = install_dir {
        if root.is_dir() {
            scan_root(root, Some(root), &mut seen_paths, &mut entries)?;
        } else if root.is_file() {
            return Err(HoneyError::InvalidInput(format!(
                "install_dir points to a file instead of a directory: {}",
                root.display()
            )));
        }
    }

    for extra in extra_roots {
        if extra.is_dir() {
            scan_root(extra, None, &mut seen_paths, &mut entries)?;
        }
    }

    entries.sort_by(|a, b| {
        a.priority_rank
            .cmp(&b.priority_rank)
            .then_with(|| a.file_name.to_lowercase().cmp(&b.file_name.to_lowercase()))
            .then_with(|| a.file_path.to_lowercase().cmp(&b.file_path.to_lowercase()))
    });

    Ok(entries)
}

/// Computes secondary fallback directories (`docs_cache/<software_id>` and matching `ProgramData`).
pub fn secondary_doc_roots_for_asset(asset: &SoftwareAsset, honey_data_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    roots.push(honey_data_dir.join("docs_cache").join(&asset.id));

    if let Some(program_data) = std::env::var_os("ProgramData") {
        let base = PathBuf::from(program_data);
        if let Some(publisher) = &asset.publisher {
            let trimmed = publisher.trim();
            if !trimmed.is_empty() {
                roots.push(base.join(trimmed));
            }
        }
        let app_dir = asset.display_name.trim();
        if !app_dir.is_empty() {
            roots.push(base.join(app_dir));
        }
    }

    roots
}

fn scan_root(
    root: &Path,
    install_dir_anchor: Option<&Path>,
    seen_paths: &mut HashSet<String>,
    out: &mut Vec<LocalDocEntry>,
) -> HoneyResult<()> {
    for entry in WalkDir::new(root)
        .max_depth(MAX_SCAN_DEPTH)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Some(ext_os) = path.extension() else {
            continue;
        };
        let ext = ext_os.to_string_lossy().to_ascii_lowercase();
        if !is_supported_doc_extension(&ext) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.len() == 0 {
            continue;
        }

        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let display_path = dunce::simplified(&canonical).to_string_lossy().into_owned();
        let dedup_key = if cfg!(windows) {
            display_path.to_ascii_lowercase()
        } else {
            display_path.clone()
        };
        if !seen_paths.insert(dedup_key) {
            continue;
        }

        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| display_path.clone());

        let (priority_rank, source_group) = classify_doc_priority(path, install_dir_anchor);

        out.push(LocalDocEntry {
            file_path: display_path,
            file_name,
            extension: ext,
            size_bytes: metadata.len(),
            priority_rank,
            source_group,
        });
    }
    Ok(())
}

fn classify_doc_priority(file_path: &Path, install_dir_anchor: Option<&Path>) -> (u32, String) {
    let Some(anchor) = install_dir_anchor else {
        return (3, "secondary".to_owned());
    };

    if let Ok(rel) = file_path.strip_prefix(anchor) {
        for component in rel.components() {
            if let std::path::Component::Normal(segment) = component {
                let lower = segment.to_string_lossy().to_ascii_lowercase();
                if HELP_DIR_NAMES.contains(&lower.as_str()) {
                    return (1, "install_help".to_owned());
                }
            }
        }
        return (2, "install_dir".to_owned());
    }

    (3, "secondary".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prioritizes_install_help_ahead_of_install_root_and_secondary_and_ignores_binaries() {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let install_dir = dir.path().join("AppInstall");
        let help_dir = install_dir.join("Help");
        let secondary_dir = dir.path().join("ProgramDataDocs");

        for d in [&help_dir, &secondary_dir] {
            if let Err(err) = std::fs::create_dir_all(d) {
                panic!("create_dir_all failed: {err}");
            }
        }

        let help_chm = help_dir.join("commands.chm");
        let root_md = install_dir.join("readme.md");
        let secondary_pdf = secondary_dir.join("external.pdf");
        let binary_exe = install_dir.join("app.exe");

        for (p, bytes) in [
            (&help_chm, b"chm-stub" as &[u8]),
            (&root_md, b"# Readme"),
            (&secondary_pdf, b"%PDF-stub"),
            (&binary_exe, b"MZ-stub"),
        ] {
            if let Err(err) = std::fs::write(p, bytes) {
                panic!("write failed: {err}");
            }
        }

        let found = match scan_local_docs(Some(&install_dir), &[secondary_dir]) {
            Ok(list) => list,
            Err(err) => panic!("scan_local_docs failed: {err}"),
        };

        assert_eq!(found.len(), 3);
        assert_eq!(found[0].file_name, "commands.chm");
        assert_eq!(found[0].priority_rank, 1);
        assert_eq!(found[0].source_group, "install_help");

        assert_eq!(found[1].file_name, "readme.md");
        assert_eq!(found[1].priority_rank, 2);

        assert_eq!(found[2].file_name, "external.pdf");
        assert_eq!(found[2].priority_rank, 3);
        assert!(!found.iter().any(|e| e.file_name.ends_with(".exe")));
    }
}
