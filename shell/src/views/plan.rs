//! A card's plan: the cards that are steps of it, as a graph laid out left to right by what each
//! step waits on. Steps are added, linked (drag from a step's dot onto the step that should wait
//! on it; a refused arrow stays in red with the reason), unlinked (the × on the selected step's
//! arrows), moved (kept in the shell's UI state), edited in the side panel, started one at a time
//! or all unblocked at once, and deleted while no session was started on them.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, IndexPath, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    h_flex,
    input::{Input, InputState, Textarea, TextareaState},
    menu::{ContextMenuExt as _, PopupMenuItem},
    select::{Select, SelectState},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::*;
use gpui_kit::prelude::*;

use super::board::truncate_chars;
use super::card_editor::{CardEditor, OnCreated, card_effort_choices, card_model_choices};
use super::common::*;
use super::start_session::{StartSessionForm, effort_at, effort_index};
use crate::assets::X;
use crate::core::*;
use crate::model::board::{self as model, StepEdit};
use crate::store::{self, Store};
use crate::ui_state::UiPrefs;

/// Asks, then starts an orchestrator of `card`'s plan with the project's defaults (the card's model
/// and effort first): an advisor in the checkout that starts sessions on the steps as they
/// unblock and follows them. `started` runs on the calling view once the start is sent.
pub fn confirm_orchestrator<V: 'static>(
    weak: WeakEntity<V>,
    store: Entity<Store>,
    card: Card,
    started: impl Fn(&mut V, &mut Context<V>) + Clone + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(settings) = store.read(cx).project.as_ref().map(|p| p.settings.clone()) else { return };
    let parallel = settings.plan_parallel.unwrap_or(DEFAULT_PLAN_PARALLEL).max(1);
    window.open_alert_dialog(cx, move |alert, _, _| {
        let (weak, store, card, settings, started) = (weak.clone(), store.clone(), card.clone(), settings.clone(), started.clone());
        alert
            .title(format!("Orchestrate \"{}\"?", truncate_chars(&card.title, 48)))
            .description(format!(
                "An orchestrator session follows this card's plan: it starts a session on each step as the step unblocks \
                 (at most {parallel} at once, \"Steps at once\" in Settings), adds or changes steps when needed and tells \
                 you how far it got. It changes no files and never merges: the steps' permission requests and questions \
                 come to you, and their work waits for your review."
            ))
            .ok_text("Start")
            .show_cancel(true)
            .centered()
            .on_ok(move |_, _, cx| {
                let request = StartSession {
                    card_id: Some(card.id.clone()),
                    backend: settings.default_backend,
                    preset: Preset::Advisor,
                    model: "default".into(),
                    effort: None,
                    advisor_model: settings.default_advisor_model.clone(),
                    extra_prompt: None,
                    create_cards: false,
                    permission_classifier: None,
                    goal: None,
                    orchestrate: true,
                };
                let (store, started) = (store.clone(), started.clone());
                weak.update(cx, |v, cx| {
                    let fut = store.read(cx).core().start_session(request);
                    store::fire(&store, cx, "Starting the orchestrator", fut);
                    started(v, cx);
                })
                .ok();
                true
            })
    });
}

const NODE_W: f32 = 200.;
const NODE_H: f32 = 64.;
const GAP_X: f32 = 80.;
const GAP_Y: f32 = 24.;
const MARGIN: f32 = 32.;
/// Length of an arrow's head.
const HEAD: f32 = 8.;
/// How far the pointer must travel before a press on a step becomes a move.
const SLOP: f32 = 4.;

/// A point in graph coordinates (pixels from the graph's origin, before panning).
type Pt = (f32, f32);

enum Gesture {
    Idle,
    /// Moving a step: `grab` is where on the step it was taken, `start` where the press was.
    Move { id: CardId, grab: Pt, start: Pt, moved: bool },
    /// Drawing an arrow from `from`'s dot; `at` follows the pointer.
    Link { from: CardId, at: Pt },
    /// Dragging the background to look around.
    Pan { last: Point<Pixels>, moved: bool },
}

/// An arrow the user drew that the plan refused; shown in red with the reason until the next
/// gesture.
struct Refused {
    from: CardId,
    to: CardId,
    reason: SharedString,
}

/// What the side panel edits of a card.
#[derive(Clone, PartialEq)]
struct Values {
    title: String,
    description: String,
    acceptance: String,
    model: Option<String>,
    effort: Option<Effort>,
}

impl Values {
    fn of(card: &Card) -> Self {
        Self {
            title: card.title.clone(),
            description: card.description_md.clone(),
            acceptance: card.acceptance_md.clone(),
            model: card.model.clone(),
            effort: card.effort,
        }
    }
}

/// The side panel's editors for the selected step.
struct Panel {
    id: CardId,
    title: Entity<InputState>,
    description: Entity<TextareaState>,
    acceptance: Entity<TextareaState>,
    model: Entity<SelectState<Vec<SharedString>>>,
    models: Vec<Option<String>>,
    effort: Entity<SelectState<Vec<SharedString>>>,
    /// What the editors were filled with, or last saved: what they hold beyond it was typed.
    base: Values,
    /// The card as last seen: only its own changes refill the panel (not a save still on its way).
    seen: Values,
    error: Option<SharedString>,
}

