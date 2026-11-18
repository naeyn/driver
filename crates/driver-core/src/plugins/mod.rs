//! Project plugins: `.driver/plugins/<name>/` folders with a `plugin.toml` and a
//! stdio MCP server (spec "Plugins"). See `docs/plugins.md` for writing one.
//!
//! Lifecycle, per project (only the user's checkout is watched, never worktrees):
//!
//! * **Detection**: a scan when the project opens, then a polling watcher (every
//!   [`SCAN_EVERY`]); a change counts once two scans agree (debounce). Each folder's
//!   files are hashed into a fingerprint.
//! * **Pending**: a plugin without an approval, or whose server command or
//!   capabilities differ from the approved ones, waits for the user. An inbox item of
//!   kind `plugin_activation` carries the manifest, capabilities, file hashes and,
//!   for a re-approval, the changes.
//! * **Activation** (`plugin.activate`, user only, never a gateway tool) stores the
//!   approval in `<appdata>/projects/<id>/plugin-approvals.toml`, tamper-checked like
//!   the working agreement, and starts the server.
//! * **Active**: the server runs (minimal environment, stderr to
//!   `plugin-logs/<name>.log`, process tree in a job object); its model-visible tools
//!   are in the gateway registry as `plugin.<name>.<tool>`.
//! * **Edits**: a code change restarts the server and sends `panel.reload`; a change of
//!   the command or capabilities stops it and makes it pending again.
//! * **Crashes**: failed (with the stderr tail), restarted with backoff (1, 2, 4 .. 60
//!   s; at most [`MAX_RESTARTS`] in a row).
//! * **Disable / remove**: user only. Servers stop on project close, core exit, disable
//!   and remove.

pub mod library;
pub mod mcp;
pub mod panels;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use driver_proto::methods::{PluginFileParams, PluginFileResult, PluginRef};
use driver_proto::notifications::{
    PanelReload, PanelToolResult, PanelToolResultParams, PluginRemoved, PluginUpdated,
};
use driver_proto::{
    ErrorCode, EventData, InboxKind, PluginCapabilities, PluginFile, PluginInfo, PluginManifest,
    PluginRequest, PluginState, PluginTool,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use crate::app::{hash, App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::gateway::{self, Access, ToolDef, ToolOutput, ToolSource};
use crate::inbox;
use crate::project;
use crate::util;

/// Plugin folders, relative to the project root.
pub const PLUGINS_DIR: &str = ".driver/plugins";
pub const MANIFEST: &str = "plugin.toml";
/// Watcher interval.
pub const SCAN_EVERY: Duration = Duration::from_millis(700);
/// Files hashed per plugin; the rest are ignored (and the plugin is marked).
pub const MAX_FILES: usize = 500;
/// Larger files are fingerprinted by size and time only.
const MAX_HASH_BYTES: u64 = 16 * 1024 * 1024;
/// Crash restarts in a row before the core gives up.
pub const MAX_RESTARTS: u32 = 8;
/// A server that ran this long before crashing starts a new backoff series.
const STABLE_AFTER: Duration = Duration::from_secs(60);

/// Entries that are not part of a plugin (dependencies, caches, logs).
pub fn ignored(name: &str) -> bool {
    matches!(
        name,
        "node_modules" | ".git" | "__pycache__" | ".venv" | "venv" | ".DS_Store" | "Thumbs.db"
    ) || name.ends_with(".log")
        || name.ends_with(".pyc")
}

/// Plugin (folder) name: 1..=64 of lowercase letters, digits, `-`, `_`, starting with a
/// letter or digit.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && n
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

// ---------------------------------------------------------------------------
// folder snapshots

/// The files of a plugin folder.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub files: Vec<PluginFile>,
    pub fingerprint: String,
    /// Newest modification time of a file.
    pub newest: Option<SystemTime>,
    /// More than [`MAX_FILES`] files.
    pub truncated: bool,
}

type HashCache = Mutex<HashMap<PathBuf, (u64, Option<SystemTime>, String)>>;

/// Hash every (non-ignored) file under `dir`.
pub fn snapshot(dir: &Path, cache: Option<&HashCache>) -> Snapshot {
    let mut files = Vec::new();
    let mut newest: Option<SystemTime> = None;
    let mut truncated = false;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if ignored(&name) {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            let path = e.path();
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            if !ft.is_file() {
                continue; // symlinks and others
            }
            if files.len() >= MAX_FILES {
                truncated = true;
                continue;
            }
            let Ok(meta) = e.metadata() else { continue };
            let mtime = meta.modified().ok();
            if let Some(m) = mtime {
                newest = Some(newest.map_or(m, |n: SystemTime| n.max(m)));
            }
            let size = meta.len();
            let cached = cache.and_then(|c| {
                c.lock()
                    .unwrap()
                    .get(&path)
                    .filter(|(s, t, _)| *s == size && *t == mtime)
                    .map(|(_, _, h)| h.clone())
            });
            let h = match cached {
                Some(h) => h,
                None => {
                    let h = if size > MAX_HASH_BYTES {
                        format!("big-{size}-{:?}", mtime)
                    } else {
                        match std::fs::read(&path) {
                            Ok(b) => format!("{:016x}", project::fnv1a(&b)),
                            Err(_) => continue,
                        }
                    };
                    if let Some(c) = cache {
                        c.lock().unwrap().insert(path.clone(), (size, mtime, h.clone()));
                    }
                    h
                }
            };
            let rel = util::relative_to(&util::slash(&path), &util::slash(dir)).unwrap_or(name);
            files.push(PluginFile {
                path: rel,
                hash: h,
                size,
            });
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut all = String::new();
    for f in &files {
        all.push_str(&f.path);
        all.push(':');
        all.push_str(&f.hash);
        all.push('\n');
    }
    Snapshot {
        fingerprint: hash(&all),
        files,
        newest,
        truncated,
    }
}

// ---------------------------------------------------------------------------
// manifest

fn safe_domain(d: &str) -> bool {
    !d.is_empty()
        && d.len() <= 253
        && d
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '*' | ':' | '/' | '_'))
}

