//! Only ExpandCollapse on a navigation container can change the inspected UI.
use super::{
    db::f32_slice_to_le_bytes,
    embedder::Embedder,
    input_arbiter,
    interface_probe::{audit, digest, invalid, uid},
    onboarding_queue::{ActiveStep, Checkpoint, OnboardingQueue},
    ui_structure, HoneyResult, HoneyState,
};
use rusqlite::params;
use std::path::{Path, PathBuf};

#[derive(serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SafeTraversalInput {
    pub task_id: String,
    pub software_id: String,
    pub target_path: String,
}

#[derive(serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TraversalSummary {
    pub indexed: u32,
    pub blocked: u32,
    pub expanded: u32,
    pub truncated: bool,
}

pub(super) fn destructive(label: &str) -> bool {
    let normalized = label.to_ascii_lowercase().replace(['&', '_'], "");
    [
        "删除",
        "移除",
        "清空",
        "卸载",
        "格式化",
        "退出",
        "关闭",
        "保存",
        "覆盖",
        "打印",
        "发送",
        "上传",
        "发布",
        "支付",
        "购买",
        "刪除",
        "清空",
        "解除安裝",
        "格式化",
        "離開",
        "關閉",
        "儲存",
        "覆蓋",
        "列印",
        "傳送",
        "上傳",
        "發佈",
        "支付",
        "購買",
        "delete",
        "remove",
        "erase",
        "uninstall",
        "format",
        "exit",
        "quit",
        "close",
        "save",
        "overwrite",
        "print",
        "send",
        "upload",
        "publish",
        "pay",
        "purchase",
    ]
    .iter()
    .any(|word| normalized.contains(word))
}

fn sandbox(root: &str, target: &str) -> HoneyResult<PathBuf> {
    let base = dunce::canonicalize(root)?;
    let file = dunce::canonicalize(target)?;
    if root.trim().is_empty() || !base.is_dir() || !file.is_file() || !file.starts_with(&base) {
        return Err(invalid("open a practice copy inside practice_dir"));
    }
    Ok(file)
}

fn title_segment(segment: &str) -> &str {
    let clean = |c: char| c.is_whitespace() || c == '*';
    let s = segment.trim_matches(clean);
    s.strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .or_else(|| s.strip_prefix('(').and_then(|v| v.strip_suffix(')')))
        .unwrap_or(s)
        .trim_matches(clean)
}

fn practice_window<'a>(
    target: &Path,
    windows: &'a [super::WindowSnapshot],
) -> HoneyResult<&'a super::WindowSnapshot> {
    let path = target
        .to_str()
        .ok_or_else(|| invalid("invalid document path"))?;
    let name = target
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| invalid("invalid document name"))?;
    // Only consider a bare filename after ruling out all exact path matches.
    for expected in [path, name] {
        let mut matches = windows.iter().filter(|w| {
            let title = w.window_title.as_str();
            std::iter::once(title)
                .chain(title.split(" - "))
                .any(|s| title_segment(s).eq_ignore_ascii_case(expected))
        });
        if let Some(w) = matches.next() {
            return if matches.next().is_none() {
                Ok(w)
            } else {
                Err(invalid("ambiguous practice window"))
            };
        }
    }
    Err(invalid("no matching practice window"))
}

pub(super) struct Node {
    pub parent: Option<usize>,
    pub name: String,
    pub automation: String,
    pub role: String,
    pub tooltip: String,
    pub container: bool,
}
impl Node {
    // Unnamed UIA containers pass their nearest named ancestor on to their children.
    #[cfg(any(windows, test))]
    fn record(self, nodes: &mut Vec<Self>) -> Option<usize> {
        if self.name.trim().is_empty() {
            return self.parent;
        }
        let id = nodes.len();
        nodes.push(self);
        Some(id)
    }

    fn risk(&self) -> &'static str {
        if destructive(&self.name) || destructive(&self.automation) || destructive(&self.tooltip) {
            "destructive_blocked"
        } else if self.container {
            "container"
        } else {
            "safe"
        }
    }
}

