//! Plugins, skills and import results as the list views show them: ordering, labels, which
//! actions an item offers, and the picks an import confirmation sends. Pure; unit tested.

use std::collections::HashSet;

use driver_proto::audit::{CheckResult, CheckStatus, InitOutcome, LibraryStatus, SkillInfo, SkillScope, SuggestedCardState};
use driver_proto::gateway::{LibraryPlugin, PluginInfo, PluginState, PluginTool};

use crate::core::{CliSessionSummary, Column, InitApply, InitCardEdit};

// ---------------------------------------------------------------------------------------------
// Plugins

/// One row of the Plugins view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginRow {
    /// A plugin of the project (by name).
    Project(String),
    /// A library plugin the project does not have.
    Library(String),
}

/// Plugins that want the user first: waiting for activation, then broken, then the rest.
pub fn state_rank(s: PluginState) -> u8 {
    match s {
        PluginState::Pending => 0,
        PluginState::Failed => 1,
        PluginState::Invalid => 2,
        PluginState::Starting => 3,
        PluginState::Active => 4,
        PluginState::Disabled => 5,
    }
}

pub fn state_label(s: PluginState) -> &'static str {
    match s {
        PluginState::Pending => "Waiting for activation",
        PluginState::Starting => "Starting",
        PluginState::Active => "Active",
        PluginState::Failed => "Failed",
        PluginState::Disabled => "Disabled",
        PluginState::Invalid => "Invalid manifest",
    }
}

/// Project plugins by state then name; then library plugins the project does not have, by name.
pub fn plugin_rows(plugins: &[PluginInfo], library: &[LibraryPlugin]) -> Vec<PluginRow> {
    let mut p: Vec<&PluginInfo> = plugins.iter().collect();
    p.sort_by(|a, b| state_rank(a.state).cmp(&state_rank(b.state)).then_with(|| a.name.cmp(&b.name)));
    let names: HashSet<&str> = plugins.iter().map(|p| p.name.as_str()).collect();
    let mut l: Vec<&LibraryPlugin> = library.iter().filter(|l| !l.in_project && !names.contains(l.name.as_str())).collect();
    l.sort_by(|a, b| a.name.cmp(&b.name));
    p.into_iter().map(|p| PluginRow::Project(p.name.clone())).chain(l.into_iter().map(|l| PluginRow::Library(l.name.clone()))).collect()
}

/// Tokens the plugin's tools add to every session's context: the tools the model sees.
pub fn context_cost(tools: &[PluginTool]) -> u64 {
    tools.iter().filter(|t| t.model_visible).map(|t| t.est_tokens as u64).sum()
}

/// What the user can do with a project plugin in its state (the core refuses the rest).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginActions {
    /// Label of the activate button: approve a pending plugin, or enable a disabled one.
    pub activate: Option<&'static str>,
    pub disable: bool,
    pub restart: bool,
    pub promote: bool,
    /// The library copy is newer: offer the (explicit) update.
    pub update: bool,
}

pub fn plugin_actions(p: &PluginInfo) -> PluginActions {
    let link = p.library.as_ref();
    let in_library = link.is_some_and(|l| l.in_library);
    let newer = link.is_some_and(|l| l.newer);
    let same_as_library = link.and_then(|l| l.library_fingerprint.as_deref()) == Some(p.fingerprint.as_str());
    PluginActions {
        activate: match p.state {
            PluginState::Pending if p.changes.is_empty() => Some("Activate"),
            PluginState::Pending => Some("Approve changes and activate"),
            PluginState::Disabled => Some("Enable"),
            _ => None,
        },
        // `plugin.disable` refuses a plugin that was never activated.
        disable: p.approved && matches!(p.state, PluginState::Active | PluginState::Starting | PluginState::Failed),
        restart: matches!(p.state, PluginState::Active | PluginState::Starting | PluginState::Failed),
        // Promoting over a newer library copy would throw away the library's change.
        promote: p.manifest.is_some() && !newer && !(in_library && same_as_library),
        update: newer,
    }
}