fn valid_env_name(n: &str) -> bool {
    !n.is_empty()
        && !n.starts_with(|c: char| c.is_ascii_digit())
        && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Parse and check a `plugin.toml` of folder `folder`.
pub fn parse_manifest(text: &str, folder: &str) -> Result<PluginManifest, String> {
    let m: PluginManifest =
        toml::from_str(text).map_err(|e| format!("{MANIFEST}: {}", e.message()))?;
    if m.name != folder {
        return Err(format!(
            "{MANIFEST}: name {:?} must equal the folder name {folder:?}",
            m.name
        ));
    }
    if m.server.command.trim().is_empty() {
        return Err(format!("{MANIFEST}: server.command is empty"));
    }
    let mut ids = BTreeSet::new();
    for p in &m.panels {
        if p.id.trim().is_empty() || !ids.insert(p.id.clone()) {
            return Err(format!("{MANIFEST}: panel ids must be unique and not empty"));
        }
        if !p.uri.starts_with("ui://") {
            return Err(format!(
                "{MANIFEST}: panel {} has uri {:?}; panels are ui:// resources",
                p.id, p.uri
            ));
        }
    }
    if let Some(d) = m.capabilities.network.iter().find(|d| !safe_domain(d)) {
        return Err(format!("{MANIFEST}: invalid network domain {d:?}"));
    }
    if let Some(n) = m.capabilities.env.iter().find(|n| !valid_env_name(n)) {
        return Err(format!("{MANIFEST}: invalid environment variable name {n:?}"));
    }
    Ok(m)
}

// ---------------------------------------------------------------------------
// approvals

/// What the user approved for one plugin.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Approval {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Fingerprint of the folder the user reviewed (information only: code edits do
    /// not need a new approval).
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub approved: String,
    #[serde(default)]
    pub capabilities: PluginCapabilities,
}

fn yes() -> bool {
    true
}

impl Approval {
    pub fn of(m: &PluginManifest, fingerprint: &str) -> Approval {
        Approval {
            command: m.server.command.clone(),
            args: m.server.args.clone(),
            cwd: m.server.cwd.clone(),
            enabled: true,
            fingerprint: fingerprint.to_string(),
            approved: util::now(),
            capabilities: m.capabilities.clone(),
        }
    }
}

fn set_diff(what: &str, old: &[String], new: &[String], out: &mut Vec<String>) {
    let o: BTreeSet<&String> = old.iter().collect();
    let n: BTreeSet<&String> = new.iter().collect();
    for x in n.difference(&o) {
        out.push(format!("{what}: + {x}"));
    }
    for x in o.difference(&n) {
        out.push(format!("{what}: - {x}"));
    }
}

/// What differs between an approval and a manifest (server command and capabilities),
/// one line each. Empty: the approval covers the manifest.
pub fn diff(a: &Approval, m: &PluginManifest) -> Vec<String> {
    let mut out = Vec::new();
    if a.command != m.server.command {
        out.push(format!("command: {:?} -> {:?}", a.command, m.server.command));
    }
    if a.args != m.server.args {
        out.push(format!("args: {:?} -> {:?}", a.args, m.server.args));
    }
    if a.cwd != m.server.cwd {
        out.push(format!("cwd: {:?} -> {:?}", a.cwd, m.server.cwd));
    }
    set_diff("network", &a.capabilities.network, &m.capabilities.network, &mut out);
    set_diff("paths", &a.capabilities.paths, &m.capabilities.paths, &mut out);
    set_diff("env", &a.capabilities.env, &m.capabilities.env, &mut out);
    out
}

/// Every approval of a project.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Approvals {
    #[serde(default)]
    pub plugins: BTreeMap<String, Approval>,
}

const KV_APPROVALS_JSON: &str = "plugin_approvals.json";
const KV_APPROVALS_HASH: &str = "plugin_approvals.hash";

fn render_approvals(a: &Approvals) -> String {
    let body = toml::to_string(a).unwrap_or_default();
    format!("# Plugin approvals of this project. Written by Agentic Driver; edits made here are reverted.\n{body}")
}

/// Write the approvals file and the core's own copy.
pub fn save_approvals(app: &App, p: &ProjectCtx, a: &Approvals) -> CoreResult<()> {
    let text = render_approvals(a);
    let path = app.paths.plugin_approvals(&p.id);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        project::write_atomic(&path, &text)?;
    }
    p.store.kv_set(KV_APPROVALS_JSON, &serde_json::to_string(a)?)?;
    p.store.kv_set(KV_APPROVALS_HASH, &hash(&text))?;
    Ok(())
}

/// The approvals, tamper-checked: a file changed (or written) behind the core's back
/// is replaced by the core's copy, with an inbox notice.
pub fn load_approvals(app: &App, p: &ProjectCtx) -> Approvals {
    let path = app.paths.plugin_approvals(&p.id);
    let file = std::fs::read_to_string(&path).ok();
    let stored: Option<Approvals> = p
        .store
        .kv_get(KV_APPROVALS_JSON)
        .ok()
        .flatten()
        .and_then(|j| serde_json::from_str(&j).ok());
    let stored_hash = p.store.kv_get(KV_APPROVALS_HASH).ok().flatten();
    let (a, tampered) = match (file, stored) {
        (Some(text), Some(a)) => {
            let ok = stored_hash.as_deref() == Some(hash(&text).as_str());
            (a, !ok)
        }
        (None, Some(a)) => {
            let empty = a.plugins.is_empty();
            (a, !empty)
        }
        // A file the core never wrote: not trusted.
        (Some(_), None) => (Approvals::default(), true),
        (None, None) => (Approvals::default(), false),
    };
    if tampered {
        if let Err(e) = save_approvals(app, p, &a) {
            tracing::error!("cannot restore {}: {e}", path.display());
        }
        inbox::notice(
            app,
            p,
            "Plugin approvals restored",
            &format!(
                "{} was changed outside the app; the approvals saved in the app were restored.",
                util::slash(&path)
            ),
        );
    }
    a
}

// ---------------------------------------------------------------------------
// host

struct Slot {
    info: PluginInfo,
    server: Option<Arc<mcp::Server>>,
    /// Bumped by every start and stop; late results of an older run are ignored.
    gen: u64,
    /// Raw tool and resource lists of the server.
    raw_tools: Vec<Value>,
    resources: Vec<Value>,
    started_at: Option<Instant>,
    newest: Option<SystemTime>,
    /// Send `panel.reload` once the restarted server is up.
    reload: bool,
}

impl Slot {
    fn new(info: PluginInfo) -> Slot {
        Slot {
            info,
            server: None,
            gen: 0,
            raw_tools: Vec::new(),
            resources: Vec::new(),
            started_at: None,
            newest: None,
            reload: false,
        }
    }
}

/// The plugins of one open project (in [`ProjectCtx`]).
pub struct Host {
    slots: Mutex<BTreeMap<String, Slot>>,
    /// Serializes lifecycle decisions (scan, user operations, start results).
    op: tokio::sync::Mutex<()>,
    /// Debounce: fingerprint seen by the last scan.
    observed: Mutex<HashMap<String, String>>,
    cache: HashCache,
    stop_tx: watch::Sender<bool>,
    closed: AtomicBool,
}

