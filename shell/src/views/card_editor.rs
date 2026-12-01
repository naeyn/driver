//! Create / edit a card: title, Markdown description (write/preview), acceptance notes, the
//! cards it depends on, the card it is a step of, and the model and effort its sessions use.

use std::cell::Cell;

use gpui_kit::component::{
    ActiveTheme as _, IndexPath, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    select::{Select, SelectEvent, SelectState},
    text::TextView,
    v_flex, WindowExt as _,
};
use gpui_kit::*;
use gpui_kit::prelude::*;

use super::common::*;
use super::start_session::{MODELS, effort_at, effort_index};
use crate::core::*;
use crate::store::{self, Store};

/// Called with the new card's id once the core created it.
pub type OnCreated = Box<dyn FnOnce(CardId, &mut App)>;

pub struct CardEditor {
    store: Entity<Store>,
    card: Option<Card>,
    title: Entity<InputState>,
    description: Entity<TextareaState>,
    acceptance: Entity<TextareaState>,
    column: Entity<SelectState<Vec<SharedString>>>,
    /// The cards this one depends on, as edited; `deps_before` is what the card had (ids of
    /// deleted cards left out).
    deps: Vec<CardId>,
    deps_before: Vec<CardId>,
    /// "id · title" of the cards that may be added (`model::board::dependency_candidates`).
    dep_picker: Entity<SelectState<Vec<SharedString>>>,
    /// "Step of": `NO_PARENT` or "id · title" of a card this one may be a step of; `parent_before`
    /// is what it started on, so an untouched picker sends nothing.
    parent: Entity<SelectState<Vec<SharedString>>>,
    parent_before: Option<CardId>,
    /// Model and effort for sessions on this card ([`card_model_choices`], [`card_effort_choices`]);
    /// a row is sent only when it differs from the one the editor opened on.
    model: Entity<SelectState<Vec<SharedString>>>,
    models: Vec<Option<String>>,
    model_before: usize,
    effort: Entity<SelectState<Vec<SharedString>>>,
    effort_before: usize,
    preview: bool,
    error: Option<SharedString>,
    /// Called with the new card's id once the core created it (the board selects it).
    on_created: Option<OnCreated>,
    /// The draft went to the core; later submits (the same Enter seen twice) do nothing.
    sent: bool,
    _subs: Vec<Subscription>,
}

/// The "Step of" picker's first row.
const NO_PARENT: &str = "None";

/// The card's model picker: "Project default", the listed models, and the card's own model when
/// the list lacks it (an agent may name any). Returns the labels, their values and `current`'s row.
pub fn card_model_choices(current: Option<&str>) -> (Vec<SharedString>, Vec<Option<String>>, usize) {
    let mut values: Vec<Option<String>> =
        std::iter::once(None).chain(MODELS.iter().filter(|m| **m != "default").map(|m| Some(m.to_string()))).collect();
    if let Some(m) = current.filter(|m| !values.iter().any(|v| v.as_deref() == Some(*m))) {
        values.push(Some(m.to_string()));
    }
    let labels = values.iter().map(|v| v.clone().map_or_else(|| SharedString::from("Project default"), SharedString::from)).collect();
    let row = values.iter().position(|v| v.as_deref() == current).unwrap_or(0);
    (labels, values, row)
}

/// The card's effort picker; rows as [`effort_at`] / [`effort_index`] count them.
pub fn card_effort_choices() -> Vec<SharedString> {
    std::iter::once(SharedString::from("Project default")).chain(Effort::ALL.iter().map(|e| SharedString::from(e.as_str()))).collect()
}

/// The "Step of" choices for card `id` (`None`: a new card), and the row of `current`.
fn parent_items(store: &Entity<Store>, id: Option<&str>, current: Option<&str>, cx: &App) -> (Vec<SharedString>, usize) {
    let cards = &store.read(cx).cards;
    let mut items = vec![SharedString::from(NO_PARENT)];
    let mut row = 0;
    for c in crate::model::board::parent_candidates(cards, id) {
        if Some(c.id.as_str()) == current {
            row = items.len();
        }
        items.push(format!("{} · {}", c.id, c.title).into());
    }
    (items, row)
}

/// The card id in a picker value ("id · title"); `None` for [`NO_PARENT`].
fn picked_id(v: &str) -> Option<CardId> {
    (v != NO_PARENT).then(|| v.split_once(" · ").map_or(v, |(id, _)| id).to_string())
}

