//! Step 3. Only the main window may create a launch grant or publish a reviewed proposal.
use super::{
    asset_repo::SoftwareAsset,
    error::{HoneyError, HoneyResult},
    interface_probe::{active, audit, digest, invalid, uid, write_new},
    onboarding_queue::{ActiveStep, Checkpoint, OnboardingQueue, QueueAction},
    region::{ScreenRect, WindowSnapshot},
    software_bundle, HoneyState,
};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LaunchConfirmation {
    pub task_id: String,
    pub software_id: String,
    pub window_key: String,
    pub instruction: String,
    pub launch_confirmed: bool,
    pub windows: Vec<WindowSnapshot>,
}

#[derive(Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RegionDraft {
    pub region_name: String,
    pub region_purpose: String,
    pub bounds: ScreenRect,
    pub recognition_source: String,
    pub collapsed_by_interface: bool,
    pub human_verified: bool,
}

#[derive(Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WindowStructureProposal {
    pub proposal_id: String,
    pub software_id: String,
    pub hwnd: u64,
    pub window_title: String,
    pub dpi_scale: f64,
    pub baseline_path: String,
    pub baseline_sha256: String,
    pub width: u32,
    pub height: u32,
    pub uia_completeness: String,
    pub regions: Vec<RegionDraft>,
}

#[derive(Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SaveCalibratedRegionsInput {
    pub software_id: String,
    pub proposal_id: String,
    pub regions: Vec<RegionDraft>,
}

#[derive(Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WindowStructure {
    pub id: String,
    pub software_id: String,
    pub window_key: String,
    pub window_title_sample: String,
    pub launch_instruction: String,
    pub launch_confirmed: bool,
    pub baseline_snapshot_path: String,
    pub baseline_snapshot_sha256: String,
    pub dpi_scale: f64,
    pub window_width_px: u32,
    pub window_height_px: u32,
    pub uia_completeness: String,
    pub auto_narrowed_by_2b: bool,
    pub reviewed_at_ms: i64,
}

#[derive(Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SavedRegion {
    pub id: String,
    pub region: RegionDraft,
    pub snapshot_crop_path: String,
    pub snapshot_crop_sha256: String,
}
#[derive(Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WindowStructureDetail {
    pub window: WindowStructure,
    pub regions: Vec<SavedRegion>,
}

pub(super) struct Review {
    pub launch: LaunchConfirmation,
    pub proposal: Option<WindowStructureProposal>,
}

impl Drop for Review {
    fn drop(&mut self) {
        if let Some(p) = self.proposal.take() {
            let _ = fs::remove_file(p.baseline_path);
        }
    }
}

pub(super) fn windows_for(
    state: &HoneyState,
    asset: &SoftwareAsset,
) -> HoneyResult<Vec<WindowSnapshot>> {
    let mut list = state.window_inspector().list_visible_windows()?;
    list.retain(|w| {
        !w.minimized && w.bounds.is_valid() && w.pid != std::process::id() && owns(asset, w.pid)
    });
    Ok(list)
}

#[cfg(windows)]
fn owns(asset: &SoftwareAsset, pid: u32) -> bool {
    let Some(path) =
        super::region_platform::process_path(pid).and_then(|p| dunce::canonicalize(p).ok())
    else {
        return false;
    };
    if let Some(exe) = asset.executable_path.as_deref().filter(|s| !s.is_empty()) {
        return dunce::canonicalize(exe).is_ok_and(|p| p == path);
    }
    asset
        .install_dir
        .as_deref()
        .filter(|s| !s.is_empty())
        .and_then(|s| dunce::canonicalize(s).ok())
        .is_some_and(|dir| dir.parent().is_some() && path.starts_with(dir))
}
#[cfg(not(windows))]
fn owns(_: &SoftwareAsset, _: u32) -> bool {
    false
}