impl Default for Host {
    fn default() -> Self {
        Host::new()
    }
}

impl Host {
    pub fn new() -> Host {
        Host {
            slots: Mutex::new(BTreeMap::new()),
            op: tokio::sync::Mutex::new(()),
            observed: Mutex::new(HashMap::new()),
            cache: Mutex::new(HashMap::new()),
            stop_tx: watch::channel(false).0,
            closed: AtomicBool::new(false),
        }
    }

    /// The running server of an active plugin.
    pub fn server(&self, name: &str) -> Option<Arc<mcp::Server>> {
        self.slots
            .lock()
            .unwrap()
            .get(name)
            .filter(|s| s.info.state == PluginState::Active)
            .and_then(|s| s.server.clone())
    }

    pub fn info(&self, name: &str) -> Option<PluginInfo> {
        self.slots.lock().unwrap().get(name).map(|s| s.info.clone())
    }

    pub fn infos(&self) -> Vec<PluginInfo> {
        self.slots
            .lock()
            .unwrap()
            .values()
            .map(|s| s.info.clone())
            .collect()
    }

    /// Raw `resources/list` entries of a plugin.
    pub fn resources(&self, name: &str) -> Vec<Value> {
        self.slots
            .lock()
            .unwrap()
            .get(name)
            .map(|s| s.resources.clone())
            .unwrap_or_default()
    }

    fn newest(&self, name: &str) -> Option<SystemTime> {
        self.slots.lock().unwrap().get(name).and_then(|s| s.newest)
    }

    /// Stop every server and the watcher (project close, core exit).
    pub fn stop_all(&self, p: &ProjectCtx) {
        self.closed.store(true, Ordering::SeqCst);
        self.stop_tx.send_replace(true);
        let mut g = self.slots.lock().unwrap();
        for (name, slot) in g.iter_mut() {
            stop_slot(p, name, slot);
        }
    }
}

fn plugin_dir(p: &ProjectCtx, name: &str) -> PathBuf {
    p.root.join(PLUGINS_DIR).join(name)
}

fn log_path(app: &App, p: &ProjectCtx, name: &str) -> PathBuf {
    app.paths.plugin_logs(&p.id).join(format!("{name}.log"))
}

fn source(name: &str) -> ToolSource {
    ToolSource::Plugin(name.to_string())
}

/// Kill the server and take its tools out of the registry. The slot's state is left
/// to the caller.
fn stop_slot(p: &ProjectCtx, name: &str, slot: &mut Slot) {
    slot.gen += 1;
    if let Some(s) = slot.server.take() {
        s.kill();
    }
    p.tools.unregister_source(&source(name));
    slot.info.pid = None;
    slot.started_at = None;
}

fn publish(app: &App, p: &ProjectCtx, info: &PluginInfo) {
    let mut info = info.clone();
    info.library = library::link(app, &info, p.plugins.newest(&info.name));
    app.bus.publish::<PluginUpdated>(Some(&p.id), None, &info);
}

fn record(app: &App, p: &ProjectCtx, name: &str, state: PluginState, detail: Option<String>) {
    app.record(
        p,
        None,
        EventData::PluginChanged {
            name: name.to_string(),
            state,
            detail,
        },
    );
}

/// Set a slot's state, publish and record it.
fn set_state(
    app: &App,
    p: &ProjectCtx,
    name: &str,
    state: PluginState,
    detail: Option<String>,
    f: impl FnOnce(&mut Slot),
) -> Option<PluginInfo> {
    let info = {
        let mut g = p.plugins.slots.lock().unwrap();
        let slot = g.get_mut(name)?;
        let changed = slot.info.state != state;
        slot.info.state = state;
        f(slot);
        slot.info.updated = util::now();
        (slot.info.clone(), changed)
    };
    publish(app, p, &info.0);
    if info.1 || detail.is_some() {
        record(app, p, name, state, detail);
    }
    Some(info.0)
}

/// Start watching: scan now (no debounce), then poll.
pub async fn open(app: &Arc<App>, p: &Arc<ProjectCtx>) {
    scan(app, p, true).await;
    let (wa, wp) = (Arc::downgrade(app), Arc::downgrade(p));
    let mut stop = p.plugins.stop_tx.subscribe();
    let mut shutdown = app.shutdown_rx();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(SCAN_EVERY) => {}
                _ = stop.wait_for(|s| *s) => break,
                _ = shutdown.wait_for(|s| *s) => break,
            }
            let (Some(app), Some(p)) = (wa.upgrade(), wp.upgrade()) else {
                break;
            };
            if p.plugins.closed.load(Ordering::SeqCst) {
                break;
            }
            scan(&app, &p, false).await;
        }
    });
}

/// Folder names under `.driver/plugins/`.
fn folders(root: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(root.join(PLUGINS_DIR)) else {
        return Vec::new();
    };
    let mut v: Vec<String> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| !ignored(n) && !n.starts_with('.'))
        .collect();
    v.sort();
    v
}

/// Look at the folders; act on changes (immediately when `initial`, else once two
/// scans agree).
pub async fn scan(app: &Arc<App>, p: &Arc<ProjectCtx>, initial: bool) {
    let pc = p.clone();
    let snaps: Vec<(String, Snapshot)> = match tokio::task::spawn_blocking(move || {
        folders(&pc.root)
            .into_iter()
            .map(|n| {
                let s = snapshot(&plugin_dir(&pc, &n), Some(&pc.plugins.cache));
                (n, s)
            })
            .collect()
    })
    .await
    {
        Ok(v) => v,
        Err(_) => return,
    };
    let mut names: BTreeSet<String> = snaps.iter().map(|(n, _)| n.clone()).collect();
    names.extend(p.plugins.slots.lock().unwrap().keys().cloned());
    let by_name: HashMap<String, Snapshot> = snaps.into_iter().collect();
    for name in names {
        let snap = by_name.get(&name).cloned();
        let key = snap
            .as_ref()
            .map(|s| s.fingerprint.clone())
            .unwrap_or_else(|| "<gone>".into());
        {
            let mut obs = p.plugins.observed.lock().unwrap();
            let prev = obs.insert(name.clone(), key.clone());
            if !initial && prev.as_deref() != Some(key.as_str()) {
                continue; // still changing
            }
        }
        let acted = p.plugins.info(&name).map(|i| i.fingerprint);
        match (&snap, acted) {
            (None, None) => {
                p.plugins.observed.lock().unwrap().remove(&name);
                continue;
            }
            (Some(s), Some(fp)) if s.fingerprint == fp => continue,
            _ => {}
        }
        let _g = p.plugins.op.lock().await;
        sync_locked(app, p, &name, snap);
    }
}

