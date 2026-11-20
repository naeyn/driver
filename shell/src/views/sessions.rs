//! Sessions list: every session of the project, active ones first.

use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::actions::*;
use crate::assets::X;
use crate::core::*;
use crate::store::Store;

pub struct SessionsView {
    store: Entity<Store>,
    selected: usize,
    focus: FocusHandle,
    scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for SessionsView {}

impl Focusable for SessionsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Display order: needs attention, then working, then the rest.
pub fn ordered(sessions: &[Session]) -> Vec<Session> {
    let mut v = sessions.to_vec();
    v.sort_by_key(|s| match s.state {
        SessionState::WaitingPermission | SessionState::WaitingAnswer => 0,
        SessionState::TakenOver => 1,
        SessionState::Starting | SessionState::Running => 2,
        SessionState::Idle | SessionState::Interrupted => 3,
        SessionState::Failed => 4,
        SessionState::InReview => 5,
        SessionState::Finished => 6,
    });
    v
}

impl SessionsView {
    pub fn new(store: Entity<Store>, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.observe(&store, |_, _, cx| cx.notify())];
        Self { store, selected: 0, focus: cx.focus_handle(), scroll: ScrollHandle::new(), _subs: subs }
    }

    fn select(&mut self, delta: isize, cx: &mut Context<Self>) {
        let n = self.store.read(cx).sessions.len();
        if n == 0 {
            return;
        }
        self.selected = (self.selected as isize + delta).clamp(0, n as isize - 1) as usize;
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn open_selected(&mut self, cx: &mut Context<Self>) {
        let list = ordered(&self.store.read(cx).sessions);
        if let Some(s) = list.get(self.selected) {
            cx.emit(Nav::Go(Route::Session(s.id.clone())));
        }
    }
}

impl Render for SessionsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let list = ordered(&store.sessions);
        let cards: Vec<Option<String>> = list.iter().map(|s| s.card_id.as_ref().and_then(|c| store.card(c)).map(|c| c.title.clone())).collect();
        self.selected = self.selected.min(list.len().saturating_sub(1));
        let running = list.iter().filter(|s| s.is_running()).count();
        // fold from 0.0: an empty float sum is -0.0, which prints as "-0.00".
        let total: f64 = list.iter().fold(0.0, |a, s| a + s.usage.cost_usd);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let focused = self.focus.is_focused(_window);

        let header_row = h_flex()
            .flex_none()
            .h(px(30.))
            .px_5()
            .gap_4()
            .text_xs()
            .text_color(muted)
            .border_b_1()
            .border_color(theme.border)
            .child(div().w(px(140.)).child("STATE"))
            .child(div().flex_1().child("SESSION"))
            .child(div().w(px(110.)).child("PRESET"))
            .child(div().w(px(120.)).child("MODEL"))
            .child(div().w(px(100.)).child("STARTED"))
            .child(div().w(px(64.)).text_right().child("COST"));

        let mut rows = v_flex().id("sessions-rows").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.scroll);
        for (i, (s, card)) in list.iter().zip(cards).enumerate() {
            let selected = i == self.selected;
            let id = s.id.clone();
            rows = rows.child(
                h_flex()
                    .id(("session-row", i))
                    .flex_none()
                    .h(px(52.))
                    .px_5()
                    .gap_4()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.6))
                    .cursor_pointer()
                    .relative()
                    .when(selected, |d| d.bg(theme.list_active).when(focused, |d| d.child(div().absolute().left_0().top_0().bottom_0().w(px(2.)).bg(theme.primary))))
                    .hover(|st| st.bg(theme.list_hover))
                    .child(h_flex().w(px(140.)).child(state_pill(s.state, cx)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .min_w_0()
                                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).truncate().child(s.title.clone()))
                                    .when(s.pending_permission.is_some(), |d| {
                                        d.child(Icon::new(X::ShieldAlert).xsmall().text_color(warn_text(cx)))
                                    }),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .text_xs()
                                    .text_color(muted)
                                    .min_w_0()
                                    .child(s.id.clone())
                                    .children(card.map(|c| div().truncate().child(format!("· {c}"))))
                                    .children(s.branch.clone().map(|b| h_flex().gap_1().child("·").child(Icon::new(X::GitBranch).xsmall()).child(b))),
                            ),
                    )
                    .child(div().w(px(110.)).text_sm().child(s.preset.label()))
                    .child(div().w(px(120.)).min_w_0().truncate().text_sm().text_color(muted).child(short_model(&s.model)))
                    .child(div().w(px(100.)).text_sm().text_color(muted).child(s.started.clone()))
                    .child(div().w(px(64.)).text_sm().text_right().font_family(cx.theme().mono_font_family.clone()).child(format!("${:.2}", s.usage.cost_usd)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = i;
                        cx.emit(Nav::Go(Route::Session(id.clone())));
                    })),
            );
        }

        let body = if list.is_empty() {
            empty_state(IconName::Bot, "No sessions yet", "Start one from a card on the board (select a card, press S).", cx).into_any_element()
        } else {
            v_flex().size_full().child(header_row).child(rows).into_any_element()
        };

        v_flex()
            .id("sessions-view")
            .key_context("List")
            .track_focus(&self.focus)
            .size_full()
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.select(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.select(1, cx)))
            .on_action(cx.listener(|this, _: &OpenSelected, _, cx| this.open_selected(cx)))
            .child(
                page_header("Sessions", Some(format!("{running} running · ${total:.2} spent").into()), cx)
                    .child(key_hint("up down", "select", cx))
                    .child(key_hint("enter", "open", cx)),
            )
            .child(div().flex_1().min_h_0().child(body))
    }
}
