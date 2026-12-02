//! Maps `driver-proto` wire types onto the shell's view-model types (`core::types`).
//!
//! Pure functions only; `core::real` calls them on every response and notification.

use std::path::PathBuf;

use driver_proto as p;
use driver_proto::event::{EventData, MessageOrigin, TurnOutcome};
use driver_proto::rpc::RpcError;

use super::types::*;
use super::CoreError;

// ---------------------------------------------------------------------------------------------
// Projects

pub fn settings(s: &p::project::ProjectSettings) -> ProjectSettings {
    ProjectSettings {
        default_backend: Backend::ClaudeCode,
        default_preset: preset(s.default_preset),
        default_model: s.default_model.clone().unwrap_or_default(),
        default_effort: s.default_effort,
        default_advisor_model: s.default_advisor_model.clone(),
        merge_style: match s.merge_style {
            p::project::MergeStyle::Squash => MergeStyle::Squash,
            p::project::MergeStyle::Merge => MergeStyle::MergeCommit,
        },
        inherit_user_mcp: s.inherit_user_mcp,
        keep_driver_local: s.commit_rule == p::project::CommitRule::ExcludeLocally,
        session_cap: s.session_cap,
        max_tool_result_tokens: s.max_tool_result_tokens,
        audit: s.audit.clone(),
        permission_classifier: s.permission_classifier,
        worktree_setup: s.worktree_setup.clone(),
        auto_resolve_conflicts: s.auto_resolve_conflicts,
        commit_accepted_proposals: s.commit_accepted_proposals,
        usage_limit_action: s.usage_limit_action,
        keep_awake: s.keep_awake,
        plan_parallel: s.plan_parallel,
        manager: s.manager.clone(),
    }
}

/// Applies the shell-editable fields onto the core's settings, keeping the ones the shell does
/// not show (session cap).
pub fn settings_to_proto(s: &ProjectSettings, base: &p::project::ProjectSettings) -> p::project::ProjectSettings {
    let mut out = base.clone();
    out.default_backend = p::ids::BackendId::claude_code();
    out.default_preset = preset_to_proto(s.default_preset);
    out.default_model = Some(s.default_model.trim().to_string()).filter(|m| !m.is_empty());
    out.default_effort = s.default_effort;
    out.default_advisor_model = s.default_advisor_model.clone().filter(|a| !a.trim().is_empty());
    out.merge_style = merge_style_to_proto(s.merge_style);
    out.inherit_user_mcp = s.inherit_user_mcp;
    out.commit_rule = if s.keep_driver_local { p::project::CommitRule::ExcludeLocally } else { p::project::CommitRule::Commit };
    out.session_cap = s.session_cap.filter(|n| *n > 0);
    out.max_tool_result_tokens = s.max_tool_result_tokens;
    out.audit = s.audit.clone();
    out.permission_classifier = s.permission_classifier;
    out.worktree_setup = s.worktree_setup.as_deref().map(str::trim).filter(|c| !c.is_empty()).map(str::to_string);
    out.auto_resolve_conflicts = s.auto_resolve_conflicts;
    out.commit_accepted_proposals = s.commit_accepted_proposals;
    out.usage_limit_action = s.usage_limit_action;
    out.keep_awake = s.keep_awake;
    out.plan_parallel = s.plan_parallel.filter(|n| *n > 0);
    out.manager = manager_settings_to_proto(&s.manager);
    out
}

/// The manager's settings as the core takes them: blank text fields are no value.
fn manager_settings_to_proto(m: &ManagerSettings) -> ManagerSettings {
    let text = |v: &Option<String>| v.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
    ManagerSettings {
        card_filter: text(&m.card_filter),
        model: text(&m.model),
        session_model: text(&m.session_model),
        budget_percent: m.budget_percent.min(100),
        ..m.clone()
    }
}

/// A `manager_report` event as a report of the Manager view; `None` for any other event.
pub fn manager_report(ev: &p::event::Event) -> Option<ManagerReport> {
    let EventData::ManagerReport { summary, details, needs_user } = &ev.data else { return None };
    Some(ManagerReport {
        seq: ev.seq,
        session_id: ev.session_id.as_ref().map(|s| s.0.clone()).unwrap_or_default(),
        at_ms: parse_rfc3339_ms(&ev.at).unwrap_or(0),
        summary: summary.clone(),
        details: details.clone(),
        needs_user: *needs_user,
    })
}

/// The markdown a report shows in the manager's transcript: the summary in bold, the details
/// below.
pub fn manager_report_markdown(summary: &str, details: &str, needs_user: bool) -> String {
    let mut out = format!("**{}**", summary.trim());
    if needs_user {
        out.push_str("\n\n*Needs you.*");
    }
    if !details.trim().is_empty() {
        out.push_str("\n\n");
        out.push_str(details.trim());
    }
    out
}

pub fn manager_info(m: p::methods::ManagerInfo) -> ManagerInfo {
    ManagerInfo { instructions: m.instructions, path: m.path, session: m.session.map(|s| s.id.0) }
}

pub fn merge_style_to_proto(m: MergeStyle) -> p::project::MergeStyle {
    match m {
        MergeStyle::Squash => p::project::MergeStyle::Squash,
        MergeStyle::MergeCommit => p::project::MergeStyle::Merge,
    }
}

pub fn project(pr: &p::project::Project) -> ProjectInfo {
    ProjectInfo {
        id: pr.id.0.clone(),
        name: pr.name.clone(),
        root: PathBuf::from(&pr.root),
        base_branch: pr.current_branch.clone().unwrap_or_else(|| "HEAD (detached)".into()),
        settings: settings(&pr.settings),
        has_commits: pr.has_commits,
    }
}

pub fn recent(pr: &p::project::Project) -> RecentProject {
    RecentProject {
        name: pr.name.clone(),
        path: PathBuf::from(&pr.root),
        last_opened: if pr.open { "open".into() } else { String::new() },
    }
}

pub fn preset(pr: p::agreement::Preset) -> Preset {
    match pr {
        p::agreement::Preset::Advisor => Preset::Advisor,
        p::agreement::Preset::Reviewer => Preset::Reviewer,
        p::agreement::Preset::Pair => Preset::Pair,
        p::agreement::Preset::Implementer => Preset::Implementer,
    }
}

