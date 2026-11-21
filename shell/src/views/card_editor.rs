//! Create / edit a card: title, Markdown description (write/preview) and acceptance notes.

use std::cell::Cell;

use gpui_kit::component::{
    ActiveTheme as _, IndexPath, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    select::{Select, SelectState},
    text::TextView,
    v_flex, WindowExt as _,
};
use gpui_kit::*;
use gpui_kit::prelude::*;

use super::common::*;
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
    preview: bool,
    error: Option<SharedString>,
    /// Called with the new card's id once the core created it (the board selects it).
    on_created: Option<OnCreated>,
    /// The draft went to the core; later submits (the same Enter seen twice) do nothing.
    sent: bool,
    _subs: Vec<Subscription>,
}

impl CardEditor {
    fn new(store: Entity<Store>, card: Option<Card>, column: Column, window: &mut Window, cx: &mut Context<Self>) -> Self {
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
        let subs = vec![cx.subscribe_in(&title, window, |this: &mut Self, _, ev: &InputEvent, window, cx| match ev {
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
        Self { store, card, title, description, acceptance, column, preview: false, error: None, on_created: None, sent: false, _subs: subs }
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
        let heading = if card.is_some() { "Edit card" } else { "New card" };
        let editor = cx.new(|cx| {
            let mut e = CardEditor::new(store, card, column, window, cx);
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
        let draft = CardDraft {
            title,
            description_md: self.description.read(cx).value().to_string(),
            acceptance_md: self.acceptance.read(cx).value().to_string(),
            column: if self.card.is_none() { column } else { None },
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
            .child(field("Acceptance notes", cx).child(Textarea::new(&self.acceptance).h(px(100.))));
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
