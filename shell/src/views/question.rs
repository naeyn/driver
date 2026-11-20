//! The form for a question the agent asked (`AskUserQuestion`) or a plan it presents for approval
//! (`ExitPlanMode`). Shown inline in the session view and in the Inbox detail.
//!
//! A question is not a permission: nothing answers it but the user. Each question's option list
//! carries the "Question" key context: number keys pick (the number after the last option is
//! "Other" and focuses the free-text field), up / down move between questions, Enter sends, Esc
//! skips. The free-text fields sit outside that context, so digits typed there stay text; Enter
//! there sends and Esc goes back to the options.

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    kbd::Kbd,
    text::TextView,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::actions::*;
use crate::assets::X;
use crate::core::convert::PLAN_KEEP;
use crate::core::*;
use crate::store::Store;

/// Raised when the form was sent or skipped (the core then withdraws the question).
#[derive(Clone, Debug)]
pub enum QuestionEvent {
    Done,
}

pub struct QuestionForm {
    store: Entity<Store>,
    pub request: QuestionRequest,
    /// Per question, per option: picked.
    picks: Vec<Vec<bool>>,
    /// Per question: the "Other" text (for a plan: the feedback).
    other: Vec<Entity<InputState>>,
    /// Per question: focus of its option list.
    focus: Vec<FocusHandle>,
    /// Inbox: room for a long plan. Session: the form shares the view with the transcript.
    roomy: bool,
    /// The plan and the questions scroll; the footer (keys, Skip, Send) stays in view.
    scroll: ScrollHandle,
    sending: bool,
    error: Option<String>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<QuestionEvent> for QuestionForm {}

impl Focusable for QuestionForm {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus[0].clone()
    }
}

