//! Window placement and the last view, remembered between starts.
//!
//! Kept next to the core's data (`<data dir>/shell-ui.json`, the same directory `--data-dir` /
//! `DRIVER_DATA_DIR` select), so an isolated test run never moves the user's own window. The
//! mock core (screenshots, UI work) neither reads nor writes it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gpui_kit::*;
use serde::{Deserialize, Serialize};

use crate::model::transcript::Visibility;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiState {
    #[serde(default)]
    pub window: Option<SavedBounds>,
    /// A route as `--view` takes it (board, sessions, session:<id>, …).
    #[serde(default)]
    pub view: Option<String>,
    /// How much of the agent's work session transcripts show.
    #[serde(default)]
    pub transcript_visibility: Visibility,
    /// Where the user moved steps in plan graphs: `"{project id}/{card id}"` → step id → x, y.
    /// Steps not listed are laid out by what they wait on.
    #[serde(default)]
    pub plan_positions: BTreeMap<String, BTreeMap<String, [f32; 2]>>,
}

/// Restore bounds in logical pixels, plus whether the window was maximized.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedBounds {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    #[serde(default)]
    pub maximized: bool,
}

/// The remembered state plus where it lives; `path` is `None` when nothing is persisted.
#[derive(Default)]
pub struct UiPrefs {
    path: Option<PathBuf>,
    pub state: UiState,
    saved: UiState,
}

impl Global for UiPrefs {}

impl UiPrefs {
    pub fn load(persist: bool, data_dir: Option<&Path>) -> Self {
        let path = if persist { state_path(data_dir) } else { None };
        let state = path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<UiState>(&s).ok())
            .unwrap_or_default();
        Self { path, saved: state.clone(), state }
    }

    /// Writes the state if it changed since the last write. Failures are ignored: losing the
    /// window position is not worth an error message.
    pub fn flush(&mut self) {
        let Some(path) = self.path.as_deref() else { return };
        if self.state == self.saved {
            return;
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let Ok(json) = serde_json::to_string_pretty(&self.state) else { return };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() && std::fs::rename(&tmp, path).is_ok() {
            self.saved = self.state.clone();
        }
    }

    pub fn remember_bounds(&mut self, wb: WindowBounds) {
        let (b, maximized) = match wb {
            WindowBounds::Windowed(b) => (b, false),
            WindowBounds::Maximized(b) => (b, true),
            // Fullscreen is not restored; keep the windowed size behind it.
            WindowBounds::Fullscreen(b) => (b, false),
        };
        if b.size.width <= px(0.) || b.size.height <= px(0.) {
            return;
        }
        self.state.window = Some(SavedBounds {
            x: f32::from(b.origin.x),
            y: f32::from(b.origin.y),
            w: f32::from(b.size.width),
            h: f32::from(b.size.height),
            maximized,
        });
    }

    /// The bounds to open the main window with: the remembered ones when they are still on a
    /// display (a monitor may have been unplugged since), else `None`.
    pub fn restore_bounds(&self, cx: &App) -> Option<WindowBounds> {
        let s = self.state.window?;
        let b = Bounds::new(point(px(s.x), px(s.y)), size(px(s.w.max(900.)), px(s.h.max(560.))));
        // Visible enough to grab: at least 120 x 40 px of it on some display.
        let visible = cx.displays().iter().any(|d| {
            let i = d.bounds().intersect(&b);
            i.size.width >= px(120.) && i.size.height >= px(40.)
        });
        if !visible {
            return None;
        }
        Some(if s.maximized { WindowBounds::Maximized(b) } else { WindowBounds::Windowed(b) })
    }
}

fn state_path(data_dir: Option<&Path>) -> Option<PathBuf> {
    let root = data_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os(driver_proto::transport::DATA_DIR_ENV).filter(|d| !d.is_empty()).map(PathBuf::from))
        .or_else(|| dirs::data_local_dir().map(|d| d.join("agentic-driver")))?;
    Some(root.join("shell-ui.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui_kit::*` brings GPUI's own `test` attribute into scope; use the standard one.
    use std::prelude::v1::test;

    #[test]
    fn state_round_trips_and_tolerates_missing_fields() {
        let dir = std::env::temp_dir().join(format!("driver-shell-ui-{}", std::process::id()));
        let mut p = UiPrefs::load(true, Some(&dir));
        assert_eq!(p.state, UiState::default());
        p.remember_bounds(WindowBounds::Maximized(Bounds::new(point(px(10.), px(20.)), size(px(1000.), px(700.)))));
        p.state.view = Some("sessions".into());
        p.state.plan_positions.insert("p-1/c-111".into(), BTreeMap::from([("c-107".to_string(), [32., 120.])]));
        p.flush();
        let q = UiPrefs::load(true, Some(&dir));
        assert_eq!(q.state, p.state);
        assert!(q.state.window.unwrap().maximized);
        assert_eq!(q.state.plan_positions["p-1/c-111"]["c-107"], [32., 120.]);
        let partial: UiState = serde_json::from_str(r#"{"view":"inbox"}"#).unwrap();
        assert_eq!(partial.view.as_deref(), Some("inbox"));
        assert!(partial.window.is_none());
        let _ = std::fs::remove_dir_all(&dir);
        // Not persisted: nothing is read or written.
        let mut off = UiPrefs::load(false, Some(&dir));
        off.state.view = Some("board".into());
        off.flush();
        assert!(!dir.exists());
    }
}
