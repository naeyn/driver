//! Fake audit data for the mock core: hints, proposals, skills, guidelines, checks, the manual
//! guide, the Claude Code history preview and an import outcome.

use driver_proto::agreement::{PermissionRule, RuleAction, RuleSource};
use driver_proto::audit::*;
use driver_proto::ids::SessionId as Sid;

use super::types::{CheckEntry, CliHistoryPreview, CliSessionSummary, GuidelineInfo, ManualInfo};

/// About four characters per token, like the core's estimator.
pub fn est(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(4)
}

fn ev_event(session: &str, seq: i64, note: &str) -> Evidence {
    Evidence { source: EvidenceSource::Event { session_id: Some(Sid::new(session)), seq }, note: note.into() }
}
fn ev_session(session: &str, note: &str) -> Evidence {
    Evidence { source: EvidenceSource::Session { session_id: Sid::new(session) }, note: note.into() }
}
fn ev_file(path: &str, line: Option<u32>, note: &str) -> Evidence {
    Evidence { source: EvidenceSource::File { path: path.into(), line }, note: note.into() }
}
fn ev_cli(id: &str, line: u64, note: &str) -> Evidence {
    Evidence { source: EvidenceSource::CliSession { cli_session_id: id.into(), line: Some(line), uuid: None }, note: note.into() }
}
fn ev_check(check: &str, note: &str) -> Evidence {
    Evidence { source: EvidenceSource::Check { check: check.into() }, note: note.into() }
}

// ---------------------------------------------------------------------------------------------
// checks

const NO_TODO: &str = r#"# Fails when a changed Rust file adds a TODO without a card reference.
param([string[]]$Files = @())
$bad = @()
foreach ($f in $Files) {
  if ($f -notlike '*.rs') { continue }
  $n = 0
  foreach ($line in Get-Content -LiteralPath $f) {
    $n++
    if ($line -match 'TODO(?!\(c-\d+\))') { $bad += "${f}:${n}: $($line.Trim())" }
  }
}
if ($bad.Count -gt 0) {
  $bad | ForEach-Object { Write-Error $_ }
  Write-Error "TODOs need a card reference: TODO(c-123)."
  exit 1
}
"#;

const CRATE_LAYOUT: &str = r#"# Every crate under crates/ has src/lib.rs or src/main.rs and a README line in docs/.
$fail = $false
Get-ChildItem crates -Directory | ForEach-Object {
  $c = $_.Name
  if (-not (Test-Path "crates/$c/src/lib.rs") -and -not (Test-Path "crates/$c/src/main.rs")) {
    Write-Error "crates/${c}: no src/lib.rs or src/main.rs"; $fail = $true
  }
  if (-not (Select-String -Path docs/ARCHITECTURE.md -Pattern "``$c``" -Quiet)) {
    Write-Error "crates/${c}: not described in docs/ARCHITECTURE.md"; $fail = $true
  }
}
if ($fail) { exit 1 }
"#;

const FMT: &str = "#!/usr/bin/env bash\n# rustfmt --check on the changed Rust files.\nset -euo pipefail\nfiles=$(printf '%s\\n' \"$@\" | grep '\\.rs$' || true)\n[ -z \"$files\" ] && exit 0\nrustfmt --edition 2021 --check $files\n";