pub fn preset_to_proto(pr: Preset) -> p::agreement::Preset {
    match pr {
        Preset::Advisor => p::agreement::Preset::Advisor,
        Preset::Reviewer => p::agreement::Preset::Reviewer,
        Preset::Pair => p::agreement::Preset::Pair,
        Preset::Implementer => p::agreement::Preset::Implementer,
    }
}

// ---------------------------------------------------------------------------------------------
// Board

pub fn column(s: p::board::CardState) -> Column {
    match s {
        p::board::CardState::Backlog => Column::Backlog,
        p::board::CardState::Ready => Column::Ready,
        p::board::CardState::InProgress => Column::InProgress,
        p::board::CardState::Review => Column::Review,
        p::board::CardState::Done => Column::Done,
    }
}

pub fn column_to_proto(c: Column) -> p::board::CardState {
    match c {
        Column::Backlog => p::board::CardState::Backlog,
        Column::Ready => p::board::CardState::Ready,
        Column::InProgress => p::board::CardState::InProgress,
        Column::Review => p::board::CardState::Review,
        Column::Done => p::board::CardState::Done,
    }
}

/// `position` is the card's index in the core's board order (`card.list` / `project.snapshot`
/// return cards sorted). Cards without a stored order sort after ordered ones, like the core.
pub fn card(c: &p::board::Card, position: usize) -> Card {
    Card {
        id: c.id.0.clone(),
        title: c.title.clone(),
        description_md: c.description.clone(),
        acceptance_md: c.acceptance.clone(),
        column: column(c.state),
        rank: c.order.unwrap_or(i64::MAX / 2 + position as i64),
        agent_authored: c.author == p::board::Author::Agent,
        session_id: c.sessions.last().map(|s| s.0.clone()),
        // The protocol has no "created by" yet; an agent-written card's first session is the
        // reverse-mode session that wrote it (other cards it wrote are not linked).
        created_by_session: (c.author == p::board::Author::Agent).then(|| c.sessions.first().map(|s| s.0.clone())).flatten(),
        follows: c.follows.as_ref().map(|f| f.0.clone()),
        depends_on: c.depends_on.iter().map(|d| d.0.clone()).collect(),
        parent: c.parent.as_ref().map(|p| p.0.clone()),
        model: c.model.clone(),
        effort: c.effort,
    }
}

// ---------------------------------------------------------------------------------------------
// Sessions

pub fn session_state(s: p::session::SessionState) -> SessionState {
    use p::session::SessionState as S;
    match s {
        S::Starting => SessionState::Starting,
        S::Running => SessionState::Running,
        S::WaitingPermission => SessionState::WaitingPermission,
        S::WaitingAnswer => SessionState::WaitingAnswer,
        S::Idle => SessionState::Idle,
        S::Interrupted => SessionState::Interrupted,
        S::TakenOver => SessionState::TakenOver,
        S::Finished => SessionState::Finished,
        S::Failed => SessionState::Failed,
    }
}

pub fn usage(u: &p::session::Usage, duration_ms: u64) -> Usage {
    Usage {
        input_tokens: u.input_tokens + u.cache_creation_tokens,
        output_tokens: u.output_tokens,
        cache_read_tokens: u.cache_read_tokens,
        cost_usd: u.cost_usd,
        duration_ms,
    }
}

pub fn session(s: &p::session::Session, pending_permission: Option<InboxId>) -> Session {
    Session {
        id: s.id.0.clone(),
        card_id: s.card_id.as_ref().map(|c| c.0.clone()),
        title: s.title.clone(),
        backend: Backend::ClaudeCode,
        preset: preset(s.preset),
        model: s.reported_model.clone().or_else(|| s.model.clone()).unwrap_or_else(|| "default".into()),
        model_choice: s.model.clone(),
        effort: s.effort,
        advisor_model: s.advisor_model.clone(),
        state: session_state(s.state),
        workspace: PathBuf::from(&s.workspace.path),
        branch: s.workspace.branch.clone(),
        started: time_ago(&s.created),
        created_at: s.created.clone(),
        usage: usage(&s.usage, 0),
        pending_permission,
        error: s.error.clone(),
        changeset_id: s.changeset_id.as_ref().map(|c| c.0.clone()),
        stopping: s.stopping,
        live: s.live,
        tool_scope: s.tool_scope,
        parent_session: s.parent_session.as_ref().map(|p| p.0.clone()),
        reverse: s.cards.is_some(),
        token_gate: s.token_gate,
        permission_classifier: s.permission_classifier,
        archived: s.archived,
        usage_limit: s.usage_limit.clone(),
        goal: s.goal.clone(),
    }
}

pub fn brief(b: &p::session::HandoffBrief) -> HandoffBrief {
    HandoffBrief {
        task: b.task.clone(),
        workspace: PathBuf::from(&b.workspace.path),
        files_touched: b
            .files_touched
            .iter()
            .map(|f| {
                if f.additions + f.deletions > 0 {
                    format!("{} (+{} −{})", f.path, f.additions, f.deletions)
                } else {
                    f.path.clone()
                }
            })
            .collect(),
        last_plan: b.last_plan.clone(),
        failing_checks: b.failing_checks.clone(),
        open_permissions: b.open_permission_requests.iter().map(|r| tool_summary(&r.tool_name, &r.summary)).collect(),
    }
}

/// "Edit calc.py" from tool `Edit` and summary `Edit calc.py` (the core's summaries already
/// start with the tool name, sometimes followed by a colon); otherwise "Tool summary".
pub fn tool_summary(tool_name: &str, summary: &str) -> String {
    let summary = summary.trim();
    match summary.strip_prefix(tool_name) {
        Some("") => tool_name.to_string(),
        Some(rest) if rest.starts_with(':') || rest.starts_with(' ') => {
            format!("{tool_name} {}", rest.trim_start_matches(':').trim_start())
        }
        _ if summary.is_empty() => tool_name.to_string(),
        _ => format!("{tool_name} {summary}"),
    }
}