// ---------------------------------------------------------------------------------------------
// Skills

/// Project skills first (by name), then library skills the project does not have.
pub fn skill_order(skills: &[SkillInfo]) -> Vec<usize> {
    let mut ix: Vec<usize> = (0..skills.len()).collect();
    ix.sort_by(|&a, &b| {
        let (a, b) = (&skills[a], &skills[b]);
        (a.scope != SkillScope::Project).cmp(&(b.scope != SkillScope::Project)).then_with(|| a.name.cmp(&b.name))
    });
    ix
}

pub fn library_label(s: LibraryStatus) -> &'static str {
    match s {
        LibraryStatus::NotInLibrary => "not in your library",
        LibraryStatus::OnlyInLibrary => "only in your library",
        LibraryStatus::Same => "same as library",
        LibraryStatus::LibraryNewer => "library copy is newer",
        LibraryStatus::ProjectNewer => "project copy is newer",
        LibraryStatus::Diverged => "changed on both sides",
        LibraryStatus::Differs => "differs from library",
    }
}

/// What the user can do with a skill.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillActions {
    pub promote: bool,
    /// Promoting replaces a library copy that changed too: confirm first.
    pub promote_overwrites: bool,
    pub add: bool,
    pub update: bool,
    /// Updating replaces a project copy that changed too: confirm with that warning.
    pub update_overwrites: bool,
    pub remove: bool,
}

pub fn skill_actions(s: &SkillInfo) -> SkillActions {
    let project = s.scope == SkillScope::Project;
    let st = s.library;
    SkillActions {
        promote: project && matches!(st, LibraryStatus::NotInLibrary | LibraryStatus::ProjectNewer | LibraryStatus::Diverged | LibraryStatus::Differs),
        promote_overwrites: project && matches!(st, LibraryStatus::Diverged | LibraryStatus::Differs),
        add: !project,
        update: project && matches!(st, LibraryStatus::LibraryNewer | LibraryStatus::Diverged | LibraryStatus::Differs),
        update_overwrites: project && matches!(st, LibraryStatus::Diverged | LibraryStatus::Differs),
        remove: project,
    }
}

/// "Used in 3 of 12 sessions" / "Used in 3 sessions" / "Never used".
pub fn usage_line(s: &SkillInfo) -> String {
    let u = &s.usage;
    if u.sessions_invoked == 0 {
        return match u.sessions_available {
            Some(n) if n > 0 => format!("Never used in {n} sessions"),
            _ => "Never used".into(),
        };
    }
    let base = match u.sessions_available {
        Some(n) => format!("Used in {} of {n} sessions", u.sessions_invoked),
        None => format!("Used in {} sessions", u.sessions_invoked),
    };
    match &u.last_used {
        Some(t) => format!("{base} · last {}", short_stamp(t)),
        None => base,
    }
}

/// Sessions since the last use when that reaches the unused threshold (a project skill only).
pub fn unused_for(s: &SkillInfo, threshold: u32) -> Option<u32> {
    if s.scope != SkillScope::Project || threshold == 0 {
        return None;
    }
    s.usage.sessions_since_last_use.filter(|n| *n >= threshold)
}

/// SKILL.md for a new skill: front matter the backends read, and a body to fill in.
pub fn skill_template(name: &str) -> String {
    format!(
        "---\nname: {name}\ndescription: One sentence: what this skill does and when the agent should use it.\n---\n\n# {name}\n\n## When to use\n\n- \n\n## Steps\n\n1. \n"
    )
}

// ---- checks -----------------------------------------------------------------------------------

/// Worst first: failed, timed out, could not run, skipped, passed.
pub fn check_rank(s: CheckStatus) -> u8 {
    match s {
        CheckStatus::Failed => 0,
        CheckStatus::TimedOut => 1,
        CheckStatus::Error => 2,
        CheckStatus::Skipped => 3,
        CheckStatus::Passed => 4,
    }
}

