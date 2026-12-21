use super::*;
use crate::honey::HoneyState;
use std::sync::{Arc, Mutex};
use tauri::Emitter;
use tokio::sync::mpsc;

#[derive(serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CrossScanOptions {
    pub authorized: bool,
    #[serde(default)]
    pub deep_full_disk: bool,
}

#[derive(serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ScanJobId {
    pub job_id: String,
}

#[derive(Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    job_id: String,
    phase: &'static str,
    scanned_dirs: usize,
    skipped_permission_denied: usize,
    found_count: usize,
    done: bool,
    cancelled: bool,
    cua_unavailable: bool,
    error: Option<String>,
    candidates: Vec<InstalledSoftwareCandidate>,
}

#[derive(Default)]
struct Jobs {
    active: Option<(String, Arc<AtomicBool>)>,
    evidence: ScanEvidence,
}

#[derive(Clone, Default)]
pub struct CrossScanJobs(Arc<Mutex<Jobs>>);

impl CrossScanJobs {
    fn lock(&self) -> HoneyResult<std::sync::MutexGuard<'_, Jobs>> {
        self.0
            .lock()
            .map_err(|err| HoneyError::Internal(format!("scan lock: {err}")))
    }

    pub(crate) fn evidence(&self) -> HoneyResult<ScanEvidence> {
        Ok(self.lock()?.evidence.clone())
    }

    pub(crate) fn cancel(&self, job_id: &str) -> HoneyResult<()> {
        let jobs = self.lock()?;
        if let Some((id, token)) = &jobs.active {
            if id == job_id {
                token.store(true, Ordering::Relaxed);
                return Ok(());
            }
        }
        Err(HoneyError::InvalidInput("unknown scan job".into()))
    }

    fn admit(
        &self,
        authorized: bool,
        launch: impl FnOnce(String, Arc<AtomicBool>),
    ) -> HoneyResult<ScanJobId> {
        if !authorized {
            return Err(HoneyError::ConsentRequired(
                "software discovery requires consent".into(),
            ));
        }
        let mut jobs = self.lock()?;
        if jobs.active.is_some() {
            return Err(HoneyError::ChannelConflict("scan already running".into()));
        }
        let job_id = uuid::Uuid::new_v4().to_string();
        let token = Arc::new(AtomicBool::new(false));
        jobs.active = Some((job_id.clone(), token.clone()));
        drop(jobs);
        launch(job_id.clone(), token);
        Ok(ScanJobId { job_id })
    }

    pub(crate) fn start(
        &self,
        window: tauri::WebviewWindow,
        honey: HoneyState,
        opts: CrossScanOptions,
    ) -> HoneyResult<ScanJobId> {
        let jobs = self.clone();
        self.admit(opts.authorized, move |job_id, cancel| {
            let (tx, mut rx) = mpsc::channel(8);
            let mut last = Progress {
                job_id,
                phase: "registry",
                ..Default::default()
            };
            let mut scan = Scan {
                tx,
                progress: last.clone(),
                cancel: cancel.clone(),
            };
            let worker = tokio::task::spawn_blocking(move || {
                let rows = scan.discover(honey, opts.deep_full_disk);
                (scan.progress, rows)
            });
            tauri::async_runtime::spawn(async move {
                let emit = |progress: &Progress| {
                    if window
                        .emit_to(
                            tauri::EventTarget::webview_window("main"),
                            "honey://cross-scan-progress",
                            progress,
                        )
                        .is_err()
                    {
                        cancel.store(true, Ordering::Relaxed);
                    }
                };
                while let Some(progress) = rx.recv().await {
                    emit(&progress);
                    last = progress;
                }
                let mut evidence = ScanEvidence::new();
                match worker.await {
                    Ok((progress, rows)) => {
                        last = progress;
                        last.found_count = rows.len();
                        for batch in rows.chunks(64) {
                            if cancel.load(Ordering::Relaxed) {
                                break;
                            }
                            for row in batch {
                                if let (Some(json), Some(key)) =
                                    (&row.version_discrepancy_json, row.directory())
                                {
                                    evidence.insert(
                                        (row.display_name.clone(), row.version.clone(), key),
                                        json.clone(),
                                    );
                                }
                            }
                            last.candidates = batch.to_vec();
                            emit(&last);
                        }
                        last.candidates.clear();
                    }
                    Err(err) => last.error = Some(err.to_string()),
                }
                match jobs.lock() {
                    Ok(mut state) => {
                        last.cancelled = cancel.load(Ordering::Relaxed);
                        state.active = None;
                        if !last.cancelled && last.error.is_none() {
                            state.evidence = evidence;
                        }
                    }
                    Err(err) => last.error = Some(err.to_string()),
                }
                last.done = true;
                emit(&last);
            });
        })
    }
}

pub(super) struct Scan {
    tx: mpsc::Sender<Progress>,
    progress: Progress,
    cancel: Arc<AtomicBool>,
}