pub fn check_results(changeset: &str) -> Vec<CheckResult> {
    let pass = |name: &str, file: &str, ms: u64, msg: &str| CheckResult {
        name: name.into(),
        file: file.into(),
        rule: None,
        status: CheckStatus::Passed,
        exit_code: Some(0),
        duration_ms: ms,
        message: msg.into(),
        stdout_tail: msg.into(),
        stderr_tail: String::new(),
        truncated: false,
    };
    match changeset {
        "cs-6" => vec![
            pass("rustfmt", "fmt.sh", 840, ""),
            CheckResult {
                name: "No bare TODOs".into(),
                file: "no-todo.ps1".into(),
                rule: Some("todo-needs-card".into()),
                status: CheckStatus::Failed,
                exit_code: Some(1),
                duration_ms: 1_310,
                message: "crates/driver-core/src/leftover.rs:88: // TODO: prune on start\nTODOs need a card reference: TODO(c-123).".into(),
                stdout_tail: String::new(),
                stderr_tail: "no-todo.ps1 : crates/driver-core/src/leftover.rs:88: // TODO: prune on start\n    + CategoryInfo          : NotSpecified: (:) [Write-Error], WriteErrorException\nno-todo.ps1 : crates/driver-core/src/leftover.rs:141: // TODO handle detached HEAD\nno-todo.ps1 : TODOs need a card reference: TODO(c-123).".into(),
                truncated: false,
            },
            CheckResult {
                name: "Crate layout".into(),
                file: "crate-layout.ps1".into(),
                rule: None,
                status: CheckStatus::TimedOut,
                exit_code: None,
                duration_ms: 120_000,
                message: "killed after 120 s".into(),
                stdout_tail: String::new(),
                stderr_tail: String::new(),
                truncated: false,
            },
        ],
        _ => vec![
            pass("rustfmt", "fmt.sh", 790, ""),
            pass("No bare TODOs", "no-todo.ps1", 1_120, ""),
            pass("Crate layout", "crate-layout.ps1", 2_410, "6 crates OK"),
        ],
    }
}

pub fn checks() -> Vec<CheckEntry> {
    let results = check_results("cs-6");
    vec![
        CheckEntry {
            info: CheckInfo {
                name: "rustfmt".into(),
                file: "fmt.sh".into(),
                description: Some("rustfmt --check on changed Rust files".into()),
                rule: None,
                interpreter: Some("bash".into()),
                timeout_secs: 60,
                applies_to: vec!["**/*.rs".into()],
                problems: Vec::new(),
            },
            script: FMT.into(),
            last: Some(results[0].clone()),
            last_run: Some("2026-11-17T08:51:10Z".into()),
        },
        CheckEntry {
            info: CheckInfo {
                name: "No bare TODOs".into(),
                file: "no-todo.ps1".into(),
                description: Some("TODOs in Rust code must name a card".into()),
                rule: Some("todo-needs-card".into()),
                interpreter: Some("powershell".into()),
                timeout_secs: 120,
                applies_to: vec!["crates/**/*.rs".into(), "shell/src/**/*.rs".into()],
                problems: Vec::new(),
            },
            script: NO_TODO.into(),
            last: Some(results[1].clone()),
            last_run: Some("2026-11-17T08:51:10Z".into()),
        },
        CheckEntry {
            info: CheckInfo {
                name: "Crate layout".into(),
                file: "crate-layout.ps1".into(),
                description: Some("Every crate has an entry point and is described in ARCHITECTURE.md".into()),
                rule: None,
                interpreter: Some("powershell".into()),
                timeout_secs: 120,
                applies_to: Vec::new(),
                problems: vec!["checks.toml: `applies_to` is empty, so the check runs on every changeset".into()],
            },
            script: CRATE_LAYOUT.into(),
            last: Some(results[2].clone()),
            last_run: Some("2026-11-17T08:51:10Z".into()),
        },
    ]
}

// ---------------------------------------------------------------------------------------------
// hints

