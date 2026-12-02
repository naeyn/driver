//! Small presentational helpers shared by views.

use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, h_flex,
    kbd::Kbd,
    radio::{Radio, RadioGroup},
    text::TextView,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::core::*;

/// Wraps a message field: Tab / Shift+Tab move to the next / previous control instead of
/// indenting the text (the binding is `TabLeaves > Input` in `actions.rs`).
pub fn tab_leaves(d: Div) -> Div {
    d.key_context("TabLeaves")
        .on_action(|_: &crate::actions::NextField, window, cx| window.focus_next(cx))
        .on_action(|_: &crate::actions::PrevField, window, cx| window.focus_prev(cx))
}

/// A navigation request a view raises; the workspace routes it.
#[derive(Clone, Debug, PartialEq)]
pub enum Route {
    Welcome,
    Board,
    /// A card's plan: its steps as a graph.
    Plan(CardId),
    Sessions,
    Session(SessionId),
    ReviewQueue,
    Review(ChangesetId),
    Inbox,
    Settings,
    Agreement,
    Plugins,
    /// External MCP servers (Connections).
    Connections,
    Skills,
    Guidelines,
    Checks,
    Manual,
    /// The project manager: its reports, state and instructions (`.driver/manager.md`).
    Manager,
    /// "Import from Claude Code history": preview, run, results.
    Import,
    /// Where the agents' context tokens went (`usage.summary`).
    Usage,
}

#[derive(Clone, Debug)]
pub enum Nav {
    Go(Route),
    /// Open a session at one event of the project log (evidence links).
    SessionEvent { session_id: SessionId, seq: i64 },
    /// Open the web panel `panel` of `plugin` in the dock.
    OpenPanel { plugin: String, panel: String },
    /// Start a session from a prompt ("New session", reverse mode).
    NewSession,
    /// "Run an audit" (optionally over a reference repository).
    StartAudit,
    /// Go to `to` only while `from` is still shown: for the end of a slow call (a merge waits
    /// for the agent to stop), so it does not pull the user back from where they went meanwhile.
    GoFrom { from: Route, to: Route },
    /// Open a terminal tab in `cwd` and show the pane.
    Terminal { cwd: std::path::PathBuf, title: String },
    /// Open the user's editor at `files` inside `cwd` (runs in a terminal tab).
    Editor { cwd: std::path::PathBuf, files: Vec<String> },
    ToggleTerminal,
    /// Show or hide the quick chat drawer.
    ToggleQuickChat,
    ToggleTheme,
    QuitAll,
    /// Show the folder picker to open a project.
    OpenFolder,
}

pub fn state_color(state: SessionState, cx: &App) -> Hsla {
    let t = cx.theme();
    match state {
        SessionState::Starting | SessionState::Running => t.blue,
        // Both block the agent on the user.
        SessionState::WaitingPermission | SessionState::WaitingAnswer => t.warning,
        SessionState::Idle => t.muted_foreground,
        SessionState::Interrupted => t.warning,
        SessionState::TakenOver => t.magenta,
        SessionState::InReview => t.cyan,
        SessionState::Finished => t.green,
        SessionState::Failed => t.danger,
    }
}

/// Warning colour for text and small icons on the page background (amber is too light on white).
pub fn warn_text(cx: &App) -> Hsla {
    let w = cx.theme().warning;
    if cx.theme().is_dark() { w } else { Hsla { l: w.l * 0.55, ..w } }
}

pub fn dot(color: Hsla) -> Div {
    div().size(px(8.)).flex_none().rounded_full().bg(color)
}

/// Rounded label with a coloured dot: session state, merge state, check state.
pub fn pill(label: impl Into<SharedString>, color: Hsla, cx: &App) -> Div {
    h_flex()
        .flex_none()
        .gap_1p5()
        .px_2()
        .h(px(20.))
        .rounded(px(10.))
        .border_1()
        .border_color(color.opacity(0.45))
        .bg(color.opacity(0.12))
        .text_xs()
        .text_color(cx.theme().foreground)
        .child(dot(color).size(px(6.)))
        .child(label.into())
}

pub fn state_pill(state: SessionState, cx: &App) -> Div {
    pill(state.label(), state_color(state, cx), cx)
}

pub fn mergeable_pill(m: Mergeable, cx: &App) -> Div {
    let t = cx.theme();
    match m {
        Mergeable::Clean => pill("Mergeable", t.green, cx),
        Mergeable::NeedsUpdate => pill("Needs update", t.warning, cx),
        Mergeable::Conflicts => pill("Conflicts", t.danger, cx),
        Mergeable::Unknown => pill("Checking…", t.muted_foreground, cx),
    }
}

