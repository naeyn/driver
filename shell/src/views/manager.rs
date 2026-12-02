//! The project manager: an advisor session in the checkout that starts sessions on ready cards,
//! watches them and reports. This view shows its reports (newest first, live), its state with
//! Start / Stop / Open, and edits its instructions (`.driver/manager.md`). The board's header
//! carries a small control for it ([`manager_control`]).

use std::collections::HashSet;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    h_flex,
    input::{InputEvent, Textarea, TextareaState},
    text::TextView,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::assets::X;
use crate::core::*;
use crate::model::manager::{self as model, ago, now_ms};
use crate::store::{self, Store};

/// What the empty instructions editor says to write.
const PLACEHOLDER: &str = "Tell the project manager how to run this project. For example:\n\n\
- Which cards to prefer: \"cards in the current plan first\", \"small fixes before features\".\n\
- When to report: \"when a changeset is ready for review\", \"when a session fails twice\".\n\
- What never to touch: \"never start cards that change the database schema\".\n\n\
Saved as .driver/manager.md; it reads the file at its next turn.";

/// Starts the project's manager with the project's settings.
pub fn start_manager<V: 'static>(store: &Entity<Store>, cx: &mut Context<V>) {
    let fut = store.read(cx).core().manager_start(None);
    store::fire(store, cx, "Starting the project manager", fut);
}

/// Asks, then stops the manager `session`. The sessions it started keep running.
pub fn confirm_stop_manager(store: Entity<Store>, session: SessionId, window: &mut Window, cx: &mut App) {
    window.open_alert_dialog(cx, move |alert, _, _| {
        let (store, session) = (store.clone(), session.clone());
        alert
            .title("Stop the project manager?")
            .description("The project manager stops. The sessions it started keep running, and their work still comes to you for review. Nothing in your checkout is changed.")
            .ok_text("Stop")
            .ok_variant(ButtonVariant::Danger)
            .show_cancel(true)
            .centered()
            .on_ok(move |_, _, cx| {
                let fut = store.read(cx).core().stop_session(session.clone(), None);
                let store2 = store.clone();
                cx.spawn(async move |cx| {
                    if let Err(e) = fut.await {
                        store2.update(cx, |s, cx| s.report("Stopping the project manager", &e, cx));
                    }
                })
                .detach();
                true
            })
    });
}

/// The board header's control: "Start manager" while none runs; else a pill with its state and
/// dispatch mode, Open, Stop and a link to its reports.
pub fn manager_control<V: EventEmitter<Nav> + 'static>(store: &Entity<Store>, cx: &mut Context<V>) -> AnyElement {
    let s = store.read(cx);
    let Some(project) = s.project.as_ref() else { return div().into_any_element() };
    let dispatch = project.settings.manager.dispatch;
    let latest_needs_you = s.manager_reports.first().is_some_and(|r| r.needs_user);
    let Some(m) = model::manager(&s.sessions).map(|m| (m.id.clone(), m.state)) else {
        let store = store.clone();
        return Button::new("manager-start")
            .small()
            .outline()
            .icon(X::Briefcase)
            .label("Start manager")
            .tooltip(format!("A project manager session starts sessions on ready cards, watches them and reports ({})", model::dispatch_short(dispatch)))
            .on_click(cx.listener(move |_, _, _, cx| start_manager(&store, cx)))
            .into_any_element();
    };
    let (id, state) = m;
    let label = format!("Manager · {} · {}", state.label().to_lowercase(), model::dispatch_short(dispatch));
    let stop = {
        let (store, id) = (store.clone(), id.clone());
        move |_: &ClickEvent, window: &mut Window, cx: &mut App| confirm_stop_manager(store.clone(), id.clone(), window, cx)
    };
    h_flex()
        .gap_1()
        .child(pill(label, state_color(state, cx), cx))
        .child(
            Button::new("manager-open")
                .ghost()
                .xsmall()
                .icon(X::SquareArrowOutUpRight)
                .tooltip("Open the project manager's session")
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(Nav::Go(Route::Session(id.clone()))))),
        )
        .child(Button::new("manager-stop").ghost().xsmall().icon(X::CircleStop).tooltip("Stop the project manager").on_click(stop))
        .child(
            Button::new("manager-reports")
                .ghost()
                .xsmall()
                .icon(if latest_needs_you { X::TriangleAlert } else { X::Briefcase })
                .label(if latest_needs_you { "Needs you" } else { "Reports" })
                .tooltip("The project manager's reports and instructions")
                .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Manager)))),
        )
        .into_any_element()
}