pub fn hints() -> Vec<Hint> {
    vec![
        Hint {
            id: "hint-correction-review".into(),
            trigger: HintTrigger::Correction {
                covered_by: vec![
                    InstructionRef { kind: InstructionKind::Guideline, name: "rust-style".into() },
                    InstructionRef { kind: InstructionKind::Check, name: "no-todo.ps1".into() },
                ],
            },
            title: "Review corrections on files the rust-style guideline covers".into(),
            summary: "Three reviews asked for the same change (error context with `anyhow::Context` instead of `map_err(|e| anyhow!(...))`). The rust-style guideline covers these files but does not say it.".into(),
            evidence: vec![
                ev_event("s-4", 1_204, "review requested changes on crates/driver-git/src/merge.rs"),
                ev_event("s-6", 1_877, "review requested changes on crates/driver-core/src/leftover.rs"),
                ev_event("s-1", 2_015, "you rewrote 4 lines in crates/driver-core/src/retention.rs"),
            ],
            signal_ids: vec!["sig-corr-1".into(), "sig-corr-2".into(), "sig-edit-1".into()],
            new_evidence: 1,
            raised_at: "2026-11-17T08:40:00Z".into(),
        },
        Hint {
            id: "hint-dead-reference".into(),
            trigger: HintTrigger::DeadReference,
            title: "The git-worktrees skill names a script that is gone".into(),
            summary: "SKILL.md line 14 runs `scripts/prune-worktrees.ps1`, which was deleted in the last merge.".into(),
            evidence: vec![ev_file(".driver/skills/git-worktrees/SKILL.md", Some(14), "`scripts/prune-worktrees.ps1` does not exist")],
            signal_ids: vec!["sig-dead-1".into()],
            new_evidence: 0,
            raised_at: "2026-11-16T17:02:00Z".into(),
        },
        Hint {
            id: "hint-session-count".into(),
            trigger: HintTrigger::SessionCount { sessions: 10 },
            title: "10 sessions since the last audit".into(),
            summary: "Signals so far: 2 repeated command sequences, 1 skill unused in 34 sessions, 1 check failing repeatedly.".into(),
            evidence: vec![
                ev_session("s-2", "repeated: cargo fmt; cargo clippy --fix; cargo test -p driver-core"),
                ev_session("s-3", "repeated: cargo fmt; cargo clippy --fix; cargo test -p driver-core"),
                ev_check("no-todo.ps1", "failed 4 of 6 runs"),
            ],
            signal_ids: vec!["sig-rep-1".into(), "sig-unused-1".into(), "sig-fric-1".into()],
            new_evidence: 3,
            raised_at: "2026-11-17T09:00:00Z".into(),
        },
    ]
}

// ---------------------------------------------------------------------------------------------
// skills

pub const GIT_WORKTREES_SKILL: &str = "---\nname: git-worktrees\ndescription: Create, inspect and clean up git worktrees for Implementer sessions on Windows.\n---\n\n# Git worktrees\n\nUse this when a task needs a second checkout of the repository.\n\n## Create\n\n```powershell\ngit worktree add ..\\wt-<card> -b driver/<card>\n```\n\n## Clean up\n\nRun `scripts/prune-worktrees.ps1` after merging.\n\n## Pitfalls\n\n- Long paths: keep worktrees close to the drive root.\n- Never delete a worktree folder by hand; use `git worktree remove`.\n";

const RUST_TESTING_SKILL: &str = "---\nname: rust-testing\ndescription: How to run and write tests in this workspace (cargo test per crate, fixtures, snapshot files).\n---\n\n# Rust testing\n\n- Run one crate: `cargo test -p driver-core`.\n- Integration tests in `crates/*/tests/` use temp repos from `tests/common`.\n- Never commit `*.snap.new`.\n";

const LEGACY_RELEASE_SKILL: &str = "---\nname: legacy-release\ndescription: Steps for the old release flow with signtool and the MSI builder (pre-2026).\n---\n\n# Legacy release\n\n1. `build\\make-msi.cmd`\n2. Sign with `signtool sign /a dist\\*.msi`.\n";

const EVENT_LOG_SKILL: &str = "---\nname: event-log\ndescription: Query the project event log (JSONL under the app data folder) to answer what happened in a session, with jq one-liners for common questions such as which tools were called, which permissions were denied, how many tokens a turn used and which files a session changed.\n---\n\n# Event log\n\nEach line is one event: `{seq, ts, session_id, type, data}`.\n";