/// Re-read one plugin folder now (after a user operation).
async fn rescan_one(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str) -> Option<Snapshot> {
    let dir = plugin_dir(p, name);
    let pc = p.clone();
    let snap = tokio::task::spawn_blocking(move || {
        dir.is_dir()
            .then(|| snapshot(&dir, Some(&pc.plugins.cache)))
    })
    .await
    .ok()
    .flatten();
    let _ = app;
    if let Some(s) = &snap {
        p.plugins
            .observed
            .lock()
            .unwrap()
            .insert(name.to_string(), s.fingerprint.clone());
    }
    snap
}

/// Look at one plugin folder now and act on it (library add / update).
pub async fn refresh(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str) -> CoreResult<PluginInfo> {
    let _g = p.plugins.op.lock().await;
    let snap = rescan_one(app, p, name).await;
    sync_locked(app, p, name, snap);
    drop(_g);
    get(app, p, name)
}

enum Decision {
    Invalid(String),
    Pending(Vec<String>),
    Disabled,
    Run,
}

/// Bring one plugin in line with its folder and approval. Holds the op lock.
fn sync_locked(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str, snap: Option<Snapshot>) {
    let Some(snap) = snap else {
        remove_slot(app, p, name, "its folder was removed");
        return;
    };
    let dir = plugin_dir(p, name);
    let manifest = if !valid_name(name) {
        Err(format!(
            "folder name {name:?}: use lowercase letters, digits, - and _"
        ))
    } else {
        match std::fs::read_to_string(dir.join(MANIFEST)) {
            Ok(t) => parse_manifest(&t, name),
            Err(_) => Err(format!("{MANIFEST} is missing")),
        }
    };
    let approvals = load_approvals(app, p);
    let approval = approvals.plugins.get(name);
    let decision = match &manifest {
        Err(e) => Decision::Invalid(e.clone()),
        Ok(m) => match approval {
            None => Decision::Pending(Vec::new()),
            Some(a) => {
                let d = diff(a, m);
                if !d.is_empty() {
                    Decision::Pending(d)
                } else if !a.enabled {
                    Decision::Disabled
                } else {
                    Decision::Run
                }
            }
        },
    };
    // Update the slot's view of the folder.
    let (code_changed, prev_state, is_new) = {
        let mut g = p.plugins.slots.lock().unwrap();
        let is_new = !g.contains_key(name);
        let slot = g.entry(name.to_string()).or_insert_with(|| {
            Slot::new(PluginInfo {
                project_id: p.id.clone(),
                name: name.to_string(),
                description: String::new(),
                state: PluginState::Pending,
                manifest: None,
                dir: util::slash(&dir),
                approved: false,
                changes: Vec::new(),
                tools: Vec::new(),
                error: None,
                stderr_tail: None,
                log: Some(util::slash(&log_path(app, p, name))),
                restarts: 0,
                pid: None,
                fingerprint: String::new(),
                files: Vec::new(),
                library: None,
                updated: util::now(),
            })
        });
        let code_changed = !is_new && slot.info.fingerprint != snap.fingerprint;
        slot.info.fingerprint = snap.fingerprint.clone();
        slot.info.files = snap.files.clone();
        slot.newest = snap.newest;
        slot.info.manifest = manifest.as_ref().ok().cloned();
        slot.info.description = manifest
            .as_ref()
            .map(|m| m.description.clone())
            .unwrap_or_default();
        (code_changed, slot.info.state, is_new)
    };
    let truncated = snap
        .truncated
        .then(|| format!("more than {MAX_FILES} files; only the first are tracked"));
    match decision {
        Decision::Invalid(e) => {
            let e = match truncated {
                Some(t) => format!("{e}; {t}"),
                None => e,
            };
            set_state(app, p, name, PluginState::Invalid, Some(e.clone()), |s| {
                stop_slot(p, name, s);
                s.info.error = Some(e);
                s.info.approved = approval.is_some();
                s.info.changes.clear();
            });
            resolve_requests(app, p, name, "the plugin is invalid");
        }
        Decision::Pending(changes) => {
            let m = manifest.expect("pending has a manifest");
            let info = set_state(
                app,
                p,
                name,
                PluginState::Pending,
                Some(if changes.is_empty() {
                    "waiting for activation".into()
                } else {
                    format!("changed: {}", changes.join("; "))
                }),
                |s| {
                    stop_slot(p, name, s);
                    s.info.error = truncated.clone();
                    s.info.approved = false;
                    s.info.changes = changes.clone();
                },
            );
            if let Some(info) = info {
                request_activation(app, p, &info, &m, &changes);
            }
        }
        Decision::Disabled => {
            set_state(app, p, name, PluginState::Disabled, None, |s| {
                stop_slot(p, name, s);
                s.info.approved = true;
                s.info.changes.clear();
                s.info.error = None;
            });
            resolve_requests(app, p, name, "approved earlier");
        }
        Decision::Run => {
            resolve_requests(app, p, name, "approved earlier");
            let running = matches!(prev_state, PluginState::Active | PluginState::Starting);
            if running && !code_changed && !is_new {
                // Only metadata changed (e.g. panels): show it.
                set_state(app, p, name, prev_state, None, |s| {
                    s.info.approved = true;
                    s.info.changes.clear();
                });
                return;
            }
            if prev_state == PluginState::Failed && !code_changed && !is_new {
                return; // the retry is scheduled
            }
            {
                let mut g = p.plugins.slots.lock().unwrap();
                if let Some(s) = g.get_mut(name) {
                    s.info.approved = true;
                    s.info.changes.clear();
                    if code_changed {
                        s.info.restarts = 0;
                        s.reload = running;
                    }
                }
            }
            start_locked(
                app,
                p,
                name,
                if code_changed { Some("files changed".into()) } else { None },
            );
        }
    }
}

fn remove_slot(app: &App, p: &ProjectCtx, name: &str, why: &str) {
    let removed = {
        let mut g = p.plugins.slots.lock().unwrap();
        g.remove(name).map(|mut s| {
            stop_slot(p, name, &mut s);
            s.info.state
        })
    };
    p.plugins.observed.lock().unwrap().remove(name);
    if let Some(state) = removed {
        record(app, p, name, state, Some(format!("removed: {why}")));
        app.bus.publish::<PluginRemoved>(
            Some(&p.id),
            None,
            &PluginRef {
                project_id: p.id.clone(),
                name: name.to_string(),
            },
        );
    }
    resolve_requests(app, p, name, "the plugin was removed");
}