pub struct ManagerView {
    store: Entity<Store>,
    window: AnyWindowHandle,
    editor: Entity<TextareaState>,
    /// The instructions as last loaded or saved; `None` until the first load.
    saved: Option<String>,
    path: String,
    saving: bool,
    /// Reports the user opened or closed (by seq). A report that needs the user starts open,
    /// the others closed.
    toggled: HashSet<i64>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for ManagerView {}

impl Focusable for ManagerView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ManagerView {
    pub fn new(store: Entity<Store>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(|cx| TextareaState::new(window, cx).placeholder(PLACEHOLDER).soft_wrap(true).rows(14));
        let subs = vec![
            cx.observe(&store, |_, _, cx| cx.notify()),
            cx.subscribe(&editor, |_, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
        ];
        Self {
            store,
            window: window.window_handle(),
            editor,
            saved: None,
            path: String::new(),
            saving: false,
            toggled: HashSet::new(),
            focus: cx.focus_handle(),
            _subs: subs,
        }
    }

    /// The view is shown: load the instructions (an edit in progress is kept).
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.store.read(cx).project.is_none() {
            return;
        }
        self.store.update(cx, |s, cx| s.refresh_manager_reports(cx));
        let fut = self.store.read(cx).core().manager_get();
        store::call(&self.store, cx, "Loading the manager's instructions", fut, |this: &mut Self, info, cx| {
            let keep = this.dirty(cx);
            this.loaded(info, keep, cx);
        });
    }

    fn text(&self, cx: &App) -> String {
        self.editor.read(cx).value().to_string()
    }

    /// The editor holds changes that are not saved.
    fn dirty(&self, cx: &App) -> bool {
        self.saved.as_ref().is_some_and(|s| *s != self.text(cx))
    }

    fn loaded(&mut self, info: ManagerInfo, keep_edit: bool, cx: &mut Context<Self>) {
        self.path = info.path;
        if !keep_edit {
            self.set_text(info.instructions.clone(), cx);
        }
        self.saved = Some(info.instructions);
        cx.notify();
    }

    fn set_text(&mut self, text: String, cx: &mut Context<Self>) {
        let editor = self.editor.clone();
        self.window.update(cx, |_, window, cx| editor.update(cx, |e, cx| e.set_value(text, window, cx))).ok();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if self.saving || !self.dirty(cx) {
            return;
        }
        self.saving = true;
        cx.notify();
        let sent = self.text(cx);
        let fut = self.store.read(cx).core().manager_save(sent.clone());
        store::call_or(
            &self.store,
            cx,
            "Saving the manager's instructions",
            fut,
            move |this: &mut Self, info, cx| {
                this.saving = false;
                // What the core kept replaces the text, unless it was edited while saving.
                let keep = this.text(cx) != sent;
                this.loaded(info, keep, cx);
            },
            |this: &mut Self, _, cx| {
                this.saving = false;
                cx.notify();
            },
        );
    }

    fn revert(&mut self, cx: &mut Context<Self>) {
        if let Some(saved) = self.saved.clone() {
            self.set_text(saved, cx);
            cx.notify();
        }
    }

    fn toggle(&mut self, seq: i64, cx: &mut Context<Self>) {
        if !self.toggled.remove(&seq) {
            self.toggled.insert(seq);
        }
        cx.notify();
    }

    // ---- state ---------------------------------------------------------------------------------