pub(super) fn target(state: &HoneyState, sid: &str, hwnd: u64) -> HoneyResult<WindowSnapshot> {
    windows_for(state, &state.assets().get_software(sid)?)?
        .into_iter()
        .find(|w| w.hwnd == hwnd)
        .ok_or_else(|| HoneyError::WindowLost("no matching application window".into()))
}

pub(super) fn apply(
    state: &HoneyState,
    id: &str,
    action: QueueAction,
) -> HoneyResult<super::OnboardingQueueItem> {
    let mut slot = state
        .review
        .lock()
        .map_err(|e| HoneyError::Internal(e.to_string()))?;
    let item = state.onboarding().apply(id, action)?;
    if slot.as_ref().is_some_and(|r| r.launch.task_id == id) {
        *slot = None;
    }
    Ok(item)
}

pub fn confirm(
    state: &HoneyState,
    sid: &str,
    key: String,
    instruction: String,
) -> HoneyResult<LaunchConfirmation> {
    if key.trim().is_empty() || instruction.trim().is_empty() {
        return Err(invalid("window key and launch instructions required"));
    }
    let mut slot = state
        .review
        .lock()
        .map_err(|e| HoneyError::Internal(e.to_string()))?;
    let q = state.onboarding();
    let t = active(&q, sid, 3)?;
    let windows = windows_for(state, &state.assets().get_software(sid)?)?;
    let grant = LaunchConfirmation {
        task_id: t.id.clone(),
        software_id: sid.into(),
        window_key: key,
        instruction,
        launch_confirmed: true,
        windows,
    };
    if t.step3_state == "pending" {
        q.checkpoint(&t.id, Checkpoint::AwaitLaunch, |_, _| Ok(()))?;
    }
    if t.step3_state == "awaiting_review" {
        q.apply(&t.id, QueueAction::CancelCalibration)?;
    }
    q.checkpoint(&t.id, Checkpoint::AwaitReview, |c, _| {
        audit(
            c,
            &t.id,
            &digest(format!("{}\0{}", grant.window_key, grant.instruction).as_bytes()),
            "launch",
            "confirmed",
            q.now(),
        )
    })?;
    *slot = Some(Review {
        launch: grant.clone(),
        proposal: None,
    });
    Ok(grant)
}

#[cfg(any(windows, test))]
fn region(
    w: &WindowSnapshot,
    rect: ScreenRect,
    purpose: &str,
    name: String,
) -> Option<RegionDraft> {
    let bounds = rect
        .intersect(&w.bounds)?
        .compute_relative_to(&w.bounds)
        .ok()?;
    Some(RegionDraft {
        region_name: if name.trim().is_empty() {
            purpose.into()
        } else {
            name
        },
        region_purpose: purpose.into(),
        bounds,
        recognition_source: "uia_auto".into(),
        collapsed_by_interface: false,
        human_verified: false,
    })
}

#[test]
fn geometric_container_is_clipped_before_relativizing() {
    let w = WindowSnapshot {
        hwnd: 1,
        pid: 2,
        process_name: "example".into(),
        window_title: String::new(),
        bounds: ScreenRect {
            x: -100,
            y: 50,
            width: 200,
            height: 100,
        },
        minimized: false,
        dpi_scale: 1.25,
    };
    let row = region(
        &w,
        ScreenRect {
            x: -120,
            y: 60,
            width: 60,
            height: 10,
        },
        "toolbar",
        String::new(),
    )
    .expect("visible portion");
    assert_eq!(
        row.bounds,
        ScreenRect {
            x: 0,
            y: 10,
            width: 40,
            height: 10
        }
    );
}