pub fn skills() -> Vec<SkillInfo> {
    let proj = r"C:\Users\nikla\Documents\repos\driver\.driver\skills";
    let lib = r"C:\Users\nikla\AppData\Local\agentic-driver\library\skills";
    let usage = |avail: u32, invoked: u32, inv: u32, last: Option<&str>, last_s: Option<&str>, since: u32| SkillUsage {
        sessions_available: Some(avail),
        sessions_invoked: invoked,
        invocations: inv,
        last_used: last.map(Into::into),
        last_used_session: last_s.map(Sid::new),
        sessions_since_last_use: Some(since),
    };
    let desc = |text: &str| text.lines().find_map(|l| l.strip_prefix("description: ")).unwrap_or("").to_string();
    let body = |text: &str| text.splitn(3, "---").nth(2).unwrap_or("").to_string();
    let mk = |name: &str, scope: SkillScope, dir: &str, text: &str, files: u32, u: SkillUsage, lib: LibraryStatus| SkillInfo {
        name: name.into(),
        scope,
        path: format!(r"{dir}\{name}"),
        description: desc(text),
        standing_tokens: est(name) + est(&desc(text)) + 4,
        body_tokens: est(&body(text)),
        body_bytes: body(text).len() as u64,
        files,
        usage: u,
        pending_proposals: Vec::new(),
        problems: Vec::new(),
        library: lib,
    };
    let mut out = vec![
        mk("git-worktrees", SkillScope::Project, proj, GIT_WORKTREES_SKILL, 2, usage(41, 17, 23, Some("2026-11-17T07:58:00Z"), Some("s-1"), 0), LibraryStatus::LibraryNewer),
        mk("rust-testing", SkillScope::Project, proj, RUST_TESTING_SKILL, 1, usage(41, 25, 40, Some("2026-11-16T15:10:00Z"), Some("s-6"), 2), LibraryStatus::Same),
        mk("legacy-release", SkillScope::Project, proj, LEGACY_RELEASE_SKILL, 1, usage(41, 0, 0, None, None, 34), LibraryStatus::NotInLibrary),
        mk("event-log", SkillScope::Project, proj, EVENT_LOG_SKILL, 3, usage(41, 3, 3, Some("2026-11-09T11:00:00Z"), Some("s-2"), 12), LibraryStatus::ProjectNewer),
        mk("pr-description", SkillScope::Library, lib, "---\nname: pr-description\ndescription: Write a pull-request description from a changeset: summary, risk, test notes.\n---\n", 1, SkillUsage::default(), LibraryStatus::OnlyInLibrary),
        mk("windows-paths", SkillScope::Library, lib, "---\nname: windows-paths\ndescription: Path handling on Windows: verbatim prefixes, long paths, case-insensitive compares.\n---\n", 2, SkillUsage::default(), LibraryStatus::OnlyInLibrary),
    ];
    for s in &mut out {
        match s.name.as_str() {
            "git-worktrees" => s.pending_proposals = vec!["prop-1".into()],
            "legacy-release" => s.pending_proposals = vec!["prop-5".into()],
            "event-log" => s.problems = vec!["description is 291 characters; keep it under 200 so the standing cost stays small".into()],
            _ => {}
        }
        if s.scope == SkillScope::Library {
            s.usage.sessions_available = None;
            s.usage.sessions_since_last_use = None;
        }
    }
    out
}

pub fn skill_files(name: &str) -> Vec<ProposalFile> {
    let main = match name {
        "git-worktrees" => GIT_WORKTREES_SKILL,
        "rust-testing" => RUST_TESTING_SKILL,
        "legacy-release" => LEGACY_RELEASE_SKILL,
        "event-log" => EVENT_LOG_SKILL,
        _ => "---\nname: skill\ndescription: (library skill)\n---\n\n# Skill\n\nLibrary copy.\n",
    };
    let mut files = vec![ProposalFile { path: "SKILL.md".into(), text: main.into() }];
    match name {
        "git-worktrees" => files.push(ProposalFile { path: "scripts/list-worktrees.ps1".into(), text: "git worktree list --porcelain | Select-String '^worktree '\n".into() }),
        "event-log" => {
            files.push(ProposalFile { path: "queries/denied.jq".into(), text: "select(.type == \"permission_answered\" and .data.decision == \"deny\")\n".into() });
            files.push(ProposalFile { path: "queries/tokens.jq".into(), text: "select(.type == \"turn_ended\") | .data.usage\n".into() });
        }
        "windows-paths" => files.push(ProposalFile { path: "examples.md".into(), text: "`\\\\?\\C:\\very\\long\\path`\n".into() }),
        _ => {}
    }
    files
}