/// When the event happened, and its meaning for the Trails view.
pub fn event_meta(ev: &p::event::Event) -> EventMeta {
    let signal = match &ev.data {
        EventData::PermissionRequested { .. } | EventData::QuestionAsked { .. } => Some(Signal::Waiting),
        EventData::PermissionDecided { .. } | EventData::PermissionCancelled { .. } | EventData::QuestionResolved { .. } => Some(Signal::Answered),
        EventData::ChangesetUpdated { stats, .. } => Some(Signal::Changeset { additions: stats.additions, deletions: stats.deletions }),
        EventData::CheckRun { status, .. } => Some(Signal::Check { passed: matches!(status, p::audit::CheckStatus::Passed) }),
        EventData::TurnEnded { outcome, usage: u, .. } => {
            Some(Signal::TurnEnded { completed: matches!(outcome, TurnOutcome::Completed), output_tokens: u.output_tokens })
        }
        EventData::Error { .. } => Some(Signal::Error),
        _ => None,
    };
    EventMeta { at_ms: parse_rfc3339_ms(&ev.at).unwrap_or(0), signal }
}

/// A task's description as one short line (Bash tasks carry the whole command).
fn task_label(description: &str) -> String {
    let line = description.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if line.chars().count() > 80 {
        format!("{}…", line.chars().take(79).collect::<String>())
    } else {
        line.to_string()
    }
}

/// Where the shell finds the core's image blobs. A reference that is not a SHA-256 hash of
/// an accepted image type is skipped, so an odd event can never point the system viewer at
/// some other file.
fn image_files(images: &[p::ImageRef]) -> Vec<ImageFile> {
    let dir = super::blob_dir().unwrap_or_default();
    images
        .iter()
        .filter(|r| r.sha256.len() == 64 && r.sha256.bytes().all(|b| b.is_ascii_hexdigit()) && p::image_ext(&r.media_type).is_some())
        .map(|r| ImageFile { path: dir.join(r.file_name()), media_type: r.media_type.clone() })
        .collect()
}