/// [`mergeable_pill`], or "Resolving…" while the changeset's session brings it up to date
/// ("Resolve in session").
pub fn merge_pill(m: Mergeable, resolving: bool, cx: &App) -> Div {
    if resolving { pill("Resolving…", cx.theme().blue, cx) } else { mergeable_pill(m, cx) }
}

pub fn check_color(s: CheckStatus, cx: &App) -> Hsla {
    let t = cx.theme();
    match s {
        CheckStatus::Passed => t.green,
        CheckStatus::Failed => t.danger,
        CheckStatus::Running => t.blue,
        CheckStatus::NotRun => t.muted_foreground,
    }
}

/// Summary of a changeset's checks ("3/3 passed", "1 failed", ...).
pub fn checks_pill(checks: &[CheckResult], cx: &App) -> Div {
    let t = cx.theme();
    if checks.is_empty() {
        return pill("No checks", t.muted_foreground, cx);
    }
    let failed = checks.iter().filter(|c| c.status == CheckStatus::Failed).count();
    let running = checks.iter().filter(|c| c.status == CheckStatus::Running).count();
    let passed = checks.iter().filter(|c| c.status == CheckStatus::Passed).count();
    if failed > 0 {
        pill(format!("{failed} failed"), t.danger, cx)
    } else if running > 0 {
        pill("Checks running", t.blue, cx)
    } else if passed == checks.len() {
        pill(format!("{passed}/{passed} passed"), t.green, cx)
    } else if passed == 0 {
        pill("Checks not run", t.muted_foreground, cx)
    } else {
        // Some checks have not run yet: not green until they have.
        pill(format!("{passed}/{} passed", checks.len()), t.muted_foreground, cx)
    }
}

/// Count badge for the sidebar.
pub fn count_badge(n: usize, urgent: bool, cx: &App) -> Div {
    let t = cx.theme();
    // Dark text on the amber badge: the theme's warning_foreground is near white, which is unreadable on amber.
    let (bg, fg) = if urgent { (t.warning, hsla(0., 0., 0.08, 1.)) } else { (t.secondary, t.secondary_foreground) };
    div()
        .flex_none()
        .min_w(px(20.))
        .h(px(18.))
        .px_1p5()
        .rounded(px(9.))
        .bg(bg)
        .text_color(fg)
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .flex()
        .items_center()
        .justify_center()
        .child(n.to_string())
}

pub fn plus_minus(add: u32, del: u32, cx: &App) -> Div {
    h_flex()
        .gap_1p5()
        .font_family(cx.theme().mono_font_family.clone())
        .text_xs()
        .child(div().text_color(cx.theme().green).child(format!("+{add}")))
        .child(div().text_color(cx.theme().red).child(format!("−{del}")))
}

/// Page header: title, optional subtitle, actions on the right.
pub fn page_header(title: impl Into<SharedString>, subtitle: Option<SharedString>, cx: &App) -> Div {
    h_flex()
        .flex_none()
        .w_full()
        .h(px(52.))
        .px_5()
        .gap_3()
        .border_b_1()
        .border_color(cx.theme().border)
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_3()
                .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(title.into()))
                .children(subtitle.map(|s| div().text_sm().text_color(cx.theme().muted_foreground).truncate().child(s))),
        )
}

/// Marks a detail pane that has keyboard focus (its chords act on it).
pub fn focus_bar(focused: bool, cx: &App) -> Div {
    div().h(px(2.)).w(px(48.)).rounded_full().when(focused, |d| d.bg(cx.theme().ring))
}