// ---------------------------------------------------------------------------------------------
// guidelines, manual

const RUST_STYLE: &str = "---\ntitle: Rust style\n---\n- Errors: `anyhow` in binaries, `thiserror` in libraries.\n- No `unwrap()` outside tests.\n- Keep modules under 800 lines.\n";
const REVIEW: &str = "---\ntitle: Review\n---\nEvery changeset says in its last message which checks it ran and what it did not test.\n";
const WINDOWS: &str = "---\ntitle: Windows\n---\nUse PowerShell for scripts. Paths in tests go through `dunce::canonicalize`.\n";

pub fn guidelines() -> Vec<GuidelineInfo> {
    let dir = r"C:\Users\nikla\Documents\repos\driver\.driver\guidelines";
    [("rust-style", RUST_STYLE), ("review", REVIEW), ("windows", WINDOWS)]
        .into_iter()
        .map(|(name, text)| {
            let title = text.lines().find_map(|l| l.strip_prefix("title: ")).unwrap_or(name);
            let body = text.splitn(3, "---").nth(2).unwrap_or("").trim_matches('\n');
            let rendered = format!("## {title}\n\n{body}\n");
            GuidelineInfo { name: name.into(), path: format!(r"{dir}\{name}.md"), text: text.into(), standing_tokens: est(&rendered), rendered, problems: Vec::new() }
        })
        .collect()
}

pub const MANUAL: &str = "# Working by hand\n\n## Build\n\n```powershell\ncargo build -p driver-core\ncd shell; cargo build\n```\n\n## Run against a scratch core\n\n```powershell\ntarget\\debug\\driver-core.exe --socket \\\\.\\pipe\\scratch --data-dir $env:TEMP\\drv\n```\n\n## Checks\n\nRun `.driver/checks/*` with the changed files as arguments.\n";

pub fn manual() -> ManualInfo {
    ManualInfo { path: r"C:\Users\nikla\Documents\repos\driver\.driver\manual.md".into(), text: MANUAL.into(), standing_tokens: 0, template: false }
}

// ---------------------------------------------------------------------------------------------
// proposals

#[allow(clippy::too_many_arguments)]
fn proposal(id: &str, title: &str, rationale: &str, target: ProposalTarget, action: ProposalAction, content: ProposalContent, evidence: Vec<Evidence>, before: u64, after: u64, origin: ProposalOrigin) -> Proposal {
    Proposal {
        id: id.into(),
        created: "2026-11-17T08:45:00Z".into(),
        title: title.into(),
        rationale: rationale.into(),
        fingerprint: format!("{target:?}/{action:?}"),
        target,
        action,
        content,
        evidence,
        cost: ContextCost { before_tokens: before, after_tokens: after, delta_tokens: after as i64 - before as i64 },
        origin,
        state: ProposalState::Pending,
        base_hash: (action != ProposalAction::Add).then(|| "b3:5e1f0c".into()),
        edited_content: None,
        decided: None,
        decision_note: None,
        applied: None,
    }
}

