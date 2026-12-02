//! Working agreement: presets, compilation into rules and backend flags, and the
//! decision the core makes on every permission request.
//!
//! The agreement file (`<appdata>/projects/<id>/agreement.toml`) is user-only state:
//! the agent's edit tools are denied there by a protected rule, and the core keeps the
//! last text it wrote in the event store. If the file changes behind the core's back,
//! the core restores its own copy, keeps the foreign one next to it as
//! `agreement.toml.rejected-<time>` and adds a notice to the inbox.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use driver_proto::{
    BaselineMode, CardId, CompiledAgreement, PermissionRule, Preset, RuleAction, RuleSource,
    WorkingAgreement, WorkspaceKind,
};
use serde_json::Value;

use crate::error::{CoreError, CoreResult};
use crate::util;

pub const EDIT_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];
pub const SHELL_TOOLS: &[&str] = &["Bash", "PowerShell"];
pub const READ_TOOLS: &[&str] = &["Read", "Glob", "Grep", "LS", "NotebookRead"];

/// Read-only git commands every preset allows.
pub const READ_ONLY_GIT: &[&str] = &[
    "git status:*",
    "git diff:*",
    "git log:*",
    "git show:*",
    "git blame:*",
];

/// Git commands an implementer runs in its own worktree without asking: committing,
/// and bringing its branch up to date with the base branch (`review.request_update`).
/// The worktree is the session's alone and every result goes through review.
pub const IMPLEMENTER_GIT: &[&str] = &[
    "git add:*",
    "git commit:*",
    "git merge:*",
    "git rebase:*",
    "git checkout:*",
];

/// Git commands that touch remotes: always asked, whatever else allows git.
pub const REMOTE_GIT: &[&str] = &[
    "git push:*",
    "git pull:*",
    "git fetch:*",
    "git remote:*",
];

/// Paths (relative to the workspace or the checkout) the agent may never edit.
pub const PROTECTED_PATHS: &[(&str, &str)] = &[
    (".driver/project.toml", "user-only: project settings"),
    // A work session proposes changes to these through the gateway tool
    // `instructions.propose`; the user accepts or rejects them.
    (
        ".driver/guidelines/**",
        "user-only: guidelines (work sessions propose changes with the driver tool's instructions.propose)",
    ),
    (
        ".driver/checks/**",
        "user-only: checks (work sessions propose changes with the driver tool's instructions.propose)",
    ),
    (
        ".driver/skills/**",
        "user-only: skills (work sessions propose changes with the driver tool's instructions.propose)",
    ),
    (
        ".driver/manual.md",
        "user-only: manual (work sessions propose changes with the driver tool's instructions.propose)",
    ),
    (
        ".driver/board/**",
        "user-only: the board (agents use the driver tool's board.* tools)",
    ),
    (".driver/manager.md", "user-only: the project manager's instructions"),
    // `.driver/plugins/**` is not here: agents may write plugins in editing presets.
    // A plugin runs only after the user activates it, and a changed command or
    // capability makes it pending again (`plugins::diff`).
    (
        "{appdata}/**",
        "user-only: Agentic Driver app data (agreement, event log)",
    ),
];

/// App-data files the agent may not even read: secrets and user-only state. (Edits
/// anywhere in app data are already denied by `{appdata}/**` above.)
pub const PROTECTED_READ_PATHS: &[(&str, &str)] = &[
    ("{appdata}/core.token", "user-only: the core's caller token"),
    (
        "{appdata}/projects/*/agreement.toml*",
        "user-only: working agreement",
    ),
    (
        "{appdata}/projects/*/sessions/**",
        "user-only: per-session bridge secrets",
    ),
];

/// Shell commands that mention these are refused. A heuristic: the core sees only the
/// command text (`*text*` patterns match anywhere in the command, ignoring case).
pub const PROTECTED_SHELL_MENTIONS: &[(&str, &str)] = &[(
    "*core.token*",
    "user-only: mentions the core's caller token",
)];

/// Expand a rule's tool (name, group or `*`) into concrete tool names (`*` stays).
pub fn expand_tool(tool: &str) -> Vec<&str> {
    match tool {
        "@edit" => EDIT_TOOLS.to_vec(),
        "@shell" => SHELL_TOOLS.to_vec(),
        "@read" => READ_TOOLS.to_vec(),
        t => vec![t],
    }
}

pub fn tool_matches(rule_tool: &str, tool: &str) -> bool {
    rule_tool == "*" || expand_tool(rule_tool).contains(&tool)
}

pub fn is_edit_tool(tool: &str) -> bool {
    EDIT_TOOLS.contains(&tool)
}
pub fn is_shell_tool(tool: &str) -> bool {
    SHELL_TOOLS.contains(&tool)
}
pub fn is_read_tool(tool: &str) -> bool {
    READ_TOOLS.contains(&tool)
}
pub fn is_file_tool(tool: &str) -> bool {
    is_edit_tool(tool) || is_read_tool(tool)
}

fn rule(
    action: RuleAction,
    tool: &str,
    pattern: Option<&str>,
    reason: &str,
    source: RuleSource,
) -> PermissionRule {
    PermissionRule {
        action,
        tool: tool.to_string(),
        pattern: pattern.map(str::to_string),
        reason: if reason.is_empty() {
            None
        } else {
            Some(reason.to_string())
        },
        source,
    }
}

/// Trust-boundary rules added to every compilation.
pub fn protected_rules() -> Vec<PermissionRule> {
    let edit = PROTECTED_PATHS
        .iter()
        .map(|(p, r)| rule(RuleAction::Deny, "@edit", Some(p), r, RuleSource::Protected));
    let read = PROTECTED_READ_PATHS
        .iter()
        .map(|(p, r)| rule(RuleAction::Deny, "@read", Some(p), r, RuleSource::Protected));
    let shell = PROTECTED_SHELL_MENTIONS.iter().map(|(p, r)| {
        rule(
            RuleAction::Deny,
            "@shell",
            Some(p),
            r,
            RuleSource::Protected,
        )
    });
    edit.chain(read).chain(shell).collect()
}

/// The preset of a new session: the explicit one, else the card's override in the
/// agreement, else the project's `default_preset`.
pub fn session_preset(
    agreement: &WorkingAgreement,
    default_preset: Preset,
    explicit: Option<Preset>,
    card: Option<&CardId>,
) -> Preset {
    explicit
        .or_else(|| {
            card.and_then(|c| agreement.cards.get(c))
                .and_then(|o| o.preset)
        })
        .unwrap_or(default_preset)
}