#[cfg(windows)]
fn enumerate(w: &WindowSnapshot) -> windows::core::Result<(Vec<RegionDraft>, bool)> {
    use windows::Win32::{
        Foundation::HWND,
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        },
        UI::Accessibility::*,
    };
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: paired with a successful CoInitializeEx on this same worker.
            unsafe { CoUninitialize() }
        }
    }
    // SAFETY: COM lives only on this blocking thread. The inspected HWND is borrowed,
    // invalidated windows return HRESULT errors, and all interfaces drop before Apartment.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let _apartment = Apartment;
        let client: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let root = client.ElementFromHandle(HWND(w.hwnd as usize as *mut _))?;
        let walker = client.ControlViewWalker()?;
        let mut pending = vec![(root, 0)];
        let mut result = vec![];
        let mut remaining = 384;
        let mut complete = true;
        while let Some((parent, depth)) = pending.pop() {
            let mut node = walker.GetFirstChildElement(&parent);
            while let Ok(el) = node {
                if remaining == 0 || result.len() >= 64 {
                    return Ok((result, false));
                }
                remaining -= 1;
                node = walker.GetNextSiblingElement(&el);
                let Ok(role) = el.CurrentControlType() else {
                    complete = false;
                    continue;
                };
                let name = el.CurrentName().map(|s| s.to_string()).unwrap_or_default();
                let class = el
                    .CurrentClassName()
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                let purpose = if class.to_ascii_lowercase().contains("ribbon")
                    || name.eq_ignore_ascii_case("ribbon")
                {
                    "ribbon"
                } else if role == UIA_MenuBarControlTypeId {
                    "menu_bar"
                } else if role == UIA_ToolBarControlTypeId {
                    "toolbar"
                } else if role == UIA_TreeControlTypeId {
                    "nav_tree"
                } else if role == UIA_PaneControlTypeId {
                    "workspace"
                } else if role == UIA_TabControlTypeId {
                    "other"
                } else if role == UIA_StatusBarControlTypeId {
                    "status_bar"
                } else {
                    ""
                };
                if !purpose.is_empty() {
                    if let Ok(r) = el.CurrentBoundingRectangle() {
                        let rect = ScreenRect {
                            x: r.left,
                            y: r.top,
                            width: r.right.saturating_sub(r.left).max(0) as u32,
                            height: r.bottom.saturating_sub(r.top).max(0) as u32,
                        };
                        if let Some(item) = region(w, rect, purpose, name) {
                            result.push(item);
                        } else {
                            complete = false
                        }
                    } else {
                        complete = false
                    }
                }
                if depth < 2 && (purpose.is_empty() || purpose == "workspace") {
                    pending.push((el, depth + 1));
                }
            }
        }
        Ok((result, complete))
    }
}

pub(super) fn containers(w: &WindowSnapshot) -> (Vec<RegionDraft>, &'static str) {
    #[cfg(windows)]
    let (rows, complete) = enumerate(w).unwrap_or_default();
    #[cfg(not(windows))]
    let (rows, complete): (Vec<RegionDraft>, bool) = (vec![], false);
    let level = if rows.is_empty() {
        "degraded"
    } else if complete
        && rows.len() > 1
        && rows.iter().any(|r| r.region_purpose != "workspace")
        && rows
            .iter()
            .any(|r| r.bounds.width >= w.bounds.width / 2 && r.bounds.height >= w.bounds.height / 3)
    {
        "complete"
    } else {
        "partial"
    };
    (rows, level)
}

pub(super) fn covered(
    q: &OnboardingQueue,
    c: &Connection,
    grant: &LaunchConfirmation,
    hwnd: u64,
    purpose: &str,
) -> HoneyResult<bool> {
    let mut stmt = c.prepare(
        "SELECT id FROM interface_probes WHERE software_id=?1 AND adoption_status='adopted'
        AND verification_status='verified_ok' AND interface_kind='uia' AND identifier=?2
        AND json_extract(probe_command_json,'$.taskId')=?3 AND json_extract(probe_command_json,'$.hwnd')=?4",
    )?;
    let ids = stmt.query_map(
        params![grant.software_id, purpose, grant.task_id, hwnd],
        |r| r.get::<_, String>(0),
    )?;
    for id in ids {
        if super::interface_probe::intact(q, &super::interface_probe::probe(c, &id?)?)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn authorized<'a>(
    slot: &'a mut Option<Review>,
    sid: &str,
    task: &str,
) -> HoneyResult<&'a mut Review> {
    slot.as_mut()
        .filter(|r| {
            r.launch.launch_confirmed && r.launch.software_id == sid && r.launch.task_id == task
        })
        .ok_or_else(|| HoneyError::ConsentRequired("confirm launch separately".into()))
}