pub fn section_label(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

pub fn key_hint(keys: &'static str, label: impl Into<SharedString>, cx: &App) -> Div {
    h_flex()
        .gap_1()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .children(keys.split(' ').filter_map(|k| Keystroke::parse(k).ok()).map(Kbd::new))
        .child(label.into())
}

pub fn empty_state(icon: impl Into<Icon>, title: impl Into<SharedString>, body: impl Into<SharedString>, cx: &App) -> Div {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .text_color(cx.theme().muted_foreground)
        .child(Icon::new(icon).large().text_color(cx.theme().muted_foreground))
        .child(div().text_color(cx.theme().foreground).font_weight(FontWeight::MEDIUM).child(title.into()))
        .child(div().text_sm().max_w(px(420.)).text_center().child(body.into()))
}

/// Monospace block for tool input and results.
pub fn code_block(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .w_full()
        .px_3()
        .py_2()
        .rounded(cx.theme().radius)
        .bg(cx.theme().muted)
        .border_1()
        .border_color(cx.theme().border)
        .font_family(cx.theme().mono_font_family.clone())
        .text_xs()
        .text_color(cx.theme().foreground)
        .whitespace_normal()
        .child(text.into())
}

/// A tool call's input or result as markdown (see `model::toolmd`): fenced code is highlighted.
/// An error result gets a red frame.
pub fn tool_md(id: impl Into<ElementId>, md: String, error: bool, cx: &App) -> Div {
    let t = cx.theme();
    div()
        .w_full()
        .min_w_0()
        .text_xs()
        .when(error, |d| d.px_2().py_1().rounded(t.radius).border_1().border_color(t.danger.opacity(0.6)).bg(t.danger.opacity(0.06)))
        .child(TextView::markdown(id, md).selectable(true))
}

/// Unified diff snippet with coloured +/- lines (permission previews, crash leftovers).
pub fn diff_block(diff: &str, max_lines: usize, cx: &App) -> Div {
    let t = cx.theme();
    let lines: Vec<&str> = diff.lines().filter(|l| !l.starts_with("diff --git") && !l.starts_with("index ")).collect();
    let mut el = v_flex()
        .w_full()
        .py_1()
        .rounded(t.radius)
        .border_1()
        .border_color(t.border)
        .bg(t.background)
        .font_family(t.mono_font_family.clone())
        .text_xs();
    for l in lines.iter().take(max_lines) {
        let (bg, fg) = if l.starts_with("+++") || l.starts_with("---") {
            (t.transparent, t.muted_foreground)
        } else if l.starts_with('+') {
            (t.green.opacity(0.14), t.foreground)
        } else if l.starts_with('-') {
            (t.red.opacity(0.14), t.foreground)
        } else if l.starts_with("@@") {
            (t.blue.opacity(0.08), t.muted_foreground)
        } else {
            (t.transparent, t.foreground)
        };
        let text = if l.is_empty() { " ".to_string() } else { l.replace('\t', "    ") };
        el = el.child(div().px_3().bg(bg).text_color(fg).truncate().child(text));
    }
    if lines.len() > max_lines {
        el = el.child(div().px_3().text_color(t.muted_foreground).child(format!("… {} more lines", lines.len() - max_lines)));
    }
    el
}

/// Token counts for labels: 950, 12.3k, 150k, 1.2M.
pub fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0).replace(".0M", "M")
    } else if n >= 100_000 {
        format!("{}k", n / 1_000)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0).replace(".0k", "k")
    } else {
        n.to_string()
    }
}

/// Share of the limit used, 0..=1 (a zero limit reads as empty).
pub fn token_fraction(used: u64, limit: u64) -> f32 {
    if limit == 0 { 0.0 } else { (used as f64 / limit as f64).clamp(0.0, 1.0) as f32 }
}

/// "12k of 150k tokens"; past the limit (one turn can overshoot it) "175k tokens, limit 150k".
pub fn token_label(used: u64, limit: u64) -> String {
    if limit == 0 {
        format!("{} tokens", fmt_tokens(used))
    } else if used > limit {
        format!("{} tokens, limit {}", fmt_tokens(used), fmt_tokens(limit))
    } else {
        format!("{} of {} tokens", fmt_tokens(used), fmt_tokens(limit))
    }
}

/// Token meter for audit and import sessions: a bar plus "used of limit". Amber from 80 %, red
/// at the limit (where the session pauses and asks).
pub fn token_meter(used: u64, limit: u64, cx: &App) -> Div {
    let t = cx.theme();
    let f = token_fraction(used, limit);
    let color = if limit > 0 && used >= limit {
        t.danger
    } else if f >= 0.8 {
        warn_text(cx)
    } else {
        t.primary
    };
    let label = token_label(used, limit);
    h_flex()
        .gap_2()
        .min_w(px(180.))
        .child(
            div()
                .flex_1()
                .h(px(6.))
                .rounded_full()
                .bg(t.secondary)
                .child(div().h_full().rounded_full().bg(color).w(relative(f))),
        )
        .child(div().flex_none().text_xs().text_color(t.muted_foreground).child(label))
}