/// Baseline, rules and default action of a preset.
pub fn preset_rules(preset: Preset) -> (BaselineMode, Vec<PermissionRule>, RuleAction) {
    let src = RuleSource::Preset;
    let mut rules = Vec::new();
    let baseline = match preset {
        Preset::Advisor | Preset::Reviewer => {
            let why = if preset == Preset::Advisor {
                "advisor is read-only"
            } else {
                "reviewer is read-only"
            };
            rules.push(rule(RuleAction::Deny, "@edit", None, why, src));
            BaselineMode::Default
        }
        Preset::Pair => {
            rules.push(rule(
                RuleAction::Ask,
                "@edit",
                None,
                "pair: every edit is approved before it is written",
                src,
            ));
            BaselineMode::Default
        }
        Preset::Implementer => {
            rules.push(rule(
                RuleAction::Allow,
                "@edit",
                Some("**"),
                "implementer: edits in the worktree are reviewed before merge",
                src,
            ));
            for g in IMPLEMENTER_GIT {
                rules.push(rule(
                    RuleAction::Allow,
                    "@shell",
                    Some(g),
                    "implementer: git inside its own worktree",
                    src,
                ));
            }
            for g in REMOTE_GIT {
                rules.push(rule(
                    RuleAction::Ask,
                    "@shell",
                    Some(g),
                    "touches a remote",
                    src,
                ));
            }
            BaselineMode::AcceptEdits
        }
    };
    // The gateway: the core checks every call inside it (preset, scope and rules on
    // `driver:<tool>`), so the CLI need not ask for the tool itself.
    rules.push(rule(
        RuleAction::Allow,
        crate::gateway::GATEWAY_TOOL_CLI,
        None,
        "the driver tool; each call is checked by the core",
        src,
    ));
    rules.push(rule(
        RuleAction::Allow,
        "@read",
        Some("**"),
        "reading the workspace",
        src,
    ));
    for g in READ_ONLY_GIT {
        rules.push(rule(
            RuleAction::Allow,
            "@shell",
            Some(g),
            "read-only git",
            src,
        ));
    }
    (baseline, rules, RuleAction::Ask)
}

/// Compile the agreement for `preset` (default: card override, then agreement preset).
pub fn compile(
    agreement: &WorkingAgreement,
    preset: Option<Preset>,
    card: Option<&CardId>,
    workspace: Option<WorkspaceKind>,
) -> CompiledAgreement {
    let card_override = card.and_then(|c| agreement.cards.get(c));
    let preset = preset
        .or_else(|| card_override.and_then(|o| o.preset))
        .unwrap_or(agreement.preset);
    let workspace = workspace.unwrap_or_else(|| preset.workspace_kind());
    let (baseline, preset_rules, default_action) = preset_rules(preset);
    let mut rules = protected_rules();
    if let Some(o) = card_override {
        rules.extend(o.rules.iter().cloned().map(|mut r| {
            r.source = RuleSource::Card;
            r
        }));
    }
    rules.extend(agreement.rules.iter().cloned().map(|mut r| {
        r.source = RuleSource::User;
        r
    }));
    rules.extend(preset_rules);
    let mut summary = vec![
        format!(
            "preset {} in the {}",
            preset.as_str(),
            match workspace {
                WorkspaceKind::Checkout => "user's checkout",
                WorkspaceKind::Worktree => "session worktree",
            }
        ),
        format!(
            "baseline {}",
            match baseline {
                BaselineMode::Default => "default (edits and commands are checked)",
                BaselineMode::AcceptEdits => "accept edits inside the workspace",
                BaselineMode::Plan => "plan only",
            }
        ),
    ];
    summary.extend(rules.iter().map(rule_line));
    summary.push("edits outside the workspace are always asked".to_string());
    summary.push(format!("anything else: {}", action_str(default_action)));
    let mut compiled = CompiledAgreement {
        preset,
        workspace,
        baseline,
        rules,
        default_action,
        summary,
        backend_args: BTreeMap::new(),
    };
    compiled
        .backend_args
        .insert("claude-code".to_string(), claude_args(&compiled));
    compiled
}

pub fn action_str(a: RuleAction) -> &'static str {
    match a {
        RuleAction::Allow => "allow",
        RuleAction::Ask => "ask",
        RuleAction::Deny => "deny",
    }
}

fn source_str(s: RuleSource) -> &'static str {
    match s {
        RuleSource::Preset => "preset",
        RuleSource::User => "user",
        RuleSource::Card => "card",
        RuleSource::Protected => "protected",
        RuleSource::Session => "session",
    }
}

/// `deny @edit .driver/project.toml (user-only: project settings) [protected]`.
pub fn rule_line(r: &PermissionRule) -> String {
    let mut s = format!("{} {}", action_str(r.action), r.tool);
    if let Some(p) = &r.pattern {
        s.push(' ');
        s.push_str(p);
    }
    if let Some(why) = &r.reason {
        s.push_str(&format!(" ({why})"));
    }
    s.push_str(&format!(" [{}]", source_str(r.source)));
    s
}

fn pattern_is_portable(p: &str) -> bool {
    !p.contains('{') && !p.starts_with('/') && !p.contains(':') || is_shell_prefix_pattern(p)
}

fn is_shell_prefix_pattern(p: &str) -> bool {
    p.ends_with(":*")
}

/// `Tool` or `Tool(pattern)` specs for Claude's permission flags.
fn claude_specs(r: &PermissionRule) -> Vec<String> {
    let mut out = Vec::new();
    for t in expand_tool(&r.tool) {
        // `*` has no CLI form; `driver:<tool>` lives behind the gateway (core only).
        if t == "*" || t.starts_with(crate::gateway::AGREEMENT_PREFIX) {
            continue;
        }
        match &r.pattern {
            None => out.push(t.to_string()),
            Some(p) => {
                // Only Bash prefix rules and relative file globs mean the same to the CLI.
                let ok = if is_shell_tool(t) {
                    t == "Bash"
                } else if is_file_tool(t) {
                    pattern_is_portable(p) && !is_shell_prefix_pattern(p) && p != "**"
                } else {
                    false
                };
                if ok {
                    out.push(format!("{t}({p})"));
                }
            }
        }
    }
    out
}

/// Claude Code flags for a compiled agreement (the core still checks every request
/// that reaches it; these flags make the CLI ask or refuse in the same cases).
pub fn claude_args(c: &CompiledAgreement) -> Vec<String> {
    let mode = match c.baseline {
        BaselineMode::Default => "default",
        BaselineMode::AcceptEdits => "acceptEdits",
        BaselineMode::Plan => "plan",
    };
    let mut allowed = Vec::new();
    let mut disallowed = Vec::new();
    let mut ask = Vec::new();
    for r in &c.rules {
        match r.action {
            RuleAction::Allow => {
                // Only shell prefix rules: file allows are covered by the baseline and
                // must not widen what the CLI does outside the workspace.
                if r.pattern.as_deref().is_some_and(is_shell_prefix_pattern) {
                    allowed.extend(
                        claude_specs(r)
                            .into_iter()
                            .filter(|s| s.starts_with("Bash(")),
                    );
                } else if r.pattern.is_none()
                    && !r.tool.starts_with('@')
                    && !is_edit_tool(&r.tool)
                    && !is_shell_tool(&r.tool)
                {
                    allowed.extend(claude_specs(r));
                }
            }
            RuleAction::Deny => disallowed.extend(claude_specs(r)),
            RuleAction::Ask => ask.extend(claude_specs(r)),
        }
    }
    let mut args = vec!["--permission-mode".to_string(), mode.to_string()];
    dedup(&mut allowed);
    dedup(&mut disallowed);
    dedup(&mut ask);
    if !allowed.is_empty() {
        args.push("--allowedTools".into());
        args.extend(allowed);
    }
    if !disallowed.is_empty() {
        args.push("--disallowedTools".into());
        args.extend(disallowed);
    }
    if !ask.is_empty() {
        args.push("--settings".into());
        args.push(serde_json::json!({ "permissions": { "ask": ask } }).to_string());
    }
    args
}