impl CardEditor {
    fn new(store: Entity<Store>, card: Option<Card>, column: Column, parent: Option<CardId>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (t, d, a) = card
            .as_ref()
            .map(|c| (c.title.clone(), c.description_md.clone(), c.acceptance_md.clone()))
            .unwrap_or_default();
        let title = cx.new(|cx| InputState::new(window, cx).placeholder("What should be done?").default_value(t));
        let description = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Context, constraints, links. Markdown.")
                .default_value(d)
                .soft_wrap(true)
                .rows(7)
        });
        let acceptance = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("- [ ] How we know it is done")
                .default_value(a)
                .soft_wrap(true)
                .rows(4)
        });
        let labels: Vec<SharedString> = Column::ALL.iter().map(|c| c.label().into()).collect();
        let column = cx.new(|cx| SelectState::new(labels, Some(IndexPath::new(column.index())), window, cx));
        let deps: Vec<CardId> = {
            let cards = &store.read(cx).cards;
            card.iter().flat_map(|c| c.depends_on.iter()).filter(|d| cards.iter().any(|c| &c.id == *d)).cloned().collect()
        };
        let items = dep_items(&store, card.as_ref().map(|c| c.id.as_str()), &deps, cx);
        let dep_picker = cx.new(|cx| SelectState::new(items, None, window, cx).searchable(true));
        let id = card.as_ref().map(|c| c.id.clone());
        let current_parent = card.as_ref().map_or(parent, |c| c.parent.clone());
        let (parent_labels, parent_row) = parent_items(&store, id.as_deref(), current_parent.as_deref(), cx);
        // A parent no longer on the board shows as none and is not sent unless changed.
        let parent_before = if card.is_some() { parent_labels.get(parent_row).and_then(|v| picked_id(v)) } else { None };
        let parent = cx.new(|cx| SelectState::new(parent_labels, Some(IndexPath::new(parent_row)), window, cx).searchable(true));
        let (model_labels, models, model_before) = card_model_choices(card.as_ref().and_then(|c| c.model.as_deref()));
        let model = cx.new(|cx| SelectState::new(model_labels, Some(IndexPath::new(model_before)), window, cx));
        let effort_before = effort_index(card.as_ref().and_then(|c| c.effort));
        let effort = cx.new(|cx| SelectState::new(card_effort_choices(), Some(IndexPath::new(effort_before)), window, cx));
        let mut subs = vec![cx.subscribe_in(&title, window, |this: &mut Self, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::Change => {
                if this.error.take().is_some() {
                    cx.notify();
                }
            }
            InputEvent::PressEnter { .. }
                if this.submit(window, cx) => {
                    window.close_dialog(cx);
                }
            _ => {}
        })];
        subs.push(cx.subscribe_in(&dep_picker, window, |this: &mut Self, _, ev: &SelectEvent<Vec<SharedString>>, window, cx| {
            let SelectEvent::Confirm(Some(v)) = ev else { return };
            let id = v.split_once(" · ").map_or(v.as_ref(), |(id, _)| id).to_string();
            if !this.deps.contains(&id) {
                this.deps.push(id);
            }
            this.refresh_deps(window, cx);
        }));
        Self {
            store,
            card,
            title,
            description,
            acceptance,
            column,
            deps_before: deps.clone(),
            deps,
            dep_picker,
            parent,
            parent_before,
            model,
            models,
            model_before,
            effort,
            effort_before,
            preview: false,
            error: None,
            on_created: None,
            sent: false,
            _subs: subs,
        }
    }

    /// Rebuilds the picker's choices after `deps` changed.
    fn refresh_deps(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let items = dep_items(&self.store, self.card.as_ref().map(|c| c.id.as_str()), &self.deps, cx);
        self.dep_picker.update(cx, |s, cx| {
            s.set_items(items, window, cx);
            s.set_selected_index(None, window, cx);
        });
        cx.notify();
    }

    /// Opens the editor as a dialog. `card` is `None` for a new card created in `column`.
    pub fn open<V: 'static>(
        store: Entity<Store>,
        card: Option<Card>,
        column: Column,
        on_created: Option<OnCreated>,
        window: &mut Window,
        cx: &mut Context<V>,
    ) {
        Self::open_with(store, card, column, None, on_created, window, cx);
    }

    /// Opens a new card as a step of `parent` (the plan's "Add step"), in Backlog.
    pub fn open_step<V: 'static>(store: Entity<Store>, parent: CardId, on_created: Option<OnCreated>, window: &mut Window, cx: &mut Context<V>) {
        Self::open_with(store, None, Column::Backlog, Some(parent), on_created, window, cx);
    }

    fn open_with<V: 'static>(
        store: Entity<Store>,
        card: Option<Card>,
        column: Column,
        parent: Option<CardId>,
        on_created: Option<OnCreated>,
        window: &mut Window,
        cx: &mut Context<V>,
    ) {
        let heading = match (&card, &parent) {
            (Some(_), _) => "Edit card",
            (None, Some(_)) => "New step",
            (None, None) => "New card",
        };
        let editor = cx.new(|cx| {
            let mut e = CardEditor::new(store, card, column, parent, window, cx);
            e.on_created = on_created;
            e
        });
        let first = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if first.replace(false) {
                let h = editor.read(cx).title.focus_handle(cx);
                h.focus(window, cx);
            }
            let is_new = editor.read(cx).card.is_none();
            let ok = editor.clone();
            dialog
                .title(heading)
                .w(px(680.))
                .child(editor.clone())
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().child(Button::new("cancel").label("Cancel").outline()))
                        .child(
                            DialogAction::new()
                                .child(Button::new("save").primary().label(if is_new { "Create card" } else { "Save" })),
                        ),
                )
                .on_ok(move |_, window, cx| ok.update(cx, |e, cx| e.submit(window, cx)))
        });
    }

    /// Validates and sends the draft. Returns whether the dialog may close.
    fn submit(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> bool {
        // Enter in the title reaches both the input (PressEnter) and the dialog (confirm);
        // without this guard one key press created the card twice.
        if self.sent {
            return true;
        }
        let title = self.title.read(cx).value().trim().to_string();
        if title.is_empty() {
            self.error = Some("A card needs a title.".into());
            cx.notify();
            return false;
        }
        let column = self.column.read(cx).selected_index(cx).and_then(|i| Column::from_index(i.row));
        let editing = self.card.is_some();
        let parent = self.parent.read(cx).selected_value().and_then(|v| picked_id(v));
        let model_row = self.model.read(cx).selected_index(cx).map_or(self.model_before, |i| i.row);
        let effort_row = self.effort.read(cx).selected_index(cx).map_or(self.effort_before, |i| i.row);
        // Editing sends what changed; creating sends what is set.
        let draft = CardDraft {
            title,
            description_md: self.description.read(cx).value().to_string(),
            acceptance_md: self.acceptance.read(cx).value().to_string(),
            column: if editing { None } else { column },
            depends_on: if editing { (self.deps != self.deps_before).then(|| self.deps.clone()) } else { (!self.deps.is_empty()).then(|| self.deps.clone()) },
            parent: if editing { (parent != self.parent_before).then_some(parent) } else { parent.map(Some) },
            model: if editing { (model_row != self.model_before).then(|| self.models.get(model_row).cloned().flatten()) } else { self.models.get(model_row).cloned().flatten().map(Some) },
            effort: if editing { (effort_row != self.effort_before).then(|| effort_at(effort_row)) } else { effort_at(effort_row).map(Some) },
        };
        let core = self.store.read(cx).core();
        self.sent = true;
        match &self.card {
            Some(card) => store::fire(&self.store, cx, "Saving the card", core.update_card(card.id.clone(), draft)),
            None => {
                let on_created = self.on_created.take();
                store::call(&self.store, cx, "Creating the card", core.create_card(draft), move |_, id, cx| {
                    if let Some(f) = on_created {
                        f(id, cx);
                    }
                })
            }
        }
        true
    }
}

