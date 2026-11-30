//! Usage: where the agents' context tokens went (`usage.summary`), for the project (a sidebar
//! route) or one session (a dialog from the session header). Shares by source, the tools by
//! tokens, tools described but never called, the result budget and the backend's totals.
//! The project view also shows the account's plan limits (`usage.limits`): a bar per window.

use gpui_kit::component::{
    ActiveTheme as _, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::assets::X;
use crate::core::*;
use crate::store::{self, Store};

/// Tool rows shown before "n more".
const TOP_TOOLS: usize = 12;

pub struct UsageView {
    store: Entity<Store>,
    /// `None`: the whole project.
    session: Option<SessionId>,
    summary: Option<UsageSummary>,
    loading: bool,
    /// The plan limits (project view only); loaded apart from the summary, since asking the
    /// backend takes a few seconds.
    limits: Option<UsageLimits>,
    limits_loading: bool,
    /// Why the last load failed (also reported as a toast).
    error: Option<String>,
    focus: FocusHandle,
}

impl EventEmitter<Nav> for UsageView {}

impl Focusable for UsageView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl UsageView {
    pub fn new(store: Entity<Store>, session: Option<SessionId>, cx: &mut Context<Self>) -> Self {
        Self { store, session, summary: None, loading: false, limits: None, limits_loading: false, error: None, focus: cx.focus_handle() }
    }

    /// The view is shown: compute the summary (again). The core reads the event log on each
    /// call; plan limits come from the core's cache when fresh.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reload(false, cx);
    }

    /// The Refresh button: the summary, and the plan limits asked from the backend again.
    fn reload(&mut self, ask_backend: bool, cx: &mut Context<Self>) {
        if self.store.read(cx).project.is_none() {
            return;
        }
        if self.session.is_none() {
            self.load_limits(ask_backend, cx);
        }
        if self.loading {
            return;
        }
        self.loading = true;
        cx.notify();
        let fut = self.store.read(cx).core().usage_summary(self.session.clone());
        store::call_or(
            &self.store,
            cx,
            "Loading usage",
            fut,
            |this: &mut Self, s, cx| {
                this.summary = Some(s);
                this.loading = false;
                this.error = None;
                cx.notify();
            },
            |this, e, cx| {
                this.loading = false;
                this.error = Some(e.to_string());
                cx.notify();
            },
        );
    }

    /// Plan limits, quietly: a core without `usage.limits` or a backend that cannot answer
    /// leaves the section with its reason instead of raising a toast.
    fn load_limits(&mut self, refresh: bool, cx: &mut Context<Self>) {
        if self.limits_loading {
            return;
        }
        self.limits_loading = true;
        cx.notify();
        let fut = self.store.read(cx).core().usage_limits(refresh);
        cx.spawn(async move |this, cx| {
            let r = fut.await;
            this.update(cx, |this, cx| {
                this.limits_loading = false;
                this.limits = Some(match r {
                    Ok(l) => l,
                    Err(e) => UsageLimits {
                        backend: driver_proto::BackendId::claude_code(),
                        available: false,
                        reason: Some(e.to_string()),
                        plan: None,
                        limits: Vec::new(),
                        fetched_at: String::new(),
                    },
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// One session's usage in a dialog (the session header's Usage button).
    pub fn open<V: 'static>(store: Entity<Store>, session: SessionId, window: &mut Window, cx: &mut Context<V>) {
        let title = format!("Context usage · {session}");
        let view = cx.new(|cx| {
            let mut v = UsageView::new(store, Some(session), cx);
            v.refresh(cx);
            v
        });
        window.open_dialog(cx, move |d, _, _| d.title(title.clone()).w(px(880.)).child(view.clone()));
    }
}

// ---------------------------------------------------------------------------------------------
// Pure helpers (tested below).

/// What a share is, for its row: "Tool results · plugin:cargo".
pub fn share_label(s: &UsageShare) -> String {
    let kind = match s.kind {
        UsageShareKind::Instructions => "Instructions (CLAUDE.md)",
        UsageShareKind::Skills => "Skill descriptions",
        UsageShareKind::Gateway => "Gateway listing",
        UsageShareKind::Definitions => "Tool definitions",
        UsageShareKind::Results => "Tool results",
    };
    match &s.source {
        Some(src) => format!("{kind} · {src}"),
        None => kind.to_string(),
    }
}

/// Paid once per session, whatever the agent does.
pub fn share_is_standing(kind: UsageShareKind) -> bool {
    matches!(kind, UsageShareKind::Instructions | UsageShareKind::Skills | UsageShareKind::Gateway)
}

/// A tool's estimated tokens: arguments plus results.
pub fn tool_tokens(t: &UsageToolRow) -> u64 {
    t.est_input_tokens + t.est_output_tokens
}

/// "12%" of `total` ("<1%" for a sliver, "0%" for nothing).
pub fn percent(part: u64, total: u64) -> String {
    if total == 0 || part == 0 {
        return "0%".into();
    }
    let p = part as f64 * 100.0 / total as f64;
    if p < 1.0 { "<1%".into() } else { format!("{p:.0}%") }
}

/// The budget line: limit, spilled results and what they kept out.
pub fn budget_line(b: &UsageBudget) -> String {
    let limit = if b.max_tool_result_tokens == 0 {
        "results are never spilled (limit 0)".to_string()
    } else {
        format!("results over {} tokens go to a file", fmt_tokens(b.max_tool_result_tokens as u64))
    };
    if b.spilled == 0 {
        format!("Budget: {limit}; nothing spilled.")
    } else {
        format!("Budget: {limit}; {} spilled, keeping {} out of context.", plural(b.spilled as usize, "result", "results"), fmt_bytes(b.bytes_kept_out))
    }
}

/// When a limit resets, from `now` (seconds since the epoch): "resets in 2 h 10 min",
/// "resets in 4 d", "reset 3 min ago". `None` without a readable time.
pub fn resets_text(resets_at: Option<&str>, now: i64) -> Option<String> {
    let t = crate::core::convert::parse_rfc3339(resets_at?)?;
    let left = t - now;
    if left <= 0 {
        return Some(format!("reset {}", if left > -60 { "just now".into() } else { format!("{} min ago", (-left) / 60) }));
    }
    let m = (left + 59) / 60;
    Some(match m {
        0..=59 => format!("resets in {m} min"),
        60..=2879 if m % 60 == 0 => format!("resets in {} h", m / 60),
        60..=2879 => format!("resets in {} h {} min", m / 60, m % 60),
        _ => format!("resets in {} d", (m + 720) / 1440),
    })
}

/// How full a limit is: 0 fine, 1 getting close (70 % or the backend warns), 2 nearly out
/// (90 %, or the backend says it is exceeded or critical).
pub fn limit_level(l: &PlanLimit) -> u8 {
    let said = l.severity.as_deref().unwrap_or("");
    if l.percent >= 90.0 || matches!(said, "critical" | "exceeded" | "error" | "rejected") {
        2
    } else if l.percent >= 70.0 || matches!(said, "warning" | "allowed_warning") {
        1
    } else {
        0
    }
}

/// The section's note: "Max plan · Claude Code".
pub fn plan_note(u: &UsageLimits) -> Option<String> {
    let plan = u.plan.as_deref().filter(|p| !p.is_empty())?;
    let mut chars = plan.chars();
    let first = chars.next()?.to_uppercase();
    Some(format!("{first}{} plan", chars.as_str()))
}

fn fmt_bytes(n: u64) -> String {
    match n {
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / (1u64 << 20) as f64),
        n if n >= 1 << 10 => format!("{} KB", n >> 10),
        n => format!("{n} B"),
    }
}

// ---------------------------------------------------------------------------------------------
// Rendering

impl UsageView {
    fn share_color(kind: UsageShareKind, cx: &App) -> Hsla {
        let t = cx.theme();
        match kind {
            UsageShareKind::Instructions => t.chart_4,
            UsageShareKind::Skills => t.magenta,
            UsageShareKind::Gateway => t.cyan,
            UsageShareKind::Definitions => t.chart_3,
            UsageShareKind::Results => t.primary,
        }
    }

    fn stat(label: &'static str, value: String, cx: &App) -> Div {
        v_flex()
            .gap_0p5()
            .min_w(px(96.))
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child(label))
            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).font_family(cx.theme().mono_font_family.clone()).child(value))
    }

    /// One bar per plan limit, or why there are none.
    fn render_limits(&self, cx: &mut Context<Self>) -> Div {
        let t = cx.theme();
        let muted = t.muted_foreground;
        let ask = Button::new("usage-limits-refresh")
            .xsmall()
            .ghost()
            .icon(IconName::Redo)
            .tooltip("Ask the backend again")
            .loading(self.limits_loading)
            .on_click(cx.listener(|this, _, _, cx| this.load_limits(true, cx)));
        let note = self.limits.as_ref().and_then(plan_note);
        let head = h_flex().gap_2().child(section_label("Plan limits", cx)).children(note.map(|n| div().text_xs().text_color(muted).child(n))).child(ask);
        let body = match &self.limits {
            None => div().text_sm().text_color(muted).child("Asking the backend…").into_any_element(),
            Some(u) if !u.available || u.limits.is_empty() => {
                div().text_sm().text_color(muted).child(u.reason.clone().unwrap_or_else(|| "The backend reported no plan limits.".into())).into_any_element()
            }
            Some(u) => {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                let mut rows = v_flex().gap_1p5();
                for l in &u.limits {
                    let color = match limit_level(l) {
                        2 => t.danger,
                        1 => warn_text(cx),
                        _ => t.primary,
                    };
                    rows = rows.child(
                        h_flex()
                            .gap_3()
                            .text_sm()
                            .child(div().w(px(220.)).flex_none().truncate().child(l.label.clone()))
                            .child(div().flex_1().h(px(8.)).rounded_full().bg(t.secondary).child(div().h_full().rounded_full().bg(color).w(relative((l.percent / 100.0).clamp(0.0, 1.0) as f32))))
                            .child(div().w(px(44.)).flex_none().text_right().font_family(t.mono_font_family.clone()).child(format!("{:.0}%", l.percent)))
                            .child(div().w(px(150.)).flex_none().text_xs().text_color(muted).child(resets_text(l.resets_at.as_deref(), now).unwrap_or_default())),
                    );
                }
                rows.into_any_element()
            }
        };
        v_flex().gap_1p5().child(head).child(body)
    }

    fn render_totals(s: &UsageSummary, cx: &App) -> Div {
        let u = &s.totals;
        let partial = (u.partial_turns > 0).then(|| format!("{} cut off before the backend reported them: the totals are a lower bound.", plural(u.partial_turns as usize, "turn was", "turns were")));
        detail_box(cx)
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_x_6()
                    .gap_y_3()
                    .when(self_scope(s), |d| d.child(Self::stat("Sessions", s.sessions.to_string(), cx)))
                    .child(Self::stat("Turns", u.turns.to_string(), cx))
                    .child(Self::stat("Input", fmt_tokens(u.input_tokens), cx))
                    .child(Self::stat("Output", fmt_tokens(u.output_tokens), cx))
                    .child(Self::stat("Cache read", fmt_tokens(u.cache_read_tokens), cx))
                    .child(Self::stat("Cache write", fmt_tokens(u.cache_creation_tokens), cx))
                    .child(Self::stat("Cost", format!("${:.2}", u.cost_usd), cx)),
            )
            .children(partial.map(|p| div().text_xs().text_color(warn_text(cx)).child(p)))
    }

    fn render_shares(s: &UsageSummary, cx: &App) -> Div {
        let t = cx.theme();
        let total: u64 = s.shares.iter().map(|x| x.est_tokens).sum();
        let max = s.shares.iter().map(|x| x.est_tokens).max().unwrap_or(0);
        let mut rows = v_flex().gap_1p5();
        for share in &s.shares {
            let color = Self::share_color(share.kind, cx);
            rows = rows.child(
                h_flex()
                    .gap_3()
                    .text_sm()
                    .child(
                        h_flex()
                            .w(px(260.))
                            .flex_none()
                            .gap_2()
                            .min_w_0()
                            .child(div().flex_none().size(px(8.)).rounded_full().bg(color))
                            .child(div().truncate().child(share_label(share)))
                            .when(share_is_standing(share.kind), |d| d.child(div().flex_none().text_xs().text_color(t.muted_foreground).child("per session"))),
                    )
                    .child(div().flex_1().h(px(8.)).rounded_full().bg(t.secondary).child(div().h_full().rounded_full().bg(color).w(relative(token_fraction(share.est_tokens, max)))))
                    .child(div().w(px(56.)).flex_none().text_right().font_family(t.mono_font_family.clone()).child(fmt_tokens(share.est_tokens)))
                    .child(div().w(px(40.)).flex_none().text_right().text_xs().text_color(t.muted_foreground).child(percent(share.est_tokens, total))),
            );
        }
        let note = format!("~{} tokens, estimated", fmt_tokens(total));
        detail_section("Where context went", Some(note), cx).child(if s.shares.is_empty() {
            div().text_sm().text_color(t.muted_foreground).child("Nothing recorded yet.").into_any_element()
        } else {
            rows.into_any_element()
        })
    }

    fn render_tools(s: &UsageSummary, cx: &App) -> Div {
        let t = cx.theme();
        let muted = t.muted_foreground;
        let mono = t.mono_font_family.clone();
        let num = |w: f32, text: String| div().w(px(w)).flex_none().text_right().font_family(mono.clone()).child(text);
        let header = h_flex()
            .gap_3()
            .pb_1()
            .text_xs()
            .text_color(muted)
            .border_b_1()
            .border_color(t.border)
            .child(div().flex_1().min_w_0().child("TOOL"))
            .child(div().w(px(110.)).flex_none().child("SOURCE"))
            .child(div().w(px(48.)).flex_none().text_right().child("CALLS"))
            .child(div().w(px(40.)).flex_none().text_right().child("DEFS"))
            .child(div().w(px(56.)).flex_none().text_right().child("IN"))
            .child(div().w(px(56.)).flex_none().text_right().child("OUT"))
            .child(div().w(px(56.)).flex_none().text_right().child("LARGEST"))
            .child(div().w(px(56.)).flex_none().text_right().child("SPILLED"));
        let mut rows = v_flex().child(header);
        for row in s.tools.iter().take(TOP_TOOLS) {
            rows = rows.child(
                h_flex()
                    .gap_3()
                    .py_1()
                    .text_sm()
                    .border_b_1()
                    .border_color(t.border.opacity(0.5))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .child(div().truncate().font_family(mono.clone()).child(row.tool.clone()))
                            .when(row.errors > 0, |d| d.child(div().flex_none().text_xs().text_color(t.danger).child(plural(row.errors as usize, "error", "errors")))),
                    )
                    .child(div().w(px(110.)).flex_none().truncate().text_xs().text_color(muted).child(row.source.clone()))
                    .child(num(48., row.calls.to_string()))
                    .child(num(40., row.definitions.to_string()))
                    .child(num(56., fmt_tokens(row.est_input_tokens)))
                    .child(num(56., fmt_tokens(row.est_output_tokens)))
                    .child(num(56., fmt_tokens(row.largest_result_tokens)))
                    .child(num(56., if row.spilled > 0 { row.spilled.to_string() } else { "–".into() }).when(row.spilled > 0, |d| d.text_color(warn_text(cx)))),
            );
        }
        if s.tools.len() > TOP_TOOLS {
            let rest: u64 = s.tools.iter().skip(TOP_TOOLS).map(tool_tokens).sum();
            rows = rows.child(div().pt_1().text_xs().text_color(muted).child(format!("… {} more, {} tokens", s.tools.len() - TOP_TOOLS, fmt_tokens(rest))));
        }
        let note = Some("by tokens in and out, estimated".to_string());
        detail_section("Top tools", note, cx).child(if s.tools.is_empty() {
            div().text_sm().text_color(muted).child("No gateway tool was described or called.").into_any_element()
        } else {
            rows.into_any_element()
        })
    }

    fn render_never_called(s: &UsageSummary, cx: &App) -> Div {
        let note = Some("definitions served, never called: each one cost context for nothing".to_string());
        let mut names = h_flex().flex_wrap().gap_1p5();
        for n in &s.never_called {
            names = names.child(pill(n.clone(), cx.theme().muted_foreground, cx));
        }
        detail_section("Never called", note, cx).child(if s.never_called.is_empty() {
            div().text_sm().text_color(cx.theme().muted_foreground).child("Every tool described was also used.").into_any_element()
        } else {
            names.into_any_element()
        })
    }
}