impl Scan {
    pub(super) fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn report(&self) {
        if self.tx.blocking_send(self.progress.clone()).is_err() {
            self.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn discover(&mut self, honey: HoneyState, deep: bool) -> Vec<InstalledSoftwareCandidate> {
        self.report();
        if self.stopped() {
            return Vec::new();
        }
        let registry = scan_windows_uninstall_registry(&self.cancel);
        self.progress.found_count = registry.len();
        self.progress.phase = "shortcuts";
        self.report();
        if self.stopped() {
            return Vec::new();
        }
        let mut apps = match honey
            .ensure_cua_gateway()
            .and_then(|gateway| CuaGatewayAppDiscovery::new(&gateway).list_cua_apps())
        {
            Ok(apps) => apps,
            Err(_) => {
                honey.reset_cua_gateway();
                self.progress.cua_unavailable = true;
                Vec::new()
            }
        };
        self.progress.found_count += apps.len();
        #[cfg(windows)]
        if !self.stopped() {
            windows_scan::shortcuts(self, &mut apps);
        }
        self.progress.phase = "drives";
        self.report();
        #[cfg(windows)]
        if !self.stopped() {
            for root in windows_scan::fixed_drives() {
                if self.stopped() {
                    break;
                }
                self.walk(&root, deep, |scan, path| {
                    if let Some(row) = windows_scan::drive_candidate(scan, path) {
                        scan.found(&mut apps, row);
                    }
                });
            }
        }
        #[cfg(not(windows))]
        let _ = (deep, &mut apps);
        if self.stopped() {
            return Vec::new();
        }
        self.progress.phase = "merge";
        self.report();
        merge_and_deduplicate_candidates(registry, apps)
    }

    #[cfg(windows)]
    pub(super) fn found(
        &mut self,
        apps: &mut Vec<InstalledSoftwareCandidate>,
        row: InstalledSoftwareCandidate,
    ) {
        apps.push(row);
        self.progress.found_count += 1;
    }

    #[cfg(any(windows, test))]
    pub(super) fn skipped(&mut self, kind: std::io::ErrorKind) {
        if kind == std::io::ErrorKind::PermissionDenied {
            self.progress.skipped_permission_denied += 1;
        }
    }

    #[cfg(any(windows, test))]
    pub(super) fn walk(
        &mut self,
        root: &Path,
        deep: bool,
        mut visit: impl FnMut(&mut Self, &Path),
    ) {
        let mut entries = walkdir::WalkDir::new(root)
            .follow_root_links(false)
            .follow_links(false)
            .into_iter();
        while !self.stopped() {
            let Some(entry) = entries.next() else {
                break;
            };
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    if let Some(io) = err.io_error() {
                        self.skipped(io.kind());
                    }
                    continue;
                }
            };
            if entry.file_type().is_dir() {
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                let protected = matches!(
                    name.as_str(),
                    "windows"
                        | "winsxs"
                        | "$recycle.bin"
                        | "system volume information"
                        | "node_modules"
                        | ".git"
                        | "target"
                        | "dist"
                        | "__pycache__"
                );
                let extra = entry
                    .path()
                    .strip_prefix(root)
                    .ok()
                    .and_then(|p| p.iter().next())
                    .is_some_and(|part| {
                        part.to_string_lossy()
                            .to_ascii_lowercase()
                            .starts_with("program files")
                    });
                #[cfg(windows)]
                let reparse = {
                    use std::os::windows::fs::MetadataExt;
                    entry
                        .metadata()
                        .is_ok_and(|m| m.file_attributes() & 0x400 != 0)
                };
                #[cfg(not(windows))]
                let reparse = false;
                if protected || reparse || (!deep && entry.depth() > 3 + usize::from(extra)) {
                    entries.skip_current_dir();
                    continue;
                }
                self.progress.scanned_dirs += 1;
                if self.progress.scanned_dirs % 128 == 1 {
                    self.report();
                }
            } else if entry.file_type().is_file() {
                visit(self, entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::ErrorKind};

    #[test]
    fn no_discovery_worker_without_consent_and_only_matching_job_can_cancel() -> HoneyResult<()> {
        let jobs = CrossScanJobs::default();
        let mut reads = 0;
        let result = jobs.admit(false, |_, _| reads += 1);
        assert!(matches!(result, Err(HoneyError::ConsentRequired(_))));
        assert_eq!(reads, 0);
        let id = jobs.admit(true, |_, _| reads += 1)?;
        assert_eq!(reads, 1);
        assert!(jobs.cancel("wrong").is_err());
        assert!(jobs.admit(true, |_, _| {}).is_err());
        jobs.cancel(&id.job_id)?;
        assert!(jobs
            .lock()?
            .active
            .as_ref()
            .is_some_and(|(_, token)| token.load(Ordering::Relaxed)));
        Ok(())
    }

    #[test]
    fn depth_noise_permission_and_mid_walk_cancel_are_replayable() -> HoneyResult<()> {
        let root = tempfile::tempdir()?;
        for dir in [
            "a/b/c",
            "a/b/c/d",
            "Program Files (x86)/a/b/c",
            "a/WINDOWS",
            "node_modules/x",
            "a/.git",
        ] {
            let path = root.path().join(dir);
            fs::create_dir_all(&path)?;
            fs::write(path.join("app.exe"), [])?;
        }
        let (tx, mut rx) = mpsc::channel(8);
        let mut scan = Scan {
            tx,
            progress: Progress::default(),
            cancel: Arc::default(),
        };
        let mut visited = 0;
        scan.walk(root.path(), false, |scan, _| {
            visited += 1;
            if visited == 1 {
                scan.skipped(ErrorKind::PermissionDenied);
            }
            scan.skipped(ErrorKind::NotFound);
        });
        assert_eq!(visited, 2);
        assert_eq!(scan.progress.skipped_permission_denied, 1);
        assert_eq!(rx.try_recv().ok().map(|p| p.scanned_dirs), Some(1));
        visited = 0;
        scan.walk(root.path(), true, |_, _| visited += 1);
        assert_eq!(visited, 3);
        visited = 0;
        scan.walk(root.path(), true, |scan, _| {
            visited += 1;
            scan.cancel.store(true, Ordering::Relaxed);
        });
        assert_eq!(visited, 1);
        assert!(scan.stopped());
        Ok(())
    }
}