/// "1 card", "2 cards".
pub fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Replaces the session's workspace prefix in a tool summary ("Read C:\…\wt\p\abc\calc.py")
/// with nothing, so rows show "Read calc.py". Matches either slash style and any case, as
/// Windows paths come back in both.
pub fn relative_to_workspace(text: &str, workspace: &std::path::Path) -> String {
    name_workspace(text, workspace, ".")
}

/// Like [`relative_to_workspace`], but a bare workspace path becomes `name`, e.g. a core
/// message "uncommitted changes in C:\…\calc overlap the merge" reads "in your checkout".
pub fn name_workspace(text: &str, workspace: &std::path::Path, name: &str) -> String {
    let ws = workspace.display().to_string().replace('\\', "/");
    let ws = ws.trim_end_matches('/');
    if ws.len() < 3 {
        return text.to_string();
    }
    let norm = text.replace('\\', "/");
    let (lower, ws_lower) = (norm.to_lowercase(), ws.to_lowercase());
    // Lowercasing keeps byte offsets for ASCII paths; give up on anything else.
    if lower.len() != norm.len() || ws_lower.len() != ws.len() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut changed = false;
    while let Some(at) = lower[i..].find(&ws_lower) {
        let start = i + at;
        let mut end = start + ws.len();
        // Only a whole directory: the next char is a separator (dropped), the end of a word, or
        // the end of the text. A bare workspace path becomes ".".
        let bare = match norm[end..].chars().next() {
            Some('/') => {
                end += 1;
                false
            }
            None | Some(' ' | '"' | '\'') => true,
            Some(_) => {
                out.push_str(&text[i..start + ws.len()]);
                i = start + ws.len();
                continue;
            }
        };
        out.push_str(&text[i..start]);
        if bare {
            out.push_str(name);
        }
        i = end;
        changed = true;
    }
    if !changed {
        return text.to_string();
    }
    out.push_str(&text[i..]);
    out
}

