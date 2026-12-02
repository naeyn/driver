//! Board: five columns of cards, keyboard cursor, drag & drop, context menu, card editor and
//! the Start session dialog.

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, WindowExt as _, button::Button, button::ButtonVariant, button::ButtonVariants as _, h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt as _, PopupMenuItem},
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::*;
use gpui_kit::prelude::*;

use super::card_editor::CardEditor;
use super::common::*;
use super::start_session::StartSessionForm;
use crate::actions::*;
use crate::actions::StartSession;
use crate::assets::X;
use crate::core::*;
use crate::model::board::{self as model, Cursor, Dir};
use crate::store::{self, Store};

#[derive(Clone)]
struct DraggedCard {
    id: CardId,
    title: SharedString,
}

struct DragPreview {
    title: SharedString,
}

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w(px(240.))
            .px_3()
            .py_2()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().primary)
            .bg(cx.theme().popover)
            .shadow_lg()
            .text_sm()
            .opacity(0.92)
            .child(self.title.clone())
    }
}

pub struct BoardView {
    store: Entity<Store>,
    focus: FocusHandle,
    cursor: Cursor,
    /// Card the cursor sits on, so the cursor follows the card when it moves.
    selected: Option<CardId>,
    /// A card just created here: selected as soon as its `CardUpserted` has arrived.
    pending_select: Option<CardId>,
    /// Sideways scroll of a board wider than the window.
    board_scroll: ScrollHandle,
    /// The empty board's "describe the work" prompt (reverse mode); made on first render.
    reverse_prompt: Option<Entity<InputState>>,
    /// Steps are folded into their parent card ([`model::fold`]): only the parent shows.
    fold_steps: bool,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for BoardView {}

impl Focusable for BoardView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

pub fn is_double_click(ev: &ClickEvent) -> bool {
    matches!(ev, ClickEvent::Mouse(m) if m.down.click_count >= 2)
}

impl BoardView {
    pub fn new(store: Entity<Store>, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.observe(&store, |this, _, cx| {
            this.sync_cursor(cx);
            cx.notify();
        })];
        Self {
            store,
            focus: cx.focus_handle(),
            cursor: Cursor::default(),
            selected: None,
            pending_select: None,
            board_scroll: ScrollHandle::new(),
            reverse_prompt: None,
            fold_steps: false,
            _subs: subs,
        }
    }

    fn toggle_fold(&mut self, cx: &mut Context<Self>) {
        self.fold_steps = !self.fold_steps;
        self.sync_cursor(cx);
        cx.notify();
    }

    fn open_plan(&mut self, id: &str, cx: &mut Context<Self>) {
        cx.emit(Nav::Go(Route::Plan(id.to_string())));
    }

    /// Asks, starts an orchestrator of the card's plan and shows the plan.
    fn orchestrate(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(card) = self.store.read(cx).card(id).cloned() else { return };
        let plan = card.id.clone();
        super::plan::confirm_orchestrator(
            cx.weak_entity(),
            self.store.clone(),
            card,
            move |_, cx| cx.emit(Nav::Go(Route::Plan(plan.clone()))),
            window,
            cx,
        );
    }