impl Panel {
    fn new(card: &Card, window: &mut Window, cx: &mut App) -> Self {
        let title = cx.new(|cx| InputState::new(window, cx).placeholder("What should be done?").default_value(card.title.clone()));
        let description = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Context, constraints, links. Markdown.")
                .default_value(card.description_md.clone())
                .soft_wrap(true)
                .rows(6)
        });
        let acceptance = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("- [ ] How we know it is done")
                .default_value(card.acceptance_md.clone())
                .soft_wrap(true)
                .rows(4)
        });
        let (labels, models, model_row) = card_model_choices(card.model.as_deref());
        let model = cx.new(|cx| SelectState::new(labels, Some(IndexPath::new(model_row)), window, cx));
        let effort_row = effort_index(card.effort);
        let effort = cx.new(|cx| SelectState::new(card_effort_choices(), Some(IndexPath::new(effort_row)), window, cx));
        Self {
            id: card.id.clone(),
            title,
            description,
            acceptance,
            model,
            models,
            effort,
            base: Values::of(card),
            seen: Values::of(card),
            error: None,
        }
    }

    /// What the editors hold, the title trimmed as it is saved.
    fn values(&self, cx: &App) -> Values {
        let model = self.model.read(cx).selected_index(cx).and_then(|i| self.models.get(i.row).cloned());
        Values {
            title: self.title.read(cx).value().trim().to_string(),
            description: self.description.read(cx).value().to_string(),
            acceptance: self.acceptance.read(cx).value().to_string(),
            model: model.unwrap_or_else(|| self.base.model.clone()),
            effort: self.effort.read(cx).selected_index(cx).map_or(self.base.effort, |i| effort_at(i.row)),
        }
    }

    /// Something was typed or picked since the panel was filled or saved.
    fn edited(&self, cx: &App) -> bool {
        self.values(cx) != self.base
    }
}

pub struct PlanView {
    store: Entity<Store>,
    focus: FocusHandle,
    /// The card whose plan this is.
    card: Option<CardId>,
    selected: Option<CardId>,
    /// Where the user put steps; the others are laid out by what they wait on.
    positions: HashMap<CardId, Pt>,
    /// `"{project}/{card}"` the positions were loaded for.
    positions_key: Option<String>,
    gesture: Gesture,
    refused: Option<Refused>,
    /// The graph area as last painted (pointer events come in window coordinates).
    field: Rc<Cell<Bounds<Pixels>>>,
    pan: Pt,
    panel: Option<Panel>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for PlanView {}

impl Focusable for PlanView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Where each step sits: where the user put it, else its column and row by dependency.
fn place(kids: &[&Card], saved: &HashMap<CardId, Pt>) -> Vec<Pt> {
    let auto: HashMap<&str, (usize, usize)> =
        model::plan_layout(kids).into_iter().map(|(c, col, row)| (c.id.as_str(), (col, row))).collect();
    kids.iter()
        .map(|c| {
            saved.get(&c.id).copied().unwrap_or_else(|| {
                let (col, row) = auto.get(c.id.as_str()).copied().unwrap_or((0, 0));
                (MARGIN + col as f32 * (NODE_W + GAP_X), MARGIN + row as f32 * (NODE_H + GAP_Y))
            })
        })
        .collect()
}

/// The topmost step under `p`.
fn hit<'a>(steps: &[(&'a Card, Pt)], p: Pt) -> Option<&'a Card> {
    steps.iter().rev().find(|(_, (x, y))| p.0 >= *x && p.0 <= x + NODE_W && p.1 >= *y && p.1 <= y + NODE_H).map(|(c, _)| *c)
}

/// An arrow from `s` (a step's right side) to `e` (another's left side): its control points and
/// where the line ends, at the base of the head whose tip is `e`.
fn curve(s: Pt, e: Pt) -> (Pt, Pt, Pt) {
    let end = (e.0 - HEAD, e.1);
    let dx = ((end.0 - s.0).abs() / 2.).max(40.);
    ((s.0 + dx, s.1), (end.0 - dx, end.1), end)
}

fn midpoint(s: Pt, e: Pt) -> Pt {
    let (c1, c2, end) = curve(s, e);
    (
        0.125 * s.0 + 0.375 * c1.0 + 0.375 * c2.0 + 0.125 * end.0,
        0.125 * s.1 + 0.375 * c1.1 + 0.375 * c2.1 + 0.125 * end.1,
    )
}

struct Arrow {
    from: Pt,
    to: Pt,
    color: Hsla,
    width: f32,
    dashed: bool,
}

fn paint_arrow(window: &mut Window, o: Point<Pixels>, a: &Arrow) {
    let p = |q: Pt| point(o.x + px(q.0), o.y + px(q.1));
    let (c1, c2, end) = curve(a.from, a.to);
    let mut line = PathBuilder::stroke(px(a.width));
    if a.dashed {
        line = line.dash_array(&[px(5.), px(4.)]);
    }
    line.move_to(p(a.from));
    line.cubic_bezier_to(p(end), p(c1), p(c2));
    if let Ok(path) = line.build() {
        window.paint_path(path, a.color);
    }
    let mut head = PathBuilder::fill();
    head.add_polygon(&[p(a.to), p((a.to.0 - HEAD, a.to.1 - 4.5)), p((a.to.0 - HEAD, a.to.1 + 4.5))], true);
    if let Ok(path) = head.build() {
        window.paint_path(path, a.color);
    }
}

fn field(label: &'static str, cx: &App) -> Div {
    v_flex().gap_1p5().child(section_label(label, cx))
}