/// One core event as transcript events. Most events are one entry; a few lifecycle events are
/// none (not interesting in a transcript) and a failed turn is two (usage plus the error).
pub fn transcript(ev: &p::event::Event) -> Vec<TranscriptEvent> {
    let seq = ev.seq;
    let sys = |text: String| vec![TranscriptEvent::System { text }];
    match &ev.data {
        EventData::UserMessage { text, origin, images } => {
            let text = match origin {
                MessageOrigin::User | MessageOrigin::Card => text.clone(),
                MessageOrigin::ReviewComments => format!("(review comments)\n{text}"),
                MessageOrigin::HandBack => format!("(handed back)\n{text}"),
                MessageOrigin::UpdateRequest => format!("(update requested)\n{text}"),
                MessageOrigin::Core => format!("(from the core)\n{text}"),
                MessageOrigin::Orchestrator => format!("(from the orchestrator or project manager)\n{text}"),
            };
            let id = format!("u{seq}");
            let mut out = vec![TranscriptEvent::UserMessage { id: id.clone(), text }];
            if !images.is_empty() {
                out.push(TranscriptEvent::Images { target: id, images: image_files(images) });
            }
            out
        }
        EventData::AssistantText { text, parent_tool_use_id } => {
            vec![TranscriptEvent::AssistantText { id: format!("a{seq}"), parent: parent_tool_use_id.clone(), delta: text.clone() }]
        }
        // A block of its own (a fresh id), so it never merges with the text around it.
        EventData::ManagerReport { summary, details, needs_user } => vec![TranscriptEvent::AssistantText {
            id: format!("report{seq}"),
            parent: None,
            delta: manager_report_markdown(summary, details, *needs_user),
        }],
        EventData::Thinking { text, parent_tool_use_id } => {
            vec![TranscriptEvent::Thinking { id: format!("t{seq}"), parent: parent_tool_use_id.clone(), delta: text.clone() }]
        }
        EventData::ToolCall { tool_use_id, name, input, parent_tool_use_id } => vec![TranscriptEvent::ToolCallStarted {
            call_id: tool_use_id.clone(),
            parent: parent_tool_use_id.clone(),
            name: name.clone(),
            input: serde_json::to_string_pretty(input).unwrap_or_default(),
        }],
        EventData::ToolResult { tool_use_id, content, is_error, images, .. } => {
            let mut out = vec![TranscriptEvent::ToolCallFinished { call_id: tool_use_id.clone(), result: content.clone(), is_error: *is_error }];
            if !images.is_empty() {
                out.push(TranscriptEvent::Images { target: tool_use_id.clone(), images: image_files(images) });
            }
            out
        }
        EventData::TurnEnded { outcome, usage: u, duration_ms, error, result, partial, .. } => {
            let mut out = vec![TranscriptEvent::TurnEnded { usage: usage(u, duration_ms.unwrap_or(0)) }];
            if *partial {
                // A cut-off turn (core stopped, backend killed): the usage above is only what the
                // stream reported before the cut.
                out.push(TranscriptEvent::System {
                    text: "Turn cut off before it finished; the usage above is partial (what the backend reported up to the cut).".into(),
                });
                return out;
            }
            match outcome {
                TurnOutcome::Completed => {}
                TurnOutcome::Interrupted => out.push(TranscriptEvent::System { text: "Turn interrupted.".into() }),
                TurnOutcome::Error => out.push(TranscriptEvent::System {
                    text: format!("Turn failed: {}", error.as_deref().or(result.as_deref()).unwrap_or("unknown error")),
                }),
            }
            out
        }
        // The header shows the full workspace path; this line only says what kind it is (the
        // path is long enough to overflow the row).
        EventData::SessionStarted { preset: pr, model, workspace, .. } => sys(format!(
            "Session started · {} · {} · {}",
            preset(*pr).label(),
            model.as_deref().unwrap_or("default model"),
            match workspace.kind {
                p::session::WorkspaceKind::Worktree => "in its own worktree",
                p::session::WorkspaceKind::Checkout => "in your checkout",
            }
        )),
        EventData::SessionStateChanged { to, reason, .. } => {
            use p::session::SessionState as S;
            match to {
                S::Failed => sys(format!("Session failed{}", reason.as_deref().map(|r| format!(": {r}")).unwrap_or_default())),
                S::Finished => sys(format!("Session finished{}", reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default())),
                _ => vec![],
            }
        }
        EventData::BackendStarted { resumed, .. } => {
            if *resumed {
                sys("Backend resumed.".into())
            } else {
                vec![]
            }
        }
        EventData::BackendExited { code, error } => match (code, error) {
            (_, Some(e)) => sys(format!("Backend exited: {e}")),
            (Some(c), None) if *c != 0 => sys(format!("Backend exited with code {c}.")),
            _ => vec![],
        },
        EventData::BackendInit { skills, .. } if !skills.is_empty() => vec![TranscriptEvent::Skills { names: skills.clone() }],
        EventData::BackendInit { .. } => vec![],
        // The project's worktree setup command, run by the core before the agent starts.
        EventData::TaskStarted { kind: Some(kind), description, .. } if kind == "setup" => sys(format!("Running the worktree setup: {description}")),
        EventData::TaskFinished { task_id, status, summary, .. } if task_id == "worktree-setup" => {
            let summary = summary.as_deref().map(|s| format!(" ({})", s.lines().next().unwrap_or(""))).unwrap_or_default();
            sys(if status == "completed" { "Worktree setup finished.".to_string() } else { format!("Worktree setup {status}{summary}.") })
        }
        EventData::TaskStarted { task_id, description, kind, background, .. } => vec![TranscriptEvent::TaskStarted {
            task_id: task_id.clone(),
            label: task_label(description),
            background: *background,
            // Claude reports every Bash command as a `local_bash` task; anything else is an agent.
            subagent: kind.as_deref() != Some("local_bash"),
        }],
        EventData::TaskFinished { task_id, status, .. } => vec![TranscriptEvent::TaskFinished { task_id: task_id.clone(), status: status.clone() }],
        EventData::RateLimit { status, resets_at, .. } => {
            if status == "allowed" {
                vec![]
            } else {
                sys(format!("Rate limit: {status}{}", resets_at.as_deref().map(|r| format!(", resets {}", time_ago(r))).unwrap_or_default()))
            }
        }
        EventData::PermissionRequested { tool_name, summary, .. } => sys(format!("Permission asked: {}", tool_summary(tool_name, summary))),
        EventData::PermissionDecided { tool_name, summary, decision, .. } => {
            let verb = match decision.behavior {
                p::permission::Behavior::Allow => "Allowed",
                p::permission::Behavior::Deny => "Denied",
            };
            let by = match decision.decided_by {
                p::permission::DecidedBy::User => "",
                p::permission::DecidedBy::Rule => " by rule",
                p::permission::DecidedBy::Backend => " by the backend",
            };
            sys(format!("{verb}{by}: {}", tool_summary(tool_name, summary)))
        }
        EventData::PermissionCancelled { .. } => sys("Permission request cancelled.".into()),
        EventData::QuestionAsked { kind, questions, .. } => sys(question_asked_line(*kind, questions)),
        EventData::QuestionResolved { kind, state, answers, message, .. } => {
            sys(question_resolved_line(*kind, *state, answers, message.as_deref()))
        }
        EventData::ClassifierDenied { summary, reason, .. } => sys(format!(
            "Blocked by Claude Code's classifier: {summary}{}",
            reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default()
        )),
        EventData::ClassifierInactive { reason } => sys(reason.clone()),
        EventData::ChangesetUpdated { revision, stats, needs_update, .. } => sys(format!(
            "Changeset updated (revision {revision}, {} {}, +{} −{}){}",
            stats.files,
            if stats.files == 1 { "file" } else { "files" },
            stats.additions,
            stats.deletions,
            if *needs_update { ", needs update" } else { "" }
        )),
        EventData::ReviewRecorded { .. } => sys("Review recorded.".into()),
        EventData::TakenOver { .. } => sys("Taken over by the user.".into()),
        EventData::HandedBack { summary, files } => sys(if files.is_empty() {
            format!("Handed back: {summary}")
        } else {
            format!("Handed back ({}): {summary}", plural_files(files.len()))
        }),
        EventData::Error { message } => sys(format!("Error: {message}")),
        // A panel's offer arrives as `session.draft` and lands in the message field; the line
        // records where it came from.
        EventData::DraftOffered { plugin, panel, .. } => sys(format!(
            "Panel {}{} offered a draft (in the message field, not sent).",
            plugin,
            panel.as_deref().map(|p| format!("/{p}")).unwrap_or_default()
        )),
        EventData::PluginChanged { name, state, detail } => {
            sys(format!("Plugin {name}: {}{}", state.as_str(), detail.as_deref().map(|d| format!(" ({d})")).unwrap_or_default()))
        }
        EventData::ReviewEdited { path, revision, .. } => sys(format!("Edited during review: {path} (revision {revision})")),
        EventData::CheckRun { check, name, status, message, .. } => {
            let name = if name.is_empty() { check.as_str() } else { name.as_str() };
            let status = check_status_word(*status);
            sys(if message.is_empty() { format!("Check {name}: {status}") } else { format!("Check {name}: {status} ({})", first_line(message)) })
        }
        EventData::ProposalCreated { title, .. } => sys(format!("Proposed: {title} (in the inbox)")),
        EventData::ProposalDecided { proposal_id, state, .. } => sys(format!("Proposal {proposal_id} {}", proposal_state_word(*state))),
        EventData::ProposalApplied { proposal_id, files } => sys(format!("Proposal {proposal_id} applied ({})", plural_files(files.len()))),
        EventData::HintRaised { title, .. } => sys(format!("Audit hint: {title}")),
        EventData::ProposalCommitted { proposal_id, branch, files, .. } => {
            sys(format!("Proposal {proposal_id} committed on {branch} ({})", plural_files(files.len())))
        }
        EventData::BranchUpdated { target, reason, .. } => sys(format!("Merged {target} into this session's branch ({reason})")),
        EventData::LimitReset { outcome, detail, .. } => sys(limit_reset_line(outcome, detail.as_deref())),
        EventData::EditFrom { turn, files_written, files_removed, conversation_rewound, note, .. } => {
            sys(edit_from_line(*turn, *files_written, *files_removed, *conversation_rewound, note.as_deref()))
        }
        // Context accounting; summed into the session's tool-cost figures, not a transcript line.
        EventData::InstructionsRendered { .. }
        | EventData::ToolUsage { .. }
        | EventData::CardCreated { .. }
        | EventData::CardUpdated { .. }
        | EventData::CardMoved { .. }
        | EventData::CardDeleted { .. }
        | EventData::AgreementChanged { .. }
        // A `/btw` answer is shown in its own card, never in the transcript.
        | EventData::SideQuestion { .. } => vec![],
    }
}