pub fn check_word(s: CheckStatus) -> &'static str {
    match s {
        CheckStatus::Passed => "passed",
        CheckStatus::Failed => "failed",
        CheckStatus::TimedOut => "timed out",
        CheckStatus::Error => "could not run",
        CheckStatus::Skipped => "skipped",
    }
}

/// Counts of a check run. `bad` covers failed, timed out and could not run: all block a clean
/// merge the same way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChecksSummary {
    pub total: usize,
    pub passed: usize,
    pub bad: usize,
    pub skipped: usize,
}

impl ChecksSummary {
    pub fn of(results: &[CheckResult]) -> Self {
        let mut s = Self { total: results.len(), ..Default::default() };
        for r in results {
            match r.status {
                CheckStatus::Passed => s.passed += 1,
                CheckStatus::Skipped => s.skipped += 1,
                _ => s.bad += 1,
            }
        }
        s
    }

    /// "no checks", "3 passed", "1 of 4 failed", "2 passed, 1 skipped".
    pub fn label(&self) -> String {
        if self.total == 0 {
            "no checks".into()
        } else if self.bad > 0 {
            format!("{} of {} failed", self.bad, self.total)
        } else if self.skipped == 0 {
            format!("{} passed", self.passed)
        } else {
            format!("{} passed, {} skipped", self.passed, self.skipped)
        }
    }
}

/// Results worst first, then by name (the review shows failures on top).
pub fn sorted_results(results: &[CheckResult]) -> Vec<&CheckResult> {
    let mut v: Vec<&CheckResult> = results.iter().collect();
    v.sort_by(|a, b| check_rank(a.status).cmp(&check_rank(b.status)).then_with(|| a.name.cmp(&b.name)));
    v
}

/// Splits a SKILL.md (or any markdown file) into its YAML front matter and the body, so the
/// body renders as markdown and the front matter as a facts box. No front matter: `None`.
pub fn split_front_matter(text: &str) -> (Option<&str>, &str) {
    let t = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = t.strip_prefix("---\n").or_else(|| t.strip_prefix("---\r\n")) else {
        return (None, text);
    };
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            let body = &rest[at + line.len()..];
            return (Some(rest[..at].trim_end()), body.trim_start_matches(['\r', '\n']));
        }
        at += line.len();
    }
    (None, text)
}

/// Skill folder names as the backends accept them: lower case letters, digits and hyphens.
pub fn valid_skill_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("Enter a name.");
    }
    if name.len() > 64 {
        return Err("At most 64 characters.");
    }
    if !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
        return Err("Use lower-case letters, digits and hyphens.");
    }
    if name.starts_with('-') || name.ends_with('-') || name.contains("--") {
        return Err("Hyphens only between words.");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Import from Claude Code history

/// The unticked sessions after the preview was read (again). Transcripts an earlier import
/// already read are left out unless the user ticks them again: the user's ticks stay for
/// sessions listed before; new ones, and listed ones an import has read since, start unticked.
pub fn refresh_excluded(before: &[CliSessionSummary], now: &[CliSessionSummary], excluded: &HashSet<String>) -> HashSet<String> {
    let mut out: HashSet<String> = excluded.iter().filter(|id| now.iter().any(|s| &s.id == *id)).cloned().collect();
    for s in now.iter().filter(|s| s.imported) {
        if before.iter().find(|b| b.id == s.id).is_none_or(|b| !b.imported) {
            out.insert(s.id.clone());
        }
    }
    out
}

/// A suggested card as the user edits it on the results screen.
#[derive(Clone, Debug, PartialEq)]
pub struct CardEdit {
    pub keep: bool,
    pub title: String,
    pub description: String,
    pub acceptance: String,
    pub column: Column,
}

/// The user's choices on the results screen. Suggested cards start kept, plugin suggestions
/// start unticked. "Already done" candidates are information only: no card starts in Done
/// (the user moves finished work there on the board).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImportChoices {
    pub cards: Vec<CardEdit>,
    pub plugins: Vec<bool>,
}

