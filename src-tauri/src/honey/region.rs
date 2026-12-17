use crate::honey::cua_gateway::CropRegion;
use crate::honey::error::{HoneyError, HoneyResult};

/// Physical screen bounding box in Virtual Desktop pixel coordinates (`SPEC-M2` 3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ScreenRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl ScreenRect {
    pub fn is_valid(&self) -> bool {
        self.width > 0 && self.height > 0
    }

    pub fn right(&self) -> i32 {
        self.x
            .saturating_add(i32::try_from(self.width).unwrap_or(i32::MAX))
    }

    pub fn bottom(&self) -> i32 {
        self.y
            .saturating_add(i32::try_from(self.height).unwrap_or(i32::MAX))
    }

    /// Half-open containment `[x, x + width) x [y, y + height)`.
    pub fn contains_point(&self, px: i32, py: i32) -> bool {
        self.is_valid() && px >= self.x && py >= self.y && px < self.right() && py < self.bottom()
    }

    pub fn center(&self) -> (i32, i32) {
        let half_w = i32::try_from(self.width / 2).unwrap_or(0);
        let half_h = i32::try_from(self.height / 2).unwrap_or(0);
        (self.x.saturating_add(half_w), self.y.saturating_add(half_h))
    }

    /// Returns `true` when `inner` is non-empty and its click center lies inside `self`.
    pub fn contains_rect_center(&self, inner: &ScreenRect) -> bool {
        if !inner.is_valid() {
            return false;
        }
        let (cx, cy) = inner.center();
        self.contains_point(cx, cy)
    }

    pub fn intersect(&self, other: &ScreenRect) -> Option<ScreenRect> {
        if !self.is_valid() || !other.is_valid() {
            return None;
        }
        let ix1 = self.x.max(other.x);
        let iy1 = self.y.max(other.y);
        let ix2 = self.right().min(other.right());
        let iy2 = self.bottom().min(other.bottom());
        if ix2 <= ix1 || iy2 <= iy1 {
            return None;
        }
        let width = u32::try_from(ix2 - ix1).ok()?;
        let height = u32::try_from(iy2 - iy1).ok()?;
        Some(ScreenRect {
            x: ix1,
            y: iy1,
            width,
            height,
        })
    }

    /// Computes relative offset from `window_bounds` top-left for move re-anchoring.
    pub fn compute_relative_to(&self, window_bounds: &ScreenRect) -> HoneyResult<ScreenRect> {
        if !self.is_valid() || !window_bounds.is_valid() {
            return Err(HoneyError::InvalidInput(
                "screen rectangles must have positive dimensions".to_owned(),
            ));
        }
        Ok(ScreenRect {
            x: self.x.saturating_sub(window_bounds.x),
            y: self.y.saturating_sub(window_bounds.y),
            width: self.width,
            height: self.height,
        })
    }

    /// Recomputes absolute screen coordinates from a `relative_rect` and updated `window_bounds`.
    pub fn reanchor_from_relative(&self, window_bounds: &ScreenRect) -> ScreenRect {
        ScreenRect {
            x: window_bounds.x.saturating_add(self.x),
            y: window_bounds.y.saturating_add(self.y),
            width: self.width,
            height: self.height,
        }
    }

    /// Translates Per-Monitor DPI CSS/logical overlay coordinates into virtual desktop physical pixels.
    pub fn logical_to_physical(
        logical_x: f64,
        logical_y: f64,
        logical_w: f64,
        logical_h: f64,
        origin_physical_x: i32,
        origin_physical_y: i32,
        dpi_scale: f64,
    ) -> HoneyResult<ScreenRect> {
        if !logical_x.is_finite()
            || !logical_y.is_finite()
            || !logical_w.is_finite()
            || !logical_h.is_finite()
            || !dpi_scale.is_finite()
            || dpi_scale <= 0.0
        {
            return Err(HoneyError::InvalidInput(
                "logical selection coordinates and dpi_scale must be finite positive numbers"
                    .to_owned(),
            ));
        }
        if logical_w <= 0.0 || logical_h <= 0.0 {
            return Err(HoneyError::InvalidInput(
                "selection width and height must be positive".to_owned(),
            ));
        }

        let px_x = origin_physical_x.saturating_add((logical_x * dpi_scale).round() as i32);
        let px_y = origin_physical_y.saturating_add((logical_y * dpi_scale).round() as i32);
        let px_w = (logical_w * dpi_scale).round().max(1.0) as u32;
        let px_h = (logical_h * dpi_scale).round().max(1.0) as u32;

        Ok(ScreenRect {
            x: px_x,
            y: px_y,
            width: px_w,
            height: px_h,
        })
    }

    pub fn to_crop_region(self) -> CropRegion {
        CropRegion {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

/// Raw CSS/logical viewport selection bounds submitted by the Region Picker overlay before
/// Rust converts them into physical desktop coordinates using the picker origin & DPI scale.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LogicalSelectionRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub origin_physical_x: Option<i32>,
    pub origin_physical_y: Option<i32>,
    pub dpi_scale: Option<f64>,
}

impl LogicalSelectionRect {
    /// Converts this logical selection into physical screen coordinates, using fallback
    /// origin/DPI values resolved by Rust when the caller omitted them.
    pub fn to_physical(
        &self,
        fallback_origin_x: i32,
        fallback_origin_y: i32,
        fallback_dpi_scale: f64,
    ) -> HoneyResult<ScreenRect> {
        ScreenRect::logical_to_physical(
            self.x,
            self.y,
            self.width,
            self.height,
            self.origin_physical_x.unwrap_or(fallback_origin_x),
            self.origin_physical_y.unwrap_or(fallback_origin_y),
            self.dpi_scale.unwrap_or(fallback_dpi_scale),
        )
    }
}

/// Active hardware-enforced window region lock bound to an external HWND and PID (`SPEC-M2` 3.1).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ActiveRegionLock {
    pub lock_id: String,
    pub target_hwnd: u64,
    pub target_pid: u32,
    pub process_name: String,
    pub window_title: String,
    pub allowed_rect: ScreenRect,
    pub relative_rect: ScreenRect,
    pub dpi_scale: f64,
    pub locked_at: String,
    #[serde(default)]
    pub snapshot_file_path: Option<String>,
}