/// What `{appdata}/**` stands for in CLI rules: every app-data entry except `wt/`, where
/// the session's own worktree lives (keep in sync with `paths.rs`). Other sessions'
/// worktrees are guarded by the core only.
const APPDATA_CLI_SCOPES: &[&str] = &[
    "core.token",
    "projects.toml",
    "projects/**",
    "logs/**",
    "library/**",
];

/// An absolute path in the form Claude Code permission rules take: `//c/Users/x` on
/// Windows, `//home/x` on unix. (Verified with CLI 2.1.302 on Windows: `//c/...` rules
/// deny Read/Grep/Write; `C:/...` forms had no effect.)
pub fn claude_abs_path(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let s = s.strip_prefix("//?/").unwrap_or(&s).trim_end_matches('/');
    let b = s.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        format!("//{}{}", (b[0] as char).to_ascii_lowercase(), &s[2..])
    } else if s.starts_with('/') {
        format!("/{s}")
    } else {
        s.to_string()
    }
}

/// `--disallowedTools` specs for the deny rules on `{appdata}` paths, resolved to this
/// machine's app data (`claude_args` leaves them out: they are not portable). Read rules
/// become `Read(..)` (the CLI applies them to Grep/Glob too), edit rules `Edit(..)`.
/// Empty when the app-data path contains glob characters; the core still enforces.
pub fn claude_appdata_denies(c: &CompiledAgreement, appdata: &Path) -> Vec<String> {
    let base = claude_abs_path(appdata);
    if !base.starts_with("//") || base.contains(['*', '?', '[', ']', '{', '}', '(', ')']) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for r in c.rules.iter().filter(|r| r.action == RuleAction::Deny) {
        let Some(rest) = r
            .pattern
            .as_deref()
            .and_then(|p| p.strip_prefix("{appdata}/"))
        else {
            continue;
        };
        let scopes: Vec<&str> = if rest == "**" {
            APPDATA_CLI_SCOPES.to_vec()
        } else {
            vec![rest]
        };
        let mut kinds = Vec::new();
        for t in expand_tool(&r.tool) {
            if t == "*" || is_read_tool(t) {
                kinds.push("Read");
            }
            if t == "*" || is_edit_tool(t) {
                kinds.push("Edit");
            }
        }
        for k in kinds {
            for s in &scopes {
                out.push(format!("{k}({base}/{s})"));
            }
        }
    }
    dedup(&mut out);
    out
}

fn dedup(v: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    v.retain(|s| seen.insert(s.clone()));
}

/// Extra Claude Code rules for the classifier option (`--permission-mode auto`), added
/// to [`claude_args`]' rules. In auto mode the CLI's classifier decides every call that
/// no rule covers, and it also accepts calls the other modes would ask about (Write
/// inside the cwd, reads and writes outside it: docs/claude-adapter-notes.md §4b). So:
///
/// * every deny is written in each form the CLI needs to enforce it before the
///   classifier runs: `PowerShell(...)` next to `Bash(...)`, absolute `//c/...` forms
///   for patterns relative to the project root (when the session works elsewhere),
///   `{workspace}` and absolute patterns, the app-data paths, and file rules as
///   `Read(...)`/`Edit(...)`, which the CLI applies to all its read or edit tools;
/// * every explicit ask is kept the same way, so it still reaches the core;
/// * every edit is asked (bare `Edit`, `Write`, ...): edits reach the core and keep the
///   agreement's rules, including "edits outside the workspace are always asked";
/// * shell commands that mention user-only state ([`CLASSIFIER_SHELL_ASKS`]) are asked:
///   the file rules do not see shell commands, so without these the classifier would
///   decide about them. A mention check is a heuristic (paths can be built at run
///   time); it keeps the obvious cases with the user.
///
/// `Err(reason)` when a deny or ask cannot be written as a CLI rule (glob syntax the
/// CLI may read differently, a rule on every tool, a path with glob characters): the
/// caller then keeps the rule-based mode.
/// Text whose mention in a shell command keeps the command asked in classifier mode:
/// the project's `.driver/` folder (settings, guidelines, checks, skills, board) and
/// the agreement and project list in app data. (`core.token` is denied outright.)
pub const CLASSIFIER_SHELL_ASKS: &[&str] = &[".driver", "agreement.toml", "projects.toml"];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClassifierRules {
    /// More `--disallowedTools` specs.
    pub deny: Vec<String>,
    /// More `permissions.ask` specs.
    pub ask: Vec<String>,
}

pub fn claude_classifier_rules(
    c: &CompiledAgreement,
    workspace: &Path,
    project_root: &Path,
    appdata: &Path,
) -> Result<ClassifierRules, String> {
    let ws = classifier_base(workspace, "workspace")?;
    let root = classifier_base(project_root, "project")?;
    let app = classifier_base(appdata, "app-data")?;
    let mut out = ClassifierRules::default();
    for r in &c.rules {
        let list = match r.action {
            RuleAction::Allow => continue,
            RuleAction::Deny => &mut out.deny,
            RuleAction::Ask => &mut out.ask,
        };
        let specs = classifier_specs(r, &ws, &root, &app).map_err(|why| {
            format!("the rule \"{}\" {why}", rule_line(r))
        })?;
        list.extend(specs);
    }
    out.deny.extend(claude_appdata_denies(c, appdata));
    out.ask.extend(EDIT_TOOLS.iter().map(|t| t.to_string()));
    for m in CLASSIFIER_SHELL_ASKS {
        out.ask
            .extend(SHELL_TOOLS.iter().map(|t| format!("{t}(*{m}*)")));
    }
    dedup(&mut out.deny);
    dedup(&mut out.ask);
    Ok(out)
}

/// A directory as a CLI rule prefix (`//c/...`), refused when it holds characters a
/// CLI pattern would read as syntax.
fn classifier_base(p: &Path, what: &str) -> Result<String, String> {
    let base = claude_abs_path(p);
    if !base.starts_with("//") || base.contains(['*', '?', '[', ']', '{', '}', '(', ')']) {
        return Err(format!(
            "cannot be enforced by Claude Code: the {what} path {} cannot be written as a permission rule",
            util::slash(p)
        ));
    }
    Ok(base)
}