    fn render_state(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let store = self.store.read(cx);
        let settings = store.project.as_ref().map(|p| p.settings.manager.clone()).unwrap_or_default();
        let running = model::manager(&store.sessions).cloned();
        let mut facts = vec![
            ("Starting sessions", model::dispatch_label(settings.dispatch).to_string()),
            ("At once", plural(settings.parallel as usize, "session", "sessions")),
            ("Usage budget", if settings.budget_percent == 0 { "no check".into() } else { format!("starts nothing above {}% of a plan limit", settings.budget_percent) }),
        ];
        if settings.check_every_minutes > 0 {
            facts.push(("Looks again", format!("every {} min while idle", settings.check_every_minutes)));
        }
        let settings_link = Button::new("manager-settings")
            .xsmall()
            .ghost()
            .icon(IconName::Settings)
            .label("Change in Settings")
            .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Settings))));
        let mut body = detail_box(cx);
        match &running {
            Some(s) => {
                let (id, id2) = (s.id.clone(), s.id.clone());
                let store = self.store.clone();
                body = body
                    .child(
                        h_flex()
                            .gap_2()
                            .child(state_pill(s.state, cx))
                            .child(div().flex_1().min_w_0().truncate().text_xs().text_color(theme.muted_foreground).child(format!(
                                "{} · {} · started {} · ${:.2}",
                                s.id,
                                short_model(&s.model),
                                s.started,
                                s.usage.cost_usd
                            ))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("manager-view-open")
                                    .small()
                                    .outline()
                                    .icon(X::SquareArrowOutUpRight)
                                    .label("Open session")
                                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(Nav::Go(Route::Session(id.clone()))))),
                            )
                            .child(
                                Button::new("manager-view-stop")
                                    .small()
                                    .outline()
                                    .icon(X::CircleStop)
                                    .label("Stop")
                                    .on_click(move |_, window, cx| confirm_stop_manager(store.clone(), id2.clone(), window, cx)),
                            ),
                    );
            }
            None => {
                body = body
                    .child(div().text_sm().text_color(theme.muted_foreground).child(
                        "Not running. Once started it starts sessions on ready cards (as Settings allow), follows them and reports here. Its permission requests and questions come to you.",
                    ))
                    .child(h_flex().child(
                        Button::new("manager-view-start")
                            .small()
                            .primary()
                            .icon(X::CirclePlay)
                            .label("Start manager")
                            .on_click(cx.listener(|this, _, _, cx| start_manager(&this.store.clone(), cx))),
                    ));
            }
        }
        for (label, value) in facts {
            body = body.child(setting(label, value, cx));
        }
        detail_section("MANAGER", None, cx).child(body.child(h_flex().child(settings_link)))
    }

    // ---- instructions --------------------------------------------------------------------------

    fn render_instructions(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let dirty = self.dirty(cx);
        let note = match (&self.saved, dirty) {
            (None, _) => "loading…".to_string(),
            (Some(_), true) => "unsaved changes".to_string(),
            (Some(s), false) if s.trim().is_empty() => "no file yet".to_string(),
            (Some(_), false) => "saved".to_string(),
        };
        let path = if self.path.is_empty() { MANAGER_INSTRUCTIONS_FILE.to_string() } else { self.path.clone() };
        detail_section("INSTRUCTIONS", Some(note), cx)
            .child(div().text_xs().text_color(theme.muted_foreground).child(format!("{path}. What to prefer, when to report, what never to touch. Empty deletes the file.")))
            .child(Textarea::new(&self.editor).h(px(300.)))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("manager-save")
                            .small()
                            .primary()
                            .icon(X::Save)
                            .label("Save")
                            .loading(self.saving)
                            .disabled(!dirty)
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    )
                    .child(
                        Button::new("manager-revert")
                            .small()
                            .outline()
                            .icon(X::RotateCcw)
                            .label("Revert")
                            .disabled(!dirty || self.saving)
                            .on_click(cx.listener(|this, _, _, cx| this.revert(cx))),
                    ),
            )
    }

    // ---- reports -------------------------------------------------------------------------------

    fn render_report(&self, r: &ManagerReport, now: i64, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let seq = r.seq;
        let open = self.toggled.contains(&seq) != r.needs_user;
        let has_details = !r.details.trim().is_empty();
        let head = h_flex()
            .id(("manager-report", seq as usize))
            .gap_2()
            .items_start()
            .when(has_details, |d| d.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| this.toggle(seq, cx))))
            .child(div().pt_0p5().child(if has_details {
                Icon::new(if open { X::ChevronDown } else { X::ChevronRight }).xsmall().text_color(theme.muted_foreground)
            } else {
                Icon::new(X::Minus).xsmall().text_color(theme.muted_foreground)
            }))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).whitespace_normal().child(r.summary.clone()))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(ago(now, r.at_ms))),
            )
            .children(r.needs_user.then(|| pill("Needs you", warn_text(cx), cx)));
        let mut row = v_flex()
            .gap_2()
            .px_3()
            .py_2p5()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(if r.needs_user { warn_text(cx).opacity(0.5) } else { theme.border })
            .when(r.needs_user, |d| d.bg(warn_text(cx).opacity(0.06)))
            .child(head);
        if open && has_details {
            row = row.child(div().pl_6().text_sm().child(TextView::markdown(SharedString::from(format!("manager-report-{seq}")), r.details.clone()).selectable(true)));
        }
        row.into_any_element()
    }

    fn render_reports(&self, cx: &mut Context<Self>) -> Div {
        let reports = self.store.read(cx).manager_reports.clone();
        let now = now_ms();
        let waiting = model::needs_user(&reports);
        let note = match (reports.len(), waiting) {
            (0, _) => None,
            (n, 0) => Some(plural(n, "report", "reports")),
            (n, w) => Some(format!("{} · {w} asked for you", plural(n, "report", "reports"))),
        };
        let mut section = detail_section("REPORTS", note, cx);
        if reports.is_empty() {
            return section.child(div().text_sm().text_color(cx.theme().muted_foreground).child(
                "No reports yet. The project manager reports when it starts sessions, when work is ready for review and when something needs you.",
            ));
        }
        for r in &reports {
            section = section.child(self.render_report(r, now, cx));
        }
        section
    }
}