pub fn preregister(
    state: &HoneyState,
    sid: &str,
    hwnd: u64,
) -> HoneyResult<WindowStructureProposal> {
    let mut slot = state
        .review
        .lock()
        .map_err(|e| HoneyError::Internal(e.to_string()))?;
    let q = state.onboarding();
    let task = active(&q, sid, 3)?;
    let review = authorized(&mut slot, sid, &task.id)?;
    let w = target(state, sid, hwnd)?;
    if !review
        .launch
        .windows
        .iter()
        .any(|old| old.pid == w.pid && old.hwnd == hwnd)
        || task.step3_state != "awaiting_review"
    {
        return Err(invalid("window changed, confirm launch again"));
    }
    let (mut regions, level) = containers(&w);
    let bounds = w.bounds.to_crop_region();
    software_bundle::checked_dir(&q.base()?.join("captures"), true)?;
    let pack = state.ensure_cua_gateway()?.capture_region_observation(
        state.cua_session_id(),
        w.pid,
        hwnd,
        bounds,
        bounds,
        "calibration",
    )?;
    let mut cleanup = PendingFiles(vec![PathBuf::from(&pack.file_path)]);
    let after = target(state, sid, hwnd)?;
    if after.pid != w.pid || after.bounds != w.bounds {
        return Err(invalid("window moved during capture"));
    }
    // A single FindFirst result cannot prove coverage of multiple same-role containers.
    let mut counts = std::collections::HashMap::new();
    for r in &regions {
        *counts.entry(r.region_purpose.clone()).or_insert(0) += 1;
    }
    q.write(|c, _| {
        for r in &mut regions {
            let scale = |n: u32, total: u32, pixels: u32| {
                (u64::from(n) * u64::from(pixels) / u64::from(total)) as u32
            };
            let b = &mut r.bounds;
            let x = |n| scale(n, w.bounds.width, pack.width);
            let y = |n| scale(n, w.bounds.height, pack.height);
            *b = ScreenRect {
                x: x(b.x as u32) as i32,
                y: y(b.y as u32) as i32,
                width: x(b.width).max(1),
                height: y(b.height).max(1),
            };
            r.collapsed_by_interface = counts[&r.region_purpose] == 1
                && covered(&q, c, &review.launch, hwnd, &r.region_purpose)?;
        }
        Ok(())
    })?;
    let proposal = WindowStructureProposal {
        proposal_id: uid(),
        software_id: sid.into(),
        hwnd,
        window_title: w.window_title,
        dpi_scale: w.dpi_scale,
        baseline_path: pack.file_path,
        baseline_sha256: pack.sha256,
        width: pack.width,
        height: pack.height,
        uia_completeness: level.into(),
        regions,
    };
    if let Some(old) = review.proposal.replace(proposal.clone()) {
        let _ = fs::remove_file(old.baseline_path);
    }
    cleanup.0.clear();
    Ok(proposal)
}

struct PendingFiles(Vec<PathBuf>);
impl Drop for PendingFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}
impl PendingFiles {
    fn png(&mut self, dir: &Path, id: &str, bytes: &[u8]) -> HoneyResult<String> {
        let path = dir.join(format!("{id}.png"));
        write_new(&path, bytes)?;
        self.0.push(path.clone());
        Ok(path.display().to_string())
    }
}