    fn reverse_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some(p) = &self.reverse_prompt {
            return p.clone();
        }
        let p = cx.new(|cx| InputState::new(window, cx).placeholder("What should be built? For example: add CSV export to the reports page"));
        self._subs.push(cx.subscribe_in(&p, window, |this: &mut Self, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.start_reverse(window, cx);
            }
        }));
        self.reverse_prompt = Some(p.clone());
        p
    }

    /// Reverse mode from the empty board: the New session form with the prompt filled in (the
    /// user still picks backend and model there); the agent writes the cards.
    fn start_reverse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.reverse_prompt.as_ref().map(|p| p.read(cx).value().trim().to_string()).unwrap_or_default();
        let nav = cx.weak_entity();
        let prompt = self.reverse_prompt.clone();
        StartSessionForm::open_new(
            self.store.clone(),
            (!text.is_empty()).then_some(text),
            move |session, cx| {
                nav.update(cx, |_, cx| cx.emit(Nav::Go(Route::Session(session)))).ok();
                let _ = &prompt;
            },
            window,
            cx,
        );
    }

    fn render_reverse_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let prompt = self.reverse_prompt(window, cx);
        let theme = cx.theme().clone();
        v_flex()
            .flex_none()
            .mx_4()
            .mt_3()
            .p_4()
            .gap_3()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.5))
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(div().pt_0p5().child(Icon::new(X::Sparkles).small().text_color(theme.primary)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().font_weight(FontWeight::MEDIUM).child("The board is empty"))
                            .child(div().text_sm().text_color(theme.muted_foreground).child(
                                "Describe the work and an agent breaks it into cards on the board, then works through them (you review every change). Or add cards yourself: New card (N), then start a session on one (S).",
                            )),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&prompt)))
                    .child(
                        Button::new("reverse-start")
                            .primary()
                            .icon(X::Sparkles)
                            .label("New session")
                            .tooltip("Opens the New session form with this prompt (Ctrl+Shift+N)")
                            .on_click(cx.listener(|this, _, window, cx| this.start_reverse(window, cx))),
                    ),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(key_hint("ctrl-l", "type here", cx))
                    .child(key_hint("enter", "continue", cx))
                    .child(div().flex_1())
                    .child(
                        Button::new("reverse-import")
                            .ghost()
                            .small()
                            .icon(X::Import)
                            .label("Import from Claude Code history")
                            .tooltip("Turn earlier Claude Code sessions in this folder into cards")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Import)))),
                    ),
            )
    }

    /// The columns as shown: with folded steps left out.
    fn cols(&self, cx: &App) -> Vec<Vec<CardId>> {
        let cards = &self.store.read(cx).cards;
        let full = model::columns(cards);
        if self.fold_steps { model::fold(&full, cards) } else { full }
    }

    /// An index counted on the shown column (without `moved`) as the core counts it.
    fn core_index(&self, moved: &str, column: Column, index: usize, cx: &App) -> usize {
        if !self.fold_steps {
            return index;
        }
        let cards = &self.store.read(cx).cards;
        let full = model::columns(cards);
        model::unfold_index(&full, &model::fold(&full, cards), moved, column, index)
    }

    /// Keeps the cursor on the selected card after the board changes.
    fn sync_cursor(&mut self, cx: &App) {
        let cols = self.cols(cx);
        if let Some(id) = self.pending_select.take() {
            if Cursor::of(&cols, &id).is_some() {
                self.selected = Some(id);
            } else if self.store.read(cx).card(&id).is_none() {
                // Not arrived yet. A card that arrived folded away is not waited for.
                self.pending_select = Some(id);
            }
        }
        if let Some(c) = self.selected.as_ref().and_then(|id| Cursor::of(&cols, id)) {
            self.cursor = c;
        } else {
            self.cursor = self.cursor.clamp(&cols);
            self.selected = self.cursor.card(&cols).cloned();
        }
    }

    fn select(&mut self, id: &str, cx: &mut Context<Self>) {
        let cols = self.cols(cx);
        if let Some(c) = Cursor::of(&cols, id) {
            self.cursor = c;
            self.selected = Some(id.to_string());
            cx.notify();
        }
    }

    fn step(&mut self, dir: Dir, cx: &mut Context<Self>) {
        let cols = self.cols(cx);
        self.cursor = self.cursor.step(&cols, dir);
        self.selected = self.cursor.card(&cols).cloned();
        cx.notify();
    }

    fn move_selected(&mut self, dir: Dir, cx: &mut Context<Self>) {
        let cols = self.cols(cx);
        let Some(id) = self.cursor.card(&cols).cloned() else { return };
        if let Some((column, index)) = model::move_target(&cols, self.cursor, dir) {
            let index = self.core_index(&id, column, index, cx);
            self.move_card(id, column, index, cx);
        }
    }

    pub fn move_card(&mut self, id: CardId, column: Column, index: usize, cx: &mut Context<Self>) {
        self.selected = Some(id.clone());
        // Agents never set done, so the user learns here which cards are free to start now.
        let notice = {
            let cards = &self.store.read(cx).cards;
            let to_done = column == Column::Done && cards.iter().any(|c| c.id == id && c.column != Column::Done);
            if to_done { model::unblocked_notice(cards, std::slice::from_ref(&id)) } else { None }
        };
        let fut = self.store.read(cx).core().move_card(id, column, index);
        let Some(text) = notice else {
            store::fire(&self.store, cx, "Moving the card", fut);
            return;
        };
        store::call(&self.store, cx, "Moving the card", fut, move |this: &mut Self, _, cx| {
            this.store.update(cx, |s, cx| s.notice(NoticeLevel::Info, text, cx));
        });
    }

    fn selected_card(&self, cx: &App) -> Option<Card> {
        let cols = self.cols(cx);
        let id = self.cursor.card(&cols)?;
        self.store.read(cx).card(id).cloned()
    }

    pub fn new_card(&mut self, column: Column, window: &mut Window, cx: &mut Context<Self>) {
        let board = cx.weak_entity();
        let select: super::card_editor::OnCreated = Box::new(move |id, cx| {
            board
                .update(cx, |b, cx| {
                    b.pending_select = Some(id);
                    b.sync_cursor(cx);
                    cx.notify();
                })
                .ok();
        });
        CardEditor::open(self.store.clone(), None, column, Some(select), window, cx);
    }

    pub fn edit_card(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let card = self.store.read(cx).card(id).cloned();
        if let Some(card) = card {
            CardEditor::open(self.store.clone(), Some(card.clone()), card.column, None, window, cx);
        }
    }

    pub fn start_session(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let card = self.store.read(cx).card(id).cloned();
        if let Some(card) = card {
            let nav = cx.weak_entity();
            StartSessionForm::open(
                self.store.clone(),
                Some(card),
                move |session, cx| {
                    nav.update(cx, |_, cx| cx.emit(Nav::Go(Route::Session(session)))).ok();
                },
                window,
                cx,
            );
        }
    }

    /// Delete with confirmation. The core refuses while a session on the card is working.
    pub fn delete_card(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(card) = self.store.read(cx).card(id).cloned() else { return };
        let session = card.session_id.as_ref().and_then(|s| self.store.read(cx).session(s)).map(|s| (s.title.clone(), s.state));
        let weak = cx.weak_entity();
        let detail = match session {
            Some((title, state)) if state.is_active() => format!("Its session \"{title}\" is still working; stop it first or the core refuses."),
            Some((title, _)) => format!("Its session \"{title}\" stays in the session list."),
            None => "The card is removed from the board.".into(),
        };
        window.open_alert_dialog(cx, move |alert, _, _| {
            let weak = weak.clone();
            let id = card.id.clone();
            alert
                .title(format!("Delete \"{}\"?", card.title))
                .description(format!("{detail} This cannot be undone."))
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .centered()
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| {
                        let fut = this.store.read(cx).core().delete_card(id.clone());
                        store::fire(&this.store, cx, "Deleting the card", fut);
                    })
                    .ok();
                    true
                })
        });
    }

    /// The project manager's control in the header (start it, or its state with Open and Stop).
    fn render_manager(&self, cx: &mut Context<Self>) -> AnyElement {
        super::manager::manager_control(&self.store, cx)
    }

    fn open_session(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(s) = self.store.read(cx).card(id).and_then(|c| c.session_id.clone()) {
            cx.emit(Nav::Go(Route::Session(s)));
        }
    }

    /// `selected` is only true while the board has focus: an unfocused board shows no cursor.
    fn render_card(&self, card: &Card, selected: bool, column: Column, index: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let session = card.session_id.as_ref().and_then(|s| store.session(s));
        let id = card.id.clone();
        let weak = cx.weak_entity();
        let title: SharedString = card.title.clone().into();
        let border = if selected { theme.primary } else { theme.border };
        let drop_bg = theme.drop_target;

        let mut meta = h_flex().gap_2().min_w_0().child(
            div().text_xs().font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).child(card.id.clone()),
        );
        if let Some(f) = &card.follows {
            meta = meta.child(div().text_xs().text_color(theme.muted_foreground).truncate().child(format!("follows {f}")));
        }
        // Relations, derived from `depends_on`: open dependencies and the open cards waiting on this one.
        let blocked_by = model::blocked_by(&store.cards, card);
        let blocks = if card.column == Column::Done { 0 } else { model::blocks(&store.cards, &card.id).len() };
        if let Some(first) = blocked_by.first() {
            let more = if blocked_by.len() > 1 { format!(" +{}", blocked_by.len() - 1) } else { String::new() };
            meta = meta.child(div().text_xs().text_color(warn_text(cx)).truncate().child(format!("blocked by #{}{more}", first.id)));
        }
        if blocks > 0 {
            meta = meta.child(div().text_xs().text_color(theme.muted_foreground).truncate().child(format!("blocks {blocks}")));
        }
        // Plans: a step names its parent; a parent shows how far its steps are (click: the plan).
        let parent = card.parent.as_ref().and_then(|p| store.card(p));
        if let Some(p) = parent {
            meta = meta.child(div().text_xs().text_color(theme.muted_foreground).truncate().max_w(px(160.)).child(format!("step of {}", p.title)));
        }
        let progress = model::plan_progress(&store.cards, &card.id);
        if let Some((done, all)) = progress {
            let plan_id = card.id.clone();
            meta = meta.child(
                h_flex()
                    .id(SharedString::from(format!("plan-{}", card.id)))
                    .gap_1()
                    .px_1p5()
                    .rounded(px(4.))
                    .bg(theme.primary.opacity(0.1))
                    .text_xs()
                    .text_color(theme.primary)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.primary.opacity(0.2)))
                    .tooltip(|window, cx| gpui_kit::component::tooltip::Tooltip::new("Open the plan").build(window, cx))
                    .child(Icon::new(X::Workflow).xsmall().text_color(theme.primary))
                    .child(format!("{done}/{all} done"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_plan(&plan_id, cx);
                    })),
            );
        }
        // Ready cards that still wait on others are listed but de-emphasized.
        let dim = column == Column::Ready && !blocked_by.is_empty();
        if card.agent_authored {
            meta = meta.child(
                h_flex()
                    .gap_1()
                    .px_1p5()
                    .rounded(px(4.))
                    .bg(theme.magenta.opacity(0.14))
                    .text_xs()
                    .text_color(theme.magenta)
                    .child(Icon::new(IconName::Bot).xsmall().text_color(theme.magenta))
                    .child("Proposed"),
            );
        }
        let session_el = session.map(|s| {
            let mut row = h_flex().gap_1().child(state_pill(s.state, cx));
            if s.pending_permission.is_some() {
                row = row.child(Icon::new(IconName::TriangleAlert).xsmall().text_color(warn_text(cx)));
            }
            row
        });

        let mut desc = card.description_md.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
        if desc.len() > 90 {
            let mut cut = 90;
            while !desc.is_char_boundary(cut) {
                cut -= 1;
            }
            desc.truncate(cut);
            desc.push('…');
        }

        let menu_id = card.id.clone();
        let menu_weak = weak.clone();
        let has_session = card.session_id.is_some();
        let has_plan = progress.is_some();
        let orchestrating = model::orchestrator(&self.store.read(cx).sessions, &card.id).is_some();
        let parent_plan = parent.map(|p| (p.id.clone(), p.title.clone()));
        let theme = cx.theme();
        div()
            .id(SharedString::from(format!("card-{}", card.id)))
            .w_full()
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .rounded(theme.radius)
            .border_1()
            .when(selected, |d| d.border_2().p(px(11.)))
            .border_color(border)
            .bg(theme.background)
            .shadow_xs()
            .cursor_pointer()
            .hover(|s| s.bg(theme.list_hover))
            .when(dim, |d| d.opacity(0.6))
            .child(div().text_sm().font_weight(FontWeight::MEDIUM).line_height(rems(1.3)).child(title.clone()))
            .when(!desc.is_empty(), |d| d.child(div().text_xs().text_color(theme.muted_foreground).line_clamp(2).text_ellipsis().child(desc)))
            .child(h_flex().flex_wrap().justify_between().gap_x_2().gap_y_1().child(meta).children(session_el))
            .on_click(cx.listener({
                let id = id.clone();
                move |this, ev: &ClickEvent, window, cx| {
                    this.select(&id, cx);
                    window.focus(&this.focus, cx);
                    if is_double_click(ev) {
                        this.edit_card(&id, window, cx);
                    }
                }
            }))
            .on_drag(DraggedCard { id: id.clone(), title: title.clone() }, |d, _, _, cx| {
                cx.new(|_| DragPreview { title: d.title.clone() })
            })
            .drag_over::<DraggedCard>(move |s, _, _, _| s.border_color(drop_bg).bg(drop_bg.opacity(0.4)))
            .on_drop(cx.listener(move |this, d: &DraggedCard, _, cx| {
                let cols = this.cols(cx);
                let ix = model::drop_index(&cols, &d.id, column, index);
                let ix = this.core_index(&d.id, column, ix, cx);
                this.move_card(d.id.clone(), column, ix, cx);
            }))
            .context_menu(move |menu, _, _| {
                let mut menu = menu;
                let w = menu_weak.clone();
                let i = menu_id.clone();
                menu = menu.item(PopupMenuItem::new("Edit…").on_click(move |_, window, cx| {
                    w.update(cx, |b, cx| b.edit_card(&i, window, cx)).ok();
                }));
                let w = menu_weak.clone();
                let i = menu_id.clone();
                menu = menu.item(PopupMenuItem::new("Start session…").on_click(move |_, window, cx| {
                    w.update(cx, |b, cx| b.start_session(&i, window, cx)).ok();
                }));
                if has_session {
                    let w = menu_weak.clone();
                    let i = menu_id.clone();
                    menu = menu.item(PopupMenuItem::new("Open session").on_click(move |_, _, cx| {
                        w.update(cx, |b, cx| b.open_session(&i, cx)).ok();
                    }));
                }
                let w = menu_weak.clone();
                let i = menu_id.clone();
                menu = menu.item(PopupMenuItem::new(if has_plan { "Open plan" } else { "Plan steps…" }).on_click(move |_, _, cx| {
                    w.update(cx, |b, cx| b.open_plan(&i, cx)).ok();
                }));
                if has_plan && !orchestrating {
                    let w = menu_weak.clone();
                    let i = menu_id.clone();
                    menu = menu.item(PopupMenuItem::new("Orchestrate plan…").on_click(move |_, window, cx| {
                        w.update(cx, |b, cx| b.orchestrate(&i, window, cx)).ok();
                    }));
                }
                if let Some((pid, ptitle)) = parent_plan.clone() {
                    let w = menu_weak.clone();
                    let label = format!("Open plan of \"{}\"", truncate_chars(&ptitle, 32));
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                        w.update(cx, |b, cx| b.open_plan(&pid, cx)).ok();
                    }));
                }
                let w = menu_weak.clone();
                let i = menu_id.clone();
                menu = menu.item(PopupMenuItem::new("Delete…").on_click(move |_, window, cx| {
                    w.update(cx, |b, cx| b.delete_card(&i, window, cx)).ok();
                }));
                menu = menu.separator().label("Move to");
                for target in Column::ALL {
                    let w = menu_weak.clone();
                    let i = menu_id.clone();
                    let item = PopupMenuItem::new(target.label())
                        .disabled(target == column)
                        .on_click(move |_, _, cx| {
                            w.update(cx, |b, cx| {
                                // The end of the full column, folded steps included.
                                let len = model::columns(&b.store.read(cx).cards)[target.index()].len();
                                b.move_card(i.clone(), target, len, cx);
                            })
                            .ok();
                        });
                    menu = menu.item(item);
                }
                menu
            })
    }

    fn render_column(&self, column: Column, ids: &[CardId], focused: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let focused_col = focused && self.cursor.column == column.index();
        let cards: Vec<_> = ids
            .iter()
            .enumerate()
            .filter_map(|(i, id)| {
                let card = self.store.read(cx).card(id)?.clone();
                let selected = focused_col && self.cursor.row == i;
                Some(self.render_card(&card, selected, column, i, cx).into_any_element())
            })
            .collect();
        let len = ids.len();
        let theme = cx.theme();
        let drop_bg = theme.drop_target;
        let can_add = matches!(column, Column::Backlog | Column::Ready);
        v_flex()
            .flex_1()
            .min_w(px(COLUMN_MIN_W))
            .h_full()
            .rounded(theme.radius_lg)
            .bg(theme.secondary.opacity(0.5))
            .border_1()
            .border_color(theme.border.opacity(0.6))
            .child(
                h_flex()
                    .flex_none()
                    .h(px(40.))
                    .px_3()
                    .gap_2()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(column.label()))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(len.to_string()))
                    .child(div().flex_1())
                    .when(can_add, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("add-{}", column.index())))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Plus)
                                .tooltip("New card (n)")
                                .on_click(cx.listener(move |this, _, window, cx| this.new_card(column, window, cx))),
                        )
                    }),
            )
            .child(
                div()
                    .id(SharedString::from(format!("col-{}", column.index())))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .pb_2()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(cards)
                    // Dropping on empty space appends to the column.
                    .child(
                        div()
                            .id(SharedString::from(format!("col-end-{}", column.index())))
                            .flex_1()
                            .min_h(px(48.))
                            .rounded(theme.radius)
                            .drag_over::<DraggedCard>(move |s, _, _, _| s.bg(drop_bg.opacity(0.5)))
                            .on_drop(cx.listener(move |this, d: &DraggedCard, _, cx| {
                                let cols = this.cols(cx);
                                let ix = model::drop_index(&cols, &d.id, column, len);
                                let ix = this.core_index(&d.id, column, ix, cx);
                                this.move_card(d.id.clone(), column, ix, cx);
                            })),
                    ),
            )
    }
}

