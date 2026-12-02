//! Realistic fake data for the mock core.

use std::path::{Path, PathBuf};

use super::types::*;

pub fn recent_projects() -> Vec<RecentProject> {
    vec![
        RecentProject {
            name: "driver".into(),
            path: PathBuf::from(r"C:\Users\nikla\Documents\repos\driver"),
            last_opened: "today".into(),
        },
        RecentProject {
            name: "ledger-api".into(),
            path: PathBuf::from(r"C:\Users\nikla\Documents\repos\ledger-api"),
            last_opened: "3 days ago".into(),
        },
        RecentProject {
            name: "homepage".into(),
            path: PathBuf::from(r"C:\Users\nikla\Documents\repos\homepage"),
            last_opened: "last month".into(),
        },
    ]
}

pub fn project(root: &Path) -> ProjectInfo {
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "project".into());
    ProjectInfo {
        id: "prj-1".into(),
        name,
        root: root.to_path_buf(),
        base_branch: "main".into(),
        settings: ProjectSettings {
            default_backend: Backend::ClaudeCode,
            default_preset: Preset::Implementer,
            default_model: "sonnet".into(),
            default_effort: None,
            default_advisor_model: None,
            merge_style: MergeStyle::Squash,
            inherit_user_mcp: true,
            keep_driver_local: false,
            session_cap: Some(4),
            max_tool_result_tokens: None,
            audit: AuditSettings::default(),
            permission_classifier: false,
            worktree_setup: None,
            auto_resolve_conflicts: true,
            commit_accepted_proposals: true,
            usage_limit_action: LimitAction::Off,
            keep_awake: true,
            plan_parallel: None,
            manager: ManagerSettings::default(),
        },
        has_commits: true,
    }
}

fn card(id: &str, title: &str, column: Column, rank: i64, agent: bool, session: Option<&str>) -> Card {
    Card {
        id: id.into(),
        title: title.into(),
        description_md: String::new(),
        acceptance_md: String::new(),
        column,
        rank,
        agent_authored: agent,
        session_id: session.map(Into::into),
        created_by_session: None,
        follows: None,
        depends_on: Vec::new(),
        parent: None,
        model: None,
        effort: None,
    }
}

pub fn cards() -> Vec<Card> {
    let mut cards = vec![
        card("c-101", "Retention: prune discarded changesets after 7 days", Column::InProgress, 0, false, Some("s-1")),
        card("c-102", "Explain the event log schema", Column::InProgress, 1, false, Some("s-2")),
        card("c-103", "Tidy error messages in driverctl", Column::InProgress, 2, false, Some("s-3")),
        card("c-104", "Squash merge with co-author trailer", Column::Review, 0, false, Some("s-4")),
        card("c-105", "Capture stream-json fixtures for the adapter", Column::Review, 1, true, Some("s-5")),
        card("c-106", "Leftover scan on core start", Column::Review, 2, false, Some("s-6")),
        card("c-107", "Named-pipe transport for JSON-RPC on Windows", Column::Ready, 0, false, None),
        card("c-108", "Permission bridge: `driver-core mcp-bridge`", Column::Ready, 1, false, Some("s-7")),
        card("c-109", "Board cards as Markdown with front matter", Column::Ready, 2, true, None),
        card("c-110", "Usage view per session", Column::Backlog, 0, false, None),
        card("c-111", "Proposal: check script for crate layout", Column::Backlog, 1, true, None),
        card("c-112", "Settings: per-card working agreement override", Column::Backlog, 2, false, None),
        card("c-113", "Workspace skeleton and CI", Column::Done, 0, false, None),
        card("c-114", "Spike: GPUI vs Qt for the shell", Column::Done, 1, false, None),
    ];
    cards[0].description_md = "Discarded changesets are kept as hidden refs under `refs/driver/discarded/*`.\n\nPrune refs older than **7 days** on core start and once a day.\n\n- keep anything still referenced by an open review\n- log every pruned ref to the event log".into();
    cards[0].acceptance_md = "- `driverctl gc --dry-run` lists what would go\n- unit test with a fake clock".into();
    cards[1].description_md = "Walk me through `events.db`: tables, how replay works, and what is append-only.".into();
    cards[2].description_md = "Error messages from `driverctl` print Rust debug output. Make them human.".into();
    cards[3].description_md = "Squash merges should keep the agent as `Co-authored-by`.".into();
    cards[6].description_md = "Use `\\\\.\\pipe\\driver-<project-id>`; one instance per project.".into();
    cards[8].description_md = "_Proposed by session s-5._ Cards live in `.driver/board/<id>.md`.".into();
    // Relations: c-109 waits on c-107 (c-113 is done); c-112 waits on c-107 and c-110.
    cards[8].depends_on = vec!["c-107".into(), "c-113".into()];
    cards[11].depends_on = vec!["c-107".into(), "c-110".into()];
    // A plan: c-111's steps are c-107, c-109, c-110, c-112 and c-113 (done).
    for ix in [6, 8, 9, 11, 12] {
        cards[ix].parent = Some("c-111".into());
    }
    cards[11].model = Some("sonnet".into());
    cards[11].effort = Some(Effort::High);
    cards
}

#[allow(clippy::too_many_arguments)]
fn session(id: &str, card: Option<&str>, title: &str, preset: Preset, state: SessionState, workspace: &str, branch: Option<&str>, started: &str, cost: f64) -> Session {
    Session {
        id: id.into(),
        card_id: card.map(Into::into),
        title: title.into(),
        backend: Backend::ClaudeCode,
        preset,
        model: "sonnet".into(),
        model_choice: Some("sonnet".into()),
        effort: None,
        advisor_model: None,
        state,
        workspace: PathBuf::from(workspace),
        branch: branch.map(Into::into),
        started: started.into(),
        created_at: format!("2026-11-18T09:{:02}:00Z", id.trim_start_matches("s-").parse::<u32>().unwrap_or(0) % 60),
        usage: Usage {
            input_tokens: (cost * 180_000.0) as u64,
            output_tokens: (cost * 21_000.0) as u64,
            cache_read_tokens: (cost * 900_000.0) as u64,
            cost_usd: cost,
            duration_ms: (cost * 600_000.0) as u64,
        },
        pending_permission: None,
        error: None,
        changeset_id: None,
        stopping: false,
        live: true,
        tool_scope: ToolScope::Work,
        parent_session: None,
        reverse: false,
        token_gate: None,
        permission_classifier: false,
        archived: false,
        usage_limit: None,
        goal: None,
    }
}

