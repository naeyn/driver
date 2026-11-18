//! The personal plugin library: `<appdata>/library/plugins/<name>/`, shared by every
//! project of this user. All operations are user-only RPCs (`plugin.library.*`); no
//! gateway tool reaches the library, and the working agreement denies agents the
//! library folder.
//!
//! `<appdata>/library/index.json` records, per plugin, the fingerprint and time of the
//! last promote. A project copy is behind ("library copy is newer") when the
//! fingerprints differ and the library copy was saved after the project copy's newest
//! file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use driver_proto::{LibraryLink, LibraryPlugin, PluginInfo, Timestamp};
use serde::{Deserialize, Serialize};

use super::{ignored, parse_manifest, plugin_dir, snapshot, valid_name, MANIFEST};
use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::project;
use crate::util;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Entry {
    fingerprint: String,
    updated: Timestamp,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Index {
    #[serde(default)]
    plugins: BTreeMap<String, Entry>,
}

fn index_file(app: &App) -> PathBuf {
    app.paths
        .library_dir()
        .parent()
        .map(|d| d.join("index.json"))
        .unwrap_or_else(|| app.paths.root.join("library-index.json"))
}

fn load_index(app: &App) -> Index {
    std::fs::read_to_string(index_file(app))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_index(app: &App, i: &Index) -> CoreResult<()> {
    project::write_atomic(&index_file(app), &serde_json::to_string_pretty(i)?)
}

fn lib_dir(app: &App, name: &str) -> PathBuf {
    app.paths.library_dir().join(name)
}

fn check_name(name: &str) -> CoreResult<()> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(CoreError::invalid_params(format!(
            "invalid plugin name {name:?}"
        )))
    }
}

/// Copy a plugin folder (without dependencies, caches and logs).
pub fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let name = e.file_name();
        if ignored(&name.to_string_lossy()) {
            continue;
        }
        let ft = e.file_type()?;
        let dest = to.join(&name);
        if ft.is_dir() {
            copy_dir(&e.path(), &dest)?;
        } else if ft.is_file() {
            std::fs::copy(e.path(), &dest)?;
        }
    }
    Ok(())
}

/// Move a folder: rename, else copy and delete.
pub fn move_dir(from: &Path, to: &Path) -> CoreResult<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    copy_all(from, to)?;
    std::fs::remove_dir_all(from)?;
    Ok(())
}

/// Copy everything (for moves).
fn copy_all(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let dest = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_all(&e.path(), &dest)?;
        } else {
            std::fs::copy(e.path(), &dest)?;
        }
    }
    Ok(())
}

fn system_time_of(ts: &str) -> Option<SystemTime> {
    util::parse_ts(ts).map(SystemTime::from)
}

/// How a project plugin relates to the library (`None`: not in the library).
pub fn link(app: &App, info: &PluginInfo, newest: Option<SystemTime>) -> Option<LibraryLink> {
    let idx = load_index(app);
    let e = idx.plugins.get(&info.name)?;
    if !lib_dir(app, &info.name).is_dir() {
        return None;
    }
    Some(LibraryLink {
        in_library: true,
        newer: is_newer(e, &info.fingerprint, newest),
        library_fingerprint: Some(e.fingerprint.clone()),
        library_updated: Some(e.updated.clone()),
    })
}

fn is_newer(e: &Entry, project_fp: &str, project_newest: Option<SystemTime>) -> bool {
    if e.fingerprint == project_fp {
        return false;
    }
    match (system_time_of(&e.updated), project_newest) {
        (Some(lib), Some(proj)) => lib > proj,
        (Some(_), None) => true,
        _ => false,
    }
}

fn describe(app: &App, name: &str, e: &Entry) -> LibraryPlugin {
    let dir = lib_dir(app, name);
    let snap = snapshot(&dir, None);
    let manifest = std::fs::read_to_string(dir.join(MANIFEST))
        .ok()
        .and_then(|t| parse_manifest(&t, name).ok());
    LibraryPlugin {
        name: name.to_string(),
        description: manifest
            .as_ref()
            .map(|m| m.description.clone())
            .unwrap_or_default(),
        dir: util::slash(&dir),
        manifest,
        fingerprint: snap.fingerprint,
        files: snap.files,
        updated: e.updated.clone(),
        in_project: false,
        newer: false,
    }
}

/// `plugin.library.list`. With a project: `in_project` and `newer` per plugin.
pub fn list(app: &App, p: Option<&ProjectCtx>) -> Vec<LibraryPlugin> {
    let idx = load_index(app);
    let mut out = Vec::new();
    for (name, e) in &idx.plugins {
        if !lib_dir(app, name).is_dir() {
            continue;
        }
        let mut lp = describe(app, name, e);
        if let Some(p) = p {
            if let Some(info) = p.plugins.info(name) {
                lp.in_project = true;
                lp.newer = is_newer(e, &info.fingerprint, p.plugins.newest(name));
            } else if plugin_dir(p, name).is_dir() {
                lp.in_project = true;
            }
        }
        out.push(lp);
    }
    out
}