pub fn proposals() -> Vec<Proposal> {
    let audit = ProposalOrigin::Audit { session_id: Some(Sid::new("s-9")) };
    vec![
        proposal(
            "prop-1",
            "git-worktrees: replace the deleted prune script",
            "SKILL.md still runs scripts/prune-worktrees.ps1, which was removed; `git worktree prune` does the same.",
            ProposalTarget::Skill { name: "git-worktrees".into() },
            ProposalAction::Edit,
            ProposalContent::Patch {
                edits: vec![TextEdit {
                    old: "Run `scripts/prune-worktrees.ps1` after merging.".into(),
                    new: "Run `git worktree prune` after merging, then `git branch -d driver/<card>`.".into(),
                }],
            },
            vec![ev_file(".driver/skills/git-worktrees/SKILL.md", Some(14), "names a deleted script"), ev_event("s-4", 1_310, "the agent ran the script and got 'not recognized'")],
            30,
            30,
            audit.clone(),
        ),
        proposal(
            "prop-2",
            "New check: no unwrap() in driver-core",
            "Two reviews asked to replace unwrap() in non-test code; the rust-style guideline says so but nothing enforces it.",
            ProposalTarget::Check { name: "no-unwrap.ps1".into() },
            ProposalAction::Add,
            ProposalContent::Full {
                text: "# Fails when changed non-test Rust code in crates/ calls unwrap().\nparam([string[]]$Files = @())\n$hits = foreach ($f in $Files) {\n  if ($f -notlike 'crates/*.rs' -or $f -like '*/tests/*') { continue }\n  Select-String -LiteralPath $f -Pattern '\\.unwrap\\(\\)' | Where-Object { $_.Line -notmatch '#\\[test\\]' }\n}\nif ($hits) {\n  $hits | ForEach-Object { Write-Error (\"{0}:{1}: {2}\" -f $_.Path, $_.LineNumber, $_.Line.Trim()) }\n  exit 1\n}\n".into(),
                files: Vec::new(),
            },
            vec![ev_event("s-4", 1_204, "review: 'please no unwrap here'"), ev_event("s-6", 1_877, "review: 'unwrap on user input'")],
            0,
            0,
            audit.clone(),
        ),
        proposal(
            "prop-3",
            "rust-style: say how to add error context",
            "Three corrections were about error context; the guideline does not mention it.",
            ProposalTarget::Guideline { name: "rust-style".into() },
            ProposalAction::Edit,
            ProposalContent::Patch {
                edits: vec![TextEdit {
                    old: "- No `unwrap()` outside tests.\n".into(),
                    new: "- No `unwrap()` outside tests.\n- Add context with `.with_context(|| format!(\"reading {path}\"))`, not `map_err(|e| anyhow!(...))`.\n".into(),
                }],
            },
            vec![ev_event("s-4", 1_204, "review requested changes on merge.rs"), ev_event("s-6", 1_877, "review requested changes on leftover.rs"), ev_event("s-1", 2_015, "you rewrote 4 lines in retention.rs")],
            42,
            66,
            audit.clone(),
        ),
        proposal(
            "prop-4",
            "Ask before agents edit migrations",
            "From your sentence in session s-2.",
            ProposalTarget::WorkingAgreement,
            ProposalAction::Edit,
            ProposalContent::Agreement {
                preset: None,
                rules: vec![
                    PermissionRule { action: RuleAction::Ask, tool: "Edit".into(), pattern: Some("migrations/**".into()), reason: Some("Schema changes need a human look first.".into()), source: RuleSource::User },
                    PermissionRule { action: RuleAction::Ask, tool: "Write".into(), pattern: Some("migrations/**".into()), reason: Some("Schema changes need a human look first.".into()), source: RuleSource::User },
                    PermissionRule { action: RuleAction::Deny, tool: "Bash".into(), pattern: Some("sqlx migrate run*".into()), reason: Some("Migrations run only by hand.".into()), source: RuleSource::User },
                ],
                instruction: Some("Agents should never touch the migrations folder without asking me first, and never run migrations themselves.".into()),
            },
            vec![ev_event("s-2", 640, "your message")],
            0,
            0,
            audit.clone(),
        ),
        proposal(
            "prop-5",
            "Remove the legacy-release skill",
            "Not used in the last 34 sessions (threshold 30). Every session pays for its description.",
            ProposalTarget::Skill { name: "legacy-release".into() },
            ProposalAction::Remove,
            ProposalContent::None,
            vec![ev_file(".driver/skills/legacy-release/SKILL.md", None, "last used: never")],
            24,
            0,
            ProposalOrigin::Automatic { reason: "unused for 34 sessions (threshold 30)".into() },
        ),
        proposal(
            "prop-6",
            "Manual guide: how to run the checks by hand",
            "You ran the checks by hand twice after taking over and looked up the arguments each time.",
            ProposalTarget::ManualGuide,
            ProposalAction::Edit,
            ProposalContent::Patch {
                edits: vec![TextEdit {
                    old: "Run `.driver/checks/*` with the changed files as arguments.\n".into(),
                    new: "Run `.driver/checks/*` with the changed files as arguments:\n\n```powershell\n$files = git diff --name-only main...\n.driver\\checks\\no-todo.ps1 -Files $files\n```\n".into(),
                }],
            },
            vec![ev_event("s-3", 712, "take over: you ran no-todo.ps1 without arguments")],
            0,
            0,
            audit,
        ),
    ]
}