/// CLI specs of one deny or ask rule in classifier mode (see [`ClassifierRules`]).
fn classifier_specs(
    r: &PermissionRule,
    ws: &str,
    root: &str,
    app: &str,
) -> Result<Vec<String>, String> {
    let pattern = r.pattern.as_deref().filter(|p| *p != "*");
    let tools: Vec<&str> = match (r.tool.as_str(), pattern) {
        ("*", None) => return Err("applies to every tool".into()),
        // With a pattern, `*` matches file and shell tools only (`rule_matches`).
        ("*", Some(_)) => EDIT_TOOLS
            .iter()
            .chain(READ_TOOLS)
            .chain(SHELL_TOOLS)
            .copied()
            .collect(),
        (t, _) => expand_tool(t),
    };
    let mut out = Vec::new();
    for t in tools {
        // `driver:<tool>` lives behind the gateway: the core checks it on every call.
        if t.starts_with(crate::gateway::AGREEMENT_PREFIX) {
            continue;
        }
        let Some(p) = pattern else {
            out.push(t.to_string());
            continue;
        };
        if is_shell_tool(t) {
            if p.contains(['(', ')']) {
                return Err("has a command pattern with parentheses".into());
            }
            out.push(format!("{t}({p})"));
        } else if is_file_tool(t) {
            let kind = if is_edit_tool(t) { "Edit" } else { "Read" };
            match classifier_paths(p, ws, root, app)? {
                None => out.push(kind.to_string()),
                Some(paths) => out.extend(paths.into_iter().map(|f| format!("{kind}({f})"))),
            }
        }
        // Other tools with a pattern never match in `decide`: nothing to enforce.
    }
    Ok(out)
}

/// A file pattern as CLI path patterns. `None`: the whole tool (`**`).
fn classifier_paths(
    p: &str,
    ws: &str,
    root: &str,
    app: &str,
) -> Result<Option<Vec<String>>, String> {
    let (prefix, rest) = if let Some(rest) = p.strip_prefix("{appdata}") {
        (Some(app), rest)
    } else if let Some(rest) = p.strip_prefix("{workspace}") {
        (Some(ws), rest)
    } else {
        (None, p)
    };
    let absolute = prefix.is_none() && (p.starts_with('/') || p.get(1..2) == Some(":"));
    // `C:/...` or `C:\...`; a drive-relative `C:x` has no CLI form.
    let drive = absolute
        && p.get(1..2) == Some(":")
        && p.as_bytes()[0].is_ascii_alphabetic()
        && matches!(p.get(2..3), Some("/") | Some("\\"));
    let drive_colon = usize::from(drive);
    if rest.contains(['{', '}', '[', ']', '?', '(', ')'])
        || rest.matches(':').count() > drive_colon
        || (absolute && !drive && !p.starts_with('/'))
    {
        return Err("uses a pattern Claude Code may read differently".into());
    }
    if let Some(base) = prefix {
        if base == app && (rest == "/**" || rest.is_empty()) {
            // The session's own worktree lives in app data: the same scopes as
            // `claude_appdata_denies`.
            return Ok(Some(
                APPDATA_CLI_SCOPES
                    .iter()
                    .map(|s| format!("{app}/{s}"))
                    .collect(),
            ));
        }
        return Ok(Some(vec![format!("{base}{rest}")]));
    }
    if absolute {
        return Ok(Some(vec![claude_abs_path(Path::new(p))]));
    }
    if p == "**" {
        return Ok(None);
    }
    let mut v = vec![p.to_string()];
    if root != ws {
        v.push(format!("{root}/{}", p.trim_start_matches("./")));
    }
    Ok(Some(v))
}

// ---------------------------------------------------------------------------
// decisions

/// Paths a decision is evaluated against.
#[derive(Clone, Debug)]
pub struct DecideCtx<'a> {
    pub workspace: &'a Path,
    pub project_root: &'a Path,
    pub appdata: &'a Path,
}

/// Outcome of [`decide`].
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub action: RuleAction,
    /// The rule that decided; `None` = default action.
    pub rule: Option<PermissionRule>,
    /// Target path for file tools: workspace-relative when inside, else absolute.
    pub path: Option<String>,
    /// Absolute target path for file tools.
    pub abs_path: Option<PathBuf>,
    /// Why (for denies: told to the agent).
    pub reason: String,
}

/// Resolve `.` and `..` without touching the file system.
pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Target file of a file tool call.
pub fn target_path(tool: &str, input: &Value, workspace: &Path) -> Option<PathBuf> {
    if !is_file_tool(tool) {
        return None;
    }
    let raw = ["file_path", "notebook_path", "path"]
        .iter()
        .find_map(|k| input.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())?;
    let p = PathBuf::from(raw);
    let abs = if p.is_absolute() || raw.starts_with('/') || raw.starts_with('\\') {
        p
    } else {
        workspace.join(p)
    };
    Some(normalize(&abs))
}

fn glob_match(pattern: &str, path: &str) -> bool {
    match globset::GlobBuilder::new(pattern)
        .literal_separator(true)
        .case_insensitive(cfg!(windows))
        .build()
    {
        Ok(g) => g.compile_matcher().is_match(path),
        Err(_) => false,
    }
}

fn file_pattern_matches(pattern: &str, abs: &Path, ctx: &DecideCtx) -> bool {
    let abs_s = util::slash(abs);
    let in_ws = util::relative_to(&abs_s, &util::slash(ctx.workspace));
    if let Some(rest) = pattern.strip_prefix("{appdata}") {
        if in_ws.is_some() {
            return false;
        }
        let pat = format!("{}{}", util::slash(ctx.appdata).trim_end_matches('/'), rest);
        return glob_match(&pat, &abs_s);
    }
    if let Some(rest) = pattern.strip_prefix("{workspace}") {
        let pat = format!(
            "{}{}",
            util::slash(ctx.workspace).trim_end_matches('/'),
            rest
        );
        return glob_match(&pat, &abs_s);
    }
    let is_abs = pattern.starts_with('/') || pattern.get(1..2) == Some(":");
    if is_abs {
        return glob_match(pattern, &abs_s);
    }
    if let Some(rel) = &in_ws {
        if !rel.is_empty() && glob_match(pattern, rel) {
            return true;
        }
    }
    if let Some(rel) = util::relative_to(&abs_s, &util::slash(ctx.project_root)) {
        if !rel.is_empty() && glob_match(pattern, &rel) {
            return true;
        }
    }
    false
}

const SHELL_OPERATORS: &[&str] = &["&&", "||", ";", "|", "`", "$(", ">", "<", "\n", "&"];

fn has_shell_operators(cmd: &str) -> bool {
    SHELL_OPERATORS.iter().any(|op| cmd.contains(op))
}