fn resolve_requests(app: &App, p: &ProjectCtx, name: &str, why: &str) {
    inbox::resolve_where(app, p, why, |i| {
        i.kind == InboxKind::PluginActivation && i.plugin.as_ref().is_some_and(|r| r.name == name)
    });
}

fn request_activation(
    app: &App,
    p: &ProjectCtx,
    info: &PluginInfo,
    m: &PluginManifest,
    changes: &[String],
) {
    let title = if changes.is_empty() {
        format!("Plugin {} wants to run", info.name)
    } else {
        format!("Plugin {} changed its server or capabilities", info.name)
    };
    let mut detail = format!(
        "Runs: {} {}\nNetwork for panels: {}\nPaths outside the project: {}\nEnvironment: {}\n{} files in {}",
        m.server.command,
        m.server.args.join(" "),
        list_or_none(&m.capabilities.network),
        list_or_none(&m.capabilities.paths),
        list_or_none(&m.capabilities.env),
        info.files.len(),
        info.dir,
    );
    if !changes.is_empty() {
        detail.push_str("\nChanged since the last approval:\n");
        for c in changes {
            detail.push_str("- ");
            detail.push_str(c);
            detail.push('\n');
        }
    }
    let mut item = inbox::new_item(p, InboxKind::PluginActivation, &title);
    item.detail = detail;
    item.plugin = Some(PluginRequest {
        name: info.name.clone(),
        dir: info.dir.clone(),
        manifest: m.clone(),
        files: info.files.clone(),
        fingerprint: info.fingerprint.clone(),
        changes: changes.to_vec(),
    });
    inbox::add(app, p, item);
}

fn list_or_none(v: &[String]) -> String {
    if v.is_empty() {
        "none".into()
    } else {
        v.join(", ")
    }
}

/// Start (or restart) the server in the background. Holds the op lock.
fn start_locked(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str, why: Option<String>) {
    if p.plugins.closed.load(Ordering::SeqCst) {
        return;
    }
    let mut gen = 0;
    let mut spec = None;
    set_state(app, p, name, PluginState::Starting, why, |s| {
        stop_slot(p, name, s);
        gen = s.gen;
        s.info.error = None;
        if let Some(m) = &s.info.manifest {
            spec = Some(mcp::Spec {
                name: name.to_string(),
                dir: plugin_dir(p, name),
                command: m.server.command.clone(),
                args: m.server.args.clone(),
                cwd: m.server.cwd.clone(),
                env: m.capabilities.env.clone(),
                extra_env: vec![
                    ("DRIVER_PLUGIN_NAME".into(), name.to_string()),
                    ("DRIVER_PLUGIN_DIR".into(), util::slash(&plugin_dir(p, name))),
                    ("DRIVER_PROJECT_ROOT".into(), util::slash(&p.root)),
                ],
                log: log_path(app, p, name),
            });
        }
    });
    let Some(spec) = spec else { return };
    let (wa, wp) = (Arc::downgrade(app), Arc::downgrade(p));
    let name = name.to_string();
    tokio::spawn(async move {
        let (tx, rx) = mpsc::unbounded_channel();
        let started = mcp::start(&spec, tx).await;
        let lists = match &started {
            Ok(server) => {
                let tools = server.list_tools().await;
                let resources = server.list_resources().await.unwrap_or_default();
                Some((tools, resources))
            }
            Err(_) => None,
        };
        let (Some(app), Some(p)) = (wa.upgrade(), wp.upgrade()) else {
            return;
        };
        let _g = p.plugins.op.lock().await;
        let current = p
            .plugins
            .slots
            .lock()
            .unwrap()
            .get(&name)
            .is_some_and(|s| s.gen == gen);
        match (started, lists) {
            (Ok(server), _) if !current => server.kill(),
            (Ok(server), Some((Ok(tools), resources))) => {
                activate_server(&app, &p, &name, gen, server.clone(), tools, resources);
                tokio::spawn(watch_server(wa, wp, name, gen, server, rx));
            }
            (Ok(server), Some((Err(e), _))) => {
                let tail = server.stderr_tail();
                server.kill();
                fail_locked(&app, &p, &name, gen, format!("tools/list failed: {e}"), tail);
            }
            (Err((e, tail)), _) if current => {
                fail_locked(&app, &p, &name, gen, format!("the server did not start: {e}"), tail);
            }
            _ => {}
        }
    });
}

/// The server is up: register its tools and mark the plugin active.
fn activate_server(
    app: &Arc<App>,
    p: &Arc<ProjectCtx>,
    name: &str,
    gen: u64,
    server: Arc<mcp::Server>,
    tools: Vec<Value>,
    resources: Vec<Value>,
) {
    let pid = server.pid();
    let defs = tool_defs(name, &tools);
    p.tools.replace_source(&source(name), defs);
    let mut reload = false;
    let n_tools = tools.len();
    set_state(
        app,
        p,
        name,
        PluginState::Active,
        Some(format!("{n_tools} tools")),
        |s| {
            if s.gen != gen {
                return;
            }
            s.server = Some(server);
            s.info.pid = pid;
            s.info.tools = tools.iter().filter_map(plugin_tool).collect();
            s.info.error = None;
            s.raw_tools = tools;
            s.resources = resources;
            s.started_at = Some(Instant::now());
            reload = std::mem::take(&mut s.reload);
        },
    );
    if reload {
        app.bus.publish::<PanelReload>(
            Some(&p.id),
            None,
            &PluginRef {
                project_id: p.id.clone(),
                name: name.to_string(),
            },
        );
    }
}

/// Events of one run of a server.
async fn watch_server(
    wa: Weak<App>,
    wp: Weak<ProjectCtx>,
    name: String,
    gen: u64,
    server: Arc<mcp::Server>,
    mut rx: mpsc::UnboundedReceiver<mcp::ServerEvent>,
) {
    while let Some(ev) = rx.recv().await {
        let (Some(app), Some(p)) = (wa.upgrade(), wp.upgrade()) else {
            return;
        };
        let current = || {
            p.plugins
                .slots
                .lock()
                .unwrap()
                .get(&name)
                .is_some_and(|s| s.gen == gen)
        };
        match ev {
            mcp::ServerEvent::ToolsChanged => {
                let Ok(tools) = server.list_tools().await else { continue };
                let _g = p.plugins.op.lock().await;
                if !current() {
                    return;
                }
                p.tools.replace_source(&source(&name), tool_defs(&name, &tools));
                set_state(&app, &p, &name, PluginState::Active, None, |s| {
                    s.info.tools = tools.iter().filter_map(plugin_tool).collect();
                    s.raw_tools = tools;
                });
            }
            mcp::ServerEvent::ResourcesChanged => {
                let Ok(resources) = server.list_resources().await else { continue };
                let _g = p.plugins.op.lock().await;
                if !current() {
                    return;
                }
                set_state(&app, &p, &name, PluginState::Active, None, |s| {
                    s.resources = resources;
                });
            }
            mcp::ServerEvent::Exited { status } => {
                let _g = p.plugins.op.lock().await;
                if current() && !server.was_killed() {
                    let tail = server.stderr_tail();
                    fail_locked(&app, &p, &name, gen, format!("the server exited ({status})"), tail);
                }
                return;
            }
        }
    }
}