impl QuestionForm {
    pub fn new(store: Entity<Store>, request: QuestionRequest, roomy: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let plan = request.kind == QuestionKind::Plan;
        // A question without questions cannot be answered, only skipped; keep one empty slot so
        // the form still has something to focus.
        let n = request.questions.len().max(1);
        let picks: Vec<Vec<bool>> = (0..n).map(|i| vec![false; request.questions.get(i).map_or(0, |q| q.options.len())]).collect();
        let mut subs = Vec::new();
        let mut other = Vec::new();
        for i in 0..n {
            let placeholder = if plan { "Feedback for the agent (it keeps planning)" } else { "Other: write your own answer" };
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            subs.push(cx.subscribe_in(&input, window, move |this: &mut Self, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => this.other_changed(i, cx),
                InputEvent::PressEnter { .. } => this.send(window, cx),
                _ => {}
            }));
            other.push(input);
        }
        let focus = (0..n).map(|_| cx.focus_handle()).collect();
        Self { store, request, picks, other, focus, roomy, scroll: ScrollHandle::new(), sending: false, error: None, _subs: subs }
    }

    /// Focuses question `i`'s options and scrolls it into view.
    fn focus_question(&self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = self.focus.get(i) else { return };
        window.focus(f, cx);
        // The scrolled body holds the plan (and its file line) before the questions.
        let lead = if self.is_plan() { 1 + usize::from(self.request.plan_file.is_some()) } else { 0 };
        self.scroll.scroll_to_item(lead + i);
        cx.notify();
    }

    pub fn id(&self) -> &str {
        self.request.id.as_str()
    }

    /// Something in the form has focus.
    pub fn contains_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus.iter().any(|f| f.contains_focused(window, cx)) || self.other.iter().any(|o| o.focus_handle(cx).is_focused(window))
    }

    fn question(&self, i: usize) -> Option<&Question> {
        self.request.questions.get(i)
    }

    fn is_plan(&self) -> bool {
        self.request.kind == QuestionKind::Plan
    }

    /// Option `ix` of question `i` (the one after the last option is "Other").
    fn pick(&mut self, i: usize, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(q) = self.question(i).cloned() else { return };
        if ix >= q.options.len() {
            if ix == q.options.len() {
                let h = self.other[i].focus_handle(cx);
                window.focus(&h, cx);
            }
            return;
        }
        let multi = q.multi_select;
        toggle_pick(&mut self.picks[i], ix, multi);
        self.error = None;
        // One answer per single-choice question: a picked option replaces the written one
        // (for a plan, "Approve" drops the feedback).
        if !multi && self.picks[i][ix] && !self.other[i].read(cx).value().is_empty() {
            self.other[i].update(cx, |o, cx| o.set_value("", window, cx));
        }
        // A single choice is made: go on to the next question.
        let next = if !multi && self.picks[i][ix] && i + 1 < self.focus.len() { i + 1 } else { i };
        self.focus_question(next, window, cx);
    }

    /// Writing an answer to a single-choice question replaces the picked option; for a plan,
    /// feedback means "keep planning".
    fn other_changed(&mut self, i: usize, cx: &mut Context<Self>) {
        let written = !self.other[i].read(cx).value().trim().is_empty();
        let Some(q) = self.question(i) else { return };
        if !written || q.multi_select {
            return;
        }
        let keep = self.is_plan().then(|| q.options.iter().position(|o| o.label == PLAN_KEEP)).flatten();
        for (ix, p) in self.picks[i].iter_mut().enumerate() {
            *p = Some(ix) == keep;
        }
        self.error = None;
        cx.notify();
    }

    fn move_focus(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cur) = self.focus.iter().position(|f| f.is_focused(window)) else { return };
        let next = step_index(cur, delta, self.focus.len());
        self.focus_question(next, window, cx);
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sending {
            return;
        }
        let texts: Vec<String> = self.other.iter().map(|o| o.read(cx).value().to_string()).collect();
        let answers = match collect_answers(&self.request.questions, &self.picks, &texts) {
            Ok(a) => a,
            Err((i, msg)) => {
                self.error = Some(msg);
                self.focus_question(i, window, cx);
                return;
            }
        };
        self.submit(answers, false, cx);
    }

    fn skip(&mut self, cx: &mut Context<Self>) {
        if !self.sending {
            self.submit(Vec::new(), true, cx);
        }
    }

    fn submit(&mut self, answers: Vec<QuestionAnswer>, skip: bool, cx: &mut Context<Self>) {
        self.sending = true;
        self.error = None;
        let fut = self.store.read(cx).core().answer_question(self.request.id.0.clone(), answers, skip, None);
        let what = if skip { "Skipping the question" } else { "Sending your answer" };
        crate::store::call_or(
            &self.store,
            cx,
            what,
            fut,
            |_: &mut Self, _, cx| cx.emit(QuestionEvent::Done),
            |this: &mut Self, e, cx| {
                this.sending = false;
                this.error = Some(format!("{e:#}"));
                cx.notify();
            },
        );
        cx.notify();
    }

    fn render_question(&self, i: usize, q: &Question, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let focused = self.focus[i].is_focused(window);
        let several = self.request.questions.len() > 1;
        let plan = self.is_plan();
        let mut options = v_flex().gap_1();
        for (ix, o) in q.options.iter().enumerate() {
            let picked = self.picks[i].get(ix).copied().unwrap_or(false);
            options = options.child(
                h_flex()
                    .id(SharedString::from(format!("q{i}-opt{ix}")))
                    .gap_2p5()
                    .items_start()
                    .px_2()
                    .py_1()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(if picked { theme.primary.opacity(0.7) } else { theme.border })
                    .when(picked, |d| d.bg(theme.primary.opacity(0.08)))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.list_hover))
                    .child(number_badge(ix + 1, cx))
                    .child(choice_mark(picked, q.multi_select, cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(o.label.clone()))
                            .when(!o.description.is_empty(), |d| d.child(div().text_xs().text_color(theme.muted_foreground).whitespace_normal().child(o.description.clone()))),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| this.pick(i, ix, window, cx))),
            );
        }
        let how = match (plan, q.multi_select) {
            (true, _) => "",
            (false, true) => "pick any",
            (false, false) => "pick one",
        };
        let list = v_flex()
            .id(SharedString::from(format!("q{i}-options")))
            .key_context("Question")
            .track_focus(&self.focus[i])
            .gap_1p5()
            .p_1p5()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(if focused { theme.ring } else { theme.transparent })
            .on_action(cx.listener(move |this, _: &PickOption1, window, cx| this.pick(i, 0, window, cx)))
            .on_action(cx.listener(move |this, _: &PickOption2, window, cx| this.pick(i, 1, window, cx)))
            .on_action(cx.listener(move |this, _: &PickOption3, window, cx| this.pick(i, 2, window, cx)))
            .on_action(cx.listener(move |this, _: &PickOption4, window, cx| this.pick(i, 3, window, cx)))
            .on_action(cx.listener(move |this, _: &PickOption5, window, cx| this.pick(i, 4, window, cx)))
            .on_action(cx.listener(move |this, _: &PickOption6, window, cx| this.pick(i, 5, window, cx)))
            .on_action(cx.listener(move |this, _: &PickOption7, window, cx| this.pick(i, 6, window, cx)))
            .on_action(cx.listener(move |this, _: &PickOption8, window, cx| this.pick(i, 7, window, cx)))
            .on_action(cx.listener(move |this, _: &PickOption9, window, cx| this.pick(i, 8, window, cx)))
            .on_action(cx.listener(|this, _: &SelectUp, window, cx| this.move_focus(-1, window, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, window, cx| this.move_focus(1, window, cx)))
            .on_action(cx.listener(|this, _: &SendAnswer, window, cx| this.send(window, cx)))
            .on_action(cx.listener(|this, _: &SkipQuestion, _, cx| this.skip(cx)))
            .on_click(cx.listener(move |this, _, window, cx| this.focus_question(i, window, cx)))
            .when(!plan, |d| {
                d.child(
                    h_flex()
                        .gap_2()
                        .min_w_0()
                        .when(!q.header.is_empty(), |d| d.child(header_chip(&q.header, cx)))
                        .child(div().flex_1().min_w_0().text_sm().font_weight(FontWeight::SEMIBOLD).whitespace_normal().child(q.question.clone()))
                        .when(several || !how.is_empty(), |d| d.child(div().flex_none().text_xs().text_color(theme.muted_foreground).child(how))),
                )
            })
            .child(options);
        let other_n = q.options.len() + 1;
        let other = h_flex()
            .key_context("QuestionOther")
            .gap_2p5()
            .px_2()
            .on_action(cx.listener(move |this, _: &Back, window, cx| this.focus_question(i, window, cx)))
            .child(number_badge(other_n, cx))
            .child(div().flex_1().child(Input::new(&self.other[i]).small()));
        v_flex().gap_1().child(list).child(other)
    }
}