/// `s` cut to `n` characters, with "…" when cut.
pub fn truncate_chars(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((at, _)) => format!("{}…", &s[..at]),
        None => s.to_string(),
    }
}

/// Narrowest a board column gets; below that the board scrolls sideways.
const COLUMN_MIN_W: f32 = 190.;
const COLUMN_GAP: f32 = 12.;
const BOARD_PAD: f32 = 16.;

impl Render for BoardView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cols = self.cols(cx);
        let focused = self.focus.contains_focused(window, cx);
        let columns: Vec<_> = Column::ALL.iter().map(|c| self.render_column(*c, &cols[c.index()], focused, cx).into_any_element()).collect();
        let total = self.store.read(cx).cards.len();
        let has_plans = self.store.read(cx).cards.iter().any(|c| c.parent.is_some());
        let has_commits = self.store.read(cx).project.as_ref().is_none_or(|p| p.has_commits);
        // Wide enough for every column at its minimum: the scroll area then scrolls instead of
        // clipping the last columns of a narrow window.
        let n = Column::ALL.len() as f32;
        let board_min_w = n * COLUMN_MIN_W + (n - 1.) * COLUMN_GAP + 2. * BOARD_PAD;
        let narrow = window.viewport_size().width < px(1280.);
        let note = |icon: IconName, title: &'static str, text: String, cx: &App| {
            h_flex()
                .flex_none()
                .mx_4()
                .mt_3()
                .px_3()
                .py_2()
                .gap_3()
                .items_start()
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().secondary.opacity(0.5))
                .text_sm()
                .child(div().pt_0p5().child(gpui_kit::component::Icon::new(icon).small().text_color(cx.theme().muted_foreground)))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().font_weight(FontWeight::MEDIUM).child(title))
                        .child(div().text_color(cx.theme().muted_foreground).child(text)),
                )
        };
        let no_commits_note = (!has_commits).then(|| {
            note(
                IconName::Info,
                "This repository has no commits yet",
                "Implementer sessions branch off your latest commit, so commit once in your checkout first (for example `git commit --allow-empty -m \"Initial commit\"`). Advisor and Pair sessions work without one.".into(),
                cx,
            )
        });
        // Board keys are plain letters: the empty board's prompt sits outside the "Board" context
        // so typing in it never triggers them.
        let header = page_header("Board", Some(plural(total, "card", "cards").into()), cx).child(
            h_flex()
                .gap_3()
                .child(key_hint("n", "new", cx))
                .child(key_hint("enter", "edit", cx))
                .child(key_hint("s", "start session", cx))
                // Narrow windows keep the header on one line; the palette lists them all.
                .when(!narrow, |d| d.child(key_hint("alt-right", "move", cx)).child(key_hint("delete", "delete", cx)))
                .child(self.render_manager(cx))
                .when(has_plans, |d| {
                    d.child(
                        Button::new("fold-steps")
                            .ghost()
                            .small()
                            .icon(X::ListTree)
                            .label(if self.fold_steps { "Show steps" } else { "Fold steps" })
                            .selected(self.fold_steps)
                            .tooltip("Show only the parent of cards that are steps of a plan")
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_fold(cx))),
                    )
                })
                .child(
                    Button::new("new-card")
                        .primary()
                        .small()
                        .icon(IconName::Plus)
                        .label("New card")
                        .on_click(cx.listener(|this, _, window, cx| this.new_card(Column::Backlog, window, cx))),
                ),
        );
        let empty_prompt = (total == 0).then(|| self.render_reverse_prompt(window, cx));
        let theme = cx.theme();
        let board = v_flex()
            .id("board")
            .key_context("Board")
            .track_focus(&self.focus)
            .flex_1()
            .min_h_0()
            .on_action(cx.listener(|this, _: &FocusPrompt, window, cx| {
                if let Some(p) = this.reverse_prompt.clone().filter(|_| this.store.read(cx).cards.is_empty()) {
                    p.focus_handle(cx).focus(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NewCard, window, cx| {
                let col = Column::from_index(this.cursor.column).filter(|c| matches!(c, Column::Backlog | Column::Ready)).unwrap_or(Column::Backlog);
                this.new_card(col, window, cx)
            }))
            .on_action(cx.listener(|this, _: &EditCard, window, cx| {
                if let Some(c) = this.selected_card(cx) {
                    this.edit_card(&c.id, window, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &StartSession, window, cx| {
                if let Some(c) = this.selected_card(cx) {
                    this.start_session(&c.id, window, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &DeleteCard, window, cx| {
                if let Some(c) = this.selected_card(cx) {
                    this.delete_card(&c.id, window, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &OpenCardSession, _, cx| {
                if let Some(c) = this.selected_card(cx) {
                    this.open_session(&c.id, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.step(Dir::Up, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.step(Dir::Down, cx)))
            .on_action(cx.listener(|this, _: &SelectLeft, _, cx| this.step(Dir::Left, cx)))
            .on_action(cx.listener(|this, _: &SelectRight, _, cx| this.step(Dir::Right, cx)))
            .on_action(cx.listener(|this, _: &MoveCardUp, _, cx| this.move_selected(Dir::Up, cx)))
            .on_action(cx.listener(|this, _: &MoveCardDown, _, cx| this.move_selected(Dir::Down, cx)))
            .on_action(cx.listener(|this, _: &MoveCardLeft, _, cx| this.move_selected(Dir::Left, cx)))
            .on_action(cx.listener(|this, _: &MoveCardRight, _, cx| this.move_selected(Dir::Right, cx)))
            .child(
                // The columns fill the window and keep a minimum width; below that the board
                // scrolls sideways, with a visible scrollbar (shift + wheel or drag).
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div().id("board-scroll").size_full().overflow_x_scroll().track_scroll(&self.board_scroll).child(
                            h_flex()
                                .h_full()
                                .w_full()
                                .min_w(px(board_min_w))
                                .items_start()
                                .gap(px(COLUMN_GAP))
                                .p(px(BOARD_PAD))
                                .bg(theme.background)
                                .children(columns),
                        ),
                    )
                    .horizontal_scrollbar(&self.board_scroll),
            );
        v_flex().id("board-page").size_full().child(header).children(no_commits_note).children(empty_prompt).child(board)
    }
}