/// Backoff before restart `n` (1-based): 1, 2, 4 .. 60 s.
pub fn backoff(n: u32) -> Duration {
    Duration::from_secs(1u64 << n.saturating_sub(1).min(6)).min(Duration::from_secs(60))
}

/// Mark failed and schedule a restart. Holds the op lock.
fn fail_locked(
    app: &Arc<App>,
    p: &Arc<ProjectCtx>,
    name: &str,
    gen: u64,
    error: String,
    tail: String,
) {
    let mut retry: Option<(u64, Duration)> = None;
    let mut error = error;
    let mut current = false;
    {
        let g = p.plugins.slots.lock().unwrap();
        if let Some(s) = g.get(name) {
            current = s.gen == gen;
        }
    }
    if !current {
        return;
    }
    set_state(app, p, name, PluginState::Failed, Some(error.clone()), |s| {
        let stable = s.started_at.is_some_and(|t| t.elapsed() >= STABLE_AFTER);
        stop_slot(p, name, s);
        if stable {
            s.info.restarts = 0;
        }
        s.info.stderr_tail = (!tail.trim().is_empty()).then(|| tail.clone());
        if s.info.restarts >= MAX_RESTARTS {
            error.push_str(&format!(
                "; gave up after {MAX_RESTARTS} restarts (plugin.restart tries again)"
            ));
        } else {
            s.info.restarts += 1;
            retry = Some((s.gen, backoff(s.info.restarts)));
        }
        s.info.error = Some(error.clone());
    });
    tracing::warn!(project = %p.id, plugin = name, "plugin failed: {error}");
    if let Some((gen, delay)) = retry {
        let (wa, wp) = (Arc::downgrade(app), Arc::downgrade(p));
        let name = name.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let (Some(app), Some(p)) = (wa.upgrade(), wp.upgrade()) else {
                return;
            };
            let _g = p.plugins.op.lock().await;
            let due = p
                .plugins
                .slots
                .lock()
                .unwrap()
                .get(&name)
                .is_some_and(|s| s.gen == gen && s.info.state == PluginState::Failed);
            if due {
                start_locked(&app, &p, &name, Some("restart after a crash".into()));
            }
        });
    }
}

// ---------------------------------------------------------------------------
// tools

fn visibility(raw: &Value) -> (bool, bool) {
    match raw.pointer("/_meta/ui/visibility").and_then(Value::as_array) {
        Some(v) => {
            let has = |x: &str| v.iter().any(|e| e.as_str() == Some(x));
            (has("model"), has("app"))
        }
        None => (true, true),
    }
}

fn resource_uri(raw: &Value) -> Option<String> {
    raw.pointer("/_meta/ui/resourceUri")
        .or_else(|| raw.get("_meta").and_then(|m| m.get("ui/resourceUri")))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// A tool as listed in [`PluginInfo::tools`].
pub fn plugin_tool(raw: &Value) -> Option<PluginTool> {
    let name = raw.get("name")?.as_str()?.to_string();
    let (model_visible, app_visible) = visibility(raw);
    Some(PluginTool {
        description: raw
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        est_tokens: gateway::est_tokens(&raw.to_string()),
        model_visible,
        app_visible,
        resource_uri: resource_uri(raw),
        name,
    })
}

/// Gateway definitions of a plugin's model-visible tools.
pub fn tool_defs(plugin: &str, tools: &[Value]) -> Vec<ToolDef> {
    let mut out = Vec::new();
    for raw in tools {
        let Some(t) = plugin_tool(raw) else { continue };
        if !t.model_visible {
            continue;
        }
        let read_only = raw
            .pointer("/annotations/readOnlyHint")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let description = if t.description.trim().is_empty() {
            raw.get("title")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("Tool {} of plugin {plugin}.", t.name))
        } else {
            t.description.clone()
        };
        let schema = raw
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object"}));
        let (pl, tool, uri) = (plugin.to_string(), t.name.clone(), t.resource_uri.clone());
        let mut def = ToolDef::new(
            &format!("plugin.{plugin}.{}", t.name),
            &description,
            schema,
            gateway::handler(move |cx, args| {
                call_tool(cx, pl.clone(), tool.clone(), uri.clone(), args)
            }),
        )
        .source(source(plugin))
        .access(if read_only { Access::Any } else { Access::Editing });
        if read_only {
            def = def.read_only();
        }
        out.push(def);
    }
    out
}

/// A gateway call of a plugin tool. The result also goes to the plugin's panels.
async fn call_tool(
    cx: gateway::CallCtx,
    plugin: String,
    tool: String,
    resource_uri: Option<String>,
    args: Value,
) -> CoreResult<ToolOutput> {
    let server = cx.project.plugins.server(&plugin).ok_or_else(|| {
        CoreError::new(
            ErrorCode::PluginNotActive,
            format!("plugin {plugin} is not running"),
        )
    })?;
    let r = server.call_tool(&tool, args.clone()).await.map_err(|e| {
        CoreError::new(ErrorCode::PluginCallFailed, format!("plugin {plugin}: {e}"))
    })?;
    cx.app.bus.publish::<PanelToolResult>(
        Some(&cx.project.id),
        Some(&cx.session.id),
        &PanelToolResultParams {
            project_id: cx.project.id.clone(),
            plugin: plugin.clone(),
            tool: tool.clone(),
            resource_uri,
            session_id: Some(cx.session.id.clone()),
            arguments: args,
            result: r.clone(),
        },
    );
    Ok(ToolOutput {
        content: r
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        is_error: r.get("isError").and_then(Value::as_bool).unwrap_or(false),
        structured: r.get("structuredContent").cloned(),
    })
}

// ---------------------------------------------------------------------------
// user operations

fn not_found(name: &str) -> CoreError {
    CoreError::not_found(format!("plugin {name}"))
}

pub fn list(app: &App, p: &ProjectCtx) -> Vec<PluginInfo> {
    p.plugins
        .infos()
        .into_iter()
        .map(|mut i| {
            i.library = library::link(app, &i, p.plugins.newest(&i.name));
            i
        })
        .collect()
}