impl Render for QuestionForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let plan = self.is_plan();
        let questions = self.request.questions.clone();
        // Inline in a session the body scrolls within a fixed height, so the transcript stays in
        // view; the Inbox detail pane scrolls as a whole.
        let mut body = v_flex()
            .id("question-body")
            .track_scroll(&self.scroll)
            .when(!self.roomy, |d| d.max_h(px(380.)))
            .overflow_y_scroll()
            .gap_3();
        if plan {
            let text = self.request.plan.clone().unwrap_or_default();
            let max = if self.roomy { px(560.) } else { px(220.) };
            let theme = cx.theme();
            body = body.child(
                div()
                    .id("plan-text")
                    .max_h(max)
                    .overflow_y_scroll()
                    .p_3()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .text_sm()
                    .child(if text.trim().is_empty() {
                        div().text_color(theme.muted_foreground).child("The agent sent no plan text.").into_any_element()
                    } else {
                        TextView::markdown(SharedString::from(format!("plan-{}", self.request.id.as_str())), text).selectable(true).into_any_element()
                    }),
            );
            if let Some(f) = self.request.plan_file.clone() {
                body = body.child(div().text_xs().text_color(cx.theme().muted_foreground).child(format!("Saved as {f}")));
            }
        }
        for (i, q) in questions.iter().enumerate() {
            body = body.child(self.render_question(i, q, window, cx));
        }
        if questions.is_empty() {
            body = body.child(div().text_sm().text_color(cx.theme().muted_foreground).child("The agent's question came without choices. Skip it, or answer in the message box after skipping."));
        }
        let theme = cx.theme();
        let sending = self.sending;
        let send_label = if plan { "Send" } else { "Send answer" };
        v_flex()
            .gap_2()
            .child(body)
            .children(self.error.clone().map(|e| div().text_xs().text_color(theme.danger).whitespace_normal().child(e)))
            .child(
                h_flex()
                    .gap_2()
                    .child(key_hint("1 2 3", "pick", cx))
                    .child(key_hint("up down", "question", cx))
                    .child(key_hint("enter", "send", cx))
                    .child(key_hint("escape", "skip", cx))
                    .child(div().flex_1())
                    .child(
                        Button::new("question-skip")
                            .small()
                            .outline()
                            .label("Skip")
                            .tooltip(if plan { "Do not decide now: the agent stays in plan mode and waits" } else { "Tell the agent you would rather not answer" })
                            .disabled(sending)
                            .on_click(cx.listener(|this, _, _, cx| this.skip(cx))),
                    )
                    .child(
                        Button::new("question-send")
                            .small()
                            .primary()
                            .icon(IconName::Check)
                            .label(send_label)
                            .loading(sending)
                            .disabled(sending || questions.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
                    ),
            )
    }
}

/// The short tag in front of a question ("Approach").
pub fn header_chip(text: &str, cx: &App) -> Div {
    let t = cx.theme();
    div()
        .flex_none()
        .px_1p5()
        .h(px(18.))
        .flex()
        .items_center()
        .rounded(px(4.))
        .border_1()
        .border_color(t.border)
        .bg(t.secondary)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(t.secondary_foreground)
        .child(text.to_string())
}

fn number_badge(n: usize, _cx: &App) -> AnyElement {
    const DIGITS: [&str; 9] = ["1", "2", "3", "4", "5", "6", "7", "8", "9"];
    match n.checked_sub(1).and_then(|i| DIGITS.get(i)).and_then(|d| Keystroke::parse(d).ok()) {
        Some(k) => div().flex_none().pt_0p5().child(Kbd::new(k)).into_any_element(),
        // Past 9 there is no key: keep the column.
        None => div().flex_none().w(px(18.)).into_any_element(),
    }
}