pub fn traverse(state: &HoneyState, input: SafeTraversalInput) -> HoneyResult<TraversalSummary> {
    let q = state.onboarding();
    // Serialize with pause, abort and calibration. No DB mutex is held during COM or embedding.
    let _guard = state
        .review
        .lock()
        .map_err(|_| invalid("review lock unavailable"))?;
    let ActiveStep::Solidify(step) = q.cursor(&input.task_id)? else {
        return Err(invalid("expected step 4"));
    };
    if step.task().software_id != input.software_id || step.task().step4_state != "pending" {
        return Err(invalid("stale traversal"));
    }
    let asset = state.assets().get_software(&input.software_id)?;
    let target = sandbox(
        asset
            .practice_dir
            .as_deref()
            .ok_or_else(|| invalid("practice_dir required"))?,
        &input.target_path,
    )?;
    let windows = ui_structure::windows_for(state, &asset)?;
    let w = practice_window(&target, &windows)?;
    let epoch = input_arbiter::epoch();
    let lease = input_arbiter::acquire(epoch)?;
    let (nodes, expanded, truncated) = walk(w, epoch)?;
    drop(lease);
    let current = ui_structure::target(state, &asset.id, w.hwnd)?;
    if current.pid != w.pid || current.window_title != w.window_title {
        return Err(invalid("practice window changed"));
    }
    let mut summary = index(&q, state.embedder().as_ref(), &input, nodes)?;
    summary.expanded = expanded;
    summary.truncated = truncated;
    Ok(summary)
}

#[cfg(not(windows))]
fn walk(_: &super::WindowSnapshot, _: u64) -> HoneyResult<(Vec<Node>, u32, bool)> {
    Err(invalid("Windows UI Automation required"))
}

#[cfg(windows)]
fn walk(w: &super::WindowSnapshot, epoch: u64) -> HoneyResult<(Vec<Node>, u32, bool)> {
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
            // SAFETY: one successful CoInitializeEx call on this blocking worker.
            unsafe { CoUninitialize() }
        }
    }
    let failure = |e: windows::core::Error| invalid(&e.to_string());
    let tick = input_arbiter::input_tick()?;
    // SAFETY: COM pointers stay in this apartment and drop before it. HWND is borrowed;
    // UIA reports stale elements through HRESULT. Never use Invoke, Select or synthetic input.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .map_err(failure)?;
        let _apt = Apartment;
        let client: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).map_err(failure)?;
        let root = client
            .ElementFromHandle(HWND(w.hwnd as usize as *mut _))
            .map_err(failure)?;
        let walker = client.ControlViewWalker().map_err(failure)?;
        let mut stack = vec![(root.clone(), None, 0)];
        let mut nodes = vec![];
        let mut expanded = 0;
        let mut budget = 1024;
        let mut truncated = false;
        while let Some((parent, parent_id, depth)) = stack.pop() {
            let mut next = walker.GetFirstChildElement(&parent);
            while let Ok(el) = next {
                if budget == 0 {
                    return Ok((nodes, expanded, true));
                }
                budget -= 1;
                input_arbiter::check(epoch)?;
                next = walker.GetNextSiblingElement(&el);
                if el.CurrentProcessId().ok() != Some(w.pid as i32) {
                    continue;
                }
                let Ok(kind) = el.CurrentControlType() else {
                    continue;
                };
                let name = el.CurrentName().map(|s| s.to_string()).unwrap_or_default();
                let automation = el
                    .CurrentAutomationId()
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                let navigation =
                    [UIA_MenuItemControlTypeId, UIA_TreeItemControlTypeId].contains(&kind);
                let pattern = if navigation {
                    el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    )
                    .ok()
                } else {
                    None
                };
                let state = pattern
                    .as_ref()
                    .and_then(|p| p.CurrentExpandCollapseState().ok());
                let expandable = state == Some(ExpandCollapseState_Collapsed)
                    || state == Some(ExpandCollapseState_Expanded);
                let container = expandable
                    || [
                        UIA_MenuBarControlTypeId,
                        UIA_MenuControlTypeId,
                        UIA_ToolBarControlTypeId,
                        UIA_TreeControlTypeId,
                        UIA_TabControlTypeId,
                        UIA_TabItemControlTypeId,
                        UIA_PaneControlTypeId,
                        UIA_GroupControlTypeId,
                        UIA_CustomControlTypeId,
                    ]
                    .contains(&kind);
                if !container && name.trim().is_empty() {
                    continue;
                }
                let n = Node {
                    parent: parent_id,
                    name: name.trim().to_owned(),
                    automation,
                    role: kind.0.to_string(),
                    tooltip: el
                        .CurrentHelpText()
                        .map(|s| s.to_string())
                        .unwrap_or_default(),
                    container,
                };
                let descend = container && n.risk() == "container";
                let child_parent = n.record(&mut nodes);
                if !descend {
                    continue;
                }
                if depth >= 12 {
                    truncated = true;
                    continue;
                }
                if let Some(p) = pattern.filter(|_| state == Some(ExpandCollapseState_Collapsed)) {
                    if root.CurrentName().map_err(failure)? != w.window_title.as_str()
                        || input_arbiter::input_tick()? != tick
                    {
                        return Err(invalid("practice window or user input changed"));
                    }
                    input_arbiter::check(epoch)?;
                    if p.Expand().is_err() {
                        continue;
                    }
                    expanded += 1;
                }
                stack.push((el, child_parent, depth + 1));
            }
        }
        Ok((nodes, expanded, truncated))
    }
}