/// Live window metadata returned by [`WindowInspectorPort`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WindowSnapshot {
    pub hwnd: u64,
    pub pid: u32,
    pub process_name: String,
    pub window_title: String,
    pub bounds: ScreenRect,
    pub minimized: bool,
    pub dpi_scale: f64,
}

/// Clickable UIA element summary constrained inside an [`ActiveRegionLock`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct UiaElementSummary {
    pub element_token: String,
    pub name: String,
    pub role: String,
    pub automation_id: Option<String>,
    pub bounds: ScreenRect,
    pub clickable: bool,
}

/// Focused UIA/Win32 control geometry returned by [`WindowInspectorPort`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FocusedElementInfo {
    pub hwnd: u64,
    pub bounds: ScreenRect,
}

/// Port decoupling live HWND/bounds/PID inspection from Win32 FFI for deterministic unit testing.
pub trait WindowInspectorPort: Send + Sync {
    fn inspect_window(&self, hwnd: u64) -> HoneyResult<Option<WindowSnapshot>>;

    fn focused_element(&self) -> HoneyResult<Option<FocusedElementInfo>> {
        Ok(None)
    }

    fn find_matching_windows(
        &self,
        _process_name: &str,
        _title_hint: &str,
    ) -> HoneyResult<Vec<WindowSnapshot>> {
        Ok(Vec::new())
    }

    fn list_visible_windows(&self) -> HoneyResult<Vec<WindowSnapshot>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_contains_half_open_bounds_and_intersections_cleanly() {
        let allowed = ScreenRect {
            x: 100,
            y: 100,
            width: 300,
            height: 200,
        };
        assert!(allowed.contains_point(100, 100));
        assert!(allowed.contains_point(200, 180));
        assert!(allowed.contains_point(399, 299));
        assert!(!allowed.contains_point(99, 150));
        assert!(!allowed.contains_point(400, 150));
        assert!(!allowed.contains_point(401, 150));
        assert!(!allowed.contains_point(200, 300));

        let inner = ScreenRect {
            x: 190,
            y: 170,
            width: 20,
            height: 20,
        };
        assert!(allowed.contains_rect_center(&inner));

        let outside = ScreenRect {
            x: 410,
            y: 170,
            width: 40,
            height: 20,
        };
        assert!(!allowed.contains_rect_center(&outside));
    }

    #[test]
    fn logical_to_physical_preserves_sub_2px_accuracy_at_125_and_150_dpi() {
        let px_125 = ScreenRect::logical_to_physical(100.0, 80.0, 240.0, 160.0, 0, 0, 1.25)
            .expect("125% DPI");
        assert_eq!(
            px_125,
            ScreenRect {
                x: 125,
                y: 100,
                width: 300,
                height: 200,
            }
        );

        let px_150 = ScreenRect::logical_to_physical(101.0, 67.0, 200.0, 120.0, -1920, 0, 1.5)
            .expect("150% DPI multi-monitor");
        assert_eq!(px_150.x, -1920 + 152);
        assert_eq!(px_150.y, 101);
        assert_eq!(px_150.width, 300);
        assert_eq!(px_150.height, 180);
    }

    #[test]
    fn active_region_lock_snapshot_field_is_backward_compatible() {
        let legacy_json = r#"{
            "lockId": "lock-legacy",
            "targetHwnd": 123,
            "targetPid": 456,
            "processName": "acad.exe",
            "windowTitle": "Drawing1",
            "allowedRect": { "x": 10, "y": 20, "width": 300, "height": 200 },
            "relativeRect": { "x": 5, "y": 5, "width": 300, "height": 200 },
            "dpiScale": 1.25,
            "lockedAt": "1700000000000"
        }"#;
        let legacy: ActiveRegionLock =
            serde_json::from_str(legacy_json).expect("legacy ActiveRegionLock without snapshot");
        assert_eq!(legacy.snapshot_file_path, None);

        let with_snap = ActiveRegionLock {
            snapshot_file_path: Some("captures/lock-1.png".to_owned()),
            ..legacy
        };
        let roundtrip: ActiveRegionLock =
            serde_json::from_str(&serde_json::to_string(&with_snap).expect("serialize"))
                .expect("deserialize");
        assert_eq!(
            roundtrip.snapshot_file_path.as_deref(),
            Some("captures/lock-1.png")
        );
    }
}
