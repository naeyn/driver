//! "Start session" dialog: backend, preset, model, optional extra prompt. Also the "New session"
//! dialog (reverse mode): a required prompt and no card; the agent writes cards for what it does.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, IndexPath, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{InputEvent, Textarea, TextareaState},
    radio::{Radio, RadioGroup},
    select::{Select, SelectState},
    v_flex, WindowExt as _,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::core::*;
use crate::store::Store;

/// Models offered in the picker. "Default" defers to the project setting / backend default.
pub const MODELS: [&str; 5] = ["default", "fable", "opus", "sonnet", "haiku"];

/// Advisor models offered in the picker (Claude Code's `--advisor`): the agent consults the
/// advisor at key moments. "off" runs without one. Claude Code rejects an advisor that is not
/// stronger than the session's model.
pub const ADVISOR_MODELS: [&str; 4] = ["off", "fable", "opus", "sonnet"];

/// Labels of the advisor picker.
pub fn advisor_options() -> Vec<SharedString> {
    ADVISOR_MODELS.iter().map(|m| if *m == "off" { "No advisor".into() } else { format!("Advisor: {m}").into() }).collect()
}

/// The advisor model at picker row `ix` (row 0: none).
pub fn advisor_at(ix: usize) -> Option<String> {
    ADVISOR_MODELS.get(ix).filter(|m| **m != "off").map(|m| m.to_string())
}

/// The advisor picker row of `advisor` (`None`: none).
pub fn advisor_index(advisor: Option<&str>) -> usize {
    advisor.and_then(|a| ADVISOR_MODELS.iter().position(|x| *x == a)).unwrap_or(0)
}

/// Labels of the effort picker: "Default" (no `--effort`, the backend decides) and the levels.
pub fn effort_options() -> Vec<SharedString> {
    std::iter::once(SharedString::from("Default")).chain(Effort::ALL.iter().map(|e| SharedString::from(e.as_str()))).collect()
}

/// The effort at picker row `ix` (row 0: the default).
pub fn effort_at(ix: usize) -> Option<Effort> {
    ix.checked_sub(1).and_then(|i| Effort::ALL.get(i).copied())
}

/// The picker row of `effort`.
pub fn effort_index(effort: Option<Effort>) -> usize {
    effort.and_then(|e| Effort::ALL.iter().position(|x| *x == e)).map_or(0, |i| i + 1)
}

/// The model picker row of `model` (a chosen alias; `None`: the default).
pub fn model_index(model: Option<&str>) -> usize {
    model.and_then(|m| MODELS.iter().position(|x| *x == m)).unwrap_or(0)
}

/// The model labels of the picker.
pub fn model_options() -> Vec<SharedString> {
    MODELS.iter().map(|m| if *m == "default" { "Default".into() } else { (*m).into() }).collect()
}

/// "This card asks for …" under the pickers, when the card names a model or effort.
fn card_run_note(card: &Card) -> Option<String> {
    let parts: Vec<String> = card.model.iter().map(|m| format!("model {m}")).chain(card.effort.map(|e| format!("effort {}", e.as_str()))).collect();
    (!parts.is_empty()).then(|| format!("This card asks for {}; \"Default\" keeps that.", parts.join(" and ")))
}

type Started = Rc<dyn Fn(SessionId, &mut App)>;

pub struct StartSessionForm {
    store: Entity<Store>,
    card: Option<Card>,
    backend: Entity<SelectState<Vec<SharedString>>>,
    model: Entity<SelectState<Vec<SharedString>>>,
    /// Reasoning effort; starts at the project's default effort.
    effort: Entity<SelectState<Vec<SharedString>>>,
    /// Advisor tool model; starts at the project's default.
    advisor: Entity<SelectState<Vec<SharedString>>>,
    preset: Preset,
    prompt: Entity<TextareaState>,
    starting: bool,
    on_started: Started,
    /// The selected backend cannot run (e.g. `claude` is not installed), with what to do.
    backend_problem: Option<String>,
    /// "New session" (reverse mode): the prompt is the task, and the session creates its cards.
    reverse: bool,
    /// Let Claude Code's classifier decide instead of asking (Pair / Implementer only); starts
    /// at the project setting.
    classifier: bool,
    /// Set the card's acceptance notes as the agent's goal (`/goal`); offered when the card
    /// has some.
    goal: bool,
    /// Enter in the prompt (reverse mode) or the dialog's own OK; the dialog closes on success.
    _subs: Vec<Subscription>,
}