pub(super) fn index(
    q: &OnboardingQueue,
    embedder: &dyn Embedder,
    input: &SafeTraversalInput,
    nodes: Vec<Node>,
) -> HoneyResult<TraversalSummary> {
    if nodes.is_empty() {
        return Err(invalid("no UIA controls discovered"));
    }
    let sid = &input.software_id;
    let mut paths: Vec<String> = vec![];
    let mut ids = vec![];
    let mut seen = std::collections::HashSet::new();
    for n in &nodes {
        let path = match n.parent {
            Some(i) => format!("{} > {}", paths[i], n.name),
            None => n.name.clone(),
        };
        let mut unique = path.clone();
        let mut suffix = 1;
        while !seen.insert(unique.clone()) {
            suffix += 1;
            unique = format!("{path} [{suffix}]");
        }
        ids.push(digest(
            format!("{sid}\0{unique}\0{}\0{}", n.role, n.automation).as_bytes(),
        ));
        paths.push(unique);
    }
    let vectors = embedder.embed_texts(&paths)?;
    if vectors.len() != nodes.len() {
        return Err(invalid("incomplete capability embeddings"));
    }
    let now = q.now();
    q.checkpoint(&input.task_id, Checkpoint::Traversing, |c, t| {
        if &t.software_id != sid {
            return Err(invalid("wrong traversal account"));
        }
        for (i, n) in nodes.iter().enumerate() {
            let id = &ids[i];
            c.execute(
                "INSERT INTO capability_nodes(id, software_id, parent_id, node_kind, name,
            uia_automation_id, uia_control_type, uia_path, tooltip, source_kind,
            verified_live, sort_order, risk_level, traversal_task_id)  VALUES(?1, ?2, ?3,
            ?4, ?5, ?6, ?7, ?8, ?9,'uia',1, ?10, ?11, ?12)  ON CONFLICT(id) DO UPDATE SET
            parent_id=excluded.parent_id, node_kind=excluded.node_kind,
            sort_order=excluded.sort_order,  tooltip=excluded.tooltip, verified_live=1,
            risk_level=excluded.risk_level, traversal_task_id=excluded.traversal_task_id,
            name=excluded.name, uia_path=excluded.uia_path,
            uia_automation_id=excluded.uia_automation_id,
            uia_control_type=excluded.uia_control_type",
                params![
                    id,
                    sid,
                    n.parent.map(|p| &ids[p]),
                    if n.container { "menu" } else { "command" },
                    n.name,
                    n.automation,
                    n.role,
                    paths[i],
                    n.tooltip,
                    i,
                    n.risk(),
                    t.id
                ],
            )?;
            c.execute("DELETE FROM capability_nodes_fts WHERE node_id=?1", [id])?;
            c.execute(
                "INSERT INTO capability_nodes_fts(node_id, software_id, name, uia_path,
            description) VALUES(?1, ?2, ?3, ?4, ?5)",
                params![id, sid, n.name, paths[i], n.tooltip],
            )?;
            c.execute("DELETE FROM capability_nodes_vec WHERE node_id=?1", [id])?;
            c.execute(
                "INSERT INTO capability_nodes_vec(node_id, software_id, embedding) VALUES(?1,
            ?2, ?3)",
                params![id, sid, f32_slice_to_le_bytes(&vectors[i])],
            )?;
            c.execute(
                "INSERT INTO capability_ledger_entries(id, software_id, capability_node_id,
            feature_name, entry_path, impl_channel, updated_at_ms)  VALUES(?1, ?2, ?3, ?4,
            ?5, ?6, ?7) ON CONFLICT(capability_node_id) DO NOTHING",
                params![
                    uid(),
                    sid,
                    id,
                    n.name,
                    paths[i],
                    if n.risk() == "safe" {
                        "ui_uia"
                    } else {
                        "unmapped"
                    },
                    now
                ],
            )?;
        }
        audit(c, &t.id, sid, "tree_traversal", "indexed", now)
    })?;
    Ok(TraversalSummary {
        indexed: nodes.len() as u32,
        blocked: nodes
            .iter()
            .filter(|n| n.risk() == "destructive_blocked")
            .count() as u32,
        expanded: 0,
        truncated: false,
    })
}

