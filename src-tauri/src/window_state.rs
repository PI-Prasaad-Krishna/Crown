// Crown Browser — Cross-Platform Persistent Window Geometry & Maximized State Manager
// Tracks live restored bounds and maximized state per window without overwriting restored
// dimensions when maximized or minimized, preserves mixed-DPI multi-monitor virtual desktop
// physical coordinates (including negative left/top monitors), and persists normal-window
// state atomically to <app_data_dir>/window_state.json (Incognito never writes).

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const DEFAULT_WINDOW_WIDTH: f64 = 1200.0;
pub const DEFAULT_WINDOW_HEIGHT: f64 = 800.0;
pub const MIN_WINDOW_WIDTH: f64 = 360.0;
pub const MIN_WINDOW_HEIGHT: f64 = 540.0;
pub const MAX_WINDOW_DIM: f64 = 16384.0;
const CASCADE_STEP_PHYS_PX: i32 = 32;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedWindowState {
    /// Logical restored width (independent of display DPI scale).
    pub width: f64,
    /// Logical restored height (independent of display DPI scale).
    pub height: f64,
    /// Physical virtual-desktop X coordinate (supports negative coordinates for left monitors).
    pub x: Option<i32>,
    /// Physical virtual-desktop Y coordinate (supports negative coordinates for top monitors).
    pub y: Option<i32>,
    /// True if the window was maximized when last closed.
    pub maximized: bool,
}

impl Default for SavedWindowState {
    fn default() -> Self {
        Self {
            width: DEFAULT_WINDOW_WIDTH,
            height: DEFAULT_WINDOW_HEIGHT,
            x: None,
            y: None,
            maximized: false,
        }
    }
}

impl SavedWindowState {
    pub fn sanitized(self) -> Self {
        let width = if self.width.is_finite() {
            self.width.clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_DIM)
        } else {
            DEFAULT_WINDOW_WIDTH
        };
        let height = if self.height.is_finite() {
            self.height.clamp(MIN_WINDOW_HEIGHT, MAX_WINDOW_DIM)
        } else {
            DEFAULT_WINDOW_HEIGHT
        };
        let (x, y) = match (self.x, self.y) {
            (Some(px), Some(py)) if px.abs() <= 32768 && py.abs() <= 32768 => (Some(px), Some(py)),
            _ => (None, None),
        };
        Self {
            width,
            height,
            x,
            y,
            maximized: self.maximized,
        }
    }
}

/// Virtual-desktop monitor rectangle in physical screen pixels plus display DPI scale factor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhysicalMonitorRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale_factor: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LaunchWindowGeometry {
    pub width: f64,
    pub height: f64,
    /// Validated physical virtual-desktop top-left position (applied via PhysicalPosition).
    pub physical_position: Option<(i32, i32)>,
    pub maximized: bool,
}

struct WindowStateInner {
    saved: SavedWindowState,
    live_windows: HashMap<String, SavedWindowState>,
    // Tracks windows currently in CloseRequested -> Destroyed teardown so late teardown resize
    // events can never re-insert or corrupt saved window_state.json.
    closing_windows: HashSet<String>,
    // Tracks (last_emitted_maximized, monotonic_seq) per window to deduplicate & order resize events.
    maximized_events: HashMap<String, (bool, u64)>,
}

pub struct WindowStateManager {
    state_path: PathBuf,
    inner: Mutex<WindowStateInner>,
}

impl WindowStateManager {
    pub fn new(app_data_dir: &Path) -> Self {
        let state_path = app_data_dir.join("window_state.json");
        let saved = load_state_from_disk(&state_path).unwrap_or_default();
        Self {
            state_path,
            inner: Mutex::new(WindowStateInner {
                saved,
                live_windows: HashMap::new(),
                closing_windows: HashSet::new(),
                maximized_events: HashMap::new(),
            }),
        }
    }