/// The usage-limit banner's text: when the limit resets and what happens then.
pub fn usage_limit_text(stop: &p::session::UsageLimitStop) -> String {
    let window = match stop.limit_type.as_deref() {
        Some("five_hour") => "The 5-hour limit",
        Some("seven_day") | Some("seven_day_opus") | Some("seven_day_sonnet") => "The weekly limit",
        _ => "The limit",
    };
    let when = time_ago(&stop.resets_at);
    let then = match stop.action {
        p::session::LimitAction::Resume => " Agentic Driver resumes the session then.",
        p::session::LimitAction::Snooze => " The session stays quiet until then; you are told when it can continue.",
        p::session::LimitAction::Off => " Resume it at the reset, or snooze until then.",
    };
    let when = if when.starts_with("in ") { format!("resets {when}") } else { format!("reset {when}") };
    format!("{window} {when} ({} UTC).{then}", short_time(&stop.resets_at))
}

/// The transcript line of a fired usage-limit timer.
pub fn limit_reset_line(outcome: &str, detail: Option<&str>) -> String {
    match outcome {
        "resumed" => "Usage limit reset: resumed the session.".into(),
        "ready" => "Usage limit reset: the session can continue.".into(),
        "skipped" => format!("Usage limit reset: not resumed ({}).", detail.unwrap_or("the session changed")),
        _ => format!("Usage limit reset: resuming failed: {}", detail.unwrap_or("unknown error")),
    }
}

/// "Edit from here: files back to turn 2 (3 written, 1 removed); the conversation resumes there."
pub fn edit_from_line(turn: Option<u32>, written: u32, removed: u32, rewound: bool, note: Option<&str>) -> String {
    let at = match turn {
        Some(n) => format!("turn {n}"),
        None => "the base commit".into(),
    };
    let tail = if rewound {
        "; the conversation resumes there.".to_string()
    } else {
        match note {
            Some(n) => format!(". {n}"),
            None => ".".into(),
        }
    };
    format!("Edit from here: files back to {at} ({written} written, {removed} removed){tail}")
}

/// "Asked you: Which colour? (+1 more)" / "Plan presented for your approval."
pub fn question_asked_line(kind: QuestionKind, questions: &[Question]) -> String {
    match kind {
        QuestionKind::Plan => "Plan presented for your approval.".into(),
        QuestionKind::Ask => {
            let first = questions.first().map(|q| q.question.trim()).unwrap_or("a question");
            match questions.len() {
                0 | 1 => format!("Asked you: {first}"),
                n => format!("Asked you: {first} (+{} more)", n - 1),
            }
        }
    }
}

/// "You answered: Colour = Red" / "Plan approved." / "Question skipped." / "Question withdrawn (...)".
pub fn question_resolved_line(kind: QuestionKind, state: QuestionState, answers: &[QuestionAnswer], message: Option<&str>) -> String {
    let note = message.map(str::trim).filter(|m| !m.is_empty());
    match (kind, state) {
        (_, QuestionState::Pending) => "Question pending.".into(),
        (QuestionKind::Plan, QuestionState::Answered) => {
            let a = answers.first().cloned().unwrap_or_default();
            if a.selected.iter().any(|l| l == PLAN_APPROVE) {
                "Plan approved.".into()
            } else {
                match a.other.as_deref().map(str::trim).filter(|o| !o.is_empty()) {
                    Some(f) => format!("Plan not approved; keep planning. Feedback: {f}"),
                    None => "Plan not approved; keep planning.".into(),
                }
            }
        }
        (QuestionKind::Ask, QuestionState::Answered) => {
            let parts: Vec<String> = answers.iter().map(QuestionAnswer::text).collect();
            format!("You answered: {}", parts.join(" · "))
        }
        (_, QuestionState::Skipped) => match note {
            Some(n) => format!("You skipped the question: {n}"),
            None => "You skipped the question.".into(),
        },
        (_, QuestionState::Cancelled) => match note {
            Some(n) => format!("Question withdrawn before an answer ({n})."),
            None => "Question withdrawn before an answer.".into(),
        },
    }
}

/// The option of a plan approval that approves (the core's label).
pub const PLAN_APPROVE: &str = "Approve";
/// The option of a plan approval that keeps planning.
pub const PLAN_KEEP: &str = "Keep planning";

fn plural_files(n: usize) -> String {
    if n == 1 { "1 file".into() } else { format!("{n} files") }
}

fn first_line(s: &str) -> &str {
    s.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim()
}

pub fn check_status_word(s: p::audit::CheckStatus) -> &'static str {
    use p::audit::CheckStatus as S;
    match s {
        S::Passed => "passed",
        S::Failed => "failed",
        S::TimedOut => "timed out",
        S::Error => "could not run",
        S::Skipped => "skipped",
    }
}

fn proposal_state_word(s: p::audit::ProposalState) -> &'static str {
    use p::audit::ProposalState as S;
    match s {
        S::Pending => "is pending",
        S::Accepted => "accepted",
        S::EditedAccepted => "accepted with edits",
        S::Rejected => "rejected",
    }
}

// ---------------------------------------------------------------------------------------------
// Review

pub fn changeset(c: &p::review::Changeset) -> Changeset {
    use p::review::{ChangesetState, Mergeability};
    let mergeable = if c.needs_update {
        Mergeable::NeedsUpdate
    } else {
        match c.mergeable {
            Mergeability::Clean => Mergeable::Clean,
            Mergeability::Conflicts => Mergeable::Conflicts,
            Mergeability::Unknown => Mergeable::Unknown,
        }
    };
    Changeset {
        id: c.id.0.clone(),
        card_id: c.card_id.as_ref().map(|x| x.0.clone()),
        session_id: c.session_id.as_ref().map(|x| x.0.clone()),
        title: c.title.clone(),
        backend: Backend::ClaudeCode,
        branch: c.branch.clone(),
        files_changed: c.stats.files,
        additions: c.stats.additions,
        deletions: c.stats.deletions,
        checks: Vec::new(),
        mergeable,
        conflicts: c.conflicts.clone(),
        created: time_ago(&c.created),
        revision: c.revision,
        changes_requested: c.state == ChangesetState::ChangesRequested,
        audit_checks: c.audit_checks.clone(),
        checks_running: c.checks_running,
        untested: c.untested.clone(),
        checks_revision: c.checks_revision,
    }
}

/// Changesets still in the review queue (queued or changes requested).
pub fn in_queue(c: &p::review::Changeset) -> bool {
    matches!(c.state, p::review::ChangesetState::Queued | p::review::ChangesetState::ChangesRequested)
}

