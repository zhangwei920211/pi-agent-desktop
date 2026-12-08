use std::collections::HashSet;

use crate::honey::asset_repo::{CapabilityNodeInput, CapabilitySourceKind, NodeKind};
use crate::honey::error::{HoneyError, HoneyResult};

/// Budget escalation ladder used to recover from truncated or degraded UIA tree captures.
pub const ESCALATION_MAX_ELEMENTS: [u32; 3] = [250, 750, 2000];

/// Completion state of a UIA crawl after budget escalation.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type,
)]
#[serde(rename_all = "snake_case")]
pub enum CrawlStatus {
    Complete,
    Incomplete,
}

/// Raw UIA element snapshot returned by `cua-driver` `get_window_state` port.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiaRawElement {
    pub id: String,
    pub parent_id: Option<String>,
    pub role: String,
    pub name: String,
    pub automation_id: Option<String>,
    pub uia_path: Option<String>,
    pub shortcut: Option<String>,
    pub description: Option<String>,
    pub depth: u32,
}

/// Window UIA snapshot mirroring `cua-driver` completeness and degradation signals.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiaSnapshot {
    pub elements_complete: Option<bool>,
    pub degraded: bool,
    pub degraded_reason: Option<String>,
    pub truncated: Option<bool>,
    pub truncation_reason: Option<String>,
    pub elements: Vec<UiaRawElement>,
}

/// Final crawl result mapping live UIA elements to hierarchical [`CapabilityNodeInput`] entries.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrawlResult {
    pub status: CrawlStatus,
    pub attempts: u32,
    pub final_max_elements: u32,
    pub reason: Option<String>,
    pub nodes: Vec<CapabilityNodeInput>,
}

/// Port decoupling UIA window tree reads from the `cua-driver` stdio MCP sidecar transport.
pub trait UiaTreeFetcherPort: Send + Sync {
    fn fetch_window_state(&self, hwnd: u64, max_elements: u32) -> HoneyResult<UiaSnapshot>;
}

/// Returns `true` when `cua-driver` signals truncation, partial traversal, or UIA degradation.
pub fn is_snapshot_incomplete(snapshot: &UiaSnapshot) -> bool {
    snapshot.degraded
        || snapshot.elements_complete == Some(false)
        || snapshot.truncated == Some(true)
}

/// Crawls window UIA capabilities while escalating `max_elements` (`250 -> 750 -> 2000`) on truncation/degradation.
///
/// Guarantees a partial or degraded capture is never misclassified as [`CrawlStatus::Complete`].
pub fn crawl_window_capabilities(
    fetcher: &dyn UiaTreeFetcherPort,
    hwnd: u64,
) -> HoneyResult<CrawlResult> {
    if hwnd == 0 {
        return Err(HoneyError::InvalidInput(
            "window handle `hwnd` must be non-zero".to_owned(),
        ));
    }

    let mut attempts = 0_u32;
    let mut final_budget = ESCALATION_MAX_ELEMENTS[0];
    let mut latest_snapshot: Option<UiaSnapshot> = None;
    let mut incomplete_final = false;

    for &budget in &ESCALATION_MAX_ELEMENTS {
        attempts = attempts.saturating_add(1);
        final_budget = budget;
        let snapshot = fetcher.fetch_window_state(hwnd, budget)?;
        let incomplete = is_snapshot_incomplete(&snapshot);
        latest_snapshot = Some(snapshot);
        if !incomplete {
            incomplete_final = false;
            break;
        }
        incomplete_final = true;
    }

    let snapshot = latest_snapshot.ok_or_else(|| {
        HoneyError::Internal("UIA crawler completed without capturing any snapshot".to_owned())
    })?;

    let reason = if incomplete_final {
        Some(describe_incompleteness(&snapshot, final_budget))
    } else {
        None
    };

    let status = if incomplete_final {
        CrawlStatus::Incomplete
    } else {
        CrawlStatus::Complete
    };

    let nodes = convert_elements_to_nodes(&snapshot.elements);

    Ok(CrawlResult {
        status,
        attempts,
        final_max_elements: final_budget,
        reason,
        nodes,
    })
}