/// The project view lists its session count; a session's view does not.
fn self_scope(s: &UsageSummary) -> bool {
    s.session_id.is_none()
}

impl Render for UsageView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let embedded = self.session.is_some();
        let theme = cx.theme();
        let has_project = self.store.read(cx).project.is_some();
        let refresh = Button::new("usage-refresh")
            .small()
            .ghost()
            .icon(IconName::Redo)
            .label("Refresh")
            .loading(self.loading)
            .on_click(cx.listener(|this, _, _, cx| this.reload(true, cx)));

        let body = match &self.summary {
            _ if !has_project => empty_state(X::Gauge, "No project open", "Open a project to see where its sessions' context went.", cx).into_any_element(),
            None if self.loading => empty_state(X::Gauge, "Reading the event log…", "Usage is computed from the recorded events.", cx).into_any_element(),
            None => empty_state(X::Gauge, "No usage to show", self.error.clone().unwrap_or_else(|| "Nothing was loaded yet.".into()), cx).into_any_element(),
            Some(s) if s.sessions == 0 => empty_state(X::Gauge, "No sessions yet", "Start a session; its context usage shows up here.", cx).into_any_element(),
            Some(s) => v_flex()
                .gap_5()
                .child(Self::render_totals(s, cx))
                .child(div().text_sm().text_color(theme.muted_foreground).child(budget_line(&s.budget)))
                .child(Self::render_shares(s, cx))
                .child(Self::render_tools(s, cx))
                .child(Self::render_never_called(s, cx))
                .into_any_element(),
        };

        if embedded {
            return v_flex()
                .id("usage-dialog")
                .track_focus(&self.focus)
                .gap_3()
                .child(h_flex().justify_between().child(div().text_xs().text_color(theme.muted_foreground).child("Estimated from the session's events; totals are the backend's numbers.")).child(refresh))
                .child(div().id("usage-dialog-body").max_h(px(560.)).overflow_y_scroll().pr_2().child(body));
        }
        let subtitle = self.summary.as_ref().filter(|s| s.sessions > 0).map(|s| SharedString::from(format!("{} · ${:.2}", plural(s.sessions as usize, "session", "sessions"), s.totals.cost_usd)));
        // Plan limits belong to the account, but are shown with a project like the rest.
        let body = if has_project { v_flex().gap_5().child(self.render_limits(cx)).child(body).into_any_element() } else { body };
        v_flex()
            .id("usage-view")
            .track_focus(&self.focus)
            .size_full()
            .child(page_header("Usage", subtitle, cx).child(refresh))
            .child(div().id("usage-body").flex_1().min_h_0().overflow_y_scroll().px_5().py_4().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fixtures;
    // `gpui_kit::*` brings GPUI's own `test` attribute into scope; use the standard one.
    use std::prelude::v1::test;

    #[test]
    fn labels_percentages_and_budget() {
        let s = fixtures::usage_summary(None);
        assert_eq!(share_label(&s.shares[0]), "Tool results · plugin:cargo");
        assert_eq!(share_label(&s.shares[1]), "Gateway listing");
        assert!(share_is_standing(UsageShareKind::Skills) && !share_is_standing(UsageShareKind::Results));
        assert_eq!(percent(0, 10), "0%");
        assert_eq!(percent(1, 1000), "<1%");
        assert_eq!(percent(25, 100), "25%");
        assert_eq!(percent(5, 0), "0%");
        assert_eq!(tool_tokens(&s.tools[0]), 960 + 31_400);
        let b = UsageBudget { max_tool_result_tokens: 25_000, spilled: 0, bytes_kept_out: 0 };
        assert_eq!(budget_line(&b), "Budget: results over 25k tokens go to a file; nothing spilled.");
        let b = UsageBudget { max_tool_result_tokens: 0, spilled: 2, bytes_kept_out: 3 << 20 };
        assert_eq!(budget_line(&b), "Budget: results are never spilled (limit 0); 2 results spilled, keeping 3.0 MB out of context.");
    }

    #[test]
    fn plan_limit_texts() {
        let now = crate::core::convert::parse_rfc3339("2026-01-15T12:00:00Z").unwrap();
        let at = |ts: &str| resets_text(Some(ts), now);
        assert_eq!(at("2026-01-15T12:30:00Z").as_deref(), Some("resets in 30 min"));
        assert_eq!(at("2026-01-15T14:00:00Z").as_deref(), Some("resets in 2 h"));
        assert_eq!(at("2026-01-15T17:50:00.303392+00:00").as_deref(), Some("resets in 5 h 50 min"));
        assert_eq!(at("2026-01-19T12:00:00Z").as_deref(), Some("resets in 4 d"));
        assert_eq!(at("2026-01-15T11:50:00Z").as_deref(), Some("reset 10 min ago"));
        assert_eq!(resets_text(None, now), None);
        assert_eq!(at("soon"), None);

        let u = fixtures::usage_limits();
        assert_eq!(plan_note(&u).as_deref(), Some("Max plan"));
        let odd = UsageLimits { plan: Some("éclair".into()), ..u.clone() };
        assert_eq!(plan_note(&odd).as_deref(), Some("Éclair plan"));
        let levels: Vec<u8> = u.limits.iter().map(limit_level).collect();
        assert_eq!(levels, [0, 0, 1]);
        let warned = PlanLimit { severity: Some("warning".into()), percent: 10.0, ..Default::default() };
        assert_eq!(limit_level(&warned), 1);
        assert!(u.limits.iter().all(|l| resets_text(l.resets_at.as_deref(), now).is_some()));
    }

    #[test]
    fn fixture_is_consistent() {
        // The mock's numbers obey what the core promises: tools by tokens, largest first; every
        // never-called tool has a row with no calls; shares largest first.
        for s in [fixtures::usage_summary(None), fixtures::usage_summary(Some("s-1"))] {
            assert!(s.tools.windows(2).all(|w| tool_tokens(&w[0]) >= tool_tokens(&w[1])));
            assert!(s.shares.windows(2).all(|w| w[0].est_tokens >= w[1].est_tokens));
            for n in &s.never_called {
                assert!(s.tools.iter().any(|t| &t.tool == n && t.calls == 0), "{n}");
            }
        }
    }
}