const WT: &str = r"C:\Users\nikla\AppData\Roaming\agentic-driver\projects\prj-1\worktrees";
const CHECKOUT: &str = r"C:\Users\nikla\Documents\repos\driver";

pub fn sessions() -> Vec<Session> {
    let mut s = vec![
        session("s-1", Some("c-101"), "Retention: prune discarded changesets", Preset::Implementer, SessionState::Running, &format!(r"{WT}\s-1"), Some("driver/c-101-retention"), "12 min ago", 0.84),
        session("s-2", Some("c-102"), "Explain the event log schema", Preset::Advisor, SessionState::Idle, CHECKOUT, None, "40 min ago", 0.12),
        session("s-3", Some("c-103"), "Tidy error messages in driverctl", Preset::Pair, SessionState::WaitingPermission, CHECKOUT, None, "5 min ago", 0.09),
        session("s-4", Some("c-104"), "Squash merge with co-author trailer", Preset::Implementer, SessionState::InReview, &format!(r"{WT}\s-4"), Some("driver/c-104-squash-trailer"), "2 h ago", 1.31),
        session("s-5", Some("c-105"), "Capture stream-json fixtures", Preset::Implementer, SessionState::InReview, &format!(r"{WT}\s-5"), Some("driver/c-105-fixtures"), "3 h ago", 2.07),
        session("s-6", Some("c-106"), "Leftover scan on core start", Preset::Implementer, SessionState::InReview, &format!(r"{WT}\s-6"), Some("driver/c-106-leftovers"), "yesterday", 0.66),
        session("s-7", Some("c-108"), "Permission bridge", Preset::Implementer, SessionState::Failed, &format!(r"{WT}\s-7"), Some("driver/c-108-bridge"), "1 h ago", 0.31),
    ];
    s[2].pending_permission = Some("in-1".into());
    s[3].changeset_id = Some("cs-4".into());
    s[4].changeset_id = Some("cs-5".into());
    s[5].changeset_id = Some("cs-6".into());
    s[6].error = Some("claude exited with status 1: API rate limit reached; resume after reset (14:20)".into());
    // The project manager: an advisor in the checkout without a card. It started s-1 and s-4.
    let mut pm = session("s-pm", None, "Project manager", Preset::Advisor, SessionState::Idle, CHECKOUT, None, "2 h ago", 0.38);
    pm.tool_scope = ToolScope::Manage;
    pm.model = "opus".into();
    pm.model_choice = Some("opus".into());
    s[0].parent_session = Some(pm.id.clone());
    s[3].parent_session = Some(pm.id.clone());
    s.push(pm);
    s
}

/// One turn of the mock project manager: what it did, then what it reported, `minutes_ago`.
pub struct ManagerTurn {
    pub minutes_ago: i64,
    pub events: Vec<TranscriptEvent>,
    pub summary: &'static str,
    pub details: &'static str,
    pub needs_user: bool,
}

/// The mock project manager's history, oldest first: four turns, each ending in a report.
pub fn manager_turns() -> Vec<ManagerTurn> {
    use TranscriptEvent as E;
    vec![
        ManagerTurn {
            minutes_ago: 118,
            events: vec![
                E::UserMessage { id: "u1".into(), text: "(from the core)\nLook at the board, start what can start (as dispatch allows) and report.".into() },
                text("a1", None, "Three cards are ready. c-101 and c-104 have no open dependencies; c-109 waits on c-107."),
                tool("t1", None, "mcp__driver__manage_start", "{\n  \"card_id\": \"c-101\"\n}"),
                done("t1", "Started s-1 on c-101 (you allowed it)."),
                tool("t2", None, "mcp__driver__manage_start", "{\n  \"card_id\": \"c-104\"\n}"),
                done("t2", "Started s-4 on c-104 (you allowed it)."),
            ],
            summary: "Started two sessions: c-101 retention and c-104 squash trailer",
            details: "- **c-101** Retention: prune discarded changesets (s-1)\n- **c-104** Squash merge with co-author trailer (s-4)\n\nc-109 waits on c-107, so it stays in Ready.",
            needs_user: false,
        },
        ManagerTurn {
            minutes_ago: 64,
            events: vec![text("a2", None, "s-4 finished its turn and its changeset is in review. Checks passed.")],
            summary: "c-104 is ready for your review",
            details: "s-4 queued **cs-4** (3 files, +48 −12). All checks passed. Nothing else is waiting on it.",
            needs_user: false,
        },
        ManagerTurn {
            minutes_ago: 31,
            events: vec![
                text("a3", None, "s-7 failed on the API rate limit. The account is at 84% of its 5-hour limit, above the 80% budget."),
                tool("t3", None, "mcp__driver__usage_limits", "{}"),
                done("t3", "5-hour window: 84% used, resets at 14:20."),
            ],
            summary: "Holding new starts until the limit resets at 14:20",
            details: "The 5-hour limit is at **84%**, above the 80% budget in Settings. c-107 and c-109 are next once it resets.",
            needs_user: false,
        },
        ManagerTurn {
            minutes_ago: 6,
            events: vec![text("a4", None, "c-108's session failed twice on the same step. Restarting it again will not help.")],
            summary: "c-108 needs a decision: the permission bridge keeps failing",
            details: "s-7 failed twice while starting the MCP bridge:\n\n```\nclaude exited with status 1: API rate limit reached\n```\n\nEither split the card (bridge skeleton first, then the permission round trip) or take it over by hand. I will not restart it until you decide.",
            needs_user: true,
        },
    ]
}

/// What the mock project manager's instructions file holds at first.
pub fn manager_instructions() -> String {
    "# Project manager\n\nPrefer cards in the current plan (c-111) over loose ones.\n\nReport when a changeset is ready for review and when a session fails twice.\n\nNever start cards that touch `crates/driver-git` while a merge is in review.\n".into()
}