pub fn get(app: &App, p: &ProjectCtx, name: &str) -> CoreResult<PluginInfo> {
    let mut i = p.plugins.info(name).ok_or_else(|| not_found(name))?;
    i.library = library::link(app, &i, p.plugins.newest(name));
    Ok(i)
}

/// Largest file `plugin.file` shows.
pub const MAX_VIEW_BYTES: u64 = 4 * 1024 * 1024;

/// `plugin.file` (user only): one file of a plugin folder for the code viewer of an
/// activation request. Only files in the listing the user reviews (the pending
/// request's, else the current one) can be read, and the content must still match
/// the hash shown (`PluginChanged` otherwise: review again).
pub fn file(p: &ProjectCtx, params: &PluginFileParams) -> CoreResult<PluginFileResult> {
    let name = params.name.as_str();
    if !valid_name(name) {
        return Err(not_found(name));
    }
    let request = inbox::list(p, false)
        .into_iter()
        .filter(|i| i.kind == InboxKind::PluginActivation)
        .filter_map(|i| i.plugin)
        .find(|r| r.name == name);
    let listed = match (request, p.plugins.info(name)) {
        (Some(r), _) => r.files,
        (None, Some(i)) => i.files,
        (None, None) => return Err(not_found(name)),
    };
    let rel = params.path.replace('\\', "/");
    let entry = listed.iter().find(|f| f.path == rel).ok_or_else(|| {
        CoreError::not_found(format!("{rel} is not a listed file of plugin {name}"))
    })?;
    let expected = params.hash.clone().unwrap_or_else(|| entry.hash.clone());
    let parts = driver_audit::fsutil::validate_rel_path(&rel)
        .map_err(|e| CoreError::invalid_params(format!("{rel}: {e}")))?;
    let mut full: Vec<String> = PLUGINS_DIR.split('/').map(str::to_string).collect();
    full.push(name.to_string());
    full.extend(parts.iter().cloned());
    driver_audit::fsutil::ensure_no_links(&p.root, &full).map_err(CoreError::invalid_params)?;
    let path = driver_audit::fsutil::join_parts(&plugin_dir(p, name), &parts);
    let changed = |hash: &str| {
        CoreError::with_data(
            ErrorCode::PluginChanged,
            format!("{rel} of plugin {name} changed since it was listed; review it again"),
            json!({"path": rel, "hash": hash}),
        )
    };
    let meta = match std::fs::metadata(&path) {
        Ok(m) if m.is_file() => m,
        _ => return Err(changed("")),
    };
    if meta.len() > MAX_VIEW_BYTES {
        return Err(CoreError::invalid_params(format!(
            "{rel} is {} bytes; files above {MAX_VIEW_BYTES} bytes are not shown",
            meta.len()
        )));
    }
    let bytes = std::fs::read(&path)?;
    let hash = format!("{:016x}", project::fnv1a(&bytes));
    if hash != expected {
        return Err(changed(&hash));
    }
    let size = bytes.len() as u64;
    let (text, binary) = match String::from_utf8(bytes) {
        Ok(t) => (t, false),
        Err(e) => (String::from_utf8_lossy(e.as_bytes()).into_owned(), true),
    };
    Ok(PluginFileResult {
        path: rel,
        hash,
        size,
        text,
        binary,
    })
}

/// `plugin.activate` (user only): approve the current manifest and start.
pub async fn activate(
    app: &Arc<App>,
    p: &Arc<ProjectCtx>,
    name: &str,
    fingerprint: Option<&str>,
) -> CoreResult<PluginInfo> {
    let _g = p.plugins.op.lock().await;
    let snap = rescan_one(app, p, name).await.ok_or_else(|| not_found(name))?;
    if let Some(fp) = fingerprint {
        if fp != snap.fingerprint {
            sync_locked(app, p, name, Some(snap.clone()));
            return Err(CoreError::with_data(
                ErrorCode::PluginChanged,
                format!("plugin {name} changed since you reviewed it; review it again"),
                json!({"fingerprint": snap.fingerprint}),
            ));
        }
    }
    let text = std::fs::read_to_string(plugin_dir(p, name).join(MANIFEST))
        .map_err(|_| CoreError::new(ErrorCode::PluginInvalid, format!("{MANIFEST} is missing")))?;
    let m = parse_manifest(&text, name).map_err(|e| CoreError::new(ErrorCode::PluginInvalid, e))?;
    if !valid_name(name) {
        return Err(CoreError::new(
            ErrorCode::PluginInvalid,
            format!("folder name {name:?}: use lowercase letters, digits, - and _"),
        ));
    }
    let mut approvals = load_approvals(app, p);
    approvals
        .plugins
        .insert(name.to_string(), Approval::of(&m, &snap.fingerprint));
    save_approvals(app, p, &approvals)?;
    // Force a fresh start even when the slot was failed.
    {
        let mut g = p.plugins.slots.lock().unwrap();
        if let Some(s) = g.get_mut(name) {
            s.info.restarts = 0;
            if s.info.state == PluginState::Failed {
                s.info.state = PluginState::Pending;
            }
        }
    }
    sync_locked(app, p, name, Some(snap));
    resolve_requests(app, p, name, "activated");
    get(app, p, name)
}

/// `plugin.disable` (user only).
pub async fn disable(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str) -> CoreResult<PluginInfo> {
    let _g = p.plugins.op.lock().await;
    p.plugins.info(name).ok_or_else(|| not_found(name))?;
    let mut approvals = load_approvals(app, p);
    let a = approvals.plugins.get_mut(name).ok_or_else(|| {
        CoreError::invalid_state(format!("plugin {name} was never activated"))
    })?;
    a.enabled = false;
    save_approvals(app, p, &approvals)?;
    set_state(app, p, name, PluginState::Disabled, Some("disabled by the user".into()), |s| {
        stop_slot(p, name, s);
        s.info.error = None;
    });
    get(app, p, name)
}

/// `plugin.restart` (user only): start again now, with a fresh backoff.
pub async fn restart(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str) -> CoreResult<PluginInfo> {
    let _g = p.plugins.op.lock().await;
    let info = p.plugins.info(name).ok_or_else(|| not_found(name))?;
    match info.state {
        PluginState::Active | PluginState::Starting | PluginState::Failed => {}
        s => {
            return Err(CoreError::invalid_state(format!(
                "plugin {name} is {}",
                s.as_str()
            )))
        }
    }
    {
        let mut g = p.plugins.slots.lock().unwrap();
        if let Some(s) = g.get_mut(name) {
            s.info.restarts = 0;
            s.reload = true;
        }
    }
    start_locked(app, p, name, Some("restarted by the user".into()));
    get(app, p, name)
}