/// Radio (one choice) or checkbox (several).
fn choice_mark(picked: bool, multi: bool, cx: &App) -> Div {
    let t = cx.theme();
    let color = if picked { t.primary } else { t.muted_foreground.opacity(0.6) };
    let mark = div().flex_none().mt(px(3.)).size(px(14.)).border_1().border_color(color).flex().items_center().justify_center();
    if multi {
        mark.rounded(px(3.)).when(picked, |d| d.bg(t.primary).child(Icon::new(IconName::Check).xsmall().text_color(t.primary_foreground)))
    } else {
        mark.rounded_full().when(picked, |d| d.child(div().size(px(6.)).rounded_full().bg(t.primary)))
    }
}

/// Icon for questions in lists and banners.
pub fn question_icon() -> Icon {
    Icon::new(X::MessageCircleQuestionMark)
}

/// Picking option `ix`: a single-choice question has at most one pick (picking it again keeps
/// it); a multiple-choice question toggles.
pub fn toggle_pick(picks: &mut [bool], ix: usize, multi: bool) {
    if ix >= picks.len() {
        return;
    }
    if multi {
        picks[ix] = !picks[ix];
    } else {
        for (j, p) in picks.iter_mut().enumerate() {
            *p = j == ix;
        }
    }
}

/// The answers to send, one per question, or the first question without one (index and what to
/// tell the user).
pub fn collect_answers(questions: &[Question], picks: &[Vec<bool>], other: &[String]) -> Result<Vec<QuestionAnswer>, (usize, String)> {
    let mut out = Vec::new();
    for (i, q) in questions.iter().enumerate() {
        let selected: Vec<String> = q
            .options
            .iter()
            .zip(picks.get(i).map(Vec::as_slice).unwrap_or(&[]))
            .filter(|(_, p)| **p)
            .map(|(o, _)| o.label.clone())
            .collect();
        let text = other.get(i).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let a = QuestionAnswer { selected, other: text };
        if a.is_empty() {
            let what = if q.header.is_empty() { format!("question {}", i + 1) } else { format!("\"{}\"", q.header) };
            return Err((i, format!("Pick an option or write an answer for {what} (or skip).")));
        }
        out.push(a);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui_kit::*` brings GPUI's own `test` attribute into scope; use the standard one.
    use std::prelude::v1::test;

    fn q(header: &str, labels: &[&str], multi: bool) -> Question {
        Question {
            question: format!("{header}?"),
            header: header.into(),
            options: labels.iter().map(|l| QuestionOption { label: (*l).into(), description: String::new() }).collect(),
            multi_select: multi,
        }
    }

    #[test]
    fn single_choice_keeps_one_pick_and_multi_toggles() {
        let mut p = vec![false; 3];
        toggle_pick(&mut p, 1, false);
        toggle_pick(&mut p, 2, false);
        assert_eq!(p, [false, false, true]);
        toggle_pick(&mut p, 2, false);
        assert_eq!(p, [false, false, true], "picking the same choice again keeps it");
        let mut m = vec![false; 3];
        toggle_pick(&mut m, 0, true);
        toggle_pick(&mut m, 2, true);
        toggle_pick(&mut m, 0, true);
        assert_eq!(m, [false, false, true]);
        toggle_pick(&mut m, 7, true);
        assert_eq!(m, [false, false, true], "out of range is ignored");
    }

    #[test]
    fn answers_follow_the_picks_and_the_free_text() {
        let qs = vec![q("Approach", &["Minimal", "Refactor"], false), q("Extras", &["Tests", "Docs", "Changelog"], true)];
        let picks = vec![vec![false, true], vec![true, false, true]];
        let a = collect_answers(&qs, &picks, &["".into(), "  and a demo ".into()]).unwrap();
        assert_eq!(a[0], QuestionAnswer { selected: vec!["Refactor".into()], other: None });
        assert_eq!(a[1], QuestionAnswer { selected: vec!["Tests".into(), "Changelog".into()], other: Some("and a demo".into()) });
        assert_eq!(a[1].text(), "Tests, Changelog, and a demo");
        // Free text alone answers a question.
        let a = collect_answers(&qs, &[vec![false, false], vec![false, true, false]], &["my own way".into(), String::new()]).unwrap();
        assert_eq!(a[0].text(), "my own way");
    }

    #[test]
    fn an_unanswered_question_is_named() {
        let qs = vec![q("Approach", &["Minimal", "Refactor"], false), q("Extras", &["Tests"], true)];
        let err = collect_answers(&qs, &[vec![true, false], vec![false]], &[String::new(), "   ".into()]).unwrap_err();
        assert_eq!(err.0, 1);
        assert!(err.1.contains("\"Extras\""), "{}", err.1);
    }
}