fn split_shell(cmd: &str) -> Vec<String> {
    let mut parts = vec![cmd.to_string()];
    for op in ["&&", "||", ";", "|", "\n", "&"] {
        parts = parts
            .iter()
            .flat_map(|p| p.split(op).map(str::to_string).collect::<Vec<_>>())
            .collect();
    }
    parts
        .into_iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// `*text*`: the command mentions `text` anywhere (ignoring case).
fn mention_pattern(pattern: &str) -> Option<&str> {
    let inner = pattern.strip_prefix('*')?.strip_suffix('*')?;
    (!inner.is_empty() && !inner.contains('*')).then_some(inner)
}

fn shell_cmd_matches(pattern: &str, cmd: &str) -> bool {
    if let Some(text) = mention_pattern(pattern) {
        return cmd.to_lowercase().contains(&text.to_lowercase());
    }
    let cmd = cmd.trim();
    match pattern.strip_suffix(":*") {
        Some(prefix) => {
            let prefix = prefix.trim();
            cmd == prefix
                || (cmd.starts_with(prefix) && cmd[prefix.len()..].starts_with(char::is_whitespace))
        }
        None => cmd == pattern.trim(),
    }
}

/// Does `r` apply to this call?
fn rule_matches(
    r: &PermissionRule,
    tool: &str,
    input: &Value,
    abs: Option<&Path>,
    ctx: &DecideCtx,
) -> bool {
    if !tool_matches(&r.tool, tool) {
        return false;
    }
    let Some(pattern) = &r.pattern else {
        return true;
    };
    if pattern == "*" {
        return true;
    }
    if is_file_tool(tool) {
        return match abs {
            Some(a) => file_pattern_matches(pattern, a, ctx),
            // Glob/Grep without a path search the workspace.
            None => !is_edit_tool(tool) && (pattern == "**" || pattern == "{workspace}/**"),
        };
    }
    if is_shell_tool(tool) {
        let cmd = input.get("command").and_then(Value::as_str).unwrap_or("");
        if mention_pattern(pattern).is_some() {
            return shell_cmd_matches(pattern, cmd);
        }
        return match r.action {
            // An allow covers exactly one simple command.
            RuleAction::Allow => !has_shell_operators(cmd) && shell_cmd_matches(pattern, cmd),
            // Ask/deny match if any part of a compound command matches.
            _ => split_shell(cmd)
                .iter()
                .any(|part| shell_cmd_matches(pattern, part)),
        };
    }
    false
}

/// Decide a tool call. Evaluation order: protected rules, `session_rules`, then the
/// compiled card/user/preset rules. Any matching deny wins, otherwise the first match.
pub fn decide(
    compiled: &CompiledAgreement,
    session_rules: &[PermissionRule],
    ctx: &DecideCtx,
    tool: &str,
    input: &Value,
) -> Verdict {
    let abs = target_path(tool, input, ctx.workspace);
    let path = abs.as_ref().map(|a| {
        util::relative_to(&util::slash(a), &util::slash(ctx.workspace))
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| util::slash(a))
    });
    let inside = abs
        .as_ref()
        .map(|a| util::relative_to(&util::slash(a), &util::slash(ctx.workspace)).is_some())
        .unwrap_or(true);
    if tool == "Grep" && abs.as_deref().is_some_and(|a| searches_appdata(a, ctx)) {
        return Verdict {
            action: RuleAction::Deny,
            rule: Some(rule(
                RuleAction::Deny,
                "Grep",
                Some("{appdata}"),
                "user-only: searching there would read the caller token and the agreement",
                RuleSource::Protected,
            )),
            path,
            abs_path: abs,
            reason: "user-only: searching there would read the caller token and the agreement"
                .to_string(),
        };
    }
    let ordered = compiled
        .rules
        .iter()
        .filter(|r| r.source == RuleSource::Protected)
        .chain(session_rules.iter())
        .chain(
            compiled
                .rules
                .iter()
                .filter(|r| r.source != RuleSource::Protected),
        );
    let matching: Vec<&PermissionRule> = ordered
        .filter(|r| rule_matches(r, tool, input, abs.as_deref(), ctx))
        .collect();
    let chosen = matching
        .iter()
        .find(|r| r.action == RuleAction::Deny)
        .or_else(|| matching.first())
        .copied();
    let (mut action, rule, mut reason) = match chosen {
        Some(r) => (
            r.action,
            Some(r.clone()),
            r.reason.clone().unwrap_or_else(|| rule_line(r)),
        ),
        None => (compiled.default_action, None, "no rule matches".to_string()),
    };
    if action == RuleAction::Allow && is_edit_tool(tool) && !inside {
        action = RuleAction::Ask;
        reason = "edit outside the workspace".to_string();
    }
    Verdict {
        action,
        rule,
        path,
        abs_path: abs,
        reason,
    }
}

/// A content search rooted at app data, above it, or inside it (outside the workspace).
fn searches_appdata(target: &Path, ctx: &DecideCtx) -> bool {
    let t = util::slash(target);
    let app = util::slash(ctx.appdata);
    if util::relative_to(&app, &t).is_some() {
        return true; // app data itself or an ancestor
    }
    util::relative_to(&t, &app).is_some()
        && util::relative_to(&t, &util::slash(ctx.workspace)).is_none()
}

/// One-line summary of a tool call, e.g. `Write src/main.rs` or `Bash: cargo test`.
pub fn summarize_call(tool: &str, input: &Value, path: Option<&str>) -> String {
    if let Some(p) = path {
        return format!("{tool} {p}");
    }
    if let Some(c) = input.get("command").and_then(Value::as_str) {
        return format!("{tool}: {}", util::one_line(c, 120));
    }
    if let Some(u) = input.get("url").and_then(Value::as_str) {
        return format!("{tool} {u}");
    }
    tool.to_string()
}

/// "Always allow" suggestions for a request, narrowest first.
pub fn suggestions(tool: &str, input: &Value, path: Option<&str>) -> Vec<PermissionRule> {
    let mk = |t: &str, p: Option<String>, why: &str| PermissionRule {
        action: RuleAction::Allow,
        tool: t.to_string(),
        pattern: p,
        reason: Some(why.to_string()),
        source: RuleSource::Session,
    };
    let mut out = Vec::new();
    if is_shell_tool(tool) {
        if let Some(cmd) = input.get("command").and_then(Value::as_str) {
            let cmd = cmd.trim();
            if !has_shell_operators(cmd) {
                out.push(mk(tool, Some(cmd.to_string()), "this exact command"));
                let words: Vec<&str> = cmd.split_whitespace().collect();
                if words.len() >= 2 {
                    out.push(mk(
                        tool,
                        Some(format!("{} {}:*", words[0], words[1])),
                        "commands starting like this",
                    ));
                }
            }
        }
    } else if is_file_tool(tool) {
        if let Some(p) = path {
            let abs = Path::new(p).is_absolute() || p.starts_with('/');
            if !abs {
                out.push(mk(tool, Some(p.to_string()), "this file"));
                if let Some((dir, _)) = p.rsplit_once('/') {
                    out.push(mk(tool, Some(format!("{dir}/**")), "this folder"));
                }
            } else {
                out.push(mk(tool, Some(p.to_string()), "this file"));
            }
        }
        if is_edit_tool(tool) {
            out.push(mk("@edit", Some("**".into()), "all edits in the workspace"));
        }
    } else {
        out.push(mk(tool, None, "this tool"));
    }
    out
}