pub fn save(state: &HoneyState, input: SaveCalibratedRegionsInput) -> HoneyResult<WindowStructure> {
    let mut slot = state
        .review
        .lock()
        .map_err(|e| HoneyError::Internal(e.to_string()))?;
    let q = state.onboarding();
    let t = active(&q, &input.software_id, 3)?;
    let review = authorized(&mut slot, &input.software_id, &t.id)?;
    let saved = publish(&q, review, input)?;
    *slot = None;
    Ok(saved)
}

pub(super) fn publish(
    q: &OnboardingQueue,
    r: &Review,
    input: SaveCalibratedRegionsInput,
) -> HoneyResult<WindowStructure> {
    let g = &r.launch;
    let ActiveStep::Calibrate(step) = q.cursor(&g.task_id)? else {
        return Err(invalid("calibration expired"));
    };
    let p = r
        .proposal
        .as_ref()
        .ok_or_else(|| invalid("missing proposal"))?;
    if !g.launch_confirmed
        || step.task().software_id != g.software_id
        || p.software_id != g.software_id
        || input.software_id != g.software_id
        || p.proposal_id != input.proposal_id
        || input.regions.is_empty()
        || input.regions.len() > 128
    {
        return Err(invalid(
            "invalid calibration owner, proposal or region count",
        ));
    }
    let meta = fs::symlink_metadata(&p.baseline_path)?;
    if !meta.is_file() || software_bundle::linked(&meta) || meta.len() > 16 * 1024 * 1024 {
        return Err(invalid("invalid baseline"));
    }
    let bytes = fs::read(&p.baseline_path)?;
    if digest(&bytes) != p.baseline_sha256 {
        return Err(invalid("baseline changed"));
    }
    let img = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
        .map_err(|e| invalid(&e.to_string()))?;
    if (img.width(), img.height()) != (p.width, p.height) {
        return Err(invalid("snapshot dimensions changed"));
    }
    let dir = software_bundle::prepare(q.base()?, &g.software_id)?.join("snapshots");
    let mut files = PendingFiles(vec![]);
    let id = uid();
    let mut saved = None;
    q.calibrated(step, |c, t| {
        let now = q.now();
        let mut regions = vec![];
        let mut area = 0u64;
        for mut region in input.regions {
            let b = region.bounds;
            if region.region_name.trim().is_empty() || !b.is_valid() || b.x < 0 || b.y < 0 || b.width > p.width.saturating_sub(b.x as u32) || b.height > p.height.saturating_sub(b.y as u32) {
                return Err(invalid("region outside baseline"));
            }
            area = area.saturating_add(u64::from(b.width) * u64::from(b.height));
            if area > u64::from(p.width) * u64::from(p.height) * 8 {
                return Err(invalid("excessive overlapping regions"));
            }
            let original = p.regions.iter().find(|o| o.region_purpose == region.region_purpose && o.bounds == b);
            region.recognition_source = if original.is_some() {
                "uia_auto"
            } else if region.recognition_source == "human_drawn" {
                "human_drawn"
            } else {
                "human_adjusted"
            }
            .into();
            region.collapsed_by_interface = original.is_some_and(|o| o.collapsed_by_interface) && covered(q, c, g, p.hwnd, &region.region_purpose)?;
            let mut crop = Cursor::new(Vec::new());
            img.crop_imm(b.x as u32, b.y as u32, b.width, b.height)
                .write_to(&mut crop, image::ImageFormat::Png)
                .map_err(|e| HoneyError::Io(e.to_string()))?;
            let rid = uid();
            let path = files.png(&dir, &rid, crop.get_ref())?;
            regions.push((rid, region, path, digest(crop.get_ref())));
        }
        let narrow = regions.iter().any(|(_, r, _, _)| r.collapsed_by_interface);
        let baseline = files.png(&dir, &id, &bytes)?;
        c.execute(
            "INSERT INTO window_structures(id,software_id,window_key,window_title_sample,launch_instruction,launch_confirmed,
          baseline_snapshot_path,baseline_snapshot_sha256,dpi_scale,window_width_px,window_height_px,uia_completeness,
          auto_narrowed_by_2b,reviewed_at_ms,created_at_ms,updated_at_ms) VALUES(?1,?2,?3,?4,?5,1,?6,?7,?8,?9,?10,?11,?12,?13,?13,?13)",
            params![
                id,
                t.software_id,
                g.window_key,
                p.window_title,
                g.instruction,
                baseline,
                p.baseline_sha256,
                p.dpi_scale,
                p.width,
                p.height,
                p.uia_completeness,
                narrow,
                now
            ],
        )?;
        for (rid, r, path, sha) in regions {
            let b = r.bounds;
            c.execute(
                "INSERT INTO semantic_regions(id,software_id,window_structure_id,region_name,region_purpose,relative_x,relative_y,width,height,
                recognition_source,collapsed_by_interface,snapshot_crop_path,snapshot_crop_sha256,human_verified,updated_at_ms)
                VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
                params![
                    rid,
                    t.software_id,
                    id,
                    r.region_name,
                    r.region_purpose,
                    b.x,
                    b.y,
                    b.width,
                    b.height,
                    r.recognition_source,
                    r.collapsed_by_interface,
                    path,
                    sha,
                    r.human_verified,
                    now
                ],
            )?;
        }
        audit(c, &t.id, &id, "calibration", "approved", now)?;
        saved = Some(c.query_row("SELECT * FROM window_structures WHERE id=?1", [&id], window_row)?);
        Ok(())
    })?;
    files.0.clear();
    saved.ok_or_else(|| invalid("missing saved window"))
}