fn field(label: &'static str, cx: &App) -> Div {
    v_flex().gap_1p5().child(section_label(label, cx))
}

/// The picker's choices: "id · title" of each card `id` may depend on.
fn dep_items(store: &Entity<Store>, id: Option<&str>, chosen: &[CardId], cx: &App) -> Vec<SharedString> {
    crate::model::board::dependency_candidates(&store.read(cx).cards, id, chosen).into_iter().map(|c| format!("{} · {}", c.id, c.title).into()).collect()
}

impl Render for CardEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let preview = self.preview;
        let desc_text = self.description.read(cx).value();
        let tabs = h_flex()
            .gap_1()
            .child(
                Button::new("write")
                    .ghost()
                    .xsmall()
                    .label("Write")
                    .selected(!preview)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preview = false;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("preview")
                    .ghost()
                    .xsmall()
                    .label("Preview")
                    .selected(preview)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preview = true;
                        cx.notify();
                    })),
            );
        let description = if preview {
            div()
                .id("desc-preview")
                .h(px(172.))
                .overflow_y_scroll()
                .px_3()
                .py_2()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .text_sm()
                .child(if desc_text.trim().is_empty() {
                    div().text_color(theme.muted_foreground).child("Nothing to preview.").into_any_element()
                } else {
                    TextView::markdown("desc-md", desc_text).selectable(true).into_any_element()
                })
                .into_any_element()
        } else {
            Textarea::new(&self.description).h(px(172.)).into_any_element()
        };
        let mut body = v_flex()
            .gap_4()
            .px_1()
            .child(
                field("Title", cx)
                    .child(Input::new(&self.title))
                    .children(self.error.clone().map(|e| div().text_xs().text_color(cx.theme().danger).child(e))),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(h_flex().justify_between().child(section_label("Description", cx)).child(tabs))
                    .child(description),
            )
            .child(field("Acceptance notes", cx).child(Textarea::new(&self.acceptance).h(px(100.))))
            .child(self.render_deps(cx))
            .child(
                h_flex()
                    .gap_4()
                    .items_start()
                    .child(
                        field("Step of", cx)
                            .flex_1()
                            .min_w_0()
                            .child(Select::new(&self.parent).small().search_placeholder("Search by id or title")),
                    )
                    .child(field("Model", cx).w(px(150.)).flex_none().child(Select::new(&self.model).small()))
                    .child(field("Effort", cx).w(px(150.)).flex_none().child(Select::new(&self.effort).small())),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("A step belongs to a larger card's plan. Model and effort apply to sessions started on this card unless the session picks its own."),
            );
        if self.card.is_none() {
            body = body.child(field("Column", cx).child(div().w(px(200.)).child(Select::new(&self.column).small())));
        } else if let Some(card) = &self.card {
            let theme = cx.theme();
            body = body.child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(card.id.clone())
                    .child("·")
                    .child(card.column.label())
                    .when(card.agent_authored, |d| d.child("·").child("Proposed by an agent"))
                    .when_some(card.follows.clone(), |d, f| d.child("·").child(format!("Follows up {f}"))),
            );
        }
        body
    }
}