/// `plugin.library.promote`: copy the project's plugin into the library (replacing an
/// older copy).
pub async fn promote(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str) -> CoreResult<LibraryPlugin> {
    check_name(name)?;
    let src = plugin_dir(p, name);
    let text = std::fs::read_to_string(src.join(MANIFEST))
        .map_err(|_| CoreError::not_found(format!("plugin {name}")))?;
    parse_manifest(&text, name)
        .map_err(|e| CoreError::new(driver_proto::ErrorCode::PluginInvalid, e))?;
    let dest = lib_dir(app, name);
    let staging = app
        .paths
        .library_dir()
        .join(format!(".{name}-{}", util::short_id("tmp")));
    let (s2, st2, d2) = (src.clone(), staging.clone(), dest.clone());
    let snap = tokio::task::spawn_blocking(move || -> CoreResult<super::Snapshot> {
        copy_dir(&s2, &st2)?;
        if d2.exists() {
            std::fs::remove_dir_all(&d2)?;
        }
        std::fs::rename(&st2, &d2)?;
        Ok(snapshot(&d2, None))
    })
    .await
    .map_err(CoreError::from)
    .and_then(|r| r);
    if snap.is_err() && staging.exists() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    let snap = snap?;
    let mut idx = load_index(app);
    let e = Entry {
        fingerprint: snap.fingerprint.clone(),
        updated: util::now(),
    };
    idx.plugins.insert(name.to_string(), e.clone());
    save_index(app, &idx)?;
    tracing::info!(project = %p.id, plugin = name, "plugin promoted to the library");
    if let Some(info) = p.plugins.info(name) {
        super::publish(app, p, &info);
    }
    let mut lp = describe(app, name, &e);
    lp.in_project = true;
    Ok(lp)
}

fn library_entry(app: &App, name: &str) -> CoreResult<Entry> {
    check_name(name)?;
    let idx = load_index(app);
    match idx.plugins.get(name) {
        Some(e) if lib_dir(app, name).is_dir() => Ok(e.clone()),
        _ => Err(CoreError::not_found(format!("library plugin {name}"))),
    }
}

/// `plugin.library.add`: copy a library plugin into the project. It is pending until
/// the user activates it there.
pub async fn add(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str) -> CoreResult<PluginInfo> {
    library_entry(app, name)?;
    let dest = plugin_dir(p, name);
    if dest.exists() {
        return Err(CoreError::invalid_state(format!(
            "the project already has a plugin {name}; use plugin.library.update"
        )));
    }
    let src = lib_dir(app, name);
    let d2 = dest.clone();
    tokio::task::spawn_blocking(move || copy_dir(&src, &d2)).await??;
    super::refresh(app, p, name).await
}

/// `plugin.library.update`: replace the project's copy with the library's. Files the
/// library copy does not have are deleted (dependencies such as `node_modules` stay).
/// A changed command or capability makes the plugin pending; a code change restarts it.
pub async fn update(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str) -> CoreResult<PluginInfo> {
    library_entry(app, name)?;
    let dest = plugin_dir(p, name);
    if !dest.is_dir() {
        return Err(CoreError::not_found(format!("plugin {name}")));
    }
    let src = lib_dir(app, name);
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let theirs = snapshot(&src, None);
        let ours = snapshot(&dest, None);
        let keep: std::collections::HashSet<&str> =
            theirs.files.iter().map(|f| f.path.as_str()).collect();
        for f in &ours.files {
            if !keep.contains(f.path.as_str()) {
                let _ = std::fs::remove_file(dest.join(&f.path));
            }
        }
        copy_dir(&src, &dest)
    })
    .await??;
    super::refresh(app, p, name).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_needs_a_different_and_later_copy() {
        let e = Entry {
            fingerprint: "a".into(),
            updated: "2026-01-02T00:00:00.000Z".into(),
        };
        let before = system_time_of("2026-01-01T00:00:00.000Z");
        let after = system_time_of("2026-01-03T00:00:00.000Z");
        assert!(!is_newer(&e, "a", before));
        assert!(is_newer(&e, "b", before));
        assert!(!is_newer(&e, "b", after));
    }

    #[test]
    fn copy_skips_dependencies() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src");
        std::fs::create_dir_all(src.join("node_modules/x")).unwrap();
        std::fs::create_dir_all(src.join("ui")).unwrap();
        std::fs::write(src.join("plugin.toml"), "x").unwrap();
        std::fs::write(src.join("ui/a.html"), "y").unwrap();
        std::fs::write(src.join("node_modules/x/i.js"), "z").unwrap();
        let dst = d.path().join("dst");
        copy_dir(&src, &dst).unwrap();
        assert!(dst.join("ui/a.html").is_file());
        assert!(!dst.join("node_modules").exists());
        let moved = d.path().join("moved/here");
        move_dir(&dst, &moved).unwrap();
        assert!(moved.join("plugin.toml").is_file() && !dst.exists());
    }
}
