//! Model, effort and advisor pickers for a running conversation (session header, quick chat).
//!
//! Bound to a session, a choice goes to the core at once (`session.set_options`): it applies
//! from the next turn, and an idle backend restarts through its resume. Unbound (a quick chat
//! before its first message), the pickers only hold the choice for the first `quick.send`.

use gpui_kit::component::{
    IndexPath, Sizable as _,
    select::{Select, SelectEvent, SelectState},
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::start_session::{advisor_at, advisor_index, advisor_options, effort_at, effort_index, effort_options, model_index, model_options, MODELS};
use crate::core::*;
use crate::store::{self, Store};

type Picker = Entity<SelectState<Vec<SharedString>>>;

pub struct RunOptions {
    store: Entity<Store>,
    model: Picker,
    effort: Picker,
    advisor: Picker,
    /// The session the pickers change; `None`: they only hold the choice.
    session: Option<SessionId>,
    /// What the pickers last showed for the session, so changes made elsewhere (another client,
    /// `quick.send` with options) are followed without undoing a choice in flight.
    shown: (Option<String>, Option<Effort>, Option<String>),
    _subs: Vec<Subscription>,
}

impl RunOptions {
    pub fn new(store: Entity<Store>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = store.read(cx).project.as_ref().map(|p| p.settings.clone());
        let model_choice = settings.as_ref().map(|s| s.default_model.clone()).filter(|m| !m.is_empty() && m != "default");
        let effort_choice = settings.as_ref().and_then(|s| s.default_effort);
        let advisor_choice = settings.as_ref().and_then(|s| s.default_advisor_model.clone());
        let model = cx.new(|cx| SelectState::new(model_options(), Some(IndexPath::new(model_index(model_choice.as_deref()))), window, cx));
        let effort = cx.new(|cx| SelectState::new(effort_options(), Some(IndexPath::new(effort_index(effort_choice))), window, cx));
        let advisor = cx.new(|cx| SelectState::new(advisor_options(), Some(IndexPath::new(advisor_index(advisor_choice.as_deref()))), window, cx));
        let subs = vec![
            cx.subscribe(&model, |this, _, ev: &SelectEvent<Vec<SharedString>>, cx| {
                if let SelectEvent::Confirm(Some(_)) = ev {
                    let m = this.model_choice(cx);
                    this.apply(Some(m), None, None, cx);
                }
            }),
            cx.subscribe(&effort, |this, _, ev: &SelectEvent<Vec<SharedString>>, cx| {
                if let SelectEvent::Confirm(Some(_)) = ev {
                    let e = this.effort_choice(cx);
                    this.apply(None, Some(e), None, cx);
                }
            }),
            cx.subscribe(&advisor, |this, _, ev: &SelectEvent<Vec<SharedString>>, cx| {
                if let SelectEvent::Confirm(Some(_)) = ev {
                    let a = this.advisor_choice(cx);
                    this.apply(None, None, Some(a), cx);
                }
            }),
        ];
        Self { store, model, effort, advisor, session: None, shown: (model_choice, effort_choice, advisor_choice), _subs: subs }
    }

    /// Follows `session` (its current model and effort); `None` keeps the current choice.
    pub fn bind(&mut self, session: Option<&Session>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = session else {
            self.session = None;
            return;
        };
        let now = (s.model_choice.clone(), s.effort, s.advisor_model.clone());
        if self.session.as_deref() != Some(s.id.as_str()) || self.shown != now {
            self.session = Some(s.id.clone());
            let m = model_index(now.0.as_deref());
            let e = effort_index(now.1);
            let a = advisor_index(now.2.as_deref());
            self.model.update(cx, |p, cx| p.set_selected_index(Some(IndexPath::new(m)), window, cx));
            self.effort.update(cx, |p, cx| p.set_selected_index(Some(IndexPath::new(e)), window, cx));
            self.advisor.update(cx, |p, cx| p.set_selected_index(Some(IndexPath::new(a)), window, cx));
            self.shown = now;
        }
    }

    /// The chosen model alias (`None`: the backend's default).
    pub fn model_choice(&self, cx: &App) -> Option<String> {
        let row = self.model.read(cx).selected_index(cx).map_or(0, |i| i.row);
        MODELS.get(row).filter(|m| **m != "default").map(|m| m.to_string())
    }

    /// The chosen effort (`None`: the backend's default).
    pub fn effort_choice(&self, cx: &App) -> Option<Effort> {
        effort_at(self.effort.read(cx).selected_index(cx).map_or(0, |i| i.row))
    }

    /// The chosen advisor model (`None`: no advisor).
    pub fn advisor_choice(&self, cx: &App) -> Option<String> {
        advisor_at(self.advisor.read(cx).selected_index(cx).map_or(0, |i| i.row))
    }

    fn apply(&mut self, model: Option<Option<String>>, effort: Option<Option<Effort>>, advisor: Option<Option<String>>, cx: &mut Context<Self>) {
        let Some(id) = self.session.clone() else { return };
        if let Some(m) = &model {
            self.shown.0 = m.clone();
        }
        if let Some(e) = effort {
            self.shown.1 = e;
        }
        if let Some(a) = &advisor {
            self.shown.2 = a.clone();
        }
        let fut = self.store.read(cx).core().set_session_options(id, model, effort, advisor);
        store::fire(&self.store, cx, "Changing the model, effort or advisor", fut);
    }
}

impl Render for RunOptions {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_none()
            .gap_1p5()
            .items_center()
            .child(div().w(px(104.)).child(Select::new(&self.model).xsmall()))
            .child(div().w(px(96.)).child(Select::new(&self.effort).xsmall()))
            .child(div().w(px(124.)).child(Select::new(&self.advisor).xsmall()))
    }
}