// ---------------------------------------------------------------------------------------------
// Claude Code history import

pub fn cli_history() -> CliHistoryPreview {
    let s = |id: &str, prompt: &str, started: &str, ended: &str, files: &[&str], messages: u32| CliSessionSummary {
        id: id.into(),
        first_prompt: prompt.into(),
        started: started.into(),
        ended: ended.into(),
        files_touched: files.iter().map(|f| f.to_string()).collect(),
        messages,
        bytes: messages as u64 * 3_100,
        imported: false,
    };
    let sessions = vec![
        s("7c1e0d6a", "Set up a cargo workspace with driver-core, driver-git and driver-proto", "2026-09-02 09:14", "2026-09-02 11:40", &["Cargo.toml", "crates/driver-core/src/main.rs", "crates/driver-proto/src/lib.rs"], 84),
        s("2f9b44c1", "Why does git worktree add fail with long paths on Windows?", "2026-09-05 14:02", "2026-09-05 14:31", &[], 12),
        s("b81a77e0", "Implement the named-pipe transport for JSON-RPC", "2026-09-11 10:20", "2026-09-11 16:05", &["crates/driver-core/src/rpc/pipe.rs", "crates/driver-core/src/rpc/mod.rs"], 133),
        s("0d3c9f12", "Add squash merge with a co-author trailer. My API key is sk-ant-[redacted]", "2026-10-01 08:45", "2026-10-01 10:12", &["crates/driver-git/src/merge.rs"], 61),
        s("e44f1b9a", "Write a check that fails on TODO without a card reference", "2026-10-14 13:30", "2026-10-14 13:58", &[".driver/checks/no-todo.ps1"], 19),
        s("91aa02c7", "Retention: prune discarded changesets after 7 days (didn't finish)", "2026-10-29 17:10", "2026-10-29 18:44", &["crates/driver-core/src/retention.rs"], 77),
        s("5b6e3d20", "Spike GPUI vs Qt for the shell", "2026-11-03 09:00", "2026-11-03 15:20", &["shell/SPIKE.md", "shell/src/main.rs"], 142),
        s("c2d8e117", "Look up ENG-482 in Linear and summarise the acceptance criteria", "2026-11-12 11:11", "2026-11-12 11:19", &[], 6),
    ];
    CliHistoryPreview {
        source_dir: r"C:\Users\nikla\.claude\projects\C--Users-nikla-Documents-repos-driver".into(),
        first: Some("2026-09-02".into()),
        last: Some("2026-11-12".into()),
        sessions,
        skipped: vec![r"C:\Users\nikla\.claude\projects\C--Users-nikla-Documents-repos-driver-old\a01f.jsonl: cwd is another checkout".into()],
        status: Default::default(),
    }
}