pub fn review_comment(c: &ReviewComment) -> p::review::ReviewComment {
    p::review::ReviewComment {
        path: c.file.clone(),
        hunk: Some(c.hunk),
        line: None,
        old_side: false,
        body: c.text.clone(),
    }
}

// ---------------------------------------------------------------------------------------------
// Inbox and permissions

pub fn permission_item(r: &p::permission::PermissionRequest, session_title: &str) -> InboxItem {
    let preview = r.preview.as_ref().map(|d| crate::model::diff::to_unified(&crate::model::diff::from_proto(d)));
    InboxItem {
        id: r.id.0.clone(),
        created: time_ago(&r.created),
        kind: InboxKind::Permission(PermissionRequest {
            session_id: r.session_id.0.clone(),
            session_title: session_title.to_string(),
            tool: r.tool_name.clone(),
            input: serde_json::to_string_pretty(&r.input).unwrap_or_default(),
            diff_preview: preview.filter(|d| !d.is_empty()),
        }),
        actions: Vec::new(),
    }
}

pub fn inbox_action(a: p::inbox::InboxAction) -> InboxAction {
    use p::inbox::InboxAction as A;
    match a {
        A::Dismiss => InboxAction::Dismiss,
        A::Keep => InboxAction::Keep,
        A::Delete => InboxAction::Delete,
        A::OpenAsReview => InboxAction::OpenAsReview,
        A::Resume => InboxAction::Resume,
        A::StartAudit => InboxAction::StartAudit,
        A::Accept => InboxAction::Accept,
        A::Reject => InboxAction::Reject,
        A::Continue => InboxAction::Continue,
        A::Stop => InboxAction::Stop,
    }
}

pub fn inbox_action_to_proto(a: InboxAction) -> p::inbox::InboxAction {
    use p::inbox::InboxAction as A;
    match a {
        InboxAction::Dismiss => A::Dismiss,
        InboxAction::Keep => A::Keep,
        InboxAction::Delete => A::Delete,
        InboxAction::OpenAsReview => A::OpenAsReview,
        InboxAction::Resume => A::Resume,
        InboxAction::StartAudit => A::StartAudit,
        InboxAction::Accept => A::Accept,
        InboxAction::Reject => A::Reject,
        InboxAction::Continue => A::Continue,
        InboxAction::Stop => A::Stop,
    }
}

/// `None` for permission-request items (the shell lists pending permission requests from
/// `permissions` directly) and for resolved items.
pub fn inbox_item(i: &p::inbox::InboxItem, session_title: impl Fn(&str) -> Option<String>) -> Option<InboxItem> {
    use p::inbox::InboxKind as K;
    if i.state != p::inbox::InboxState::Open {
        return None;
    }
    let sid = i.session_id.as_ref().map(|s| s.0.clone());
    let notice = || {
        InboxKind::Notice(InboxNotice {
            title: i.title.clone(),
            detail: i.detail.clone(),
            session_id: sid.clone(),
            changeset_id: i.changeset_id.as_ref().map(|c| c.0.clone()),
            needs_update: false,
        })
    };
    let kind = match i.kind {
        K::PermissionRequest => return None,
        // Only a pending question is shown; a settled one leaves the inbox with its item.
        K::Question => match &i.question {
            Some(q) if q.state == QuestionState::Pending => InboxKind::Question(Box::new(q.clone())),
            Some(_) => return None,
            None => notice(),
        },
        K::Leftover => {
            let l = i.leftover.clone().unwrap_or(p::inbox::Leftover { worktree: None, branch: None, dirty: false, unmerged_commits: 0 });
            InboxKind::Leftover(Leftover {
                path: PathBuf::from(l.worktree.unwrap_or_else(|| i.title.clone())),
                branch: l.branch,
                uncommitted_files: u32::from(l.dirty),
                unmerged_commits: l.unmerged_commits,
            })
        }
        K::SessionFailed => InboxKind::FailedSession(FailedSession {
            session_id: sid.clone().unwrap_or_default(),
            session_title: sid.as_deref().and_then(&session_title).unwrap_or_else(|| i.title.clone()),
            error: if i.detail.is_empty() { i.title.clone() } else { i.detail.clone() },
        }),
        K::NeedsUpdate | K::Notice => InboxKind::Notice(InboxNotice {
            title: i.title.clone(),
            detail: i.detail.clone(),
            session_id: sid,
            changeset_id: i.changeset_id.as_ref().map(|c| c.0.clone()),
            needs_update: i.kind == K::NeedsUpdate,
        }),
        K::Hint => match &i.hint {
            Some(h) => InboxKind::Hint(Box::new(h.clone())),
            None => notice(),
        },
        K::Proposal => match &i.proposal {
            Some(p) => InboxKind::Proposal(Box::new(p.clone())),
            None => notice(),
        },
        // The session view shows the pause prompt (from `Session.token_gate`); the inbox item
        // says which session waits.
        K::TokenGate => InboxKind::TokenGate(TokenGateItem {
            session_id: sid.clone().unwrap_or_default(),
            session_title: sid.as_deref().and_then(&session_title).unwrap_or_else(|| i.title.clone()),
            status: i.token_gate,
        }),
        K::InitOutcome => InboxKind::InitOutcome { title: i.title.clone(), detail: i.detail.clone(), session_id: sid.clone() },
        K::McpApproval => match &i.mcp {
            Some(req) => InboxKind::McpApproval(Box::new(req.clone())),
            None => notice(),
        },
        K::PluginActivation => match &i.plugin {
            Some(req) => InboxKind::PluginActivation(Box::new(req.clone())),
            // A core that names the plugin only in the title: show it as a notice.
            None => InboxKind::Notice(InboxNotice {
                title: i.title.clone(),
                detail: i.detail.clone(),
                session_id: sid,
                changeset_id: None,
                needs_update: false,
            }),
        },
    };
    Some(InboxItem { id: i.id.0.clone(), created: time_ago(&i.created), kind, actions: i.actions.iter().copied().map(inbox_action).collect() })
}

// ---------------------------------------------------------------------------------------------
// Errors