    /// Registers a newly created window's initial geometry before showing/maximizing.
    /// `initial_maximized_emitted` starts at `false` matching the newly built hidden window so
    /// a subsequent `window.maximize()` cleanly transitions `false -> true` with monotonic `seq`.
    pub fn register_window(&self, win_label: &str, geom: &LaunchWindowGeometry) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.closing_windows.remove(win_label);
        g.live_windows.insert(
            win_label.to_string(),
            SavedWindowState {
                width: geom.width,
                height: geom.height,
                x: geom.physical_position.map(|p| p.0),
                y: geom.physical_position.map(|p| p.1),
                maximized: geom.maximized,
            }
            .sanitized(),
        );
        g.maximized_events
            .insert(win_label.to_string(), (false, 0));
    }

    /// Updates live geometry on Resized / Moved events for registered, non-closing windows.
    /// - Unregistered / closing / minimized windows are completely ignored.
    /// - Maximized windows flip `maximized = true` while preserving their last restored bounds.
    /// - Returns `Some((maximized, seq))` ONLY when maximized state actually changed.
    pub fn record_window_event(
        &self,
        win_label: &str,
        is_minimized: bool,
        is_maximized: bool,
        physical_pos: Option<(i32, i32)>,
        logical_size: Option<(f64, f64)>,
    ) -> Option<(bool, u64)> {
        if is_minimized {
            return None;
        }
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if g.closing_windows.contains(win_label) {
            return None;
        }
        let entry = g.live_windows.get_mut(win_label)?;

        entry.maximized = is_maximized;
        if !is_maximized {
            if let Some((w, h)) = logical_size {
                if w.is_finite() && h.is_finite() && w >= MIN_WINDOW_WIDTH && h >= MIN_WINDOW_HEIGHT
                {
                    entry.width = w.clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_DIM);
                    entry.height = h.clamp(MIN_WINDOW_HEIGHT, MAX_WINDOW_DIM);
                }
            }
            if let Some((px, py)) = physical_pos {
                if px.abs() <= 32768 && py.abs() <= 32768 {
                    entry.x = Some(px);
                    entry.y = Some(py);
                }
            }
        }

        let prev = g.maximized_events.get(win_label).copied();
        match prev {
            Some((last_max, _seq)) if last_max == is_maximized => None,
            Some((_, seq)) => {
                let next_seq = seq.saturating_add(1);
                g.maximized_events
                    .insert(win_label.to_string(), (is_maximized, next_seq));
                Some((is_maximized, next_seq))
            }
            None => {
                g.maximized_events
                    .insert(win_label.to_string(), (is_maximized, 1));
                Some((is_maximized, 1))
            }
        }
    }

    /// Persists normal (non-Incognito) window state once on close and marks the window as closing
    /// so teardown Resized/Moved events between `CloseRequested` and `Destroyed` cannot corrupt state.
    pub fn persist_on_close(&self, win_label: &str, is_incognito: bool, is_destroyed: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.maximized_events.remove(win_label);
        if is_destroyed {
            g.closing_windows.remove(win_label);
        } else {
            g.closing_windows.insert(win_label.to_string());
        }
        if let Some(removed) = g.live_windows.remove(win_label) {
            if !is_incognito {
                let clean = removed.sanitized();
                g.saved = clean.clone();
                // Serialized under mutex to prevent concurrent rename races across multiple closing windows.
                let _ = save_state_to_disk(&self.state_path, &clean);
            }
        }
    }

    /// Persists the current normal window state without removing it (e.g. before auto-update install).
    pub fn persist_current_normal(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let snapshot = g
            .live_windows
            .get("main")
            .cloned()
            .or_else(|| {
                g.live_windows
                    .iter()
                    .find(|(k, _)| !k.starts_with("incognito-"))
                    .map(|(_, v)| v.clone())
            });
        if let Some(st) = snapshot {
            let clean = st.sanitized();
            g.saved = clean.clone();
            let _ = save_state_to_disk(&self.state_path, &clean);
        }
    }

    /// Resolves launch geometry for `main`, `New window`, or `New Incognito window`.
    /// Inherits the calling/active normal window's live state (falling back to persisted disk state),
    /// clamps safely onto currently attached physical monitors, and optionally cascades restored windows.
    pub fn resolve_launch_geometry(
        &self,
        caller_window_label: Option<&str>,
        monitors: &[PhysicalMonitorRect],
        explicit_phys_pos: Option<(i32, i32)>,
        cascade_if_restored: bool,
    ) -> LaunchWindowGeometry {
        let base = {
            let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let from_caller = caller_window_label
                .filter(|lbl| !lbl.starts_with("incognito-"))
                .and_then(|lbl| g.live_windows.get(lbl).cloned());
            let from_main = g.live_windows.get("main").cloned();
            let from_any_normal = g
                .live_windows
                .iter()
                .find(|(k, _)| !k.starts_with("incognito-"))
                .map(|(_, v)| v.clone());
            from_caller
                .or(from_main)
                .or(from_any_normal)
                .unwrap_or_else(|| g.saved.clone())
                .sanitized()
        };

        clamp_geometry_to_monitors(&base, monitors, explicit_phys_pos, cascade_if_restored)
    }

    pub fn saved_snapshot(&self) -> SavedWindowState {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .saved
            .clone()
    }
}