impl ImportChoices {
    pub fn new(o: &InitOutcome) -> Self {
        Self {
            cards: o
                .cards
                .iter()
                .map(|c| CardEdit {
                    keep: true,
                    title: c.title.clone(),
                    description: c.description.clone(),
                    acceptance: c.acceptance.clone(),
                    column: suggested_column(c.suggested_state),
                })
                .collect(),
            plugins: vec![false; o.plugin_suggestions.len()],
        }
    }

    /// Cards the confirmation creates.
    pub fn card_count(&self) -> usize {
        self.cards.iter().filter(|c| c.keep).count() + self.plugins.iter().filter(|p| **p).count()
    }

    /// What `init.apply` gets: the kept suggestions, only the fields the user changed (so an
    /// untouched description keeps the core's evidence lines), and the plugin suggestions to turn
    /// into cards. Blank titles are skipped.
    pub fn apply(&self, o: &InitOutcome) -> InitApply {
        let mut out = InitApply::default();
        for (i, (edit, sug)) in self.cards.iter().zip(&o.cards).enumerate() {
            let title = edit.title.trim();
            if !edit.keep || title.is_empty() {
                continue;
            }
            let index = i as u32;
            out.cards.push(index);
            let changed = |mine: &str, theirs: &str| (mine.trim() != theirs.trim()).then(|| mine.to_string());
            let e = InitCardEdit {
                index,
                title: changed(title, &sug.title),
                description: changed(&edit.description, &sug.description),
                acceptance: changed(&edit.acceptance, &sug.acceptance),
                column: (edit.column != suggested_column(sug.suggested_state)).then_some(edit.column),
            };
            if e.title.is_some() || e.description.is_some() || e.acceptance.is_some() || e.column.is_some() {
                out.edits.push(e);
            }
        }
        out.plugin_suggestions = self.plugins.iter().enumerate().filter(|(_, k)| **k).map(|(i, _)| i as u32).collect();
        out
    }

    /// Whether the row is ticked (`None`: the row has no checkbox: skill proposals are decided
    /// in the proposal UI, "already done" and rejected items are only shown).
    pub fn ticked(&self, row: ImportRow) -> Option<bool> {
        match row {
            ImportRow::Card(i) => self.cards.get(i).map(|c| c.keep),
            ImportRow::Plugin(i) => self.plugins.get(i).copied(),
            ImportRow::Done(_) | ImportRow::Skill(_) | ImportRow::Rejected(_) => None,
        }
    }

    /// Flips the row's checkbox; false when the row has none.
    pub fn toggle(&mut self, row: ImportRow) -> bool {
        let slot = match row {
            ImportRow::Card(i) => self.cards.get_mut(i).map(|c| &mut c.keep),
            ImportRow::Plugin(i) => self.plugins.get_mut(i),
            ImportRow::Done(_) | ImportRow::Skill(_) | ImportRow::Rejected(_) => None,
        };
        match slot {
            Some(b) => {
                *b = !*b;
                true
            }
            None => false,
        }
    }
}

fn suggested_column(s: SuggestedCardState) -> Column {
    match s {
        SuggestedCardState::Backlog => Column::Backlog,
        SuggestedCardState::Ready => Column::Ready,
    }
}

/// One row of the import results list, in display order: suggested cards, "already done"
/// candidates, skill proposals, plugin ideas, then what failed validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportRow {
    Card(usize),
    Done(usize),
    Skill(usize),
    Plugin(usize),
    Rejected(usize),
}

pub fn import_rows(o: &InitOutcome) -> Vec<ImportRow> {
    let mut rows: Vec<ImportRow> = (0..o.cards.len()).map(ImportRow::Card).collect();
    rows.extend((0..o.done_candidates.len()).map(ImportRow::Done));
    rows.extend((0..o.skill_proposals.len()).map(ImportRow::Skill));
    rows.extend((0..o.plugin_suggestions.len()).map(ImportRow::Plugin));
    rows.extend((0..o.rejected.len()).map(ImportRow::Rejected));
    rows
}