#[test]
fn practice_window_prefers_full_paths_and_rejects_ambiguous_titles() -> HoneyResult<()> {
    use super::{ScreenRect, WindowSnapshot};
    let window = |title: &str| WindowSnapshot {
        hwnd: 1,
        pid: 2,
        process_name: "acad.exe".into(),
        window_title: title.into(),
        bounds: ScreenRect {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        },
        minimized: false,
        dpi_scale: 1.0,
    };
    #[cfg(not(windows))]
    let target = Path::new("E:/honey_practice_sandbox/honey-cad-eval.dwg");
    #[cfg(windows)]
    let target = Path::new(r"E:\honey_practice_sandbox\honey-cad-eval.dwg");
    let short = "Autodesk AutoCAD 2020 - [honey-cad-eval.dwg]";
    let dirty = "AutoCAD - * ( HONEY-CAD-EVAL.DWG* )";
    let full = format!("Autodesk AutoCAD 2020 - [{}]", target.display());
    for title in [short, dirty, &full] {
        assert!(practice_window(target, &[window(title)]).is_ok());
    }
    let windows = [window(short), window(dirty), window(&full), window(&full)];
    assert_eq!(practice_window(target, &windows[..3])?.window_title, full);
    for ambiguous in [&windows[..2], &windows[..]] {
        assert!(matches!(practice_window(target, ambiguous),
            Err(super::HoneyError::InvalidInput(msg)) if msg == "ambiguous practice window"));
    }
    for other in [
        "AutoCAD - [other.dwg]",
        r"AutoCAD - [D:\other\honey-cad-eval.dwg]",
    ] {
        assert!(practice_window(target, &[window(other)]).is_err());
    }
    Ok(())
}

#[test]
fn anonymous_containers_preserve_the_nearest_named_ancestor() {
    let node = |parent, name: &str| Node {
        parent,
        name: name.into(),
        automation: String::new(),
        role: "pane".into(),
        tooltip: String::new(),
        container: true,
    };
    let mut nodes = Vec::new();
    let root = node(None, "").record(&mut nodes);
    let menu = node(root, "Draw").record(&mut nodes);
    let pane = node(menu, "  ").record(&mut nodes);
    node(pane, "Line").record(&mut nodes);
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[0].parent, None);
    assert_eq!(nodes[1].parent, Some(0));
    assert_eq!(nodes[1].name, "Line");
}

#[test]
fn traversal_requires_a_real_file_beneath_the_practice_root() -> HoneyResult<()> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().join("practice");
    std::fs::create_dir(&base)?;
    let copy = base.join("copy.txt");
    std::fs::write(&copy, "ok")?;
    std::fs::write(dir.path().join("outside.txt"), "no")?;
    let root = base.to_string_lossy();
    assert!(sandbox(&root, &copy.to_string_lossy()).is_ok());
    assert!(sandbox(&root, &base.join("../outside.txt").to_string_lossy()).is_err());
    assert!(sandbox(&root, &root).is_err());
    Ok(())
}