fn describe_incompleteness(snapshot: &UiaSnapshot, budget: u32) -> String {
    let mut parts = Vec::new();
    if snapshot.degraded {
        let detail = snapshot
            .degraded_reason
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("unspecified UIA degradation");
        parts.push(format!("degraded ({detail})"));
    }
    if snapshot.truncated == Some(true) {
        let detail = snapshot
            .truncation_reason
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("element budget exceeded");
        parts.push(format!("truncated ({detail})"));
    }
    if snapshot.elements_complete == Some(false) {
        parts.push("elements_complete=false".to_owned());
    }
    if parts.is_empty() {
        format!("incomplete UIA capture at max_elements={budget}")
    } else {
        format!(
            "UIA capture remained incomplete at max_elements={budget}: {}",
            parts.join("; ")
        )
    }
}

/// Converts raw UIA elements into clean hierarchical [`CapabilityNodeInput`] records.
pub fn convert_elements_to_nodes(elements: &[UiaRawElement]) -> Vec<CapabilityNodeInput> {
    let mut seen_ids = HashSet::new();
    let mut valid_ids = HashSet::new();
    for el in elements {
        let trimmed = el.id.trim();
        if !trimmed.is_empty() && seen_ids.insert(trimmed.to_owned()) {
            valid_ids.insert(trimmed.to_owned());
        }
    }

    let mut nodes = Vec::new();
    let mut emitted_ids = HashSet::new();
    for (idx, el) in elements.iter().enumerate() {
        let trimmed_id = el.id.trim();
        if trimmed_id.is_empty() || !emitted_ids.insert(trimmed_id.to_owned()) {
            continue;
        }
        let name = el.name.trim();
        if name.is_empty() {
            continue;
        }

        let parent_id = el
            .parent_id
            .as_deref()
            .map(str::trim)
            .filter(|pid| !pid.is_empty() && *pid != trimmed_id && valid_ids.contains(*pid))
            .map(str::to_owned);

        nodes.push(CapabilityNodeInput {
            id: Some(trimmed_id.to_owned()),
            parent_id,
            node_kind: classify_node_kind(el),
            name: name.to_owned(),
            uia_automation_id: el
                .automation_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            uia_control_type: Some(el.role.trim().to_owned()).filter(|s| !s.is_empty()),
            uia_path: el
                .uia_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            shortcut: el
                .shortcut
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            description: el.description.as_deref().unwrap_or("").trim().to_owned(),
            source_kind: CapabilitySourceKind::Uia,
            verified_live: true,
            sort_order: i32::try_from(idx).unwrap_or(i32::MAX),
        });
    }

    nodes
}

