//! Projects on disk: the registry of known checkouts, `.driver/` creation,
//! `.driver/project.toml`, the commit rule.
//!
//! A project id is derived from the checkout path (`p-` + 12 hex digits of a 64-bit
//! FNV-1a hash of the normalized path), so it is stable on this machine even if the
//! registry is lost. The registry (`<appdata>/projects.toml`) records known
//! checkouts and whether they were open, so `project.list` can show them and the
//! core can reopen them after a restart.

use std::path::{Path, PathBuf};

use driver_proto::{CommitRule, ErrorCode, NotAGitRepoData, ProjectId, ProjectSettings};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};
use crate::review::Git;
use crate::util;

/// `.driver` folder name.
pub const DRIVER_DIR: &str = ".driver";

/// One registry entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub id: ProjectId,
    pub root: String,
    #[serde(default)]
    pub open: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RegistryFile {
    #[serde(default)]
    project: Vec<RegistryEntry>,
}

/// `<appdata>/projects.toml`.
pub struct Registry {
    path: PathBuf,
}

impl Registry {
    pub fn new(path: PathBuf) -> Registry {
        Registry { path }
    }

    pub fn load(&self) -> Vec<RegistryEntry> {
        match std::fs::read_to_string(&self.path) {
            Ok(s) => match toml::from_str::<RegistryFile>(&s) {
                Ok(f) => f.project,
                Err(e) => {
                    tracing::warn!("ignoring unreadable {}: {e}", self.path.display());
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        }
    }

    fn save(&self, entries: Vec<RegistryEntry>) -> CoreResult<()> {
        let text = toml::to_string_pretty(&RegistryFile { project: entries })
            .map_err(|e| CoreError::Other(anyhow::anyhow!("serialize registry: {e}")))?;
        write_atomic(&self.path, &text)
    }

    /// Insert or update an entry.
    pub fn upsert(&self, id: &ProjectId, root: &Path, open: bool) -> CoreResult<()> {
        let mut entries = self.load();
        let root_s = util::slash(root);
        match entries.iter_mut().find(|e| &e.id == id) {
            Some(e) => {
                e.root = root_s;
                e.open = open;
            }
            None => entries.push(RegistryEntry {
                id: id.clone(),
                root: root_s,
                open,
            }),
        }
        self.save(entries)
    }

    pub fn set_open(&self, id: &ProjectId, open: bool) -> CoreResult<()> {
        let mut entries = self.load();
        if let Some(e) = entries.iter_mut().find(|e| &e.id == id) {
            e.open = open;
            self.save(entries)?;
        }
        Ok(())
    }
}

/// Write via a temp file and rename.
pub fn write_atomic(path: &Path, text: &str) -> CoreResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", &util::uuid()[..8]));
    std::fs::write(&tmp, text)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// 64-bit FNV-1a.
pub fn fnv1a(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Stable id for a checkout path.
pub fn project_id_for(root: &Path) -> ProjectId {
    let key = util::path_key(&util::slash(root));
    ProjectId::new(format!(
        "p-{:012x}",
        fnv1a(key.as_bytes()) & 0xffff_ffff_ffff
    ))
}

/// Resolve the folder a client passed to the checkout's top level, or fail with
/// `NotAGitRepo` (data: [`NotAGitRepoData`]).
pub fn resolve_root(path: &str) -> CoreResult<PathBuf> {
    let p = PathBuf::from(path);
    if !p.is_dir() {
        return Err(CoreError::with_data(
            ErrorCode::NotFound,
            format!("folder {path} does not exist"),
            serde_json::to_value(NotAGitRepoData {
                path: path.to_string(),
                can_init: false,
            })
            .unwrap_or_default(),
        ));
    }
    let p = util::canonical(&p);
    match Git::toplevel(&p) {
        Some(top) => Ok(util::canonical(&top)),
        None => Err(CoreError::with_data(
            ErrorCode::NotAGitRepo,
            format!("{} is not inside a git repository", p.display()),
            serde_json::to_value(NotAGitRepoData {
                path: util::slash(&p),
                can_init: true,
            })
            .unwrap_or_default(),
        )),
    }
}

/// `.driver/project.toml`.
pub fn settings_file(root: &Path) -> PathBuf {
    root.join(DRIVER_DIR).join("project.toml")
}

const SETTINGS_HEADER: &str = "# Agentic Driver project settings. Edited by the app (project.update_settings);\n# the agent may not change this file.\n\n";

/// Create `.driver/`, `.driver/board/` and a default `project.toml` when missing.
pub fn ensure_driver_dir(root: &Path) -> CoreResult<()> {
    std::fs::create_dir_all(root.join(DRIVER_DIR).join("board"))?;
    let f = settings_file(root);
    if !f.exists() {
        save_settings(root, &ProjectSettings::default())?;
    }
    Ok(())
}

/// Read `project.toml`; defaults for missing keys; defaults (with a warning) for an
/// unreadable file.
pub fn load_settings(root: &Path) -> ProjectSettings {
    let f = settings_file(root);
    match std::fs::read_to_string(&f) {
        Ok(s) => match toml::from_str::<ProjectSettings>(&s) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("{} is invalid ({e}); using defaults", f.display());
                ProjectSettings::default()
            }
        },
        Err(_) => ProjectSettings::default(),
    }
}

pub fn save_settings(root: &Path, s: &ProjectSettings) -> CoreResult<()> {
    let body = toml::to_string_pretty(s)
        .map_err(|e| CoreError::Other(anyhow::anyhow!("serialize settings: {e}")))?;
    write_atomic(&settings_file(root), &format!("{SETTINGS_HEADER}{body}"))
}

/// Apply the commit rule through `.git/info/exclude` (never `.gitignore`).
pub fn apply_commit_rule(git: &Git, rule: CommitRule) -> CoreResult<bool> {
    git.set_driver_excluded(rule == CommitRule::ExcludeLocally)
}

/// Folder name of a checkout.
pub fn display_name(root: &Path) -> String {
    root.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| util::slash(root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_ids() {
        let a = project_id_for(Path::new("C:/Repos/X"));
        let b = project_id_for(Path::new("C:/Repos/X/"));
        assert_eq!(a, b);
        assert!(a.as_str().starts_with("p-"));
        assert_eq!(a.as_str().len(), 14);
        assert_ne!(a, project_id_for(Path::new("C:/Repos/Y")));
    }

    #[test]
    fn open_requires_git() {
        let d = tempfile::tempdir().unwrap();
        let err = resolve_root(&d.path().to_string_lossy()).unwrap_err();
        assert_eq!(err.code(), Some(ErrorCode::NotAGitRepo));
        let data: NotAGitRepoData = serde_json::from_value(err.to_rpc().data.unwrap()).unwrap();
        assert!(data.can_init);
        Git::init_repo(d.path()).unwrap();
        let sub = d.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let root = resolve_root(&sub.to_string_lossy()).unwrap();
        assert_eq!(
            util::path_key(&util::slash(&root)),
            util::path_key(&util::slash(&util::canonical(d.path())))
        );
        ensure_driver_dir(&root).unwrap();
        assert!(root.join(".driver/board").is_dir());
        let s = load_settings(&root);
        assert_eq!(s, ProjectSettings::default());

        let git = Git::open(&root).unwrap();
        assert!(apply_commit_rule(&git, CommitRule::ExcludeLocally).unwrap());
        assert!(git.is_driver_excluded());
        assert!(apply_commit_rule(&git, CommitRule::Commit).unwrap());
        assert!(!git.is_driver_excluded());
        assert!(!apply_commit_rule(&git, CommitRule::Commit).unwrap());
    }

    #[test]
    fn registry_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let r = Registry::new(d.path().join("projects.toml"));
        let id = ProjectId::new("p-1");
        r.upsert(&id, Path::new("C:/x"), true).unwrap();
        r.set_open(&id, false).unwrap();
        let e = r.load();
        assert_eq!(e.len(), 1);
        assert!(!e[0].open);
    }
}