// ---------------------------------------------------------------------------
// file

const FILE_HEADER: &str = "# Agentic Driver working agreement. User-only: change it in the app\n# (agreement.set). Changes made behind the app's back are reverted.\n";

/// Text of `agreement.toml`: a commented, human-readable compilation followed by the
/// data.
pub fn render_file(a: &WorkingAgreement) -> CoreResult<String> {
    let compiled = compile(a, None, None, None);
    let mut s = String::from(FILE_HEADER);
    s.push_str("#\n# Effective rules for the default preset:\n");
    for line in &compiled.summary {
        s.push_str(&format!("#   {line}\n"));
    }
    s.push('\n');
    s.push_str(
        &toml::to_string_pretty(a)
            .map_err(|e| CoreError::Other(anyhow::anyhow!("serialize agreement: {e}")))?,
    );
    Ok(s)
}

pub fn parse_file(text: &str) -> CoreResult<WorkingAgreement> {
    toml::from_str(text).map_err(|e| CoreError::invalid_params(format!("agreement.toml: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ctx<'a>(ws: &'a Path, root: &'a Path, app: &'a Path) -> DecideCtx<'a> {
        DecideCtx {
            workspace: ws,
            project_root: root,
            appdata: app,
        }
    }

    fn paths() -> (PathBuf, PathBuf, PathBuf) {
        if cfg!(windows) {
            (
                PathBuf::from(r"C:\data\agentic-driver\wt\p-1\s1"),
                PathBuf::from(r"C:\repos\app"),
                PathBuf::from(r"C:\data\agentic-driver"),
            )
        } else {
            (
                PathBuf::from("/data/agentic-driver/wt/p-1/s1"),
                PathBuf::from("/repos/app"),
                PathBuf::from("/data/agentic-driver"),
            )
        }
    }

    #[test]
    fn implementer_compiles_to_flags() {
        let a = WorkingAgreement::default();
        let c = compile(&a, None, None, None);
        assert_eq!(c.preset, Preset::Implementer);
        assert_eq!(c.workspace, WorkspaceKind::Worktree);
        assert_eq!(c.baseline, BaselineMode::AcceptEdits);
        assert_eq!(c.rules[0].source, RuleSource::Protected);
        let args = &c.backend_args["claude-code"];
        assert_eq!(
            &args[..2],
            &["--permission-mode".to_string(), "acceptEdits".to_string()]
        );
        assert!(args.contains(&"Bash(git status:*)".to_string()));
        assert!(args.contains(&"Edit(.driver/project.toml)".to_string()));
        assert!(args.contains(&"Write(.driver/board/**)".to_string()));
        // Plugins are written by agents; activation and capabilities stay with the user.
        assert!(!args.iter().any(|a| a.contains(".driver/plugins")));
        // The gateway tool is allowed; the core checks each call inside it.
        assert!(args.contains(&"mcp__driver__driver".to_string()));
        // App-data protection is absolute: enforced by the core, not passed to the CLI.
        assert!(!args.iter().any(|a| a.contains("appdata")));
        assert!(c
            .summary
            .iter()
            .any(|l| l.starts_with("deny @edit .driver/project.toml")));
    }

    /// Updating its branch (`git merge <base>`, conflict resolution, commit) needs no
    /// permission prompt in an implementer's own worktree; remotes stay asked.
    #[test]
    fn implementer_git_in_worktree() {
        let (ws, root, app) = paths();
        let cx = ctx(&ws, &root, &app);
        let c = compile(
            &WorkingAgreement::default(),
            Some(Preset::Implementer),
            None,
            None,
        );
        let args = &c.backend_args["claude-code"];
        for g in ["add", "commit", "merge", "rebase", "checkout"] {
            assert!(
                args.contains(&format!("Bash(git {g}:*)")),
                "{g} allowed: {args:?}"
            );
        }
        let settings = args.iter().find(|a| a.starts_with('{')).unwrap();
        for g in ["push", "pull", "fetch", "remote"] {
            assert!(settings.contains(&format!("Bash(git {g}:*)")), "{g} asked");
        }
        // Visible in the agreement view.
        assert!(c.summary.iter().any(|l| l
            == "allow @shell git merge:* (implementer: git inside its own worktree) [preset]"));
        assert!(c
            .summary
            .iter()
            .any(|l| l == "ask @shell git push:* (touches a remote) [preset]"));
        let bash = |cmd: &str| json!({ "command": cmd });
        for cmd in [
            "git merge main",
            "git add -A",
            "git commit -m \"Merge main\"",
            "git rebase --continue",
            "git checkout --theirs src/lib.rs",
            "git status",
        ] {
            assert_eq!(
                decide(&c, &[], &cx, "Bash", &bash(cmd)).action,
                RuleAction::Allow,
                "{cmd}"
            );
        }
        for cmd in [
            "git push origin driver/s1",
            "git pull",
            "git fetch origin",
            "git remote add x y",
            "git add -A && git push",
        ] {
            assert_eq!(
                decide(&c, &[], &cx, "Bash", &bash(cmd)).action,
                RuleAction::Ask,
                "{cmd}"
            );
        }
        // Other presets do not get them.
        for p in [Preset::Pair, Preset::Advisor, Preset::Reviewer] {
            let o = compile(&WorkingAgreement::default(), Some(p), None, None);
            assert_eq!(
                decide(&o, &[], &cx, "Bash", &bash("git commit -m x")).action,
                RuleAction::Ask,
                "{p:?}"
            );
        }
    }

    #[test]
    fn advisor_removes_edit_tools() {
        let c = compile(
            &WorkingAgreement::default(),
            Some(Preset::Advisor),
            None,
            None,
        );
        let args = &c.backend_args["claude-code"];
        assert_eq!(args[1], "default");
        let i = args.iter().position(|a| a == "--disallowedTools").unwrap();
        for t in EDIT_TOOLS {
            assert!(args[i..].contains(&t.to_string()));
        }
        assert_eq!(c.workspace, WorkspaceKind::Checkout);
    }

    #[test]
    fn pair_asks_and_card_override() {
        let mut a = WorkingAgreement::default();
        a.rules.push(PermissionRule {
            action: RuleAction::Allow,
            tool: "Bash".into(),
            pattern: Some("cargo test:*".into()),
            reason: None,
            source: RuleSource::User,
        });
        a.cards.insert(
            CardId::new("card-1"),
            driver_proto::CardOverride {
                preset: Some(Preset::Pair),
                rules: vec![],
            },
        );
        let c = compile(&a, None, Some(&CardId::new("card-1")), None);
        assert_eq!(c.preset, Preset::Pair);
        let args = &c.backend_args["claude-code"];
        let settings = args.iter().find(|a| a.starts_with('{')).unwrap();
        assert!(settings.contains("\"Edit\""));
        assert!(args.contains(&"Bash(cargo test:*)".to_string()));
        // The file round-trips, card keys included.
        let text = render_file(&a).unwrap();
        assert!(text.contains("# Effective rules"));
        assert_eq!(parse_file(&text).unwrap(), a);
    }

    #[test]
    fn decisions() {
        let (ws, root, app) = paths();
        let cx = ctx(&ws, &root, &app);
        let c = compile(
            &WorkingAgreement::default(),
            Some(Preset::Implementer),
            None,
            None,
        );
        let file = |p: &Path| json!({ "file_path": p.to_string_lossy() });

        // Edit inside the worktree: allowed (even though the worktree is in app data).
        let v = decide(&c, &[], &cx, "Write", &file(&ws.join("src/main.rs")));
        assert_eq!(v.action, RuleAction::Allow);
        assert_eq!(v.path.as_deref(), Some("src/main.rs"));
        // Protected path inside the worktree.
        let v = decide(
            &c,
            &[],
            &cx,
            "Edit",
            &file(&ws.join(".driver/project.toml")),
        );
        assert_eq!(v.action, RuleAction::Deny);
        // Protected path in the user's checkout.
        let v = decide(
            &c,
            &[],
            &cx,
            "Edit",
            &file(&root.join(".driver/checks/ci.toml")),
        );
        assert_eq!(v.action, RuleAction::Deny);
        // App data outside the workspace, also through `..`.
        let v = decide(
            &c,
            &[],
            &cx,
            "Write",
            &file(&app.join("projects/p-1/agreement.toml")),
        );
        assert_eq!(v.action, RuleAction::Deny);
        let sneaky = json!({ "file_path": "../../agreement.toml" });
        let v = decide(&c, &[], &cx, "Write", &sneaky);
        assert_eq!(v.action, RuleAction::Deny);
        // Other edits outside the workspace are asked.
        let v = decide(&c, &[], &cx, "Write", &file(&root.join("src/lib.rs")));
        assert_eq!(v.action, RuleAction::Ask);
        // Shell.
        let bash = |cmd: &str| json!({ "command": cmd });
        assert_eq!(
            decide(&c, &[], &cx, "Bash", &bash("git status")).action,
            RuleAction::Allow
        );
        assert_eq!(
            decide(&c, &[], &cx, "Bash", &bash("git status --short")).action,
            RuleAction::Allow
        );
        assert_eq!(
            decide(&c, &[], &cx, "Bash", &bash("git statusx")).action,
            RuleAction::Ask
        );
        assert_eq!(
            decide(&c, &[], &cx, "Bash", &bash("git status && rm -rf /")).action,
            RuleAction::Ask
        );
        assert_eq!(
            decide(&c, &[], &cx, "Bash", &bash("git log $(rm x)")).action,
            RuleAction::Ask
        );
        assert_eq!(
            decide(&c, &[], &cx, "Bash", &bash("cargo test")).action,
            RuleAction::Ask
        );
        // A session rule ("always allow") decides before the preset.
        let s = suggestions("Bash", &bash("cargo test --all"), None);
        assert_eq!(s[1].pattern.as_deref(), Some("cargo test:*"));
        let v = decide(&c, &s[1..2], &cx, "Bash", &bash("cargo test --workspace"));
        assert_eq!(v.action, RuleAction::Allow);
        assert_eq!(v.rule.unwrap().source, RuleSource::Session);
        // A user deny on part of a compound command wins.
        let mut a = WorkingAgreement::default();
        a.rules.push(PermissionRule {
            action: RuleAction::Deny,
            tool: "@shell".into(),
            pattern: Some("git push:*".into()),
            reason: Some("no pushing".into()),
            source: RuleSource::User,
        });
        let c2 = compile(&a, None, None, None);
        let v = decide(
            &c2,
            &s,
            &cx,
            "Bash",
            &bash("git status; git push origin main"),
        );
        assert_eq!(v.action, RuleAction::Deny);
        assert_eq!(v.reason, "no pushing");

        // Pair: edits asked; always-allow for the folder overrides the preset ask.
        let p = compile(&WorkingAgreement::default(), Some(Preset::Pair), None, None);
        let cxp = ctx(&root, &root, &app);
        let v = decide(&p, &[], &cxp, "Edit", &file(&root.join("src/a.rs")));
        assert_eq!(v.action, RuleAction::Ask);
        let sug = suggestions("Edit", &file(&root.join("src/a.rs")), v.path.as_deref());
        assert_eq!(sug[1].pattern.as_deref(), Some("src/**"));
        let v = decide(&p, &sug[1..2], &cxp, "Edit", &file(&root.join("src/b.rs")));
        assert_eq!(v.action, RuleAction::Allow);
        // Advisor: edits denied, reads in the workspace allowed, reads elsewhere asked.
        let adv = compile(
            &WorkingAgreement::default(),
            Some(Preset::Advisor),
            None,
            None,
        );
        assert_eq!(
            decide(&adv, &[], &cxp, "Write", &file(&root.join("x"))).action,
            RuleAction::Deny
        );
        assert_eq!(
            decide(&adv, &[], &cxp, "Read", &file(&root.join("x"))).action,
            RuleAction::Allow
        );
        assert_eq!(
            decide(&adv, &[], &cxp, "Read", &file(&app.join("x"))).action,
            RuleAction::Ask
        );
        assert_eq!(
            decide(&adv, &[], &cxp, "Grep", &json!({"pattern": "x"})).action,
            RuleAction::Allow
        );
        assert_eq!(
            decide(&adv, &[], &cxp, "WebFetch", &json!({"url": "https://x"})).action,
            RuleAction::Ask
        );

        // Secrets and user-only state in app data: not even readable.
        for p in [
            app.join("core.token"),
            app.join("projects/p-1/agreement.toml"),
            app.join("projects/p-1/sessions/s1/mcp.json"),
        ] {
            for cx in [&cx, &cxp] {
                let v = decide(&c, &[], cx, "Read", &file(&p));
                assert_eq!(v.action, RuleAction::Deny, "{}", p.display());
                assert_eq!(v.rule.unwrap().source, RuleSource::Protected);
            }
        }
        // Content searches over app data or above it are refused; the worktree is fine.
        let grep = |p: &Path| json!({"pattern": "x", "path": p.to_string_lossy()});
        for p in [
            app.clone(),
            app.parent().unwrap().to_path_buf(),
            app.join("projects"),
        ] {
            let v = decide(&c, &[], &cx, "Grep", &grep(&p));
            assert_eq!(v.action, RuleAction::Deny, "{}", p.display());
        }
        assert_eq!(
            decide(&c, &[], &cx, "Grep", &grep(&ws.join("src"))).action,
            RuleAction::Allow
        );
        assert_eq!(
            decide(&c, &[], &cx, "Grep", &json!({"pattern": "x"})).action,
            RuleAction::Allow
        );
        // Shell commands that mention the token file, in any part, any case.
        for cmd in [
            "cat ~/AppData/Local/agentic-driver/CORE.TOKEN",
            "git status; type core.token",
        ] {
            let v = decide(&c, &[], &cx, "Bash", &bash(cmd));
            assert_eq!(v.action, RuleAction::Deny, "{cmd}");
        }
        assert!(!shell_cmd_matches("*core.token*", "cargo test"));
    }

    #[test]
    fn appdata_denies_for_the_cli() {
        assert_eq!(
            claude_abs_path(Path::new(r"\\?\C:\Users\x\AppData\Local\agentic-driver\")),
            "//c/Users/x/AppData/Local/agentic-driver"
        );
        assert_eq!(
            claude_abs_path(Path::new("/home/x/.local/share/agentic-driver")),
            "//home/x/.local/share/agentic-driver"
        );
        let c = compile(
            &WorkingAgreement::default(),
            Some(Preset::Implementer),
            None,
            None,
        );
        let d = claude_appdata_denies(&c, Path::new("C:/data/agentic-driver"));
        for want in [
            "Edit(//c/data/agentic-driver/core.token)",
            "Edit(//c/data/agentic-driver/projects/**)",
            "Edit(//c/data/agentic-driver/logs/**)",
            "Read(//c/data/agentic-driver/core.token)",
            "Read(//c/data/agentic-driver/projects/*/agreement.toml*)",
            "Read(//c/data/agentic-driver/projects/*/sessions/**)",
        ] {
            assert!(d.iter().any(|s| s == want), "{want} missing from {d:?}");
        }
        // Never the whole app data: the worktree is in it.
        assert!(!d
            .iter()
            .any(|s| s.contains("agentic-driver/**") || s.contains("/wt")));
        assert!(claude_appdata_denies(&c, Path::new("C:/a[1]/x")).is_empty());
    }

    fn user_rule(action: RuleAction, tool: &str, pattern: Option<&str>) -> PermissionRule {
        rule(action, tool, pattern, "", RuleSource::User)
    }

    fn classifier(
        extra: Vec<PermissionRule>,
        preset: Preset,
    ) -> Result<ClassifierRules, String> {
        let a = WorkingAgreement {
            rules: extra,
            ..Default::default()
        };
        let c = compile(&a, Some(preset), None, None);
        claude_classifier_rules(
            &c,
            Path::new("C:/data/agentic-driver/wt/p-1/s1"),
            Path::new("C:/repos/app"),
            Path::new("C:/data/agentic-driver"),
        )
    }

    #[test]
    fn classifier_rules_keep_denies_and_asks() {
        let r = classifier(
            vec![
                user_rule(RuleAction::Deny, "@read", Some("secrets/**")),
                user_rule(RuleAction::Deny, "@shell", Some("rm -rf:*")),
                user_rule(RuleAction::Deny, "WebFetch", None),
                user_rule(RuleAction::Deny, "@edit", Some("{workspace}/generated/**")),
                user_rule(RuleAction::Deny, "Read", Some("C:/secret/**")),
                user_rule(RuleAction::Deny, "driver:board.create", None),
                user_rule(RuleAction::Ask, "@read", Some("**")),
                user_rule(RuleAction::Allow, "@shell", Some("cargo test:*")),
            ],
            Preset::Implementer,
        )
        .unwrap();
        for want in [
            // Protected, in the session's workspace and in the project root.
            "Edit(.driver/project.toml)",
            "Edit(//c/repos/app/.driver/project.toml)",
            "Edit(//c/repos/app/.driver/guidelines/**)",
            "Bash(*core.token*)",
            "PowerShell(*core.token*)",
            "Read(//c/data/agentic-driver/core.token)",
            "Read(//c/data/agentic-driver/projects/*/agreement.toml*)",
            "Edit(//c/data/agentic-driver/projects/**)",
            // The user's.
            "Read(secrets/**)",
            "Read(//c/repos/app/secrets/**)",
            "Bash(rm -rf:*)",
            "PowerShell(rm -rf:*)",
            "WebFetch",
            "Edit(//c/data/agentic-driver/wt/p-1/s1/generated/**)",
            "Read(//c/secret/**)",
        ] {
            assert!(r.deny.iter().any(|d| d == want), "{want} missing from {:?}", r.deny);
        }
        for want in [
            "Bash(git push:*)",
            "PowerShell(git push:*)",
            "Bash(*.driver*)",
            "PowerShell(*.driver*)",
            "Bash(*agreement.toml*)",
            "PowerShell(*projects.toml*)",
            "Read",
            "Edit",
            "Write",
            "MultiEdit",
            "NotebookEdit",
        ] {
            assert!(r.ask.iter().any(|a| a == want), "{want} missing from {:?}", r.ask);
        }
        // Gateway rules stay with the core; allows are not repeated; no duplicates.
        assert!(!r.deny.iter().chain(&r.ask).any(|s| s.contains("driver:")));
        assert!(!r.deny.iter().chain(&r.ask).any(|s| s.contains("cargo test")));
        let mut seen = std::collections::HashSet::new();
        assert!(r.deny.iter().all(|d| seen.insert(d)));
        // Never the whole app data: the worktree is in it.
        assert!(!r.deny.iter().any(|s| s.ends_with("agentic-driver/**)")));
    }

    #[test]
    fn classifier_rules_refuse_what_the_cli_cannot_express() {
        for (tool, pattern) in [
            ("*", None),
            ("*", Some("*")),
            ("@read", Some("src/*.{pem,key}")),
            ("@edit", Some("src/?.rs")),
            ("@edit", Some("src/[ab].rs")),
            ("@read", Some("a:b")),
            ("@shell", Some("echo (x)")),
        ] {
            let e = classifier(
                vec![user_rule(RuleAction::Deny, tool, pattern)],
                Preset::Pair,
            )
            .expect_err(&format!("{tool} {pattern:?}"));
            assert!(e.starts_with("the rule \"deny "), "{e}");
        }
        // Asks too: they would otherwise be left to the classifier.
        assert!(classifier(
            vec![user_rule(RuleAction::Ask, "@read", Some("src/?.rs"))],
            Preset::Pair
        )
        .is_err());
        // Allows are never needed in CLI form.
        assert!(classifier(
            vec![user_rule(RuleAction::Allow, "@read", Some("src/?.rs"))],
            Preset::Pair
        )
        .is_ok());
        // A base path that would read as a pattern.
        let c = compile(&WorkingAgreement::default(), Some(Preset::Pair), None, None);
        let e = claude_classifier_rules(
            &c,
            Path::new("C:/w[1]/s"),
            Path::new("C:/w[1]/s"),
            Path::new("C:/data/agentic-driver"),
        )
        .unwrap_err();
        assert!(e.contains("cannot be written as a permission rule"), "{e}");
        // `*` with a pattern covers the file and shell tools, as in `decide`.
        let r = classifier(
            vec![user_rule(RuleAction::Deny, "*", Some("vault/**"))],
            Preset::Pair,
        )
        .unwrap();
        for want in ["Edit(vault/**)", "Read(vault/**)", "Bash(vault/**)", "PowerShell(vault/**)"] {
            assert!(r.deny.iter().any(|d| d == want), "{want} missing from {:?}", r.deny);
        }
    }
}