pub fn init_outcome(session: &str) -> InitOutcome {
    let origin = ProposalOrigin::Init { session_id: Some(Sid::new(session)) };
    let skill = |id: &str, name: &str, title: &str, body: &str, ev: Vec<Evidence>| {
        let mut p = proposal(
            id,
            title,
            "Seen in several CLI sessions; worth writing down once.",
            ProposalTarget::Skill { name: name.into() },
            ProposalAction::Add,
            ProposalContent::Full { text: body.into(), files: Vec::new() },
            ev,
            0,
            est(body.lines().nth(2).unwrap_or("")) + 6,
            origin.clone(),
        );
        p.base_hash = None;
        p
    };
    InitOutcome {
        cards: vec![
            CardSuggestion {
                title: "Finish retention: prune discarded changesets after 7 days".into(),
                description: "Started in a CLI session on 2026-10-29 and left unfinished: the prune job exists but never runs on start.".into(),
                acceptance: "- Discarded changesets older than 7 days are removed on core start\n- A test covers the boundary".into(),
                suggested_state: SuggestedCardState::Ready,
                evidence: vec![ev_cli("91aa02c7", 412, "\"didn't finish, continue tomorrow\""), ev_file("crates/driver-core/src/retention.rs", Some(30), "prune() has no caller")],
            },
            CardSuggestion {
                title: "Long-path support for worktrees on Windows".into(),
                description: "Asked about twice; worktree creation fails under deep folders.".into(),
                acceptance: "- Worktrees work under a 200-character base path".into(),
                suggested_state: SuggestedCardState::Backlog,
                evidence: vec![ev_cli("2f9b44c1", 3, "first prompt")],
            },
            CardSuggestion {
                title: "Linear ticket lookup".into(),
                description: "Ticket lookups were done by hand in the CLI.".into(),
                acceptance: String::new(),
                suggested_state: SuggestedCardState::Backlog,
                evidence: vec![ev_cli("c2d8e117", 1, "first prompt")],
            },
        ],
        done_candidates: vec![
            DoneCandidate { title: "Named-pipe transport for JSON-RPC".into(), note: "Merged on 2026-09-11 (commit 1f0e9b2).".into(), evidence: vec![ev_cli("b81a77e0", 980, "\"tests pass, merging\"")] },
            DoneCandidate { title: "Squash merge with co-author trailer".into(), note: "Code is in crates/driver-git/src/merge.rs.".into(), evidence: vec![ev_cli("0d3c9f12", 410, "final summary"), ev_file("crates/driver-git/src/merge.rs", Some(1), "")] },
        ],
        skill_proposals: vec![
            skill(
                "init-prop-1",
                "windows-long-paths",
                "New skill: long paths on Windows",
                "---\nname: windows-long-paths\ndescription: Fix 'Filename too long' from git and cargo on Windows.\n---\n\n# Long paths\n\n- `git config core.longpaths true`\n- Keep worktrees near the drive root.\n",
                vec![ev_cli("2f9b44c1", 18, "the fix that worked")],
            ),
            skill(
                "init-prop-2",
                "release-build",
                "New skill: release build of the shell",
                "---\nname: release-build\ndescription: Build the shell and core in release mode and copy them into dist.\n---\n\n# Release build\n\n1. `cargo build --release`\n2. `cd shell; cargo build --release`\n",
                vec![ev_cli("5b6e3d20", 1_204, "commands repeated in 3 sessions")],
            ),
        ],
        plugin_suggestions: vec![PluginSuggestion {
            name: "linear-lookup".into(),
            summary: "Look up Linear tickets by key and show them in a panel next to the card.".into(),
            tools: vec!["lookup(key)".into(), "search(query)".into()],
            panel: Some("Tickets".into()),
            benefit: "replaces ~5 manual lookups per week".into(),
            evidence: vec![ev_cli("c2d8e117", 1, "\"Look up ENG-482 in Linear\"")],
        }],
        rejected: vec![InitRejection { item: "card \"Fix everything in the shell\"".into(), reason: "no evidence given".into() }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixtures_are_consistent() {
        let skills = skills();
        for p in proposals() {
            if let ProposalTarget::Skill { name } = &p.target {
                let s = skills.iter().find(|s| &s.name == name).expect("skill exists");
                assert!(s.pending_proposals.contains(&p.id));
            }
            assert_eq!(p.cost.delta_tokens, p.cost.after_tokens as i64 - p.cost.before_tokens as i64);
        }
        // Edits apply to the text they claim to replace.
        for p in proposals() {
            if let ProposalContent::Patch { edits } = &p.content {
                let base = match &p.target {
                    ProposalTarget::Skill { name } => skill_files(name)[0].text.clone(),
                    ProposalTarget::Guideline { name } => guidelines().into_iter().find(|g| &g.name == name).unwrap().text,
                    ProposalTarget::ManualGuide => MANUAL.to_string(),
                    _ => continue,
                };
                for e in edits {
                    assert_eq!(base.matches(&e.old).count(), 1, "{}: {:?}", p.id, e.old);
                }
            }
        }
        assert!(init_outcome("s-x").cards.iter().all(|c| !c.evidence.is_empty()));
    }
}