impl StartSessionForm {
    fn new(store: Entity<Store>, card: Option<Card>, on_started: Started, reverse: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = store.read(cx).project.as_ref().map(|p| p.settings.clone());
        let preset = settings.as_ref().map_or(Preset::Implementer, |s| s.default_preset);
        let classifier = settings.as_ref().is_some_and(|s| s.permission_classifier);
        // A card's own model and effort come first. A model the picker does not list stays on
        // "Default", which lets the core apply the card's.
        let card_model = card.as_ref().and_then(|c| c.model.clone());
        let model_ix = match card_model.as_deref() {
            Some(m) => MODELS.iter().position(|x| *x == m).unwrap_or(0),
            None => settings.as_ref().and_then(|s| MODELS.iter().position(|m| *m == s.default_model)).unwrap_or(0),
        };
        let backends: Vec<SharedString> = Backend::ALL.iter().map(|b| b.label().into()).collect();
        let backend_ix = settings.as_ref().and_then(|s| Backend::ALL.iter().position(|b| *b == s.default_backend)).unwrap_or(0);
        let backend = cx.new(|cx| SelectState::new(backends, Some(IndexPath::new(backend_ix)), window, cx));
        let model = cx.new(|cx| SelectState::new(model_options(), Some(IndexPath::new(model_ix)), window, cx));
        let effort_ix = effort_index(card.as_ref().and_then(|c| c.effort).or_else(|| settings.as_ref().and_then(|s| s.default_effort)));
        let effort = cx.new(|cx| SelectState::new(effort_options(), Some(IndexPath::new(effort_ix)), window, cx));
        let advisor_ix = advisor_index(settings.as_ref().and_then(|s| s.default_advisor_model.as_deref()));
        let advisor = cx.new(|cx| SelectState::new(advisor_options(), Some(IndexPath::new(advisor_ix)), window, cx));
        let prompt = cx.new(|cx| {
            let t = TextareaState::new(window, cx).soft_wrap(true);
            if reverse {
                t.placeholder("What should the agent do? It writes cards for the work as it goes. Enter starts, Shift+Enter adds a line.")
                    .rows(6)
                    .submit_on_enter(true)
            } else {
                t.placeholder("Optional: anything to add to the card for this run").rows(4)
            }
        });
        let mut subs = Vec::new();
        if reverse {
            subs.push(cx.subscribe_in(&prompt, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { shift: false, .. } = ev {
                    if this.submit(window, cx) {
                        window.close_dialog(cx);
                    }
                }
            }));
        }
        // Ask the core whether the backend can run at all, so a missing `claude` is explained
        // here instead of failing the start.
        let probe = store.read(cx).core().backends();
        cx.spawn(async move |this, cx| {
            if let Ok(list) = probe.await {
                let problem = list.iter().find(|b| b.backend == Backend::ClaudeCode).and_then(|b| b.problem());
                this.update(cx, |this, cx| {
                    this.backend_problem = problem;
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
        let backend_problem = store.read(cx).backend_problem.clone();
        Self { store, card, backend, model, effort, advisor, preset, prompt, starting: false, on_started, backend_problem, reverse, classifier, goal: false, _subs: subs }
    }

    /// "New session" (reverse mode): the prompt is required; the session creates its own cards.
    pub fn open_new<V: 'static>(
        store: Entity<Store>,
        prompt: Option<String>,
        on_started: impl Fn(SessionId, &mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<V>,
    ) {
        let form = cx.new(|cx| StartSessionForm::new(store, None, Rc::new(on_started), true, window, cx));
        if let Some(text) = prompt {
            form.update(cx, |f, cx| f.prompt.update(cx, |p, cx| p.set_value(text, window, cx)));
        }
        Self::show(form, "New session", window, cx);
    }

    pub fn open<V: 'static>(
        store: Entity<Store>,
        card: Option<Card>,
        on_started: impl Fn(SessionId, &mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<V>,
    ) {
        let form = cx.new(|cx| StartSessionForm::new(store, card, Rc::new(on_started), false, window, cx));
        Self::show(form, "Start session", window, cx);
    }

    fn show<V: 'static>(form: Entity<Self>, title: &'static str, window: &mut Window, cx: &mut Context<V>) {
        let first = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if first.replace(false) {
                let h = form.read(cx).prompt.focus_handle(cx);
                h.focus(window, cx);
            }
            let ok = form.clone();
            let starting = form.read(cx).starting;
            dialog
                .title(title)
                .w(px(560.))
                .child(form.clone())
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().child(Button::new("cancel").label("Cancel").outline()))
                        .child(DialogAction::new().child(
                            Button::new("start").primary().icon(gpui_kit::component::IconName::Play).label("Start").loading(starting),
                        )),
                )
                .on_ok(move |_, window, cx| ok.update(cx, |f, cx| f.submit(window, cx)))
        });
    }

    fn submit(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.starting {
            return false;
        }
        if self.reverse && self.prompt.read(cx).value().trim().is_empty() {
            self.store.update(cx, |s, cx| s.notice(NoticeLevel::Warning, "Say what the session should do first.", cx));
            return false;
        }
        let backend = self
            .backend
            .read(cx)
            .selected_index(cx)
            .and_then(|i| Backend::ALL.get(i.row).copied())
            .unwrap_or(Backend::ClaudeCode);
        let model = self.model.read(cx).selected_index(cx).map_or(0, |i| i.row);
        let effort = effort_at(self.effort.read(cx).selected_index(cx).map_or(0, |i| i.row));
        let advisor_model = advisor_at(self.advisor.read(cx).selected_index(cx).map_or(0, |i| i.row));
        let extra = self.prompt.read(cx).value().trim().to_string();
        let req = StartSession {
            card_id: self.card.as_ref().map(|c| c.id.clone()),
            backend,
            preset: self.preset,
            model: MODELS.get(model).unwrap_or(&"default").to_string(),
            effort,
            advisor_model,
            extra_prompt: (!extra.is_empty()).then_some(extra),
            create_cards: self.reverse,
            permission_classifier: classifier_preset(self.preset).then_some(self.classifier),
            goal: self.goal_text().filter(|_| self.goal),
            orchestrate: false,
        };
        // Enter can reach both the prompt's submit and the dialog's OK in one key press: start once.
        self.starting = true;
        let fut = self.store.read(cx).core().start_session(req);
        let on_started = self.on_started.clone();
        // Not bound to this form: the dialog closes (and drops the form) at once, and a start that
        // takes a few seconds must still land in the new session's view.
        let store = self.store.downgrade();
        let app: &mut App = cx;
        app.spawn(async move |cx| match fut.await {
            Ok(id) => cx.update(|cx| on_started(id, cx)),
            Err(e) => {
                store.update(cx, |s, cx| s.report("Starting the session", &e, cx)).ok();
            }
        })
        .detach();
        true
    }
}