pub fn error(e: RpcError) -> CoreError {
    let refusal = e
        .data
        .as_ref()
        .filter(|_| {
            use p::rpc::ErrorCode as C;
            matches!(
                e.kind(),
                Some(
                    C::NotMergeable
                        | C::WorktreeDirty
                        | C::MergeConflicts
                        | C::DirtyOverlap
                        | C::OperationInProgress
                        | C::ConcurrentUpdate
                        | C::CheckoutBlocked
                        | C::NothingToMerge
                        | C::UnmergedWork
                        | C::StaleEdit
                        | C::GitError
                )
            )
        })
        .and_then(|d| serde_json::from_value::<p::review::GitRefusal>(d.clone()).ok())
        .map(|r| GitRefusal {
            message: if r.message.is_empty() { e.message.clone() } else { r.message },
            kind: r.kind,
            paths: r.paths,
            worktree: r.worktree,
            detail: r.detail,
        });
    CoreError { code: e.code, message: e.message, refusal }
}

// ---------------------------------------------------------------------------------------------
// Time

/// Seconds since the Unix epoch for an RFC 3339 timestamp (`2026-11-16T18:14:24.669Z`,
/// `...+01:00`). `None` if it does not parse.
/// Like `parse_rfc3339`, in milliseconds (keeps the fraction).
pub fn parse_rfc3339_ms(ts: &str) -> Option<i64> {
    let secs = parse_rfc3339(ts)?;
    let frac = ts.get(19..).and_then(|r| r.strip_prefix('.')).map(|r| {
        let digits: String = r.chars().take_while(char::is_ascii_digit).take(3).collect();
        format!("{digits:0<3}").parse::<i64>().unwrap_or(0)
    });
    Some(secs * 1000 + frac.unwrap_or(0))
}

pub fn parse_rfc3339(ts: &str) -> Option<i64> {
    let b = ts.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> { ts.get(r)?.parse().ok() };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, s) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut rest = &ts[19..];
    if let Some(r) = rest.strip_prefix('.') {
        let digits = r.bytes().take_while(u8::is_ascii_digit).count();
        rest = &r[digits..];
    }
    let offset = match rest.as_bytes().first() {
        None | Some(b'Z') | Some(b'z') => 0,
        Some(sign @ (b'+' | b'-')) => {
            let oh: i64 = rest.get(1..3)?.parse().ok()?;
            let om: i64 = rest.get(4..6)?.parse().ok()?;
            let o = oh * 3600 + om * 60;
            if *sign == b'+' {
                o
            } else {
                -o
            }
        }
        _ => return None,
    };
    // Days from civil (Howard Hinnant).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + h * 3600 + mi * 60 + s - offset)
}

/// "just now", "4 min ago", "3 h ago", "2 d ago", or the date for older timestamps.
pub fn time_ago(ts: &str) -> String {
    let Some(t) = parse_rfc3339(ts) else { return ts.to_string() };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(t);
    let ago = now - t;
    if ago < 0 {
        // In the future (a rate limit reset): show the time until.
        let m = (-ago + 59) / 60;
        return if m < 60 { format!("in {m} min") } else { format!("in {} h", m / 60) };
    }
    match ago {
        0..=44 => "just now".into(),
        45..=3599 => format!("{} min ago", (ago + 30) / 60),
        3600..=86_399 => format!("{} h ago", ago / 3600),
        86_400..=604_799 => format!("{} d ago", ago / 86_400),
        _ => ts.get(0..10).unwrap_or(ts).to_string(),
    }
}

// ---------------------------------------------------------------------------------------------
// Audit loop, skills, init

pub fn check_entry(c: p::methods::CheckEntry) -> CheckEntry {
    CheckEntry { info: c.info, script: c.script, last: c.last, last_run: c.last_run.as_deref().map(time_ago) }
}

pub fn guideline(g: p::methods::GuidelineInfo) -> GuidelineInfo {
    GuidelineInfo { name: g.name, path: g.path, text: g.text, standing_tokens: g.standing_tokens, rendered: g.rendered, problems: g.problems }
}

pub fn manual(m: p::methods::ManualInfo) -> ManualInfo {
    ManualInfo { path: m.path, text: m.text, standing_tokens: m.standing_tokens, template: m.template }
}

/// `2026-11-16T18:14:24Z` -> `2026-11-16 18:14` (CLI transcript times, shown as dates).
fn short_time(ts: &str) -> String {
    match (ts.get(0..10), ts.get(11..16)) {
        (Some(d), Some(t)) => format!("{d} {t}"),
        _ => ts.to_string(),
    }
}

pub fn cli_session(s: p::methods::CliSessionInfo) -> CliSessionSummary {
    let started = s.started.as_deref().or(s.modified.as_deref()).map(short_time).unwrap_or_default();
    CliSessionSummary {
        id: s.id,
        first_prompt: s.first_prompt.unwrap_or_default(),
        started,
        ended: s.ended.as_deref().map(short_time).unwrap_or_default(),
        files_touched: s.files_touched,
        messages: s.messages,
        bytes: s.bytes,
        imported: s.imported,
    }
}

pub fn init_preview(r: p::methods::InitPreviewResult) -> CliHistoryPreview {
    CliHistoryPreview {
        source_dir: r.source_dir,
        sessions: r.sessions.into_iter().map(cli_session).collect(),
        first: r.first.as_deref().map(|d| d.get(0..10).unwrap_or(d).to_string()),
        last: r.last.as_deref().map(|d| d.get(0..10).unwrap_or(d).to_string()),
        skipped: r.skipped,
        status: r.status,
    }
}