fn window_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<WindowStructure> {
    Ok(WindowStructure {
        id: r.get("id")?,
        software_id: r.get("software_id")?,
        window_key: r.get("window_key")?,
        window_title_sample: r.get("window_title_sample")?,
        launch_instruction: r.get("launch_instruction")?,
        launch_confirmed: r.get("launch_confirmed")?,
        baseline_snapshot_path: r.get("baseline_snapshot_path")?,
        baseline_snapshot_sha256: r.get("baseline_snapshot_sha256")?,
        dpi_scale: r.get("dpi_scale")?,
        window_width_px: r.get("window_width_px")?,
        window_height_px: r.get("window_height_px")?,
        uia_completeness: r.get("uia_completeness")?,
        auto_narrowed_by_2b: r.get("auto_narrowed_by_2b")?,
        reviewed_at_ms: r.get("reviewed_at_ms")?,
    })
}

pub fn list(q: &OnboardingQueue, sid: &str) -> HoneyResult<Vec<WindowStructureDetail>> {
    q.write(|c, _| {
        let mut stmt = c.prepare("SELECT * FROM window_structures WHERE software_id=?1 ORDER BY reviewed_at_ms DESC")?;
        let mut regions = c.prepare("SELECT * FROM semantic_regions WHERE software_id=?1 AND window_structure_id=?2 ORDER BY rowid")?;
        let mut details = vec![];
        for window in stmt.query_map([sid], window_row)? {
            let window = window?;
            let items = regions
                .query_map((sid, &window.id), |r| {
                    Ok(SavedRegion {
                        id: r.get("id")?,
                        snapshot_crop_path: r.get("snapshot_crop_path")?,
                        snapshot_crop_sha256: r.get("snapshot_crop_sha256")?,
                        region: RegionDraft {
                            region_name: r.get("region_name")?,
                            region_purpose: r.get("region_purpose")?,
                            recognition_source: r.get("recognition_source")?,
                            collapsed_by_interface: r.get("collapsed_by_interface")?,
                            human_verified: r.get("human_verified")?,
                            bounds: ScreenRect {
                                x: r.get("relative_x")?,
                                y: r.get("relative_y")?,
                                width: r.get("width")?,
                                height: r.get("height")?,
                            },
                        },
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            details.push(WindowStructureDetail { window, regions: items });
        }
        Ok(details)
    })
}