/// The first line of a markdown file worth showing as a one-line summary: front matter's
/// `description:` when there is one, else the first non-empty line that is not a heading or a
/// rule.
pub fn summary_line(text: &str) -> String {
    let (front, body) = split_front_matter(text);
    if let Some(d) = front.and_then(|f| f.lines().find_map(|l| l.trim().strip_prefix("description:"))) {
        let d = d.trim().trim_matches('"');
        if !d.is_empty() {
            return d.to_string();
        }
    }
    body.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#') && !l.chars().all(|c| c == '-' || c == '*' || c == '_'))
        .map(|l| l.strip_prefix("- ").or_else(|| l.strip_prefix("* ")).unwrap_or(l))
        .unwrap_or("")
        .to_string()
}

/// "2026-11-16T18:20:00Z" -> "2026-11-16 18:20 UTC" (other offsets are kept as given; text that
/// is not an RFC 3339 timestamp is returned unchanged).
pub fn short_stamp(s: &str) -> String {
    let b = s.as_bytes();
    let shaped = b.len() >= 16
        && b[4] == b'-'
        && b[7] == b'-'
        && (b[10] == b'T' || b[10] == b' ')
        && b[13] == b':'
        && [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15].iter().all(|i| b[*i].is_ascii_digit());
    if !shaped {
        return s.to_string();
    }
    let rest = &s[16..];
    let rest = rest.trim_start_matches(|c: char| c == ':' || c == '.' || c.is_ascii_digit());
    let zone = match rest {
        "Z" | "z" | "+00:00" => " UTC".to_string(),
        "" => String::new(),
        other => format!(" {other}"),
    };
    format!("{} {}{zone}", &s[..10], &s[11..16])
}

#[cfg(test)]
mod tests {
    use super::*;
    use driver_proto::audit::{CardSuggestion, DoneCandidate, PluginSuggestion, SkillUsage};
    use driver_proto::gateway::LibraryLink;

    fn result(name: &str, status: CheckStatus) -> CheckResult {
        CheckResult {
            name: name.into(),
            file: format!("{name}.ps1"),
            rule: None,
            status,
            exit_code: None,
            duration_ms: 0,
            message: String::new(),
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            truncated: false,
        }
    }

