//! Review queue: every changeset waiting for a decision.

use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::actions::*;
use crate::assets::X;
use crate::core::*;
use crate::store::{self, Store};

pub struct ReviewQueueView {
    store: Entity<Store>,
    selected: usize,
    focus: FocusHandle,
    scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for ReviewQueueView {}

impl Focusable for ReviewQueueView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Mergeable first (ready to decide), then the ones that need work.
pub fn ordered(changesets: &[Changeset]) -> Vec<Changeset> {
    let mut v = changesets.to_vec();
    v.sort_by_key(|c| match c.mergeable {
        Mergeable::Clean => 0,
        Mergeable::Unknown => 1,
        Mergeable::NeedsUpdate => 2,
        Mergeable::Conflicts => 3,
    });
    v
}

impl ReviewQueueView {
    pub fn new(store: Entity<Store>, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.observe(&store, |_, _, cx| cx.notify())];
        Self { store, selected: 0, focus: cx.focus_handle(), scroll: ScrollHandle::new(), _subs: subs }
    }

    fn select(&mut self, delta: isize, cx: &mut Context<Self>) {
        let n = self.store.read(cx).changesets.len();
        if n == 0 {
            return;
        }
        self.selected = (self.selected as isize + delta).clamp(0, n as isize - 1) as usize;
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn open_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(c) = ordered(&self.store.read(cx).changesets).get(self.selected) {
            cx.emit(Nav::Go(Route::Review(c.id.clone())));
        }
    }

    /// Ctrl+Shift+R: "Resolve in session" for the selected row.
    fn resolve_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(c) = ordered(&self.store.read(cx).changesets).get(self.selected) {
            self.resolve(c.id.clone(), window, cx);
        }
    }

    /// Sends a conflicting changeset back to its session and opens the session.
    fn resolve(&mut self, id: ChangesetId, window: &mut Window, cx: &mut Context<Self>) {
        let ok = self.store.read(cx).changeset(&id).is_some_and(|c| self.store.read(cx).can_resolve(c));
        if ok {
            store::resolve_in_session(&self.store, id, window, cx, |_, session, _, cx| {
                cx.emit(Nav::GoFrom { from: Route::ReviewQueue, to: Route::Session(session) })
            });
        }
    }
}