pub fn changesets() -> Vec<Changeset> {
    let big = big_diff();
    let (files, add, del) = diff_stats(&big);
    let small = SMALL_DIFF;
    let (sf, sa, sd) = diff_stats(small);
    let leftovers = LEFTOVER_DIFF;
    let (lf, la, ld) = diff_stats(leftovers);
    vec![
        Changeset {
            id: "cs-4".into(),
            card_id: Some("c-104".into()),
            session_id: Some("s-4".into()),
            title: "Squash merge with co-author trailer".into(),
            backend: Backend::ClaudeCode,
            branch: "driver/c-104-squash-trailer".into(),
            files_changed: sf,
            additions: sa,
            deletions: sd,
            checks: vec![
                CheckResult { name: "cargo test -p driver-git".into(), status: CheckStatus::Passed, summary: "41 passed".into() },
                CheckResult { name: "crate-layout".into(), status: CheckStatus::Passed, summary: "ok".into() },
            ],
            mergeable: Mergeable::Clean,
            conflicts: Vec::new(),
            created: "25 min ago".into(),
            revision: 1,
            changes_requested: false,
            audit_checks: Some(super::fixtures_audit::check_results("cs-4")),
            checks_running: false,
            untested: None,
            checks_revision: None,
        },
        Changeset {
            id: "cs-5".into(),
            card_id: Some("c-105".into()),
            session_id: Some("s-5".into()),
            title: "Capture stream-json fixtures".into(),
            backend: Backend::ClaudeCode,
            branch: "driver/c-105-fixtures".into(),
            files_changed: files,
            additions: add,
            deletions: del,
            checks: vec![CheckResult { name: "cargo test".into(), status: CheckStatus::NotRun, summary: "needs an update first".into() }],
            mergeable: Mergeable::NeedsUpdate,
            conflicts: vec!["crates/driver-core/src/adapter/claude/tool_use.rs".into(), "crates/driver-core/src/adapter/claude/usage.rs".into()],
            created: "2 h ago".into(),
            revision: 3,
            changes_requested: false,
            audit_checks: None,
            checks_running: false,
            untested: None,
            checks_revision: None,
        },
        Changeset {
            id: "cs-6".into(),
            card_id: Some("c-106".into()),
            session_id: Some("s-6".into()),
            title: "Leftover scan on core start".into(),
            backend: Backend::ClaudeCode,
            branch: "driver/c-106-leftovers".into(),
            files_changed: lf,
            additions: la,
            deletions: ld,
            checks: vec![
                CheckResult { name: "cargo test -p driver-git".into(), status: CheckStatus::Failed, summary: "1 failed: leftover::keeps_dirty_worktree".into() },
                CheckResult { name: "crate-layout".into(), status: CheckStatus::Passed, summary: "ok".into() },
            ],
            mergeable: Mergeable::Clean,
            conflicts: Vec::new(),
            created: "yesterday".into(),
            revision: 2,
            changes_requested: false,
            audit_checks: Some(super::fixtures_audit::check_results("cs-6")),
            checks_running: false,
            untested: None,
            checks_revision: None,
        },
    ]
}

pub fn diff_for(changeset: &str) -> String {
    match changeset {
        "cs-4" => SMALL_DIFF.to_string(),
        "cs-6" => LEFTOVER_DIFF.to_string(),
        _ => big_diff(),
    }
}

pub fn inbox() -> Vec<InboxItem> {
    vec![
        InboxItem {
            id: "in-1".into(),
            created: "just now".into(),
            kind: InboxKind::Permission(PermissionRequest {
                session_id: "s-3".into(),
                session_title: "Tidy error messages in driverctl".into(),
                tool: "Edit".into(),
                input: "{\n  \"file_path\": \"crates/driver-core/src/bin/driverctl.rs\",\n  \"old_string\": \"eprintln!(\\\"{:?}\\\", err);\",\n  \"new_string\": \"eprintln!(\\\"driverctl: {err:#}\\\");\"\n}".into(),
                diff_preview: Some(PERMISSION_DIFF.into()),
            }),
            actions: vec![],
        },
        InboxItem {
            id: "in-2".into(),
            created: "4 min ago".into(),
            kind: InboxKind::Permission(PermissionRequest {
                session_id: "s-1".into(),
                session_title: "Retention: prune discarded changesets".into(),
                tool: "Bash".into(),
                input: "{\n  \"command\": \"cargo test -p driver-git retention\",\n  \"description\": \"Run retention tests\"\n}".into(),
                diff_preview: None,
            }),
            actions: vec![],
        },
        InboxItem {
            id: "in-3".into(),
            created: "on start".into(),
            kind: InboxKind::Leftover(Leftover {
                path: PathBuf::from(format!(r"{WT}\s-0")),
                branch: Some("driver/c-099-spike".into()),
                uncommitted_files: 3,
                unmerged_commits: 2,
            }),
            actions: vec![InboxAction::OpenAsReview, InboxAction::Keep, InboxAction::Delete],
        },
        InboxItem {
            id: "in-4".into(),
            created: "1 h ago".into(),
            kind: InboxKind::FailedSession(FailedSession {
                session_id: "s-7".into(),
                session_title: "Permission bridge".into(),
                error: "claude exited with status 1: API rate limit reached; resume after reset (14:20)".into(),
            }),
            actions: vec![InboxAction::Resume, InboxAction::Dismiss],
        },
        InboxItem {
            id: "in-5".into(),
            created: "20 min ago".into(),
            kind: InboxKind::Notice(InboxNotice {
                title: "Capture stream-json fixtures needs an update".into(),
                detail: "main moved after the last merge; the branch no longer applies cleanly.".into(),
                session_id: Some("s-5".into()),
                changeset_id: Some("cs-5".into()),
                needs_update: true,
            }),
            actions: vec![InboxAction::Dismiss],
        },
    ]
}

pub fn handoff_brief(session: &Session, card_title: Option<&str>) -> HandoffBrief {
    HandoffBrief {
        task: card_title.unwrap_or(&session.title).to_string(),
        workspace: session.workspace.clone(),
        files_touched: vec![
            "crates/driver-git/src/retention.rs".into(),
            "crates/driver-git/src/lib.rs".into(),
            "crates/driver-git/tests/retention.rs".into(),
        ],
        last_plan: Some("1. Add `prune_discarded(now, max_age)`\n2. Call it from core start and a daily timer\n3. Test with a fake clock".into()),
        failing_checks: vec!["cargo test -p driver-git: retention::keeps_referenced_refs".into()],
        open_permissions: vec!["Bash: cargo test -p driver-git retention".into()],
    }
}