impl Render for ManagerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (subtitle, has_project) = {
            let s = self.store.read(cx);
            let sub = match model::manager(&s.sessions) {
                Some(m) => format!("{} · {}", m.state.label(), s.project.as_ref().map_or("", |p| model::dispatch_short(p.settings.manager.dispatch))),
                None => "not running".into(),
            };
            (sub, s.project.is_some())
        };
        let header = page_header("Project manager", Some(subtitle.into()), cx);
        if !has_project {
            return v_flex()
                .id("manager")
                .track_focus(&self.focus)
                .size_full()
                .child(header)
                .child(empty_state(X::Briefcase, "No project open", "The project manager belongs to a project. Open one first.", cx));
        }
        let reports = self.render_reports(cx);
        let side = v_flex().gap_6().child(self.render_state(cx)).child(self.render_instructions(cx));
        v_flex().id("manager").track_focus(&self.focus).size_full().child(header).child(
            h_flex()
                .flex_1()
                .min_h_0()
                .child(div().id("manager-reports-pane").flex_1().min_w_0().h_full().overflow_y_scroll().child(div().max_w(px(760.)).px_6().py_5().child(reports)))
                .child(
                    div()
                        .id("manager-side")
                        .w(px(440.))
                        .flex_none()
                        .h_full()
                        .overflow_y_scroll()
                        .border_l_1()
                        .border_color(cx.theme().border)
                        .child(div().px_5().py_5().child(side)),
                ),
        )
    }
}

/// A setting's label and value in the state box (both in the text font: the values are words).
fn setting(label: &'static str, value: String, cx: &App) -> Div {
    h_flex()
        .gap_3()
        .items_start()
        .text_sm()
        .child(div().w(px(130.)).flex_none().text_color(cx.theme().muted_foreground).child(label))
        .child(div().flex_1().min_w_0().child(value))
}