/// Model name for narrow columns: `claude-haiku-4-5-20251001` becomes `haiku-4-5`; aliases
/// (`haiku`, `default`) stay as they are.
pub fn short_model(model: &str) -> String {
    let m = model.strip_prefix("claude-").unwrap_or(model);
    match m.rsplit_once('-') {
        Some((head, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => head.to_string(),
        _ => m.to_string(),
    }
}

/// Colour of a project check's outcome (`.driver/checks/`).
pub fn audit_check_color(s: audit::CheckStatus, cx: &App) -> Hsla {
    let t = cx.theme();
    match s {
        audit::CheckStatus::Passed => t.green,
        audit::CheckStatus::Failed | audit::CheckStatus::TimedOut => t.danger,
        audit::CheckStatus::Error => warn_text(cx),
        audit::CheckStatus::Skipped => t.muted_foreground,
    }
}

/// Summary pill of a project check run; `None` results: never ran.
pub fn audit_checks_pill(results: Option<&[audit::CheckResult]>, running: bool, cx: &App) -> Div {
    let t = cx.theme();
    if running {
        return pill("checks running", t.blue, cx);
    }
    let Some(r) = results else { return pill("checks not run", t.muted_foreground, cx) };
    let s = crate::model::catalog::ChecksSummary::of(r);
    let color = if s.total == 0 {
        t.muted_foreground
    } else if s.bad > 0 {
        t.danger
    } else {
        t.green
    };
    pill(format!("checks: {}", s.label()), color, cx)
}

/// One project check's result: status, rule, message, exit code, duration and output tails.
pub fn check_result_row(r: &audit::CheckResult, show_output: bool, cx: &App) -> Div {
    let t = cx.theme();
    let color = audit_check_color(r.status, cx);
    let mut meta = vec![crate::model::catalog::check_word(r.status).to_string()];
    if let Some(code) = r.exit_code {
        meta.push(format!("exit {code}"));
    }
    if r.duration_ms > 0 {
        meta.push(if r.duration_ms >= 1000 { format!("{:.1} s", r.duration_ms as f64 / 1000.0) } else { format!("{} ms", r.duration_ms) });
    }
    let mut el = v_flex()
        .gap_1()
        .child(
            h_flex()
                .gap_2()
                .child(dot(color))
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(r.name.clone()))
                .child(div().text_xs().text_color(t.muted_foreground).child(meta.join(" · ")))
                .child(div().flex_1())
                .child(div().text_xs().text_color(t.muted_foreground).font_family(t.mono_font_family.clone()).child(r.file.clone())),
        );
    if let Some(rule) = &r.rule {
        el = el.child(div().pl_4().text_xs().text_color(t.muted_foreground).child(format!("Rule: {rule}")));
    }
    if !r.message.trim().is_empty() {
        el = el.child(div().pl_4().text_sm().whitespace_normal().child(r.message.clone()));
    }
    let bad = !matches!(r.status, audit::CheckStatus::Passed | audit::CheckStatus::Skipped);
    if show_output && bad {
        let out = [r.stdout_tail.trim_end(), r.stderr_tail.trim_end()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
        if !out.is_empty() {
            el = el.child(div().pl_4().child(code_block(if r.truncated { format!("…\n{out}") } else { out }, cx)));
        }
    }
    el
}

/// Label and value of a facts box (value in the monospace font).
pub fn fact(label: impl Into<SharedString>, value: impl Into<SharedString>, cx: &App) -> Div {
    h_flex()
        .gap_3()
        .items_start()
        .text_sm()
        .child(div().w(px(130.)).flex_none().text_color(cx.theme().muted_foreground).child(label.into()))
        .child(div().flex_1().min_w_0().font_family(cx.theme().mono_font_family.clone()).child(value.into()))
}

/// Bordered box of a detail section.
pub fn detail_box(cx: &App) -> Div {
    v_flex().gap_1p5().p_3().rounded(cx.theme().radius_lg).border_1().border_color(cx.theme().border)
}

/// Tinted box for a warning or failure inside a detail pane.
pub fn tinted_box(color: Hsla, cx: &App) -> Div {
    v_flex().gap_1p5().p_3().rounded(cx.theme().radius_lg).border_1().border_color(color.opacity(0.5)).bg(color.opacity(0.07))
}

/// Section of a detail pane: a label (with an optional note) above its content.
pub fn detail_section(label: impl Into<SharedString>, note: Option<String>, cx: &App) -> Div {
    v_flex()
        .gap_1p5()
        .child(h_flex().gap_2().child(section_label(label, cx)).children(note.map(|n| div().text_xs().text_color(cx.theme().muted_foreground).child(n))))
}

/// A row of a list pane (Plugins, Skills, Guidelines, ...): icon, title with a trailing label,
/// subtitle. Selected rows are tinted; with the list focused they get the focus mark.
#[allow(clippy::too_many_arguments)]
pub fn list_row(
    id: impl Into<ElementId>,
    icon: Icon,
    color: Hsla,
    title: impl Into<SharedString>,
    trailing: impl Into<SharedString>,
    sub: impl Into<SharedString>,
    selected: bool,
    focused: bool,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    h_flex()
        .id(id)
        .relative()
        .mx_2()
        .px_2()
        .py_2()
        .gap_2p5()
        .items_start()
        .rounded(theme.radius)
        .cursor_pointer()
        .when(selected, |d| d.bg(theme.list_active))
        .when(selected && focused, |d| d.child(div().absolute().left_0().top_1().bottom_1().w(px(2.)).rounded_full().bg(theme.primary)))
        .hover(|s| s.bg(theme.list_hover))
        .child(div().pt_0p5().child(icon.small().text_color(color)))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().min_w_0().text_sm().font_weight(FontWeight::MEDIUM).truncate().child(title.into()))
                        .child(div().flex_none().text_xs().text_color(theme.muted_foreground).child(trailing.into())),
                )
                .child(div().text_xs().text_color(theme.muted_foreground).truncate().child(sub.into())),
        )
}

/// Group heading inside a list pane.
pub fn list_group(label: impl Into<SharedString>, count: usize, cx: &App) -> Div {
    h_flex().px_4().pt_3().pb_1().gap_2().child(section_label(label, cx)).child(div().text_xs().text_color(cx.theme().muted_foreground).child(count.to_string()))
}

/// Moves a list selection by `delta`, clamped to `len` rows.
pub fn step_index(selected: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    (selected as isize + delta).clamp(0, len as isize - 1) as usize
}

pub fn shorten_path(p: &std::path::Path) -> String {
    let s = p.display().to_string();
    if let Some(home) = dirs::home_dir() {
        let h = home.display().to_string();
        if let Some(rest) = s.strip_prefix(&h) {
            return format!("~{rest}");
        }
    }
    s
}

#[cfg(test)]
mod tests {
    // Not `super::*`: the gpui glob import there brings its own `test` attribute.
    use super::{fmt_tokens, name_workspace, plural, relative_to_workspace, short_model, step_index, token_fraction, token_label};
    use std::path::Path;