/// Pure, testable geometry clamping helper working in physical virtual-desktop coordinates
/// so mixed-DPI multi-monitor setups and negative left/top monitors never drift or get clipped.
pub fn clamp_geometry_to_monitors(
    base: &SavedWindowState,
    monitors: &[PhysicalMonitorRect],
    explicit_phys_pos: Option<(i32, i32)>,
    cascade_if_restored: bool,
) -> LaunchWindowGeometry {
    let clean = base.clone().sanitized();
    let mut width = clean.width;
    let mut height = clean.height;
    let mut maximized = clean.maximized;

    // Explicit tear-off coordinates always open as a restored window near the drop location.
    if let Some((ex, ey)) = explicit_phys_pos {
        maximized = false;
        if monitors.is_empty() {
            return LaunchWindowGeometry {
                width,
                height,
                physical_position: Some((ex.clamp(-32768, 32768), ey.clamp(-32768, 32768))),
                maximized,
            };
        }
        let target = monitors
            .iter()
            .copied()
            .find(|m| ex >= m.x && ex < m.x + m.width && ey >= m.y && ey < m.y + m.height)
            .unwrap_or(monitors[0]);
        let scale = target.scale_factor.max(0.5);
        let mon_log_w = (target.width as f64) / scale;
        let mon_log_h = (target.height as f64) / scale;
        width = width.min(mon_log_w.max(MIN_WINDOW_WIDTH));
        height = height.min(mon_log_h.max(MIN_WINDOW_HEIGHT));
        let phys_w = (width * scale).round() as i32;
        let phys_h = (height * scale).round() as i32;
        let cx = ex.clamp(target.x, (target.x + target.width - phys_w).max(target.x));
        let cy = ey.clamp(target.y, (target.y + target.height - phys_h).max(target.y));
        return LaunchWindowGeometry {
            width,
            height,
            physical_position: Some((cx, cy)),
            maximized,
        };
    }

    let candidate_pos = match (clean.x, clean.y) {
        (Some(px), Some(py)) => {
            if cascade_if_restored && !maximized {
                Some((
                    px.saturating_add(CASCADE_STEP_PHYS_PX),
                    py.saturating_add(CASCADE_STEP_PHYS_PX),
                ))
            } else {
                Some((px, py))
            }
        }
        _ => None,
    };

    if monitors.is_empty() {
        return LaunchWindowGeometry {
            width,
            height,
            physical_position: candidate_pos,
            maximized,
        };
    }

    // Check if the candidate window titlebar region (top ~40 logical px, >= 120 logical px wide)
    // intersects any attached monitor in physical virtual-desktop space.
    let matched_monitor = candidate_pos.and_then(|(px, py)| {
        monitors.iter().copied().find(|m| {
            let scale = m.scale_factor.max(0.5);
            let phys_w = (width * scale).round() as i32;
            let min_vis_w = (120.0 * scale).round() as i32;
            let min_tb_h = (40.0 * scale).round() as i32;
            let pad_top = (8.0 * scale).round() as i32;
            let visible_w = (px + phys_w).min(m.x + m.width) - px.max(m.x);
            let titlebar_visible = py >= m.y - pad_top && py <= m.y + m.height - min_tb_h;
            visible_w >= min_vis_w && titlebar_visible
        })
    });

    if let Some(mon) = matched_monitor {
        let scale = mon.scale_factor.max(0.5);
        let mon_log_w = (mon.width as f64) / scale;
        let mon_log_h = (mon.height as f64) / scale;
        width = width.min(mon_log_w.max(MIN_WINDOW_WIDTH));
        height = height.min(mon_log_h.max(MIN_WINDOW_HEIGHT));
        let phys_w = (width * scale).round() as i32;
        let phys_h = (height * scale).round() as i32;
        let (px, py) = candidate_pos.unwrap();
        let clamped_x = px.clamp(mon.x, (mon.x + mon.width - phys_w).max(mon.x));
        let clamped_y = py.clamp(mon.y, (mon.y + mon.height - phys_h).max(mon.y));
        LaunchWindowGeometry {
            width,
            height,
            physical_position: Some((clamped_x, clamped_y)),
            maximized,
        }
    } else {
        // Saved monitor was unplugged or coordinates are off-screen: fit cleanly on primary monitor centered.
        let primary = monitors[0];
        let scale = primary.scale_factor.max(0.5);
        let mon_log_w = (primary.width as f64) / scale;
        let mon_log_h = (primary.height as f64) / scale;
        width = width.min((mon_log_w - 24.0).max(MIN_WINDOW_WIDTH));
        height = height.min((mon_log_h - 24.0).max(MIN_WINDOW_HEIGHT));
        LaunchWindowGeometry {
            width,
            height,
            physical_position: None,
            maximized,
        }
    }
}

fn load_state_from_disk(path: &Path) -> Option<SavedWindowState> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() > 8192 {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: SavedWindowState = serde_json::from_str(&raw).ok()?;
    Some(parsed.sanitized())
}

fn save_state_to_disk(path: &Path, state: &SavedWindowState) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if let Ok(pmeta) = std::fs::symlink_metadata(parent) {
            if pmeta.file_type().is_symlink() || !pmeta.file_type().is_dir() {
                return Err("Refusing to write window_state.json into unsafe parent".to_string());
            }
        } else {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    if std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err("Refusing to overwrite symlink window_state.json".to_string());
    }
    let payload = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;

    let mut rand_bytes = [0u8; 8];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut rand_bytes)
        .map_err(|_| "CSPRNG unavailable".to_string())?;
    let tmp_path = path.with_extension(format!("json.{}.tmp", hex::encode(rand_bytes)));

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp_path).map_err(|e| e.to_string())?;
    f.write_all(payload.as_bytes()).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        e.to_string()
    })?;
    let _ = f.sync_all();
    drop(f);

    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.to_string());
    }
    Ok(())
}