// ---------------------------------------------------------------------------------------------
// Transcripts

fn usage(input: u64, output: u64, cost: f64, ms: u64) -> Usage {
    Usage { input_tokens: input, output_tokens: output, cache_read_tokens: input * 6, cost_usd: cost, duration_ms: ms }
}

fn text(id: &str, parent: Option<&str>, s: &str) -> TranscriptEvent {
    TranscriptEvent::AssistantText { id: id.into(), parent: parent.map(Into::into), delta: s.into() }
}

fn tool(call: &str, parent: Option<&str>, name: &str, input: &str) -> TranscriptEvent {
    TranscriptEvent::ToolCallStarted { call_id: call.into(), parent: parent.map(Into::into), name: name.into(), input: input.into() }
}

fn done(call: &str, result: &str) -> TranscriptEvent {
    TranscriptEvent::ToolCallFinished { call_id: call.into(), result: result.into(), is_error: false }
}

/// Where the mock keeps image files (made up on first use, like the core's blobs).
pub fn mock_blob_dir() -> PathBuf {
    std::env::temp_dir().join("driver-shell-mock").join("blobs")
}

/// A PNG made up for the fixtures: a soft gradient with a few bars, like a small chart or a
/// screenshot, so thumbnails show something.
fn mock_png(name: &str, w: u32, h: u32, hue: [u8; 3]) -> ImageFile {
    let path = mock_blob_dir().join(name);
    if !path.is_file() {
        let img = image::RgbImage::from_fn(w, h, |x, y| {
            let bar = (x * 6 / w) as u32;
            let top = h - h * (2 + (bar * 37 % 7)) / 10;
            let shade = |c: u8, k: u32| (c as u32 * k / 255) as u8;
            if y > top && x % (w / 6) > 6 {
                image::Rgb([shade(hue[0], 255), shade(hue[1], 255), shade(hue[2], 255)])
            } else {
                let g = 235 - (y * 30 / h) as u8;
                image::Rgb([g, g, g.saturating_add(8)])
            }
        });
        std::fs::create_dir_all(mock_blob_dir()).ok();
        img.save_with_format(&path, image::ImageFormat::Png).ok();
    }
    ImageFile { path, media_type: "image/png".into() }
}