    #[test]
    fn check_summary_and_order() {
        assert_eq!(ChecksSummary::of(&[]).label(), "no checks");
        let all = [result("b", CheckStatus::Passed), result("a", CheckStatus::Passed)];
        assert_eq!(ChecksSummary::of(&all).label(), "2 passed");
        let mixed = [
            result("lint", CheckStatus::Passed),
            result("todo", CheckStatus::Failed),
            result("slow", CheckStatus::TimedOut),
            result("win", CheckStatus::Skipped),
        ];
        let s = ChecksSummary::of(&mixed);
        assert_eq!((s.total, s.passed, s.bad, s.skipped), (4, 1, 2, 1));
        assert_eq!(s.label(), "2 of 4 failed");
        let names: Vec<&str> = sorted_results(&mixed).iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["todo", "slow", "win", "lint"]);
        assert_eq!(ChecksSummary::of(&[result("a", CheckStatus::Passed), result("b", CheckStatus::Skipped)]).label(), "1 passed, 1 skipped");
    }

    #[test]
    fn front_matter_is_split_off() {
        let (fm, body) = split_front_matter("---
name: x
description: y
---

# x
body
");
        assert_eq!(fm, Some("name: x
description: y"));
        assert_eq!(body, "# x
body
");
        let (fm, body) = split_front_matter("---
name: x
---
# t");
        assert_eq!(fm, Some("name: x"));
        assert_eq!(body, "# t");
        assert_eq!(split_front_matter("# plain"), (None, "# plain"));
        // An unterminated block is not front matter.
        assert_eq!(split_front_matter("---
name: x
"), (None, "---
name: x
"));
    }

    fn plugin(name: &str, state: PluginState) -> PluginInfo {
        PluginInfo {
            project_id: "p".into(),
            name: name.into(),
            description: String::new(),
            state,
            manifest: None,
            dir: String::new(),
            approved: true,
            changes: vec![],
            tools: vec![],
            error: None,
            stderr_tail: None,
            log: None,
            restarts: 0,
            pid: None,
            fingerprint: "f1".into(),
            files: vec![],
            library: None,
            updated: String::new(),
        }
    }

    fn lib(name: &str, in_project: bool) -> LibraryPlugin {
        LibraryPlugin { name: name.into(), description: String::new(), dir: String::new(), manifest: None, fingerprint: String::new(), files: vec![], updated: String::new(), in_project, newer: false }
    }

    #[test]
    fn plugin_rows_put_attention_first_and_skip_library_copies_in_the_project() {
        let ps = [plugin("zeta", PluginState::Active), plugin("beta", PluginState::Failed), plugin("alpha", PluginState::Pending), plugin("db", PluginState::Disabled)];
        let lib = [lib("db", true), lib("charts", false), lib("alpha", false)];
        let rows = plugin_rows(&ps, &lib);
        assert_eq!(
            rows,
            vec![
                PluginRow::Project("alpha".into()),
                PluginRow::Project("beta".into()),
                PluginRow::Project("zeta".into()),
                PluginRow::Project("db".into()),
                PluginRow::Library("charts".into()),
            ]
        );
    }

    #[test]
    fn context_cost_counts_model_visible_tools_only() {
        let t = |est, model| PluginTool { name: String::new(), description: String::new(), est_tokens: est, model_visible: model, app_visible: true, resource_uri: None };
        assert_eq!(context_cost(&[t(120, true), t(300, false), t(80, true)]), 200);
    }

    #[test]
    fn plugin_actions_follow_state_and_library() {
        let mut p = plugin("x", PluginState::Pending);
        p.approved = false;
        let a = plugin_actions(&p);
        assert_eq!(a.activate, Some("Activate"));
        assert!(!a.disable && !a.restart && !a.update);
        assert!(!a.promote, "no manifest, nothing to promote");

        p.changes = vec!["network: +api.example.com".into()];
        assert_eq!(plugin_actions(&p).activate, Some("Approve changes and activate"));

        let mut p = plugin("x", PluginState::Active);
        p.manifest = Some(driver_proto::gateway::PluginManifest {
            name: "x".into(),
            description: String::new(),
            server: driver_proto::gateway::PluginServer { command: "node".into(), args: vec![], cwd: None },
            panels: vec![],
            capabilities: Default::default(),
        });
        let a = plugin_actions(&p);
        assert!(a.disable && a.restart && a.promote && !a.update);

        p.library = Some(LibraryLink { in_library: true, newer: false, library_fingerprint: Some("f1".into()), library_updated: None });
        assert!(!plugin_actions(&p).promote, "identical to the library copy");

        p.library = Some(LibraryLink { in_library: true, newer: true, library_fingerprint: Some("f2".into()), library_updated: None });
        let a = plugin_actions(&p);
        assert!(a.update && !a.promote);

        let p = plugin("x", PluginState::Disabled);
        assert_eq!(plugin_actions(&p).activate, Some("Enable"));
    }

    fn skill(name: &str, scope: SkillScope, library: LibraryStatus) -> SkillInfo {
        SkillInfo {
            name: name.into(),
            scope,
            path: String::new(),
            description: String::new(),
            standing_tokens: 0,
            body_tokens: 0,
            body_bytes: 0,
            files: 1,
            usage: SkillUsage::default(),
            pending_proposals: vec![],
            problems: vec![],
            library,
        }
    }

    #[test]
    fn skills_list_project_first() {
        let s = [skill("b", SkillScope::Library, LibraryStatus::OnlyInLibrary), skill("z", SkillScope::Project, LibraryStatus::Same), skill("a", SkillScope::Project, LibraryStatus::NotInLibrary)];
        assert_eq!(skill_order(&s), vec![2, 1, 0]);
    }

    #[test]
    fn skill_actions_by_library_status() {
        let a = skill_actions(&skill("s", SkillScope::Project, LibraryStatus::NotInLibrary));
        assert!(a.promote && !a.promote_overwrites && !a.update && a.remove && !a.add);
        let a = skill_actions(&skill("s", SkillScope::Project, LibraryStatus::LibraryNewer));
        assert!(!a.promote && a.update && !a.update_overwrites);
        let a = skill_actions(&skill("s", SkillScope::Project, LibraryStatus::Diverged));
        assert!(a.promote && a.promote_overwrites && a.update && a.update_overwrites);
        let a = skill_actions(&skill("s", SkillScope::Project, LibraryStatus::Same));
        assert!(!a.promote && !a.update);
        let a = skill_actions(&skill("s", SkillScope::Library, LibraryStatus::OnlyInLibrary));
        assert!(a.add && !a.remove && !a.promote && !a.update);
    }

    #[test]
    fn usage_and_unused_warning() {
        let mut s = skill("s", SkillScope::Project, LibraryStatus::Same);
        assert_eq!(usage_line(&s), "Never used");
        s.usage.sessions_available = Some(12);
        assert_eq!(usage_line(&s), "Never used in 12 sessions");
        s.usage.sessions_invoked = 3;
        s.usage.last_used = Some("2026-11-02".into());
        assert_eq!(usage_line(&s), "Used in 3 of 12 sessions · last 2026-11-02");
        s.usage.sessions_since_last_use = Some(31);
        assert_eq!(unused_for(&s, 30), Some(31));
        assert_eq!(unused_for(&s, 40), None);
        s.scope = SkillScope::Library;
        assert_eq!(unused_for(&s, 30), None);
    }

    #[test]
    fn skill_names() {
        assert!(valid_skill_name("windows-long-paths").is_ok());
        assert!(valid_skill_name("").is_err());
        assert!(valid_skill_name("Bad Name").is_err());
        assert!(valid_skill_name("-x").is_err());
        assert!(valid_skill_name("a--b").is_err());
        assert!(skill_template("x").starts_with("---\nname: x\n"));
    }

    fn outcome() -> InitOutcome {
        InitOutcome {
            cards: vec![
                CardSuggestion { title: "Fix login".into(), description: "d".into(), acceptance: "a".into(), suggested_state: SuggestedCardState::Ready, evidence: vec![] },
                CardSuggestion { title: "Docs".into(), description: String::new(), acceptance: String::new(), suggested_state: SuggestedCardState::Backlog, evidence: vec![] },
            ],
            done_candidates: vec![DoneCandidate { title: "Migrate CI".into(), note: "merged in March".into(), evidence: vec![] }],
            skill_proposals: vec![],
            plugin_suggestions: vec![
                PluginSuggestion { name: "a".into(), summary: String::new(), tools: vec![], panel: None, benefit: String::new(), evidence: vec![] },
                PluginSuggestion { name: "b".into(), summary: String::new(), tools: vec![], panel: None, benefit: String::new(), evidence: vec![] },
            ],
            rejected: vec![],
        }
    }

    #[test]
    fn import_choices_start_with_suggestions_kept_and_extras_unticked() {
        let o = outcome();
        let c = ImportChoices::new(&o);
        assert_eq!(c.cards.len(), 2);
        assert!(c.cards.iter().all(|c| c.keep));
        assert_eq!(c.cards[0].column, Column::Ready);
        assert_eq!(c.cards[1].column, Column::Backlog);
        assert_eq!(c.plugins, vec![false, false]);
        assert_eq!(c.card_count(), 2);
        // Untouched suggestions: indices only, no edits (the core keeps its own text).
        let a = c.apply(&o);
        assert_eq!(a.cards, vec![0, 1]);
        assert!(a.edits.is_empty() && a.extra.is_empty() && a.plugin_suggestions.is_empty());
    }

    #[test]
    fn import_apply_carries_only_changed_fields_and_plugin_indices() {
        let o = outcome();
        let mut c = ImportChoices::new(&o);
        c.cards[0].title = "  Fix login on Windows ".into();
        c.cards[0].column = Column::Backlog;
        c.cards[0].acceptance = "a ".into();
        c.cards[1].keep = false;
        c.plugins[1] = true;
        assert_eq!(c.card_count(), 2);
        let a = c.apply(&o);
        assert_eq!(a.cards, vec![0]);
        assert_eq!(a.plugin_suggestions, vec![1]);
        assert!(a.extra.is_empty(), "\"already done\" items never become cards");
        assert_eq!(
            a.edits,
            vec![InitCardEdit { index: 0, title: Some("Fix login on Windows".into()), description: None, acceptance: None, column: Some(Column::Backlog) }]
        );
    }

    #[test]
    fn import_rows_follow_the_outcome_and_toggle_only_choices() {
        let o = outcome();
        let rows = import_rows(&o);
        assert_eq!(rows, vec![ImportRow::Card(0), ImportRow::Card(1), ImportRow::Done(0), ImportRow::Plugin(0), ImportRow::Plugin(1)]);
        let mut c = ImportChoices::new(&o);
        assert_eq!(c.ticked(ImportRow::Card(1)), Some(true));
        assert!(c.toggle(ImportRow::Card(1)));
        assert_eq!(c.ticked(ImportRow::Card(1)), Some(false));
        assert!(c.toggle(ImportRow::Plugin(0)));
        assert_eq!(c.plugins, vec![true, false]);
        assert!(!c.toggle(ImportRow::Skill(0)));
        assert!(!c.toggle(ImportRow::Done(0)));
        assert_eq!(c.ticked(ImportRow::Done(0)), None);
        assert_eq!(c.ticked(ImportRow::Rejected(0)), None);
        assert!(!c.toggle(ImportRow::Card(9)));
    }

    #[test]
    fn blank_titles_are_not_created() {
        let o = outcome();
        let mut c = ImportChoices::new(&o);
        c.cards[0].title = "   ".into();
        assert_eq!(c.apply(&o).cards, vec![1]);
    }

    #[test]
    fn imported_transcripts_start_excluded() {
        let s = |id: &str, imported| CliSessionSummary { id: id.into(), first_prompt: String::new(), started: String::new(), ended: String::new(), files_touched: vec![], messages: 0, bytes: 0, imported };
        let ex = refresh_excluded(&[], &[s("a", false), s("b", true)], &HashSet::new());
        assert!(ex.contains("b") && !ex.contains("a"));
        // Read again after a run that imported "a": "a" is unticked now, the user's ticks of
        // "b" (ticked again by hand) stay, a vanished "x" drops out, a new imported "c" starts out.
        let before = [s("a", false), s("b", true)];
        let now = [s("a", true), s("b", true), s("c", true), s("d", false)];
        let ex = refresh_excluded(&before, &now, &HashSet::from(["x".to_string()]));
        assert_eq!(ex, HashSet::from(["a".to_string(), "c".to_string()]));
    }

    #[test]
    fn short_stamps() {
        assert_eq!(short_stamp("2026-11-16T18:20:00Z"), "2026-11-16 18:20 UTC");
        assert_eq!(short_stamp("2026-11-16T18:20:00.123+00:00"), "2026-11-16 18:20 UTC");
        assert_eq!(short_stamp("2026-11-16T18:20:00+01:00"), "2026-11-16 18:20 +01:00");
        assert_eq!(short_stamp("2026-11-16 18:20"), "2026-11-16 18:20");
        assert_eq!(short_stamp("yesterday"), "yesterday");
        assert_eq!(short_stamp(""), "");
    }

    #[test]
    fn summary_lines() {
        assert_eq!(summary_line("---
name: x
description: Short rule
---
## Rust
- body"), "Short rule");
        assert_eq!(summary_line("---
name: x
---

## Rust style

- Errors: anyhow"), "Errors: anyhow");
        assert_eq!(summary_line("# Title
---
First words"), "First words");
        assert_eq!(summary_line(""), "");
    }
}