/// `proposal.decide` params for the user's decision.
pub fn decision(project_id: p::ids::ProjectId, proposal_id: String, d: ProposalDecision) -> p::methods::ProposalDecideParams {
    use p::methods::ProposalVerdict as V;
    let (decision, content, note) = match d {
        ProposalDecision::Accept => (V::Accept, None, None),
        ProposalDecision::AcceptEdited(c) => (V::Accept, Some(c), None),
        ProposalDecision::Reject { note } => (V::Reject, None, note.filter(|n| !n.trim().is_empty())),
    };
    p::methods::ProposalDecideParams { project_id, proposal_id, decision, content, note }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_keeps_the_manager() {
        let base = p::project::ProjectSettings::default();
        let mut s = settings(&base);
        assert_eq!(s.manager, ManagerSettings::default());
        s.manager = ManagerSettings {
            dispatch: ManagerDispatch::Auto,
            parallel: 5,
            cards: ManagerCards::User,
            card_filter: Some("  [auto] ".into()),
            new_cards: ManagerNewCards::Ready,
            budget_percent: 60,
            check_every_minutes: 30,
            model: Some("opus".into()),
            effort: Some(p::session::Effort::High),
            session_model: Some("  ".into()),
            session_effort: Some(p::session::Effort::Low),
        };
        let out = settings_to_proto(&s, &base);
        let back = settings(&out);
        assert_eq!(back.manager.dispatch, ManagerDispatch::Auto);
        assert_eq!((back.manager.parallel, back.manager.budget_percent, back.manager.check_every_minutes), (5, 60, 30));
        assert_eq!(back.manager.card_filter.as_deref(), Some("[auto]"), "trimmed");
        assert_eq!(back.manager.session_model, None, "blank is no value");
        assert_eq!((back.manager.cards, back.manager.new_cards), (ManagerCards::User, ManagerNewCards::Ready));
        assert_eq!((back.manager.effort, back.manager.session_effort), (Some(p::session::Effort::High), Some(p::session::Effort::Low)));
        assert_eq!(settings_to_proto(&back, &out), out, "a second trip changes nothing");
    }

    #[test]
    fn a_report_reads_as_bold_summary_then_details() {
        assert_eq!(manager_report_markdown(" Started c-1 ", "", false), "**Started c-1**");
        let md = manager_report_markdown("c-2 needs you", "- the bridge fails
", true);
        assert!(md.starts_with("**c-2 needs you**

*Needs you.*

- the bridge fails"), "{md}");
    }

    #[test]
    fn usage_limit_banner_says_when_and_what_happens() {
        let mut stop = p::session::UsageLimitStop {
            resets_at: "2020-01-01T14:00:00Z".into(),
            turn: 2,
            action: p::session::LimitAction::Resume,
            fire_at: "2020-01-01T14:01:30Z".into(),
            limit_type: Some("five_hour".into()),
        };
        let t = usage_limit_text(&stop);
        assert!(t.starts_with("The 5-hour limit reset "), "{t}");
        assert!(t.contains("(2020-01-01 14:00 UTC)"), "{t}");
        assert!(t.ends_with("resumes the session then."), "{t}");
        stop.action = p::session::LimitAction::Off;
        stop.limit_type = None;
        stop.resets_at = "2999-01-01T00:00:00Z".into();
        let t = usage_limit_text(&stop);
        assert!(t.starts_with("The limit resets in "), "{t}");
        assert!(t.contains("snooze"), "{t}");
        assert_eq!(limit_reset_line("skipped", Some("the session is taken over")), "Usage limit reset: not resumed (the session is taken over).");
    }

    #[test]
    fn decisions_map_onto_verdicts() {
        let pid = p::ids::ProjectId("prj".into());
        let a = decision(pid.clone(), "p1".into(), ProposalDecision::Accept);
        assert_eq!(a.decision, p::methods::ProposalVerdict::Accept);
        assert!(a.content.is_none() && a.note.is_none());
        let e = decision(pid.clone(), "p1".into(), ProposalDecision::AcceptEdited(audit::ProposalContent::None));
        assert_eq!(e.content, Some(audit::ProposalContent::None));
        let r = decision(pid.clone(), "p1".into(), ProposalDecision::Reject { note: Some("  ".into()) });
        assert_eq!(r.decision, p::methods::ProposalVerdict::Reject);
        assert!(r.note.is_none(), "blank notes are dropped");
        let r = decision(pid, "p1".into(), ProposalDecision::Reject { note: Some("too broad".into()) });
        assert_eq!(r.note.as_deref(), Some("too broad"));
    }

    #[test]
    fn cli_session_times_are_shortened() {
        let s = p::methods::CliSessionInfo {
            id: "abc".into(),
            path: "x.jsonl".into(),
            bytes: 10,
            modified: Some("2026-11-02T09:00:00Z".into()),
            started: None,
            ended: Some("2026-11-02T10:30:12Z".into()),
            first_prompt: None,
            messages: 3,
            files_touched: vec![],
            imported: true,
            match_kind: "exact".into(),
        };
        let c = cli_session(s);
        assert_eq!(c.started, "2026-11-02 09:00", "falls back to the file time");
        assert_eq!(c.ended, "2026-11-02 10:30");
        assert!(c.imported);
    }

    #[test]
    fn tool_name_not_repeated() {
        assert_eq!(tool_summary("Edit", "Edit calc.py"), "Edit calc.py");
        assert_eq!(tool_summary("Bash", "Bash: git merge main"), "Bash git merge main");
        assert_eq!(tool_summary("Bash", "git status"), "Bash git status");
        assert_eq!(tool_summary("Read", ""), "Read");
        assert_eq!(tool_summary("Edit", "EditorConfig"), "Edit EditorConfig");
    }

    #[test]
    fn rfc3339() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-11-16T18:14:24.669Z"), Some(1_794_852_864));
        assert_eq!(parse_rfc3339("2026-11-16T19:14:24+01:00"), Some(1_794_852_864));
        assert_eq!(parse_rfc3339("garbage"), None);
    }

    #[test]
    fn refusal_from_error_data() {
        let e = RpcError::new(p::rpc::ErrorCode::MergeConflicts, "conflicts in 2 files").with_data(serde_json::json!({
            "kind": "conflicts", "message": "conflicts in 2 files", "paths": ["a.rs", "b.rs"]
        }));
        let c = error(e);
        let r = c.refusal.expect("refusal");
        assert_eq!(r.kind, "conflicts");
        assert_eq!(r.paths, vec!["a.rs".to_string(), "b.rs".to_string()]);
        let plain = error(RpcError::new(p::rpc::ErrorCode::NotFound, "no such card"));
        assert!(plain.refusal.is_none());
    }

    #[test]
    fn assistant_text_gets_unique_block_ids() {
        let mk = |seq, text: &str| p::event::Event {
            seq,
            project_id: "p".into(),
            session_id: Some("s".into()),
            at: "2026-11-16T18:14:24Z".into(),
            data: EventData::AssistantText { text: text.into(), parent_tool_use_id: None },
        };
        let a = transcript(&mk(5, "one"));
        let b = transcript(&mk(9, "two"));
        match (&a[0], &b[0]) {
            (TranscriptEvent::AssistantText { id: x, .. }, TranscriptEvent::AssistantText { id: y, .. }) => assert_ne!(x, y),
            _ => panic!(),
        }
    }
}