pub fn transcript(session: &str) -> Vec<TranscriptEvent> {
    use TranscriptEvent as E;
    match session {
        "s-1" => vec![
            E::UserMessage { id: "u1".into(), text: "Work card c-101: prune discarded changesets after 7 days. Keep anything an open review still references.".into() },
            E::Thinking { id: "th1".into(), parent: None, delta: "The retention refs live under refs/driver/discarded. I need the creation time; the ref name carries a timestamp? Check driver-git first. A fake clock is required by the acceptance notes, so the function should take `now` as a parameter.".into() },
            text("a1", None, "I'll start by looking at how discarded changesets are stored today."),
            tool("t1", None, "Grep", "{\n  \"pattern\": \"refs/driver/discarded\",\n  \"path\": \"crates\"\n}"),
            done("t1", "crates/driver-git/src/review.rs:212:    let r = format!(\"refs/driver/discarded/{}-{}\", id, ts);\ncrates/driver-git/src/review.rs:240:    // TODO: prune"),
            tool("t2", None, "Read", "{\n  \"file_path\": \"crates/driver-git/src/review.rs\",\n  \"offset\": 200,\n  \"limit\": 60\n}"),
            done("t2", "200  pub fn discard(&self, cs: &ChangesetId) -> Result<()> {\n201      let ts = self.clock.now().timestamp();\n...\n240      // TODO: prune\n241  }"),
            text("a2", None, "Refs carry a unix timestamp suffix, so I can prune by name without reading commits. Before writing code I'll have a subagent check which refs open reviews still reference."),
            tool("t3", None, "Task", "{\n  \"description\": \"Find review references\",\n  \"subagent_type\": \"Explore\",\n  \"prompt\": \"List every place that keeps a ref alive for an open review\"\n}"),
            text("sa1", Some("t3"), "Searching for review state that pins refs."),
            tool("t3a", Some("t3"), "Grep", "{\n  \"pattern\": \"open_reviews|ReviewState\",\n  \"path\": \"crates/driver-git\"\n}"),
            done("t3a", "crates/driver-git/src/review.rs:31: pub struct ReviewState {\ncrates/driver-git/src/review.rs:88: fn open_reviews(&self)"),
            tool("t3b", Some("t3"), "Read", "{\n  \"file_path\": \"crates/driver-git/src/review.rs\",\n  \"offset\": 25,\n  \"limit\": 80\n}"),
            done("t3b", "31  pub struct ReviewState {\n32      pub head: Oid,\n33      pub base: Oid,\n34      pub discarded_from: Option<String>,\n..."),
            text("sa2", Some("t3"), "`ReviewState::discarded_from` is the only pin: a review reopened from a discarded ref keeps that ref alive."),
            done("t3", "Only `ReviewState::discarded_from` pins a discarded ref (review.rs:34)."),
            text("a3", None, "Plan:\n\n1. Add `prune_discarded(now, max_age, pinned)` in a new `retention.rs`.\n2. Parse the timestamp from the ref name; skip refs that are pinned.\n3. Call it on core start and once a day.\n4. Tests with a fake clock.\n\nWriting the module now."),
            tool("t4", None, "Write", "{\n  \"file_path\": \"crates/driver-git/src/retention.rs\",\n  \"content\": \"//! Retention of discarded changesets ... (78 lines)\"\n}"),
            done("t4", "File written: crates/driver-git/src/retention.rs (78 lines)"),
            tool("t5", None, "Edit", "{\n  \"file_path\": \"crates/driver-git/src/lib.rs\",\n  \"old_string\": \"pub mod review;\",\n  \"new_string\": \"pub mod retention;\\npub mod review;\"\n}"),
            done("t5", "Applied 1 edit"),
            E::TurnEnded { usage: usage(48_211, 3_904, 0.31, 74_000) },
            E::UserMessage { id: "u2".into(), text: "Also log every pruned ref to the event log. This is how the review list looks with a pinned ref:".into() },
            E::Images { target: "u2".into(), images: vec![mock_png("review-list.png", 320, 200, [70, 120, 220])] },
            text("a4", None, "Good point. The event log lives in the core, not in driver-git, so `prune_discarded` will **return** the pruned refs and the core logs them. That keeps driver-git free of the event-log dependency."),
            tool("t8", None, "Read", "{\n  \"file_path\": \"docs/retention-flow.png\"\n}"),
            done("t8", "[image]"),
            E::Images { target: "t8".into(), images: vec![mock_png("retention-flow.png", 240, 160, [60, 170, 110])] },
            tool("t9", None, "Write", "{\n  \"file_path\": \"docs/retention-report.html\",\n  \"content\": \"<!doctype html> ... (40 lines)\"\n}"),
            done("t9", "File written: docs/retention-report.html (40 lines)"),
            tool("t6", None, "Edit", "{\n  \"file_path\": \"crates/driver-git/src/retention.rs\",\n  \"old_string\": \"-> Result<usize>\",\n  \"new_string\": \"-> Result<Vec<PrunedRef>>\"\n}"),
            done("t6", "Applied 1 edit"),
            tool("t7", None, "Bash", "{\n  \"command\": \"cargo test -p driver-git retention\"\n}"),
            TranscriptEvent::ToolCallFinished { call_id: "t7".into(), result: "running 3 tests\ntest retention::prunes_old_refs ... ok\ntest retention::keeps_recent_refs ... ok\ntest retention::keeps_referenced_refs ... FAILED\n\nfailures:\n  left: [\"refs/driver/discarded/cs-2-1700000000\"]\n right: []".into(), is_error: true },
            text("a5", None, "One failure: pinned refs are pruned because I compare the full ref name against `discarded_from`, which stores only the changeset id. Fixing the comparison."),
            E::TurnEnded { usage: usage(61_877, 2_115, 0.27, 52_000) },
        ],
        "s-2" => vec![
            E::UserMessage { id: "u1".into(), text: "Explain the event log schema. What is append-only and how does replay work?".into() },
            text("a1", None, "The event log is one SQLite file per project, `events.db`.\n\n| table | purpose |\n|---|---|\n| `events` | append-only rows: `seq`, `ts`, `kind`, `session_id`, `payload` (JSON) |\n| `snapshots` | periodic materialized state, keyed by `seq` |\n\n**Append-only:** rows in `events` are never updated or deleted; corrections are new events.\n\n**Replay:** on start the core loads the newest snapshot and applies every event with a higher `seq`. That is why handlers must be deterministic and must not read the clock."),
            E::TurnEnded { usage: usage(12_011, 812, 0.05, 9_000) },
            E::UserMessage { id: "u2".into(), text: "Where is the snapshot interval set?".into() },
            tool("t1", None, "Grep", "{\n  \"pattern\": \"SNAPSHOT_EVERY\"\n}"),
            done("t1", "crates/driver-core/src/log.rs:14: const SNAPSHOT_EVERY: u64 = 500;"),
            text("a2", None, "`crates/driver-core/src/log.rs:14`: a snapshot every **500** events. It is a constant, not a setting."),
            E::TurnEnded { usage: usage(14_870, 301, 0.03, 4_000) },
        ],
        "s-3" => vec![
            E::UserMessage { id: "u1".into(), text: "driverctl prints `{:?}` for errors. Make them readable; one edit at a time.".into() },
            text("a1", None, "I'll switch the top-level handler to print the error chain with `{err:#}`."),
            tool("t1", None, "Edit", "{\n  \"file_path\": \"crates/driver-core/src/bin/driverctl.rs\"\n}"),
            E::System { text: "Waiting for permission: Edit crates/driver-core/src/bin/driverctl.rs".into() },
        ],
        "s-7" => vec![
            E::UserMessage { id: "u1".into(), text: "Implement `driver-core mcp-bridge --session <id>`.".into() },
            text("a1", None, "Starting with the stdio MCP server skeleton."),
            E::System { text: "Session failed: claude exited with status 1 (API rate limit reached)".into() },
        ],
        _ => vec![
            E::UserMessage { id: "u1".into(), text: "Work the card.".into() },
            text("a1", None, "Done. The changeset is in review."),
            E::TurnEnded { usage: usage(20_000, 1_500, 0.12, 30_000) },
        ],
    }
}

/// A long synthetic transcript (for the virtualization check): `turns` turns of mixed items.
pub fn long_transcript(turns: usize) -> Vec<TranscriptEvent> {
    let mut out = Vec::with_capacity(turns * 8);
    for t in 0..turns {
        out.push(TranscriptEvent::UserMessage { id: format!("lu{t}"), text: format!("Step {t}: continue with the next file and keep the tests green.") });
        out.push(TranscriptEvent::Thinking { id: format!("lth{t}"), parent: None, delta: format!("Turn {t}. Check the module boundaries before editing; the previous step touched the parser.") });
        out.push(text(&format!("la{t}"), None, &format!("Working on **step {t}**. I'll read the file first, then make a small edit and run the tests.\n\n```rust\nfn step_{t}() -> usize {{\n    {t}\n}}\n```")));
        let c = format!("lt{t}");
        out.push(tool(&c, None, "Read", &format!("{{\n  \"file_path\": \"src/module_{t}.rs\"\n}}")));
        out.push(done(&c, &format!("1  //! module {t}\n2  pub fn run() {{}}")));
        let e = format!("le{t}");
        out.push(tool(&e, None, "Edit", &format!("{{\n  \"file_path\": \"src/module_{t}.rs\"\n}}")));
        out.push(done(&e, "Applied 1 edit"));
        out.push(TranscriptEvent::TurnEnded { usage: usage(30_000 + t as u64, 900, 0.04, 8_000) });
    }
    out
}

/// The scripted reply the mock streams after the user sends a message.
pub fn scripted_reply(prompt: &str, turn: usize) -> (String, Vec<(String, String, String)>) {
    let text = format!(
        "Understood: _{}_\n\nI'll look at the relevant code first, then make the change and run the checks. \
         Streaming this reply word by word so the transcript shows live updates.",
        prompt.lines().next().unwrap_or("").chars().take(80).collect::<String>()
    );
    let tools = vec![
        (format!("live-{turn}-1"), "Grep".to_string(), "{\n  \"pattern\": \"prune_discarded\"\n}".to_string()),
        (format!("live-{turn}-2"), "Bash".to_string(), "{\n  \"command\": \"cargo test -p driver-git\"\n}".to_string()),
    ];
    (text, tools)
}