fn classify_node_kind(el: &UiaRawElement) -> NodeKind {
    let role = el.role.trim().to_ascii_lowercase();
    match role.as_str() {
        "tab" | "tabitem" | "ribbon_tab" => NodeKind::RibbonTab,
        "toolbar" => NodeKind::Toolbar,
        "menu" | "menubar" => NodeKind::Menu,
        "group" | "pane" | "panel" => NodeKind::Group,
        "sub_option" => NodeKind::SubOption,
        _ if el.depth >= 3 => NodeKind::SubOption,
        _ if el.depth == 2 => NodeKind::Option,
        "menuitem" | "splitbutton" | "checkbox" | "radiobutton" | "combobox" | "option" => {
            NodeKind::Option
        }
        _ => NodeKind::Command,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct SequenceMockFetcher {
        calls: Mutex<Vec<u32>>,
        scripted: Mutex<Vec<UiaSnapshot>>,
    }

    impl SequenceMockFetcher {
        fn new(responses: Vec<UiaSnapshot>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                scripted: Mutex::new(responses),
            }
        }

        fn recorded_budgets(&self) -> Vec<u32> {
            self.calls.lock().expect("lock calls").clone()
        }
    }

    impl UiaTreeFetcherPort for SequenceMockFetcher {
        fn fetch_window_state(&self, _hwnd: u64, max_elements: u32) -> HoneyResult<UiaSnapshot> {
            self.calls.lock().expect("lock calls").push(max_elements);
            let mut guard = self.scripted.lock().expect("lock scripted");
            if guard.len() > 1 {
                Ok(guard.remove(0))
            } else if let Some(last) = guard.first() {
                Ok(last.clone())
            } else {
                Err(HoneyError::Internal("no scripted UIA response".to_owned()))
            }
        }
    }

    fn sample_hierarchy() -> Vec<UiaRawElement> {
        vec![
            UiaRawElement {
                id: "tab-home".to_owned(),
                parent_id: None,
                role: "TabItem".to_owned(),
                name: "Home".to_owned(),
                automation_id: Some("TabHome".to_owned()),
                uia_path: Some("Ribbon/Home".to_owned()),
                shortcut: None,
                description: Some("Home ribbon tab".to_owned()),
                depth: 0,
            },
            UiaRawElement {
                id: "grp-draw".to_owned(),
                parent_id: Some("tab-home".to_owned()),
                role: "Group".to_owned(),
                name: "Draw".to_owned(),
                automation_id: Some("PanelDraw".to_owned()),
                uia_path: Some("Ribbon/Home/Draw".to_owned()),
                shortcut: None,
                description: None,
                depth: 1,
            },
            UiaRawElement {
                id: "opt-pline".to_owned(),
                parent_id: Some("grp-draw".to_owned()),
                role: "SplitButton".to_owned(),
                name: "Polyline".to_owned(),
                automation_id: Some("ID_Pline".to_owned()),
                uia_path: Some("Ribbon/Home/Draw/Polyline".to_owned()),
                shortcut: Some("PLINE".to_owned()),
                description: Some("Creates a 2D polyline".to_owned()),
                depth: 2,
            },
            UiaRawElement {
                id: "sub-arc".to_owned(),
                parent_id: Some("opt-pline".to_owned()),
                role: "MenuItem".to_owned(),
                name: "Arc Segment".to_owned(),
                automation_id: Some("ID_PlineArc".to_owned()),
                uia_path: Some("Ribbon/Home/Draw/Polyline/Arc".to_owned()),
                shortcut: Some("A".to_owned()),
                description: Some("Switch polyline mode to arc".to_owned()),
                depth: 3,
            },
        ]
    }

    #[test]
    fn escalates_budget_from_250_to_750_on_truncation_and_completes_cleanly() {
        let truncated_250 = UiaSnapshot {
            elements_complete: Some(false),
            degraded: false,
            degraded_reason: None,
            truncated: Some(true),
            truncation_reason: Some("budget 250 reached".to_owned()),
            elements: sample_hierarchy()[..2].to_vec(),
        };
        let complete_750 = UiaSnapshot {
            elements_complete: Some(true),
            degraded: false,
            degraded_reason: None,
            truncated: Some(false),
            truncation_reason: None,
            elements: sample_hierarchy(),
        };

        let fetcher = SequenceMockFetcher::new(vec![truncated_250, complete_750]);
        let res = crawl_window_capabilities(&fetcher, 0x1234).expect("crawl");

        assert_eq!(fetcher.recorded_budgets(), vec![250, 750]);
        assert_eq!(res.status, CrawlStatus::Complete);
        assert_eq!(res.attempts, 2);
        assert_eq!(res.final_max_elements, 750);
        assert!(res.reason.is_none());
        assert_eq!(res.nodes.len(), 4);
        assert_eq!(res.nodes[0].node_kind, NodeKind::RibbonTab);
        assert_eq!(res.nodes[1].node_kind, NodeKind::Group);
        assert_eq!(res.nodes[2].node_kind, NodeKind::Option);
        assert_eq!(res.nodes[3].node_kind, NodeKind::SubOption);
        assert!(res.nodes.iter().all(|n| n.verified_live));
    }

    #[test]
    fn degraded_or_persistently_incomplete_snapshot_never_marks_complete() {
        let degraded = UiaSnapshot {
            elements_complete: Some(false),
            degraded: true,
            degraded_reason: Some("UIA timeout on background pane".to_owned()),
            truncated: Some(true),
            truncation_reason: Some("subtree depth cutoff".to_owned()),
            elements: sample_hierarchy()[..1].to_vec(),
        };

        let fetcher = SequenceMockFetcher::new(vec![degraded]);
        let res = crawl_window_capabilities(&fetcher, 0x9999).expect("crawl degraded");

        assert_eq!(fetcher.recorded_budgets(), vec![250, 750, 2000]);
        assert_eq!(res.status, CrawlStatus::Incomplete);
        assert_eq!(res.attempts, 3);
        assert_eq!(res.final_max_elements, 2000);
        let reason = res.reason.expect("incomplete reason");
        assert!(reason.contains("degraded") && reason.contains("2000"));
        assert_eq!(res.nodes.len(), 1);
    }
}