impl StartSessionForm {
    /// The card's acceptance notes, the goal the form offers.
    fn goal_text(&self) -> Option<String> {
        self.card.as_ref().map(|c| c.acceptance_md.trim().to_string()).filter(|a| !a.is_empty())
    }
}

impl Render for StartSessionForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let target = match &self.card {
            Some(c) => h_flex()
                .gap_2()
                .px_3()
                .py_2()
                .rounded(theme.radius)
                .bg(theme.muted)
                .text_sm()
                .child(div().text_xs().font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).child(c.id.clone()))
                .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(c.title.clone())),
            None if self.reverse => h_flex()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(div().flex_1().min_w_0().whitespace_normal().child("No card yet. Cards the agent writes for this work show up on the board, marked as agent-written and linked to this session.")),
            None => h_flex().text_sm().text_color(theme.muted_foreground).child("No card: a free-form session."),
        };
        let presets = RadioGroup::vertical("preset")
            .children(Preset::ALL.iter().map(|p| {
                Radio::new(SharedString::from(format!("preset-{}", p.label()))).label(p.label())
            }))
            .selected_index(Preset::ALL.iter().position(|p| *p == self.preset))
            .on_change(cx.listener(|this, ix: &usize, _, cx| {
                if let Some(p) = Preset::ALL.get(*ix) {
                    this.preset = *p;
                    cx.notify();
                }
            }));
        v_flex()
            .gap_4()
            .px_1()
            .children(self.backend_problem.clone().map(|p| {
                v_flex()
                    .gap_1()
                    .p_3()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().danger.opacity(0.6))
                    .bg(cx.theme().danger.opacity(0.07))
                    .text_sm()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Claude Code cannot run sessions yet"))
                    .child(div().text_color(cx.theme().muted_foreground).child(p))
            }))
            .when(self.reverse, |d| d.child(v_flex().gap_1p5().child(section_label("Prompt", cx)).child(tab_leaves(div()).child(Textarea::new(&self.prompt).h(px(140.))))))
            .child(target)
            .child(
                h_flex()
                    .gap_4()
                    .items_start()
                    .child(v_flex().flex_1().gap_1p5().child(section_label("Backend", cx)).child(Select::new(&self.backend).small()))
                    .child(v_flex().flex_1().gap_1p5().child(section_label("Model", cx)).child(Select::new(&self.model).small()))
                    .child(v_flex().flex_1().gap_1p5().child(section_label("Effort", cx)).child(Select::new(&self.effort).small()))
                    .child(v_flex().flex_1().gap_1p5().child(section_label("Advisor", cx)).child(Select::new(&self.advisor).small())),
            )
            .children(self.card.as_ref().and_then(card_run_note).map(|n| div().text_xs().text_color(cx.theme().muted_foreground).child(n)))
            .child(
                v_flex().gap_1p5().child(section_label("Preset", cx)).child(
                    h_flex()
                        .w_full()
                        .gap_4()
                        .items_start()
                        .child(div().w(px(150.)).flex_none().child(presets))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px_3()
                                .py_2()
                                .rounded(cx.theme().radius)
                                .border_1()
                                .border_color(cx.theme().border)
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(div().text_color(cx.theme().foreground).font_weight(FontWeight::MEDIUM).child(self.preset.label()))
                                .child(self.preset.blurb()),
                        ),
                ),
            )
            .when(classifier_preset(self.preset), |d| {
                d.child(
                    v_flex()
                        .gap_1()
                        .child(
                            Checkbox::new("start-classifier")
                                .checked(self.classifier)
                                .label("Let Claude Code's classifier decide instead of asking")
                                .on_click(cx.listener(|this, on: &bool, _, cx| {
                                    this.classifier = *on;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .pl_6()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("Deny rules still apply and review is unchanged; edits still follow the working agreement."),
                        ),
                )
            })
            .when(self.goal_text().is_some(), |d| {
                d.child(
                    v_flex()
                        .gap_1()
                        .child(
                            Checkbox::new("start-goal")
                                .checked(self.goal)
                                .label("Keep working until the acceptance notes are met (/goal)")
                                .on_click(cx.listener(|this, on: &bool, _, cx| {
                                    this.goal = *on;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .pl_6()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("Sent after the first turn. Claude Code then keeps the notes as its goal and goes on until they hold, which can take extra turns."),
                        ),
                )
            })
            .when(!self.reverse, |d| d.child(v_flex().gap_1p5().child(section_label("Extra prompt", cx)).child(tab_leaves(div()).child(Textarea::new(&self.prompt).h(px(96.))))))

    }
}

/// Presets that can let Claude Code's classifier decide (the core ignores the option for others).
fn classifier_preset(p: Preset) -> bool {
    matches!(p, Preset::Pair | Preset::Implementer)
}

#[cfg(test)]
mod tests {
    use super::{advisor_at, advisor_index, advisor_options, effort_at, effort_index, effort_options, model_index, model_options, ADVISOR_MODELS, MODELS};
    use crate::core::Effort;

    #[test]
    fn effort_rows_round_trip() {
        assert_eq!(effort_options().len(), Effort::ALL.len() + 1);
        assert_eq!(effort_at(0), None);
        assert_eq!(effort_index(None), 0);
        for e in Effort::ALL {
            assert_eq!(effort_at(effort_index(Some(e))), Some(e));
            assert_eq!(effort_options()[effort_index(Some(e))].as_ref(), e.as_str());
        }
        assert_eq!(effort_at(99), None);
    }

    #[test]
    fn model_rows_follow_the_aliases() {
        assert_eq!(model_options().len(), MODELS.len());
        assert_eq!(model_index(None), 0);
        assert_eq!(model_index(Some("haiku")), MODELS.iter().position(|m| *m == "haiku").unwrap());
        assert_eq!(model_index(Some("unknown")), 0);
        assert!(MODELS.contains(&"fable"));
    }

    #[test]
    fn advisor_rows_round_trip() {
        assert_eq!(advisor_options().len(), ADVISOR_MODELS.len());
        assert_eq!(advisor_at(0), None);
        assert_eq!(advisor_index(None), 0);
        for m in ["fable", "opus", "sonnet"] {
            assert_eq!(advisor_at(advisor_index(Some(m))).as_deref(), Some(m));
        }
        assert_eq!(advisor_index(Some("unknown")), 0);
        assert_eq!(advisor_at(99), None);
    }
}