// ---------------------------------------------------------------------------------------------
// Diffs

pub fn diff_stats(diff: &str) -> (u32, u32, u32) {
    let mut files = 0;
    let mut add = 0;
    let mut del = 0;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            files += 1;
        } else if line.starts_with("+++") || line.starts_with("---") {
        } else if line.starts_with('+') {
            add += 1;
        } else if line.starts_with('-') {
            del += 1;
        }
    }
    (files, add, del)
}

/// The same diff after the branch was rebased onto a base that gained three lines above every
/// hunk: old-side starts move down by three.
pub fn rebased(diff: &str) -> String {
    let mut out = String::with_capacity(diff.len());
    for line in diff.split_inclusive('\n') {
        let shifted = line.strip_prefix("@@ -").and_then(|rest| {
            let (old, tail) = rest.split_once(' ')?;
            let (start, count) = old.split_once(',').unwrap_or((old, ""));
            let start: u32 = start.parse().ok()?;
            let count = if count.is_empty() { String::new() } else { format!(",{count}") };
            Some(format!("@@ -{}{count} {tail}", start + 3))
        });
        out.push_str(shifted.as_deref().unwrap_or(line));
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Working agreement

pub fn agreement() -> driver_proto::agreement::WorkingAgreement {
    use driver_proto::agreement::{PermissionRule, Preset, RuleAction, RuleSource, WorkingAgreement};
    let rule = |action, tool: &str, pattern: Option<&str>, reason: Option<&str>| PermissionRule {
        action,
        tool: tool.into(),
        pattern: pattern.map(Into::into),
        reason: reason.map(Into::into),
        source: RuleSource::User,
    };
    WorkingAgreement {
        preset: Preset::Implementer,
        rules: vec![
            rule(RuleAction::Allow, "Bash", Some("cargo test:*"), Some("tests are safe to run")),
            rule(RuleAction::Allow, "Bash", Some("cargo check:*"), None),
            rule(RuleAction::Deny, "Bash", Some("git push:*"), Some("pushing is the user's call")),
            rule(RuleAction::Ask, "@edit", Some("Cargo.toml"), Some("dependency changes need a look")),
        ],
        review_waivers: vec!["docs/**".into()],
        cards: Default::default(),
    }
}

/// What `agreement.get` returns: the agreement plus a compile for its preset. The mock compiles
/// a fixed set of protected and preset rules around the user's.
pub fn agreement_view(project_id: &str, a: &driver_proto::agreement::WorkingAgreement) -> driver_proto::methods::AgreementView {
    use driver_proto::agreement::{BaselineMode, CompiledAgreement, PermissionRule, Preset, RuleAction, RuleSource};
    let rule = |action, tool: &str, pattern: Option<&str>, reason: Option<&str>, source| PermissionRule {
        action,
        tool: tool.into(),
        pattern: pattern.map(Into::into),
        reason: reason.map(Into::into),
        source,
    };
    let mut rules = vec![
        rule(RuleAction::Deny, "@edit", Some("{appdata}/**"), Some("app data is user-only"), RuleSource::Protected),
        rule(RuleAction::Deny, "@edit", Some(".driver/project.toml"), Some("user-only"), RuleSource::Protected),
    ];
    rules.extend(a.rules.iter().cloned());
    let (baseline, preset_rules) = match a.preset {
        Preset::Advisor | Preset::Reviewer => (
            BaselineMode::Plan,
            vec![
                rule(RuleAction::Allow, "@read", None, None, RuleSource::Preset),
                rule(RuleAction::Deny, "@edit", None, Some("read-only preset"), RuleSource::Preset),
            ],
        ),
        Preset::Pair => (BaselineMode::Default, vec![rule(RuleAction::Allow, "@read", None, None, RuleSource::Preset)]),
        Preset::Implementer => (
            BaselineMode::AcceptEdits,
            vec![
                rule(RuleAction::Allow, "@read", None, None, RuleSource::Preset),
                rule(RuleAction::Allow, "@edit", Some("**"), Some("own worktree"), RuleSource::Preset),
            ],
        ),
    };
    rules.extend(preset_rules);
    let summary = rules
        .iter()
        .map(|r| {
            let action = match r.action {
                RuleAction::Allow => "allow",
                RuleAction::Ask => "ask",
                RuleAction::Deny => "deny",
            };
            let mut line = format!("{action} {}", r.tool);
            if let Some(p) = &r.pattern {
                line.push_str(&format!(" {p}"));
            }
            if let Some(reason) = &r.reason {
                line.push_str(&format!(" ({reason})"));
            }
            line
        })
        .collect();
    driver_proto::methods::AgreementView {
        project_id: project_id.into(),
        agreement: a.clone(),
        compiled: CompiledAgreement {
            preset: a.preset,
            workspace: a.preset.workspace_kind(),
            baseline,
            rules,
            default_action: RuleAction::Ask,
            summary,
            backend_args: [(
                "claude-code".to_string(),
                vec!["--permission-mode".to_string(), "default".to_string(), "--permission-prompt-tool".to_string(), "mcp__driver__permission".to_string()],
            )]
            .into_iter()
            .collect(),
        },
        path: format!(r"C:\Users\nikla\AppData\Local\agentic-driver\projects\{project_id}\agreement.toml"),
    }
}

pub const SMALL_DIFF: &str = r#"diff --git a/crates/driver-git/src/merge.rs b/crates/driver-git/src/merge.rs
index 3f2a9c1..8d0e4b7 100644
--- a/crates/driver-git/src/merge.rs
+++ b/crates/driver-git/src/merge.rs
@@ -1,10 +1,11 @@
 //! Merging an approved changeset into the base branch.

 use std::path::Path;

 use anyhow::{Context, Result};

-use crate::git::Git;
+use crate::git::{Git, Signature};
+use crate::trailer::co_author;

 #[derive(Clone, Copy, Debug, PartialEq, Eq)]
 pub enum MergeStyle {
@@ -41,16 +42,24 @@ impl Merger<'_> {
     /// Squash the changeset branch onto `base` as a single commit.
     pub fn squash(&self, branch: &str, message: &str) -> Result<Oid> {
         let base = self.git.rev_parse(&self.base)?;
         self.git
             .run(["merge", "--squash", "--no-commit", branch])
             .with_context(|| format!("squash {branch} onto {}", self.base))?;
-        let oid = self.git.commit(message)?;
+        let agent = self.agent_signature(branch)?;
+        let message = match agent {
+            Some(sig) => format!("{message}\n\n{}", co_author(&sig)),
+            None => message.to_string(),
+        };
+        let oid = self.git.commit(&message)?;
         debug_assert_ne!(oid, base);
         Ok(oid)
     }

-    fn agent_signature(&self, _branch: &str) -> Result<()> {
-        Ok(())
+    /// The author of the branch's commits when it is not the user.
+    fn agent_signature(&self, branch: &str) -> Result<Option<Signature>> {
+        let user = self.git.config("user.email")?;
+        let authors = self.git.authors(&format!("{}..{branch}", self.base))?;
+        Ok(authors.into_iter().find(|a| a.email != user))
     }
 }

diff --git a/crates/driver-git/src/trailer.rs b/crates/driver-git/src/trailer.rs
new file mode 100644
index 0000000..c1d2e3f
--- /dev/null
+++ b/crates/driver-git/src/trailer.rs
@@ -0,0 +1,22 @@
+//! Commit message trailers.
+
+use crate::git::Signature;
+
+/// `Co-authored-by: Name <email>` for a signature.
+pub fn co_author(sig: &Signature) -> String {
+    format!("Co-authored-by: {} <{}>", sig.name, sig.email)
+}
+
+#[cfg(test)]
+mod tests {
+    use super::*;
+
+    #[test]
+    fn formats_trailer() {
+        let sig = Signature { name: "Claude".into(), email: "noreply@anthropic.com".into() };
+        assert_eq!(
+            co_author(&sig),
+            "Co-authored-by: Claude <noreply@anthropic.com>"
+        );
+    }
+}
diff --git a/crates/driver-git/src/lib.rs b/crates/driver-git/src/lib.rs
index 77ab012..90cd1e2 100644
--- a/crates/driver-git/src/lib.rs
+++ b/crates/driver-git/src/lib.rs
@@ -3,4 +3,5 @@ pub mod git;
 pub mod merge;
 pub mod review;
 pub mod snapshot;
+pub mod trailer;
 pub mod worktree;
"#;

pub const LEFTOVER_DIFF: &str = r#"diff --git a/crates/driver-git/src/leftover.rs b/crates/driver-git/src/leftover.rs
new file mode 100644
index 0000000..5a6b7c8
--- /dev/null
+++ b/crates/driver-git/src/leftover.rs
@@ -0,0 +1,31 @@
+//! Leftover scan: worktrees and branches without a live session or open review.
+
+use std::path::PathBuf;
+
+use anyhow::Result;
+
+use crate::git::Git;
+
+#[derive(Debug, Clone, PartialEq, Eq)]
+pub struct Leftover {
+    pub worktree: PathBuf,
+    pub branch: Option<String>,
+    pub dirty: bool,
+    pub unmerged: usize,
+}
+
+/// Everything under our worktree root that nothing claims.
+pub fn scan(git: &Git, known: &[PathBuf]) -> Result<Vec<Leftover>> {
+    let mut out = Vec::new();
+    for wt in git.worktrees()? {
+        if known.contains(&wt.path) {
+            continue;
+        }
+        let dirty = git.at(&wt.path).is_dirty()?;
+        let unmerged = git.count(&format!("main..{}", wt.branch.as_deref().unwrap_or("HEAD")))?;
+        out.push(Leftover { worktree: wt.path, branch: wt.branch, dirty, unmerged });
+    }
+    Ok(out)
+}
+
+// Removal policy lives in the core: only clean, fully merged leftovers go silently.
diff --git a/crates/driver-git/src/worktree.rs b/crates/driver-git/src/worktree.rs
index 1b2c3d4..2c3d4e5 100644
--- a/crates/driver-git/src/worktree.rs
+++ b/crates/driver-git/src/worktree.rs
@@ -58,6 +58,6 @@ impl Worktrees {
     pub fn remove(&self, path: &Path) -> Result<()> {
-        self.git.run(["worktree", "remove", "--force", &path.to_string_lossy()])?;
+        self.git.run(["worktree", "remove", &path.to_string_lossy()])?;
         self.git.run(["worktree", "prune"])?;
         Ok(())
     }
 }
"#;

pub const PERMISSION_DIFF: &str = r#"diff --git a/crates/driver-core/src/bin/driverctl.rs b/crates/driver-core/src/bin/driverctl.rs
--- a/crates/driver-core/src/bin/driverctl.rs
+++ b/crates/driver-core/src/bin/driverctl.rs
@@ -18,7 +18,7 @@ fn main() -> ExitCode {
     match run(args) {
         Ok(()) => ExitCode::SUCCESS,
         Err(err) => {
-            eprintln!("{:?}", err);
+            eprintln!("driverctl: {err:#}");
             ExitCode::FAILURE
         }
     }
"#;

/// A generated changeset of well over 5,000 diff lines across many files.
pub fn big_diff() -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(400_000);
    let kinds = ["assistant_text", "tool_use", "tool_result", "thinking", "usage", "system_init", "permission", "subagent"];
    for (f, kind) in kinds.iter().enumerate() {
        // A new fixture file (pure additions).
        let path = format!("crates/driver-core/tests/fixtures/stream_json/{kind}.jsonl");
        let n = 420 + f * 13;
        writeln!(out, "diff --git a/{path} b/{path}\nnew file mode 100644\nindex 0000000..{:07x}\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{n} @@", 0x1a2b3c + f).unwrap();
        for i in 0..n {
            writeln!(
                out,
                "+{{\"type\":\"{kind}\",\"session_id\":\"5f0c{f:02}\",\"seq\":{i},\"message\":{{\"id\":\"msg_{f}{i:04}\",\"content\":[{{\"type\":\"text\",\"text\":\"chunk {i} of {kind}\"}}]}}}}"
            )
            .unwrap();
        }
        // A modified parser test with several hunks.
        let path = format!("crates/driver-core/src/adapter/claude/{kind}.rs");
        writeln!(out, "diff --git a/{path} b/{path}\nindex {:07x}..{:07x} 100644\n--- a/{path}\n+++ b/{path}", 0x3c4d5e + f, 0x4d5e6f + f).unwrap();
        let mut old_line = 1;
        let mut new_line = 1;
        for h in 0..12 {
            old_line += 17;
            new_line += 17 + h;
            writeln!(out, "@@ -{old_line},8 +{new_line},{} @@ impl Parser {{", 10 + (h % 3)).unwrap();
            writeln!(out, "     fn parse_{kind}_{h}(&mut self, line: &str) -> Result<Event> {{").unwrap();
            writeln!(out, "         let value: serde_json::Value = serde_json::from_str(line)?;").unwrap();
            writeln!(out, "-        let seq = value[\"seq\"].as_u64().unwrap();").unwrap();
            writeln!(out, "+        let seq = value[\"seq\"]").unwrap();
            writeln!(out, "+            .as_u64()").unwrap();
            for k in 0..(h % 3) {
                writeln!(out, "+            // case {k}: tolerate missing sequence numbers in old fixtures").unwrap();
            }
            writeln!(out, "+            .context(\"missing seq\")?;").unwrap();
            writeln!(out, "         self.check_order(seq)?;").unwrap();
            writeln!(out, "         let kind = value[\"type\"].as_str().unwrap_or_default();").unwrap();
            writeln!(out, "         debug_assert_eq!(kind, \"{kind}\");").unwrap();
            writeln!(out, "         Ok(Event::from_value(value)?)").unwrap();
            writeln!(out, "     }}").unwrap();
            old_line += 8;
            new_line += 10 + (h % 3);
        }
    }
    // A deleted file.
    let path = "crates/driver-core/tests/fixtures/legacy.jsonl";
    writeln!(out, "diff --git a/{path} b/{path}\ndeleted file mode 100644\nindex 9e8d7c6..0000000\n--- a/{path}\n+++ /dev/null\n@@ -1,240 +0,0 @@").unwrap();
    for i in 0..240 {
        writeln!(out, "-{{\"legacy\":true,\"n\":{i}}}").unwrap();
    }
    out
}

/// `usage.limits` for the mock: a Max plan, the session window 64 % used (resets in 2 h),
/// the week 23 %, one model's week 81 %.
pub fn usage_limits() -> UsageLimits {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let limit = |kind: &str, label: &str, percent: f64, secs: i64, severity: &str| PlanLimit {
        kind: kind.into(),
        label: label.into(),
        percent,
        resets_at: Some(rfc3339(now + secs)),
        severity: Some(severity.into()),
    };
    UsageLimits {
        backend: driver_proto::BackendId::claude_code(),
        available: true,
        reason: None,
        plan: Some("max".into()),
        limits: vec![
            limit("session", "Current session", 64.0, 2 * 3600 + 600, "normal"),
            limit("weekly_all", "This week, all models", 23.0, 4 * 86_400, "normal"),
            limit("weekly_scoped", "This week, Opus", 81.0, 4 * 86_400, "warning"),
        ],
        fetched_at: rfc3339(now),
    }
}

/// Seconds since the epoch as `YYYY-MM-DDTHH:MM:SSZ`.
fn rfc3339(secs: i64) -> String {
    // Civil from days (Howard Hinnant).
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// `usage.summary` for the mock: a project over four sessions, or one session (a quarter of it).
pub fn usage_summary(session: Option<&str>) -> UsageSummary {
    let div = if session.is_some() { 4 } else { 1 };
    let share = |kind, source: Option<&str>, est: u64| UsageShare { kind, source: source.map(Into::into), est_tokens: est / div };
    let row = |tool: &str, source: &str, calls: u32, defs: u32, inp: u64, out: u64, spilled: u32, largest: u64| UsageToolRow {
        tool: tool.into(),
        source: source.into(),
        calls: calls / div as u32,
        errors: if tool == "cargo.test" { 1 } else { 0 },
        definitions: defs,
        est_input_tokens: inp / div,
        est_output_tokens: out / div,
        spilled: spilled / div as u32,
        largest_result_tokens: largest,
    };
    UsageSummary {
        session_id: session.map(|s| s.to_string().into()),
        sessions: if session.is_some() { 1 } else { 4 },
        shares: vec![
            share(UsageShareKind::Results, Some("plugin:cargo"), 48_200),
            share(UsageShareKind::Gateway, None, 22_400),
            share(UsageShareKind::Results, Some("builtin"), 14_900),
            share(UsageShareKind::Instructions, None, 9_600),
            share(UsageShareKind::Skills, None, 5_200),
            share(UsageShareKind::Results, Some("mcp:github"), 4_100),
            share(UsageShareKind::Definitions, None, 2_800),
        ],
        tools: vec![
            row("cargo.test", "plugin:cargo", 24, 1, 960, 31_400, 4, 6_000),
            row("cargo.check", "plugin:cargo", 32, 1, 640, 16_800, 0, 2_100),
            row("board.list", "builtin", 18, 0, 360, 8_200, 0, 900),
            row("board.get", "builtin", 22, 0, 440, 5_900, 0, 600),
            row("github.search_issues", "mcp:github", 4, 2, 280, 4_100, 0, 1_800),
            row("cargo.clippy", "plugin:cargo", 0, 1, 0, 0, 0, 0),
            row("github.create_pr", "mcp:github", 0, 1, 0, 0, 0, 0),
        ],
        never_called: vec!["cargo.clippy".into(), "github.create_pr".into()],
        budget: UsageBudget { max_tool_result_tokens: DEFAULT_MAX_TOOL_RESULT_TOKENS, spilled: 4 / div as u32, bytes_kept_out: 412_000 / div },
        totals: driver_proto::session::Usage {
            input_tokens: 1_240_000 / div,
            output_tokens: 86_000 / div,
            cache_read_tokens: 3_900_000 / div,
            cache_creation_tokens: 210_000 / div,
            cost_usd: 7.84 / div as f64,
            turns: 96 / div as u32,
            partial_turns: 0,
        },
    }
}