impl CardEditor {
    /// "Depends on": a chip per chosen card (x removes it) and a searchable picker.
    fn render_deps(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let cards = &self.store.read(cx).cards;
        let mut chips = h_flex().gap_1p5().flex_wrap();
        for (ix, id) in self.deps.iter().enumerate() {
            let card = cards.iter().find(|c| &c.id == id);
            let done = card.is_some_and(|c| c.column == Column::Done);
            let title = card.map(|c| c.title.clone()).unwrap_or_default();
            chips = chips.child(
                h_flex()
                    .gap_1()
                    .pl_2()
                    .pr_0p5()
                    .py_0p5()
                    .max_w(px(300.))
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("#{id}")))
                    .child(div().truncate().text_color(theme.muted_foreground).child(title))
                    .when(done, |d| d.child(div().text_color(theme.success).child("done")))
                    .child(
                        Button::new(("dep-x", ix))
                            .ghost()
                            .xsmall()
                            .icon(gpui_kit::component::IconName::Close)
                            .tooltip("Remove this dependency")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if ix < this.deps.len() {
                                    this.deps.remove(ix);
                                }
                                this.refresh_deps(window, cx);
                            })),
                    ),
            );
        }
        field("Depends on", cx)
            .child(div().text_xs().text_color(theme.muted_foreground).child("Cards to finish first. A card waiting on open cards shows as blocked; nothing stops you from starting it."))
            .when(!self.deps.is_empty(), |d| d.child(chips))
            .child(div().w(px(360.)).child(Select::new(&self.dep_picker).small().placeholder("Add a card this one waits on").search_placeholder("Search by id or title")))
    }
}