impl PlanView {
    pub fn new(store: Entity<Store>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.observe(&store, |this, _, cx| {
            this.store_changed(cx);
            cx.notify();
        })];
        Self {
            store,
            focus: cx.focus_handle(),
            card: None,
            selected: None,
            positions: HashMap::new(),
            positions_key: None,
            gesture: Gesture::Idle,
            refused: None,
            field: Rc::new(Cell::new(Bounds::default())),
            pan: (0., 0.),
            panel: None,
            _subs: subs,
        }
    }

    /// Shows the plan of card `id`.
    pub fn show(&mut self, id: CardId, cx: &mut Context<Self>) {
        if self.card.as_ref() != Some(&id) {
            self.leave_panel(cx);
            self.card = Some(id);
            self.selected = None;
            self.panel = None;
            self.gesture = Gesture::Idle;
            self.refused = None;
            self.pan = (0., 0.);
            self.positions_key = None;
        }
        cx.notify();
    }

    /// Drops what refers to steps that are gone or left the plan, and follows changes to the
    /// panel's card: what was typed is kept, an untouched panel is refilled.
    fn store_changed(&mut self, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let in_plan = |id: &str| store.card(id).is_some_and(|c| c.parent.is_some() && c.parent == self.card);
        // `None`: no panel; `Some(None)`: its step is gone.
        let now = self.panel.as_ref().map(|p| store.card(&p.id).filter(|c| in_plan(&c.id)).map(Values::of));
        let refused_gone = self.refused.as_ref().is_some_and(|r| !in_plan(&r.from) || !in_plan(&r.to));
        let gesture_gone = match &self.gesture {
            Gesture::Move { id, .. } | Gesture::Link { from: id, .. } => !in_plan(id),
            _ => false,
        };
        match now {
            Some(None) => {
                self.selected = None;
                self.panel = None;
            }
            Some(Some(now)) => {
                let mut refill = false;
                if let Some(p) = self.panel.as_mut().filter(|p| p.seen != now) {
                    let held = p.values(cx);
                    if held == now {
                        // A save landed (or the change is what was typed anyway).
                        p.base = now.clone();
                    } else {
                        // Untouched: show the change. Typed: keep it; Save writes it over.
                        refill = held == p.base;
                    }
                    p.seen = now;
                }
                if refill {
                    self.panel = None;
                }
            }
            None => {}
        }
        if refused_gone {
            self.refused = None;
        }
        if gesture_gone {
            self.gesture = Gesture::Idle;
        }
    }

    // ----- positions ------------------------------------------------------------------------

    fn prefs_key(&self, cx: &App) -> Option<String> {
        let project = self.store.read(cx).project.as_ref()?.id.clone();
        Some(format!("{project}/{}", self.card.as_ref()?))
    }

    /// Loads the saved positions when the plan (or the project) changed.
    fn sync_positions(&mut self, cx: &App) {
        let key = self.prefs_key(cx);
        if key == self.positions_key {
            return;
        }
        self.positions = key
            .as_ref()
            .and_then(|k| cx.try_global::<UiPrefs>()?.state.plan_positions.get(k))
            .map(|m| m.iter().map(|(id, xy)| (id.clone(), (xy[0], xy[1]))).collect())
            .unwrap_or_default();
        self.positions_key = key;
    }

    /// Keeps the positions of the plan's steps in the UI state (written now: a drag ends rarely).
    fn save_positions(&self, cx: &mut App) {
        let Some(key) = self.positions_key.clone() else { return };
        if !cx.has_global::<UiPrefs>() {
            return;
        }
        let kids: Vec<CardId> = self
            .card
            .as_deref()
            .map(|p| model::children(&self.store.read(cx).cards, p).iter().map(|c| c.id.clone()).collect())
            .unwrap_or_default();
        let map: BTreeMap<String, [f32; 2]> =
            self.positions.iter().filter(|(id, _)| kids.contains(id)).map(|(id, (x, y))| (id.clone(), [x.round(), y.round()])).collect();
        cx.update_global::<UiPrefs, _>(|p, _| {
            if map.is_empty() {
                p.state.plan_positions.remove(&key);
            } else {
                p.state.plan_positions.insert(key, map);
            }
            p.flush();
        });
    }

    /// Forgets where the user put this plan's steps: they are laid out by dependency again.
    fn reset_layout(&mut self, cx: &mut Context<Self>) {
        self.positions.clear();
        self.pan = (0., 0.);
        self.save_positions(cx);
        cx.notify();
    }

    // ----- steps and gestures ---------------------------------------------------------------

    /// The plan's steps in board order, with where each sits.
    fn steps<'a>(&self, cards: &'a [Card]) -> Vec<(&'a Card, Pt)> {
        let Some(plan) = self.card.as_deref() else { return Vec::new() };
        let kids = model::children(cards, plan);
        let at = place(&kids, &self.positions);
        kids.into_iter().zip(at).collect()
    }

    fn to_graph(&self, p: Point<Pixels>) -> Pt {
        let o = self.field.get().origin;
        (f32::from(p.x - o.x) - self.pan.0, f32::from(p.y - o.y) - self.pan.1)
    }

    fn press_step(&mut self, id: CardId, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let p = self.to_graph(at);
        let origin = self.steps(&self.store.read(cx).cards).into_iter().find(|(c, _)| c.id == id).map_or(p, |(_, o)| o);
        if self.selected.as_ref() != Some(&id) && self.leave_panel(cx) {
            self.selected = Some(id.clone());
        }
        self.refused = None;
        self.gesture = Gesture::Move { id, grab: (p.0 - origin.0, p.1 - origin.1), start: p, moved: false };
        cx.notify();
    }

    fn press_dot(&mut self, from: CardId, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.refused = None;
        self.gesture = Gesture::Link { from, at: self.to_graph(at) };
        cx.notify();
    }

    fn press_background(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.gesture = Gesture::Pan { last: at, moved: false };
    }

    fn pointer_moved(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        if matches!(self.gesture, Gesture::Idle) {
            return;
        }
        if ev.pressed_button != Some(MouseButton::Left) {
            // The button went up where the plan did not see it.
            self.release(ev.position, cx);
            return;
        }
        let p = self.to_graph(ev.position);
        match &mut self.gesture {
            Gesture::Move { id, grab, start, moved } => {
                if !*moved && (p.0 - start.0).abs().max((p.1 - start.1).abs()) < SLOP {
                    return;
                }
                *moved = true;
                self.positions.insert(id.clone(), (p.0 - grab.0, p.1 - grab.1));
            }
            Gesture::Link { at, .. } => *at = p,
            Gesture::Pan { last, moved } => {
                let d = ev.position - *last;
                self.pan.0 += f32::from(d.x);
                self.pan.1 += f32::from(d.y);
                *last = ev.position;
                *moved = true;
            }
            Gesture::Idle => return,
        }
        cx.notify();
    }

    fn release(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        match std::mem::replace(&mut self.gesture, Gesture::Idle) {
            Gesture::Idle => return,
            Gesture::Move { moved, .. } => {
                if moved {
                    self.save_positions(cx);
                }
            }
            Gesture::Link { from, .. } => {
                let p = self.to_graph(at);
                let to = hit(&self.steps(&self.store.read(cx).cards), p).map(|c| c.id.clone());
                if let Some(to) = to.filter(|to| *to != from) {
                    self.link(from, to, cx);
                }
            }
            Gesture::Pan { moved, .. } => {
                if !moved {
                    self.refused = None;
                    if self.leave_panel(cx) {
                        self.selected = None;
                    }
                }
            }
        }
        cx.notify();
    }

    /// `to` waits on `from` from now on, or the arrow stays drawn in red with the reason.
    fn link(&mut self, from: CardId, to: CardId, cx: &mut Context<Self>) {
        match model::link(&self.store.read(cx).cards, &from, &to) {
            Ok(deps) => {
                self.refused = None;
                if let Some(card) = self.store.read(cx).card(&to).cloned() {
                    self.set_deps(&card, deps, cx);
                }
            }
            Err(reason) => self.refused = Some(Refused { from, to, reason: reason.into() }),
        }
    }

    fn unlink(&mut self, from: &str, to: &str, cx: &mut Context<Self>) {
        let Some(card) = self.store.read(cx).card(to).cloned() else { return };
        if model::step_edit(&card) == StepEdit::Locked {
            return;
        }
        let deps = card.depends_on.iter().filter(|d| *d != from).cloned().collect();
        self.set_deps(&card, deps, cx);
    }

    /// Sends `card`'s new `depends_on`. An update always carries the text, so it goes as stored
    /// (not as the side panel may have it unsaved).
    fn set_deps(&mut self, card: &Card, deps: Vec<CardId>, cx: &mut Context<Self>) {
        let draft = CardDraft {
            title: card.title.clone(),
            description_md: card.description_md.clone(),
            acceptance_md: card.acceptance_md.clone(),
            depends_on: Some(deps),
            ..Default::default()
        };
        let fut = self.store.read(cx).core().update_card(card.id.clone(), draft);
        store::fire(&self.store, cx, "Changing what the step waits on", fut);
    }

    // ----- actions ----------------------------------------------------------------------------

    fn add_step(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(plan) = self.card.clone() else { return };
        let weak = cx.weak_entity();
        let select: OnCreated = Box::new(move |id, cx| {
            weak.update(cx, |this, cx| {
                if this.leave_panel(cx) {
                    this.selected = Some(id);
                }
                cx.notify();
            })
            .ok();
        });
        CardEditor::open_step(self.store.clone(), plan, Some(select), window, cx);
    }

    fn edit_step(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(card) = self.store.read(cx).card(id).cloned() {
            let column = card.column;
            CardEditor::open(self.store.clone(), Some(card), column, None, window, cx);
        }
    }

    /// The Start session form for one step; the plan stays in view (the step shows the session).
    fn start_step(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(card) = self.store.read(cx).card(id).cloned() {
            StartSessionForm::open(self.store.clone(), Some(card), |_, _| {}, window, cx);
        }
    }

    fn open_session(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(s) = self.store.read(cx).card(id).and_then(|c| c.session_id.clone()) {
            cx.emit(Nav::Go(Route::Session(s)));
        }
    }

    /// Starts a session on every step that waits on nothing unfinished, with the project's
    /// defaults and each card's own model and effort. Each failure (the session limit) is
    /// reported on its own.
    fn start_unblocked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(plan) = self.card.clone() else { return };
        let (steps, settings) = {
            let s = self.store.read(cx);
            let steps: Vec<(CardId, String)> = model::startable(&s.cards, &plan).iter().map(|c| (c.id.clone(), c.title.clone())).collect();
            (steps, s.project.as_ref().map(|p| p.settings.clone()))
        };
        let Some(settings) = settings else { return };
        if steps.is_empty() {
            return;
        }
        let names: Vec<String> = steps.iter().take(4).map(|(id, t)| format!("#{id} {}", truncate_chars(t, 40))).collect();
        let more = steps.len().saturating_sub(4);
        let list = if more > 0 { format!("{} and {more} more", names.join(", ")) } else { names.join(", ") };
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let weak = weak.clone();
            let steps = steps.clone();
            let settings = settings.clone();
            alert
                .title(format!("Start {}?", plural(steps.len(), "step", "steps")))
                .description(format!(
                    "A session starts on each step that waits on nothing unfinished: {list}. Each uses its card's model and effort, \
                     else the project's; the project's session limit still applies."
                ))
                .ok_text("Start")
                .show_cancel(true)
                .centered()
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| {
                        for (id, _) in &steps {
                            let request = StartSession {
                                card_id: Some(id.clone()),
                                backend: settings.default_backend,
                                preset: settings.default_preset,
                                model: "default".into(),
                                effort: None,
                                advisor_model: settings.default_advisor_model.clone(),
                                extra_prompt: None,
                                create_cards: false,
                                permission_classifier: None,
                                goal: None,
                                orchestrate: false,
                            };
                            let fut = this.store.read(cx).core().start_session(request);
                            store::fire(&this.store, cx, "Starting a step", fut);
                        }
                    })
                    .ok();
                    true
                })
        });
    }

    fn open_orchestrator(&mut self, cx: &mut Context<Self>) {
        let Some(plan) = &self.card else { return };
        if let Some(s) = model::orchestrator(&self.store.read(cx).sessions, plan).map(|s| s.id.clone()) {
            cx.emit(Nav::Go(Route::Session(s)));
        }
    }

    /// Stop with confirmation: the orchestrator and the step sessions it started stop.
    fn stop_orchestrator(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(plan) = &self.card else { return };
        let Some(id) = model::orchestrator(&self.store.read(cx).sessions, plan).map(|s| s.id.clone()) else { return };
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let weak = weak.clone();
            let id = id.clone();
            alert
                .title("Stop the orchestrator?")
                .description(
                    "The orchestrator stops, and so do the step sessions it started. Work a step already finished stays \
                     queued for review; steps not started stay in the plan.",
                )
                .ok_text("Stop")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .centered()
                .on_ok(move |_, _, cx| {
                    let id = id.clone();
                    weak.update(cx, |this, cx| {
                        let fut = this.store.read(cx).core().stop_session(id, None);
                        store::fire(&this.store, cx, "Stopping the orchestrator", fut);
                    })
                    .ok();
                    true
                })
        });
    }

    /// Delete with confirmation; only a step no session was started on.
    fn delete_step(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(card) = self.store.read(cx).card(id).cloned() else { return };
        if model::step_edit(&card) != StepEdit::All {
            return;
        }
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let weak = weak.clone();
            let id = card.id.clone();
            alert
                .title(format!("Delete \"{}\"?", card.title))
                .description("The step is removed from the plan and the board. This cannot be undone.")
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .centered()
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| {
                        if this.selected.as_ref() == Some(&id) {
                            this.selected = None;
                            this.panel = None;
                        }
                        let fut = this.store.read(cx).core().delete_card(id.clone());
                        store::fire(&this.store, cx, "Deleting the step", fut);
                        cx.notify();
                    })
                    .ok();
                    true
                })
        });
    }

    /// Saves the side panel: the text always, model and effort when changed and still open.
    /// False when it cannot be saved (no title; the panel says so).
    fn save_step(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(p) = self.panel.as_mut() else { return true };
        let Some(card) = self.store.read(cx).card(&p.id).cloned() else { return true };
        let edit = model::step_edit(&card);
        if edit == StepEdit::Locked {
            return true;
        }
        let v = p.values(cx);
        if v.title.is_empty() {
            p.error = Some("A step needs a title.".into());
            cx.notify();
            return false;
        }
        let all = edit == StepEdit::All;
        let draft = CardDraft {
            title: v.title.clone(),
            description_md: v.description.clone(),
            acceptance_md: v.acceptance.clone(),
            model: (all && v.model != p.base.model).then(|| v.model.clone()),
            effort: (all && v.effort != p.base.effort).then_some(v.effort),
            ..Default::default()
        };
        p.error = None;
        let id = card.id.clone();
        let fut = self.store.read(cx).core().update_card(card.id.clone(), draft);
        store::call(&self.store, cx, "Saving the step", fut, move |this, (), cx| {
            // The editors still hold what was saved: that is their baseline now, also when the
            // card was stored a little differently (its change then refills the panel).
            if let Some(p) = this.panel.as_mut().filter(|p| p.id == id) {
                if p.values(cx) == v {
                    p.base = v;
                    cx.notify();
                }
            }
        });
        cx.notify();
        true
    }

    /// Before the panel shows another step or closes: saves what was typed in it. False when
    /// that cannot be saved (the panel stays, saying why).
    fn leave_panel(&mut self, cx: &mut Context<Self>) -> bool {
        match &self.panel {
            Some(p) if p.edited(cx) => self.save_step(cx),
            _ => true,
        }
    }

    /// Builds the side panel's editors for the selected step (they need the window).
    fn sync_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel.as_ref().map(|p| &p.id) == self.selected.as_ref() {
            return;
        }
        let card = self.selected.as_ref().and_then(|id| self.store.read(cx).card(id).cloned());
        self.panel = card.map(|c| Panel::new(&c, window, cx));
    }

    // ----- rendering --------------------------------------------------------------------------

    fn render_step(&self, card: &Card, at: Pt, cards: &[Card], target: Option<(&str, bool)>, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let state = card.session_id.as_ref().and_then(|s| store.session(s)).map(|s| s.state);
        let selected = self.selected.as_deref() == Some(card.id.as_str());
        let edit = model::step_edit(card);
        let waiting = if card.column == Column::Done { 0 } else { model::blocked_by(cards, card).len() };
        let border = match target {
            Some((t, ok)) if t == card.id => {
                if ok {
                    theme.primary
                } else {
                    theme.danger
                }
            }
            _ if selected => theme.primary,
            _ => theme.border,
        };
        let mut status = h_flex()
            .gap_1p5()
            .min_w_0()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(div().flex_none().font_family(theme.mono_font_family.clone()).child(format!("#{}", card.id)));
        status = match state {
            Some(s) if !matches!(card.column, Column::Review | Column::Done) => status.child(state_pill(s, cx)),
            _ => status.child(card.column.label()),
        };
        if waiting > 0 {
            status = status.child(div().truncate().text_color(warn_text(cx)).child(format!("waits on {waiting}")));
        }
        let dot_id = card.id.clone();
        let dot = div()
            .id(SharedString::from(format!("dot-{}", card.id)))
            .absolute()
            .top(px(NODE_H / 2. - 6.))
            .right(px(-7.))
            .size(px(12.))
            .rounded_full()
            .border_2()
            .border_color(theme.primary)
            .bg(theme.background)
            .cursor_crosshair()
            .hover(|s| s.bg(theme.primary))
            .tooltip(|window, cx| Tooltip::new("Drag onto a step that should wait on this one").build(window, cx))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.press_dot(dot_id.clone(), ev.position, cx);
                }),
            );
        let id = card.id.clone();
        let menu_card = (card.id.clone(), edit, card.session_id.is_some(), !model::children(cards, &card.id).is_empty());
        // A settled step without a session or plan has nothing to offer.
        let has_menu = edit != StepEdit::Locked || menu_card.2 || menu_card.3;
        let weak = cx.weak_entity();
        let node = div()
            .id(SharedString::from(format!("step-{}", card.id)))
            .absolute()
            .left(px(at.0))
            .top(px(at.1))
            .w(px(NODE_W))
            .h(px(NODE_H))
            .px_2p5()
            .py_2()
            .flex()
            .flex_col()
            .justify_between()
            .rounded(theme.radius)
            .border_1()
            .border_color(border)
            .bg(theme.background)
            .when(selected, |d| d.shadow_md())
            .when(!selected, |d| d.shadow_xs())
            .when(card.column == Column::Done, |d| d.opacity(0.65))
            .cursor_pointer()
            .child(div().text_sm().font_weight(FontWeight::MEDIUM).truncate().child(card.title.clone()))
            .child(status)
            .child(dot)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.press_step(id.clone(), ev.position, window, cx);
                }),
            );
        if !has_menu {
            return node.into_any_element();
        }
        node.context_menu(move |menu, _, _| {
            let (id, edit, has_session, has_plan) = menu_card.clone();
            let mut menu = menu;
            if edit == StepEdit::All {
                let (w, i) = (weak.clone(), id.clone());
                menu = menu.item(PopupMenuItem::new("Start session…").on_click(move |_, window, cx| {
                    w.update(cx, |v, cx| v.start_step(&i, window, cx)).ok();
                }));
            }
            if has_session {
                let (w, i) = (weak.clone(), id.clone());
                menu = menu.item(PopupMenuItem::new("Open session").on_click(move |_, _, cx| {
                    w.update(cx, |v, cx| v.open_session(&i, cx)).ok();
                }));
            }
            if has_plan {
                let (w, i) = (weak.clone(), id.clone());
                menu = menu.item(PopupMenuItem::new("Open its plan").on_click(move |_, _, cx| {
                    w.update(cx, |_, cx| cx.emit(Nav::Go(Route::Plan(i.clone())))).ok();
                }));
            }
            if edit != StepEdit::Locked {
                let (w, i) = (weak.clone(), id.clone());
                menu = menu.item(PopupMenuItem::new("Edit card…").on_click(move |_, window, cx| {
                    w.update(cx, |v, cx| v.edit_step(&i, window, cx)).ok();
                }));
            }
            if edit == StepEdit::All {
                let (w, i) = (weak.clone(), id.clone());
                menu = menu.separator().item(PopupMenuItem::new("Delete…").on_click(move |_, window, cx| {
                    w.update(cx, |v, cx| v.delete_step(&i, window, cx)).ok();
                }));
            }
            menu
        })
        .into_any_element()
    }

    fn render_field(&self, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let cards = &self.store.read(cx).cards;
        let steps = self.steps(cards);
        let pan = self.pan;
        let off = move |q: Pt| (q.0 + pan.0, q.1 + pan.1);
        let right_of = move |q: Pt| off((q.0 + NODE_W, q.1 + NODE_H / 2.));
        let left_of = move |q: Pt| off((q.0, q.1 + NODE_H / 2.));
        let pos: HashMap<&str, Pt> = steps.iter().map(|(c, p)| (c.id.as_str(), *p)).collect();

        // While drawing: the step under the pointer, and whether the arrow would be taken.
        let linking = match &self.gesture {
            Gesture::Link { from, at } => Some((from.clone(), *at)),
            _ => None,
        };
        let target: Option<(CardId, bool)> = linking.as_ref().and_then(|(from, at)| {
            hit(&steps, *at).filter(|t| t.id != *from).map(|t| (t.id.clone(), model::link(cards, from, &t.id).is_ok()))
        });

        let mut arrows = Vec::new();
        let mut unlinks: Vec<(CardId, CardId, Pt)> = Vec::new();
        for (c, at) in &steps {
            for d in &c.depends_on {
                let Some(from) = pos.get(d.as_str()) else { continue };
                let related = self.selected.as_deref().is_some_and(|s| s == c.id || s == d);
                let dep_done = cards.iter().find(|x| &x.id == d).is_some_and(|x| x.column == Column::Done);
                let (color, width) = if related {
                    (theme.primary, 2.)
                } else if dep_done {
                    (theme.muted_foreground.opacity(0.35), 1.5)
                } else {
                    (theme.muted_foreground.opacity(0.8), 1.5)
                };
                let (s, e) = (right_of(*from), left_of(*at));
                arrows.push(Arrow { from: s, to: e, color, width, dashed: false });
                if related && model::step_edit(c) != StepEdit::Locked {
                    unlinks.push((d.clone(), c.id.clone(), midpoint(s, e)));
                }
            }
        }
        if let Some((from, at)) = &linking {
            if let Some(f) = pos.get(from.as_str()) {
                let color = if matches!(target, Some((_, false))) { theme.danger } else { theme.primary };
                arrows.push(Arrow { from: right_of(*f), to: off(*at), color, width: 2., dashed: true });
            }
        }
        let refused = self.refused.as_ref().and_then(|r| Some((*pos.get(r.from.as_str())?, *pos.get(r.to.as_str())?, r.reason.clone())));
        let refused = refused.map(|(f, t, reason)| {
            let (s, e) = (right_of(f), left_of(t));
            arrows.push(Arrow { from: s, to: e, color: theme.danger, width: 2., dashed: true });
            (midpoint(s, e), reason)
        });

        let cell = self.field.clone();
        let surface = canvas(move |bounds, _, _| cell.set(bounds), move |bounds, _, window, _| {
            for a in &arrows {
                paint_arrow(window, bounds.origin, a);
            }
        })
        .absolute()
        .top_0()
        .left_0()
        .size_full();

        let nodes: Vec<AnyElement> = steps
            .iter()
            .map(|(c, at)| self.render_step(c, off(*at), cards, target.as_ref().map(|(t, ok)| (t.as_str(), *ok)), cx))
            .collect();

        let unlink_els = unlinks.into_iter().map(|(from, to, (mx, my))| {
            let tip = format!("#{to} stops waiting on #{from}");
            div()
                .id(SharedString::from(format!("unlink-{from}-{to}")))
                .absolute()
                .left(px(mx - 8.))
                .top(px(my - 8.))
                .size(px(16.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .border_1()
                .border_color(theme.primary)
                .bg(theme.background)
                .cursor_pointer()
                .hover(|s| s.bg(theme.danger.opacity(0.15)))
                .child(Icon::new(IconName::Close).xsmall().text_color(theme.primary))
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.unlink(&from, &to, cx);
                    }),
                )
        });

        let refused_el = refused.map(|((mx, my), reason)| {
            div()
                .absolute()
                .left(px(mx - 130.))
                .top(px(my + 10.))
                .w(px(260.))
                .px_2()
                .py_1()
                .rounded(px(4.))
                .bg(theme.background)
                .border_1()
                .border_color(theme.danger)
                .text_xs()
                .text_color(theme.danger)
                .child(reason)
        });

        let hint = div()
            .absolute()
            .left_3()
            .bottom_2()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child("Drag a step to move it · drag from its dot onto another step to make that one wait on it · drag the background or scroll to look around");

        div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .bg(theme.muted.opacity(0.35))
            .child(surface)
            .children(nodes)
            .children(unlink_els)
            .children(refused_el)
            .child(hint)
            .on_mouse_down(MouseButton::Left, cx.listener(|this, ev: &MouseDownEvent, window, cx| this.press_background(ev.position, window, cx)))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| this.pointer_moved(ev, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, ev: &MouseUpEvent, _, cx| this.release(ev.position, cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, ev: &MouseUpEvent, _, cx| this.release(ev.position, cx)))
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, cx| {
                let d = ev.delta.pixel_delta(window.line_height());
                this.pan.0 += f32::from(d.x);
                this.pan.1 += f32::from(d.y);
                cx.notify();
            }))
    }

    fn render_panel(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let p = self.panel.as_ref()?;
        let store = self.store.read(cx);
        let card = store.card(&p.id)?;
        let theme = cx.theme();
        let edit = model::step_edit(card);
        let locked = edit == StepEdit::Locked;
        let state = card.session_id.as_ref().and_then(|s| store.session(s)).map(|s| s.state);
        let note = match edit {
            StepEdit::Locked => Some("In review or done: this step is settled."),
            StepEdit::TextAndDeps => Some("A session was started on it: its text and what it waits on can still change, its model and effort not."),
            StepEdit::All => None,
        };
        let deps = card.depends_on.iter().map(|d| {
            let dep = store.card(d);
            let done = dep.is_some_and(|c| c.column == Column::Done);
            let label = match dep {
                Some(c) if c.parent == card.parent => format!("#{d} {}", c.title),
                Some(c) => format!("#{d} {} (not in this plan)", c.title),
                None => format!("#{d} (deleted)"),
            };
            let mark = if done {
                Icon::new(IconName::CircleCheck).xsmall().text_color(theme.green).into_any_element()
            } else {
                div().flex_none().size(px(10.)).mx(px(1.)).rounded_full().border_1().border_color(theme.muted_foreground).into_any_element()
            };
            h_flex().gap_1p5().text_xs().child(mark).child(div().truncate().child(label))
        });
        let deps: Vec<Div> = deps.collect();
        let id = card.id.clone();
        let has_session = card.session_id.is_some();
        let mut actions = h_flex().flex_wrap().gap_2();
        if !locked {
            actions = actions.child(Button::new("plan-save").primary().small().label("Save").on_click(cx.listener(|this, _, _, cx| {
                this.save_step(cx);
            })));
        }
        if edit == StepEdit::All {
            let i = id.clone();
            actions = actions.child(
                Button::new("plan-start-one")
                    .outline()
                    .small()
                    .icon(IconName::Play)
                    .label("Start session…")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        // The session starts from the card as stored: what was typed goes first.
                        if this.leave_panel(cx) {
                            this.start_step(&i, window, cx);
                        }
                    })),
            );
        }
        if has_session {
            let i = id.clone();
            actions = actions.child(Button::new("plan-open-session").ghost().small().label("Open session").on_click(cx.listener(move |this, _, _, cx| this.open_session(&i, cx))));
        }
        if edit == StepEdit::All {
            let i = id.clone();
            actions = actions.child(
                Button::new("plan-delete")
                    .ghost()
                    .small()
                    .icon(X::Trash)
                    .label("Delete…")
                    .on_click(cx.listener(move |this, _, window, cx| this.delete_step(&i, window, cx))),
            );
        }
        let status = match state {
            Some(s) if !matches!(card.column, Column::Review | Column::Done) => state_pill(s, cx),
            _ => div().text_xs().text_color(theme.muted_foreground).child(card.column.label()),
        };
        Some(
            v_flex()
                .id("plan-panel")
                .flex_none()
                .w(px(360.))
                .h_full()
                .overflow_y_scroll()
                .border_l_1()
                .border_color(theme.border)
                .bg(theme.background)
                .p_4()
                .gap_3()
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().text_xs().font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).child(format!("#{}", card.id)))
                        .child(status)
                        .child(div().flex_1())
                        .child(Button::new("plan-panel-close").ghost().xsmall().icon(IconName::Close).on_click(cx.listener(|this, _, _, cx| {
                            if this.leave_panel(cx) {
                                this.selected = None;
                                this.panel = None;
                            }
                            cx.notify();
                        }))),
                )
                .children(note.map(|n| div().text_xs().text_color(theme.muted_foreground).child(n)))
                .child(field("Title", cx).child(Input::new(&p.title).disabled(locked)))
                .child(field("Description", cx).child(Textarea::new(&p.description).h(px(140.)).disabled(locked)))
                .child(field("Acceptance notes", cx).child(Textarea::new(&p.acceptance).h(px(90.)).disabled(locked)))
                .child(
                    h_flex()
                        .gap_2()
                        .child(field("Model", cx).flex_1().min_w_0().child(Select::new(&p.model).small().disabled(edit != StepEdit::All)))
                        .child(field("Effort", cx).flex_1().min_w_0().child(Select::new(&p.effort).small().disabled(edit != StepEdit::All))),
                )
                .child(field("Waits on", cx).when(deps.is_empty(), |d| d.child(div().text_xs().text_color(theme.muted_foreground).child("Nothing."))).children(deps))
                .children(p.error.clone().map(|e| div().text_xs().text_color(theme.danger).child(e)))
                .child(actions)
                .into_any_element(),
        )
    }

    /// The header's buttons, built in a frame of their own: inlined into `render`, they push the debug build past
    /// the main thread's stack.
    fn render_header(&self, plan: &Card, cx: &mut Context<Self>) -> AnyElement {
        let (subtitle, startable, up, orchestrator) = {
            let store = self.store.read(cx);
            let subtitle = match model::plan_progress(&store.cards, &plan.id) {
                Some((done, all)) => format!("{done}/{all} steps done"),
                None => "No steps yet".into(),
            };
            let startable = model::startable(&store.cards, &plan.id).len();
            let up = plan.parent.as_ref().and_then(|p| store.card(p)).map(|p| (p.id.clone(), p.title.clone()));
            let orchestrator = model::orchestrator(&store.sessions, &plan.id).map(|s| (s.state, s.stopping));
            (subtitle, startable, up, orchestrator)
        };
        let arranged = !self.positions.is_empty() || self.pan != (0., 0.);
        let mut header = page_header(plan.title.clone(), Some(subtitle.into()), cx).child(
            Button::new("plan-board")
                .ghost()
                .small()
                .icon(IconName::ChevronLeft)
                .label("Board")
                .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Board)))),
        );
        if let Some((pid, ptitle)) = up {
            header = header.child(
                Button::new("plan-up")
                    .ghost()
                    .small()
                    .icon(X::Workflow)
                    .label(format!("Plan of {}", truncate_chars(&ptitle, 24)))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(Nav::Go(Route::Plan(pid.clone()))))),
            );
        }
        if arranged {
            header = header.child(
                Button::new("plan-reset")
                    .ghost()
                    .small()
                    .label("Reset layout")
                    .tooltip("Lay the steps out by what they wait on again")
                    .on_click(cx.listener(|this, _, _, cx| this.reset_layout(cx))),
            );
        }
        header = match orchestrator {
            Some((state, stopping)) => {
                let label = if stopping { "Orchestrator: stopping".to_string() } else { format!("Orchestrator: {}", state.label().to_lowercase()) };
                header
                    .child(pill(label, state_color(state, cx), cx))
                    .child(
                        Button::new("plan-orch-open")
                            .ghost()
                            .small()
                            .icon(X::SquareArrowOutUpRight)
                            .label("Open")
                            .tooltip("Open the orchestrator's session")
                            .on_click(cx.listener(|this, _, _, cx| this.open_orchestrator(cx))),
                    )
                    .child(
                        Button::new("plan-orch-stop")
                            .ghost()
                            .small()
                            .icon(X::CircleStop)
                            .label("Stop")
                            .disabled(stopping)
                            .tooltip("Stop the orchestrator and the step sessions it started")
                            .on_click(cx.listener(|this, _, window, cx| this.stop_orchestrator(window, cx))),
                    )
            }
            None => header.child(
                Button::new("plan-orchestrate")
                    .outline()
                    .small()
                    .icon(X::Sparkles)
                    .label("Orchestrate")
                    .tooltip("Start a session that runs this plan: it starts the steps as they unblock")
                    .on_click(cx.listener({
                        let plan = plan.clone();
                        move |this, _, window, cx| {
                            confirm_orchestrator(cx.weak_entity(), this.store.clone(), plan.clone(), |_, _| {}, window, cx);
                        }
                    })),
            ),
        };
        header = header
            .child(
                Button::new("plan-start-all")
                    .outline()
                    .small()
                    .icon(IconName::Play)
                    .label(format!("Start unblocked ({startable})"))
                    .disabled(startable == 0)
                    .tooltip("Start a session on each step that waits on nothing unfinished")
                    .on_click(cx.listener(|this, _, window, cx| this.start_unblocked(window, cx))),
            )
            .child(
                Button::new("plan-add")
                    .primary()
                    .small()
                    .icon(IconName::Plus)
                    .label("Add step")
                    .on_click(cx.listener(|this, _, window, cx| this.add_step(window, cx))),
            );
        header.into_any_element()
    }
}