    #[test]
    fn list_steps_clamp() {
        assert_eq!(step_index(0, -1, 3), 0);
        assert_eq!(step_index(1, 1, 3), 2);
        assert_eq!(step_index(2, 1, 3), 2);
        assert_eq!(step_index(5, 0, 0), 0);
    }

    #[test]
    fn token_labels_and_fraction() {
        assert_eq!(fmt_tokens(950), "950");
        assert_eq!(fmt_tokens(12_345), "12.3k");
        assert_eq!(fmt_tokens(2_000), "2k");
        assert_eq!(fmt_tokens(150_000), "150k");
        assert_eq!(fmt_tokens(1_200_000), "1.2M");
        assert_eq!(fmt_tokens(3_000_000), "3M");
        assert_eq!(token_fraction(75_000, 150_000), 0.5);
        assert_eq!(token_fraction(200_000, 150_000), 1.0);
        assert_eq!(token_fraction(5, 0), 0.0);
        assert_eq!(token_label(12_000, 150_000), "12k of 150k tokens");
        assert_eq!(token_label(175_000, 150_000), "175k tokens, limit 150k");
        assert_eq!(token_label(900, 0), "900 tokens");
    }

    #[test]
    fn model_names_are_shortened() {
        assert_eq!(short_model("claude-haiku-4-5-20251001"), "haiku-4-5");
        assert_eq!(short_model("claude-opus-4-1"), "opus-4-1");
        assert_eq!(short_model("haiku"), "haiku");
        assert_eq!(short_model("default"), "default");
    }

    #[test]
    fn plural_forms() {
        assert_eq!(plural(1, "card", "cards"), "1 card");
        assert_eq!(plural(0, "card", "cards"), "0 cards");
        assert_eq!(plural(3, "file", "files"), "3 files");
    }

    #[test]
    fn workspace_prefix_is_dropped() {
        let ws = Path::new("C:/Users/n/AppData/Local/Temp/wt/p-1/abc");
        assert_eq!(relative_to_workspace(r"C:\Users\n\AppData\Local\Temp\wt\p-1\abc\calc.py", ws), "calc.py");
        assert_eq!(relative_to_workspace("c:/users/n/appdata/local/temp/wt/p-1/abc/src/x.rs", ws), "src/x.rs");
        assert_eq!(relative_to_workspace("cd C:/Users/n/AppData/Local/Temp/wt/p-1/abc && ls", ws), "cd . && ls");
        // A sibling directory with the same prefix is left alone.
        assert_eq!(
            relative_to_workspace("C:/Users/n/AppData/Local/Temp/wt/p-1/abcdef/x", ws),
            "C:/Users/n/AppData/Local/Temp/wt/p-1/abcdef/x"
        );
        assert_eq!(relative_to_workspace("git status", ws), "git status");
    }

    #[test]
    fn refusal_message_names_the_checkout() {
        let ws = Path::new("C:/Users/n/repos/calc");
        assert_eq!(
            name_workspace(r"uncommitted changes in C:\Users\n\repos\calc overlap the merge: calc.py", ws, "your checkout"),
            "uncommitted changes in your checkout overlap the merge: calc.py"
        );
    }
}

/// Where a card goes when its session ends without a merge (the Stop and Discard dialogs):
/// back to Ready, Done (settled without anything to merge) or Backlog (parked).
pub const CARD_DESTINATIONS: [Column; 3] = [Column::Ready, Column::Done, Column::Backlog];

/// The card-destination choice inside a Stop or Discard dialog; `choice` holds the pick
/// (the dialog's builder runs on every frame, so the state lives outside it).
pub fn card_destination_picker(
    id: &'static str,
    label: String,
    choice: std::rc::Rc<std::cell::Cell<Column>>,
    cx: &App,
) -> impl IntoElement {
    let selected = CARD_DESTINATIONS.iter().position(|c| *c == choice.get());
    v_flex()
        .gap_1()
        .mt_2()
        .child(div().text_sm().text_color(cx.theme().muted_foreground).child(label))
        .child(
            RadioGroup::horizontal(id)
                .children(CARD_DESTINATIONS.iter().map(|c| Radio::new(SharedString::from(format!("{id}-{}", c.label()))).label(c.label())))
                .selected_index(selected)
                .on_change(move |ix, window, _| {
                    if let Some(c) = CARD_DESTINATIONS.get(*ix) {
                        choice.set(*c);
                        window.refresh();
                    }
                }),
        )
}