/// `plugin.remove` (user only): stop, forget the approval and move the folder to the
/// app data (`removed-plugins/<name>-<time>`).
pub async fn remove(app: &Arc<App>, p: &Arc<ProjectCtx>, name: &str) -> CoreResult<()> {
    let _g = p.plugins.op.lock().await;
    let dir = plugin_dir(p, name);
    if p.plugins.info(name).is_none() && !dir.is_dir() {
        return Err(not_found(name));
    }
    {
        let mut g = p.plugins.slots.lock().unwrap();
        if let Some(s) = g.get_mut(name) {
            stop_slot(p, name, s);
        }
    }
    let mut approvals = load_approvals(app, p);
    if approvals.plugins.remove(name).is_some() {
        save_approvals(app, p, &approvals)?;
    }
    if dir.is_dir() {
        let dest = app.paths.removed_plugins(&p.id).join(format!(
            "{name}-{}",
            chrono::Utc::now().format("%Y%m%d-%H%M%S")
        ));
        library::move_dir(&dir, &dest)?;
    }
    remove_slot(app, p, name, "removed by the user");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: &str = r#"
name = "hello"
description = "Says hello."

[server]
command = "node"
args = ["server.mjs"]

[[panels]]
id = "main"
title = "Hello"
uri = "ui://hello/main.html"

[capabilities]
network = ["api.example.com"]
env = ["HELLO_TOKEN"]
"#;

    #[test]
    fn manifest_parsing() {
        let m = parse_manifest(HELLO, "hello").unwrap();
        assert_eq!(m.server.command, "node");
        assert_eq!(m.panels[0].uri, "ui://hello/main.html");
        assert_eq!(m.capabilities.network, ["api.example.com"]);
        assert!(m.capabilities.paths.is_empty());

        let e = parse_manifest(HELLO, "other").unwrap_err();
        assert!(e.contains("folder name"), "{e}");
        assert!(parse_manifest("name = \"x\"", "x").unwrap_err().contains("server"));
        let bad_uri = HELLO.replace("ui://hello/main.html", "https://x/y.html");
        assert!(parse_manifest(&bad_uri, "hello").unwrap_err().contains("ui://"));
        let bad_domain = HELLO.replace("api.example.com", "x.com; script-src *");
        assert!(parse_manifest(&bad_domain, "hello").is_err());
        let bad_env = HELLO.replace("HELLO_TOKEN", "A=B");
        assert!(parse_manifest(&bad_env, "hello").is_err());
        // Minimal manifest.
        let m = parse_manifest(
            "name = \"t\"\n[server]\ncommand = \"python\"\n",
            "t",
        )
        .unwrap();
        assert!(m.panels.is_empty() && m.capabilities == PluginCapabilities::default());

        assert!(valid_name("hello-2_x"));
        assert!(!valid_name("Hello"));
        assert!(!valid_name("-x"));
        assert!(!valid_name("a b"));
    }

    #[test]
    fn capability_diff() {
        let m = parse_manifest(HELLO, "hello").unwrap();
        let a = Approval::of(&m, "fp");
        assert!(diff(&a, &m).is_empty());
        let mut m2 = m.clone();
        m2.capabilities.network.push("evil.example.org".into());
        m2.capabilities.env.clear();
        m2.server.command = "python".into();
        let d = diff(&a, &m2);
        assert_eq!(
            d,
            [
                "command: \"node\" -> \"python\"",
                "network: + evil.example.org",
                "env: - HELLO_TOKEN"
            ]
        );
        // Order of a capability list does not matter; code does not either.
        let mut m3 = m.clone();
        m3.description = "changed".into();
        m3.panels.clear();
        assert!(diff(&a, &m3).is_empty());
    }

    #[test]
    fn approvals_round_trip_as_toml() {
        let m = parse_manifest(HELLO, "hello").unwrap();
        let mut a = Approvals::default();
        a.plugins.insert("hello".into(), Approval::of(&m, "fp"));
        let text = render_approvals(&a);
        let back: Approvals = toml::from_str(&text).unwrap();
        assert_eq!(back, a);
    }

    #[test]
    fn snapshots_and_backoff() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("plugin.toml"), HELLO).unwrap();
        std::fs::create_dir_all(d.path().join("node_modules/x")).unwrap();
        std::fs::write(d.path().join("node_modules/x/i.js"), "x").unwrap();
        std::fs::create_dir_all(d.path().join("ui")).unwrap();
        std::fs::write(d.path().join("ui/main.html"), "<p>hi</p>").unwrap();
        std::fs::write(d.path().join("server.log"), "noise").unwrap();
        let cache = Mutex::new(HashMap::new());
        let s1 = snapshot(d.path(), Some(&cache));
        let paths: Vec<_> = s1.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["plugin.toml", "ui/main.html"]);
        assert_eq!(snapshot(d.path(), Some(&cache)), s1);
        std::fs::write(d.path().join("server.log"), "more noise").unwrap();
        assert_eq!(snapshot(d.path(), None).fingerprint, s1.fingerprint);
        std::fs::write(d.path().join("ui/main.html"), "<p>hello</p>").unwrap();
        assert_ne!(snapshot(d.path(), Some(&cache)).fingerprint, s1.fingerprint);

        assert_eq!(backoff(1), Duration::from_secs(1));
        assert_eq!(backoff(2), Duration::from_secs(2));
        assert_eq!(backoff(4), Duration::from_secs(8));
        assert_eq!(backoff(8), Duration::from_secs(60));
    }

    #[test]
    fn tool_visibility() {
        let tools = vec![
            json!({"name": "time", "description": "Current time.", "inputSchema": {"type": "object"},
                   "annotations": {"readOnlyHint": true}}),
            json!({"name": "refresh", "description": "Panel only.",
                   "_meta": {"ui": {"visibility": ["app"]}}}),
            json!({"name": "write", "description": "Writes.", "_meta": {"ui/resourceUri": "ui://h/m.html"}}),
        ];
        let defs = tool_defs("h", &tools);
        let names: Vec<_> = defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["plugin.h.time", "plugin.h.write"]);
        assert_eq!(defs[0].access, Access::Any);
        assert!(defs[0].read_only);
        assert_eq!(defs[1].access, Access::Editing);
        let t = plugin_tool(&tools[1]).unwrap();
        assert!(!t.model_visible && t.app_visible);
        assert_eq!(
            plugin_tool(&tools[2]).unwrap().resource_uri.as_deref(),
            Some("ui://h/m.html")
        );
    }
}