impl Render for PlanView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_positions(cx);
        self.sync_panel(window, cx);
        let root = v_flex().size_full().track_focus(&self.focus);
        let plan = self.card.as_ref().and_then(|id| self.store.read(cx).card(id)).cloned();
        let Some(plan) = plan else {
            return root.child(page_header("Plan", None, cx)).child(
                empty_state(X::Workflow, "This card is gone", "It was deleted, or it belongs to another project.", cx).child(
                    Button::new("plan-back")
                        .outline()
                        .small()
                        .label("Back to the board")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Board)))),
                ),
            );
        };
        let header = self.render_header(&plan, cx);
        let has_steps = model::plan_progress(&self.store.read(cx).cards, &plan.id).is_some();
        let body = if has_steps {
            h_flex().flex_1().min_h_0().w_full().child(self.render_field(cx)).children(self.render_panel(cx))
        } else {
            h_flex().flex_1().min_h_0().w_full().child(
                empty_state(
                    X::Workflow,
                    "No steps yet",
                    "Break this card into steps. Arrows say which step waits on which; steps that wait on nothing can start at once.",
                    cx,
                )
                .child(
                    Button::new("plan-add-first")
                        .primary()
                        .small()
                        .icon(IconName::Plus)
                        .label("Add step")
                        .on_click(cx.listener(|this, _, window, cx| this.add_step(window, cx))),
                ),
            )
        };
        root.child(header).child(body)
    }
}
