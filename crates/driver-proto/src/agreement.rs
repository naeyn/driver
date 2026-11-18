//! Working agreement (spec "Working agreement"): a preset plus the user's own rules,
//! compiled into permission rules a person can read and a backend can enforce.
//!
//! The agreement is user-only state. It lives in `<appdata>/projects/<id>/agreement.toml`
//! and only `agreement.set` changes it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ids::CardId;

/// How much the agent does on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    /// Answers, explains, suggests. Read-only in the user's checkout.
    Advisor,
    /// Reviews the user's changes and comments. Read-only in the user's checkout.
    Reviewer,
    /// Small edits in the user's checkout; every edit is approved before it is written.
    /// One Pair session per checkout.
    Pair,
    /// Works a card from start to finish in its own git worktree; the changeset is
    /// reviewed before merge.
    Implementer,
}

impl Preset {
    pub const ALL: [Preset; 4] = [
        Preset::Advisor,
        Preset::Reviewer,
        Preset::Pair,
        Preset::Implementer,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Preset::Advisor => "advisor",
            Preset::Reviewer => "reviewer",
            Preset::Pair => "pair",
            Preset::Implementer => "implementer",
        }
    }

    /// Where a session with this preset works.
    pub fn workspace_kind(self) -> crate::session::WorkspaceKind {
        match self {
            Preset::Implementer => crate::session::WorkspaceKind::Worktree,
            _ => crate::session::WorkspaceKind::Checkout,
        }
    }
}

/// What a rule does with a matching tool call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    /// Run without asking.
    Allow,
    /// Ask the user (permission request in the inbox).
    Ask,
    /// Refuse; the agent gets the rule's reason as the error.
    Deny,
}

/// Where a rule came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleSource {
    /// Built into the preset.
    Preset,
    /// Added by the user to the project agreement.
    #[default]
    User,
    /// Added by a card override.
    Card,
    /// Trust-boundary rule the core always adds (user-only app data, protected
    /// `.driver/` paths). Cannot be removed.
    Protected,
    /// "Always allow" answered on a permission request; lasts for the session.
    Session,
}

/// One permission rule.
///
/// Matching (evaluated by the core on every permission request, and compiled into
/// backend flags where the backend supports the same rule):
///
/// * `tool` is a tool name (`Edit`, `Write`, `Bash`, `mcp__server__tool`), `*` for any
///   tool, or a group: `@edit` (Edit, Write, MultiEdit, NotebookEdit),
///   `@shell` (Bash, PowerShell), `@read` (Read, Glob, Grep, LS, NotebookRead).
/// * `pattern` for file tools is a glob on the target path (`**`, `*`, `?`), relative
///   to the session's workspace, or absolute with the tokens `{workspace}` and
///   `{appdata}`. For shell tools it is a command prefix: `git status:*` matches
///   `git status` followed by anything; without `:*` it must match exactly.
///   No pattern matches every call of the tool.
/// * Precedence: any matching `deny` wins. Otherwise the first matching rule in
///   evaluation order (protected, session, card, user, preset) decides, so a user rule
///   overrides the preset and "always allow" overrides both. Nothing matching falls
///   back to [`CompiledAgreement::default_action`].
/// * `{appdata}` rules never match the session's own workspace (implementer worktrees
///   live in app data). Edits outside the workspace are asked even when a rule allows
///   them.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PermissionRule {
    pub action: RuleAction,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Why the rule exists; shown to the user and, for denies, to the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default)]
    pub source: RuleSource,
}

/// The editable part of the agreement, as stored in `agreement.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkingAgreement {
    /// Base preset of the agreement view's compiled preview. `project.update_settings`
    /// keeps it equal to `ProjectSettings::default_preset`, which is what `session.start`
    /// falls back to.
    pub preset: Preset,
    /// The user's adjustments, applied on top of the preset.
    #[serde(default)]
    pub rules: Vec<PermissionRule>,
    /// Path globs whose changes may merge without review (stored; enforcement is M2+).
    #[serde(default)]
    pub review_waivers: Vec<String>,
    /// Per-card overrides keyed by card id.
    #[serde(default)]
    pub cards: BTreeMap<CardId, CardOverride>,
}

impl Default for WorkingAgreement {
    fn default() -> Self {
        WorkingAgreement {
            preset: Preset::Implementer,
            rules: Vec::new(),
            review_waivers: Vec::new(),
            cards: BTreeMap::new(),
        }
    }
}

/// Agreement override for one card.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CardOverride {
    /// Replaces the project preset for sessions on this card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<Preset>,
    /// Added after the project rules.
    #[serde(default)]
    pub rules: Vec<PermissionRule>,
}

/// Baseline mode handed to the backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaselineMode {
    /// Every edit and shell command not allowed by a rule is asked.
    Default,
    /// Edits inside the workspace are accepted without asking.
    AcceptEdits,
    /// Planning only, no execution.
    Plan,
}

/// Fully resolved permissions for one preset (and optional card) in one workspace kind.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompiledAgreement {
    pub preset: Preset,
    pub workspace: crate::session::WorkspaceKind,
    pub baseline: BaselineMode,
    /// Effective rules in evaluation order: protected, session, card, user, preset.
    /// (Session rules are added at runtime and are not part of a compile result.)
    pub rules: Vec<PermissionRule>,
    /// Action for tool calls no rule matches.
    pub default_action: RuleAction,
    /// One line per rule, e.g. `deny Write .driver/project.toml (user-only)`.
    pub summary: Vec<String>,
    /// Backend flags the rules compile into, per backend id, for transparency.
    #[serde(default)]
    pub backend_args: BTreeMap<String, Vec<String>>,
}