impl Render for ReviewQueueView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let list = ordered(&store.changesets);
        let cards: Vec<Option<String>> = list.iter().map(|c| c.card_id.as_ref().and_then(|id| store.card(id)).map(|c| c.title.clone())).collect();
        self.selected = self.selected.min(list.len().saturating_sub(1));
        let ready = list.iter().filter(|c| c.mergeable == Mergeable::Clean).count();
        let resolving: Vec<bool> = list.iter().map(|c| store.is_resolving(c)).collect();
        let resolvable: Vec<bool> = list.iter().map(|c| store.can_resolve(c)).collect();
        let any_resolvable = resolvable.iter().any(|r| *r);
        // Its session is mid-turn: it may still commit, so merging waits.
        let working: Vec<bool> = list
            .iter()
            .map(|c| c.session_id.as_deref().and_then(|s| store.session(s)).is_some_and(|s| s.state.is_active()))
            .collect();
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let focused = self.focus.is_focused(window);

        let header_row = h_flex()
            .flex_none()
            .h(px(30.))
            .px_5()
            .gap_4()
            .text_xs()
            .text_color(muted)
            .border_b_1()
            .border_color(theme.border)
            .child(div().flex_1().child("CHANGESET"))
            .child(div().w(px(100.)).child("BACKEND"))
            .child(div().w(px(120.)).child("SIZE"))
            .child(div().w(px(130.)).child("CHECKS"))
            .child(div().w(px(150.)).child("PROJECT CHECKS"))
            .child(div().w(px(250.)).child("MERGE"));

        let mut rows = v_flex().id("queue-rows").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.scroll);
        for (i, (c, card)) in list.iter().zip(cards).enumerate() {
            let selected = i == self.selected;
            let id = c.id.clone();
            let title = card.unwrap_or_else(|| c.title.clone());
            rows = rows.child(
                h_flex()
                    .id(("queue-row", i))
                    .flex_none()
                    .h(px(56.))
                    .px_5()
                    .gap_4()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.6))
                    .cursor_pointer()
                    .relative()
                    .when(selected, |d| d.bg(theme.list_active).when(focused, |d| d.child(div().absolute().left_0().top_0().bottom_0().w(px(2.)).bg(theme.primary))))
                    .hover(|st| st.bg(theme.list_hover))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().font_weight(FontWeight::MEDIUM).truncate().child(title))
                            .child(
                                h_flex()
                                    .gap_1()
                                    .text_xs()
                                    .text_color(muted)
                                    .min_w_0()
                                    .child(Icon::new(X::GitBranch).xsmall())
                                    .child(div().truncate().child(c.branch.clone()))
                                    .child(format!("· revision {} · {}", c.revision, c.created)),
                            ),
                    )
                    .child(div().w(px(100.)).text_sm().child(c.backend.label()))
                    .child(
                        h_flex()
                            .w(px(120.))
                            .gap_2()
                            .text_sm()
                            .child(plus_minus(c.additions, c.deletions, cx))
                            .child(div().text_xs().text_color(muted).child(plural(c.files_changed as usize, "file", "files"))),
                    )
                    .child(h_flex().w(px(130.)).child(checks_pill(&c.checks, cx)))
                    .child(
                        h_flex()
                            .w(px(150.))
                            .gap_1()
                            .child(audit_checks_pill(c.audit_checks.as_deref(), c.checks_running, cx))
                            // Results of an older revision: a rerun is due.
                            .when(!c.checks_running && c.audit_checks.as_ref().is_some_and(|r| !r.is_empty()) && !crate::store::checks_current(c), |d| {
                                d.child(div().text_xs().text_color(warn_text(cx)).child("old"))
                            }),
                    )
                    .child(
                        h_flex()
                            .w(px(250.))
                            .gap_2()
                            .child(merge_pill(c.mergeable, resolving[i], cx))
                            .when(working[i] && !resolving[i], |d| d.child(pill("working", cx.theme().info, cx)))
                            .when(c.untested.is_some(), |d| d.child(pill("untested", cx.theme().warning, cx)))
                            // While its session resolves the conflicts, the pill says so.
                            .when(resolvable[i], |d| {
                                let id = id.clone();
                                d.child(
                                    Button::new(("queue-resolve", i))
                                        .primary()
                                        .xsmall()
                                        .icon(X::GitCompare)
                                        .label("Resolve in session")
                                        .tooltip_with_action("Send the conflicts to the session to resolve", &ResolveInSession, Some("List"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            // Not the row's click (open the review).
                                            cx.stop_propagation();
                                            this.selected = i;
                                            this.resolve(id.clone(), window, cx);
                                        })),
                                )
                            }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = i;
                        cx.emit(Nav::Go(Route::Review(id.clone())));
                    })),
            );
        }

        let body = if list.is_empty() {
            empty_state(X::GitPullRequest, "Nothing to review", "Changesets land here when a session finishes its work.", cx).into_any_element()
        } else {
            v_flex().size_full().child(header_row).child(rows).into_any_element()
        };

        v_flex()
            .id("review-queue")
            .key_context("List")
            .track_focus(&self.focus)
            .size_full()
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.select(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.select(1, cx)))
            .on_action(cx.listener(|this, _: &OpenSelected, _, cx| this.open_selected(cx)))
            .on_action(cx.listener(|this, _: &ResolveInSession, window, cx| this.resolve_selected(window, cx)))
            .child(
                page_header("Review queue", Some(format!("{} waiting · {ready} ready to merge", list.len()).into()), cx)
                    .child(key_hint("up down", "select", cx))
                    .child(key_hint("enter", "review", cx))
                    .when(any_resolvable, |d| d.child(key_hint("ctrl-shift-r", "resolve in session", cx))),
            )
            .child(div().flex_1().min_h_0().child(body))
    }
}
