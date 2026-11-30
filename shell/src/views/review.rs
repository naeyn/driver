//! Review view: file list plus a virtualized unified diff with hunk comments, in-place edits of
//! new-side lines, and the merge decision. The diff model lives in `crate::model::diff`.
//!
//! The view keeps the changeset `revision` it rendered. When a `changeset.updated` carries a
//! higher one (the agent committed, the branch was rebased, an edit was saved) it refetches the
//! diff and swaps it in, keeping drafted comments and collapsed files (docs/RPC.md §5).
//!
//! The review guide (`review.guide`) is a side panel: one stop at a time, its excerpts and
//! line notes jump into the diff, and the stop's lines are marked in the gutter.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    checkbox::Checkbox,
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    menu::{DropdownMenu as _, PopupMenuItem},
    scroll::ScrollableElement as _,
    spinner::Spinner,
    text::TextView,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::actions::*;
use crate::assets::X;
use crate::core::*;
use crate::Opts;
use crate::model::diff::{FileDiff, FileStatus, LineKind, ReviewModel, Row, splice_between};
use crate::model::highlight::{Lang, Tok, lang_for_path, tokenize};
use crate::store::{self, Store, StoreEvent};

const LINE_H: f32 = 20.;

/// Soft wrap of long diff lines (Alt+Z), shared by every review for the rest of the run.
static WRAP: AtomicBool = AtomicBool::new(false);

/// Frame-interval recorder for `--scroll-test`.
struct ScrollTest {
    last: Option<Instant>,
    frames: Vec<f32>,
    started: Instant,
    step: f32,
}

pub struct ReviewView {
    store: Entity<Store>,
    pub changeset_id: ChangesetId,
    model: ReviewModel,
    langs: Vec<Lang>,
    loading: bool,
    list: ListState,
    current_file: usize,
    /// The hunk Alt+J / Alt+K / a Comment click last landed on. It wins over "the hunk at the top
    /// of the viewport" while it is on screen: near the end of a diff the list cannot scroll a
    /// hunk to the top, so the top row would name the wrong hunk.
    hunk_cursor: Option<(usize, usize)>,
    files_scroll: ScrollHandle,
    comment_input: Entity<TextareaState>,
    editing: Option<(usize, usize, usize)>,
    edit_input: Entity<InputState>,
    merge_style: Option<MergeStyle>,
    /// Lines edited by the user in this review (saved to the core).
    edits_saved: usize,
    /// (path, new line, text) of every line the user edited here, so the marks survive a refetch.
    my_edits: Vec<(String, u32, String)>,
    /// The changeset revision the shown diff belongs to (0 before the first load).
    revision: u32,
    /// A refetch is in flight.
    fetching: bool,
    /// When the user last saved an edit; a revision bump right after is their own.
    last_edit: Option<Instant>,
    wrap: bool,
    /// A merge or discard the core has not answered yet (a merge first stops the agent, which
    /// takes seconds): the decision buttons wait and say so.
    deciding: Option<&'static str>,
    /// Cards the session created (still ready or backlog) the user marked "done with this
    /// merge": they move to done once the merge went through.
    done_with: std::collections::HashSet<CardId>,
    scroll_test: Option<ScrollTest>,
    /// The review guide as the core last told it, the panel shown, and the stop on screen.
    guide: Option<ReviewGuideState>,
    guide_open: bool,
    guide_stop: usize,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for ReviewView {}

impl Focusable for ReviewView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ReviewView {
    pub fn new(store: Entity<Store>, changeset_id: ChangesetId, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let comment_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Comment on this hunk. Enter adds it, Shift+Enter adds a line.")
                .soft_wrap(true)
                .auto_grow(2, 8)
                .submit_on_enter(true)
        });
        let edit_input = cx.new(|cx| InputState::new(window, cx));
        let list = ListState::new(0, ListAlignment::Top, px(400.));
        let weak = cx.entity().downgrade();
        list.set_scroll_handler(move |ev, _, cx| {
            let top = ev.visible_range.start;
            weak.update(cx, |this, cx| this.on_scrolled(top, cx)).ok();
        });
        let subs = vec![
            cx.observe(&store, |this: &mut Self, store, cx| {
                let rev = store.read(cx).changeset(&this.changeset_id).map(|c| c.revision);
                if let Some(rev) = rev {
                    if this.revision != 0 && rev > this.revision && !this.loading && !this.fetching {
                        this.refresh(cx);
                    }
                }
                cx.notify();
            }),
            cx.subscribe(&store, |this: &mut Self, _, ev: &StoreEvent, cx| {
                // Notifications may have been missed: the diff could be newer than the revision
                // the store shows, so refetch whatever we have.
                if matches!(ev, StoreEvent::Resynced) && !this.loading && !this.fetching {
                    this.refresh(cx);
                }
                if let StoreEvent::ReviewGuideDone { changeset_id, error } = ev {
                    if *changeset_id == this.changeset_id {
                        if let Some(e) = error {
                            this.store.update(cx, |s, cx| s.notice(NoticeLevel::Warning, format!("The review guide was not written: {e}"), cx));
                        }
                        this.fetch_guide(true, cx);
                    }
                }
            }),
            cx.subscribe_in(&comment_input, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { shift: false, .. } = ev {
                    this.add_comment(window, cx);
                }
            }),
            cx.subscribe_in(&edit_input, window, |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } => this.save_edit(window, cx),
                InputEvent::Blur => this.cancel_edit(window, cx),
                _ => {}
            }),
        ];
        let scroll_test = cx.global::<Opts>().scroll_test.then(|| ScrollTest { last: None, frames: Vec::new(), started: Instant::now(), step: 200. });
        let mut this = Self {
            store: store.clone(),
            changeset_id,
            model: ReviewModel::default(),
            langs: Vec::new(),
            loading: true,
            list,
            current_file: 0,
            hunk_cursor: None,
            files_scroll: ScrollHandle::new(),
            comment_input,
            editing: None,
            edit_input,
            merge_style: None,
            edits_saved: 0,
            my_edits: Vec::new(),
            revision: 0,
            fetching: false,
            last_edit: None,
            wrap: WRAP.load(Ordering::Relaxed),
            deciding: None,
            done_with: Default::default(),
            scroll_test,
            guide: None,
            guide_open: false,
            guide_stop: 0,
            focus: cx.focus_handle(),
            _subs: subs,
        };
        this.reload(cx);
        this.fetch_guide(false, cx);
        this
    }

    fn store_revision(&self, cx: &App) -> u32 {
        self.store.read(cx).changeset(&self.changeset_id).map(|c| c.revision).unwrap_or(0)
    }

    /// First load: replaces everything.
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        let rev = self.store_revision(cx);
        let fut = self.store.read(cx).core().changeset_diff(self.changeset_id.clone());
        store::call_or(
            &self.store,
            cx,
            "Loading the diff",
            fut,
            move |this: &mut Self, diff, cx| this.loaded(diff.files, rev, cx),
            |this: &mut Self, _, cx| {
                this.loading = false;
                cx.notify();
            },
        );
        cx.notify();
    }

    /// A newer revision: refetch and swap the diff in under the user's review.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.fetching = true;
        let rev = self.store_revision(cx);
        let fut = self.store.read(cx).core().changeset_diff(self.changeset_id.clone());
        store::call_or(
            &self.store,
            cx,
            "Reloading the diff",
            fut,
            move |this: &mut Self, diff, cx| this.refreshed(diff.files, rev, cx),
            |this: &mut Self, _, cx| {
                this.fetching = false;
                cx.notify();
            },
        );
    }

    fn loaded(&mut self, files: Vec<FileDiff>, revision: u32, cx: &mut Context<Self>) {
        self.model = ReviewModel::from_files(files);
        self.mark_my_edits();
        self.langs = self.model.files.iter().map(|f| lang_for_path(f.path())).collect();
        self.loading = false;
        self.revision = revision;
        self.editing = None;
        self.list.reset(self.model.rows().len());
        self.current_file = 0;
        self.hunk_cursor = None;
        if let Some(t) = self.scroll_test.as_mut() {
            t.started = Instant::now();
        }
        self.catch_up(cx);
        cx.notify();
    }

    fn refreshed(&mut self, files: Vec<FileDiff>, revision: u32, cx: &mut Context<Self>) {
        self.fetching = false;
        let drafts = self.model.comment_count();
        let old_rows = self.model.rows().to_vec();
        let dropped = self.model.replace_files(files);
        self.mark_my_edits();
        let (range, count) = splice_between(&old_rows, self.model.rows());
        if !range.is_empty() || count > 0 {
            self.list.splice(range, count);
        }
        self.langs = self.model.files.iter().map(|f| lang_for_path(f.path())).collect();
        self.editing = None;
        self.current_file = self.current_file.min(self.model.files.len().saturating_sub(1));
        self.hunk_cursor = None;
        let own = self.last_edit.is_some_and(|t| t.elapsed().as_secs() < 5);
        let previous = std::mem::replace(&mut self.revision, revision);
        if previous != 0 && previous != revision && !own {
            let text = if dropped > 0 {
                Some((NoticeLevel::Warning, format!("The diff changed (revision {revision}). {dropped} draft comment(s) were dropped: their file is no longer in the diff.")))
            } else if drafts > 0 {
                Some((NoticeLevel::Info, format!("The diff changed (revision {revision}). Your {drafts} draft comment(s) were kept.")))
            } else {
                None
            };
            if let Some((level, text)) = text {
                self.store.update(cx, |_, cx| cx.emit(StoreEvent::Notice { level, text }));
            }
        }
        self.catch_up(cx);
        cx.notify();
    }

    /// Another bump may have arrived while the diff was in flight.
    fn catch_up(&mut self, cx: &mut Context<Self>) {
        if self.store_revision(cx) > self.revision {
            self.refresh(cx);
        }
    }

    fn mark_my_edits(&mut self) {
        for (path, new_no, text) in &self.my_edits {
            for f in self.model.files.iter_mut().filter(|f| f.path() == path) {
                for l in f.hunks.iter_mut().flat_map(|h| h.lines.iter_mut()) {
                    if l.new_no == Some(*new_no) && l.kind != LineKind::Removed && &l.text == text {
                        l.user_edited = true;
                    }
                }
            }
        }
    }

    fn toggle_wrap(&mut self, cx: &mut Context<Self>) {
        self.wrap = !self.wrap;
        WRAP.store(self.wrap, Ordering::Relaxed);
        self.list.remeasure();
        cx.notify();
    }

    /// Applies a model change and splices only the rows that changed into the list.
    fn mutate<R>(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut ReviewModel) -> R) -> R {
        let old = self.model.rows().to_vec();
        let r = f(&mut self.model);
        let (range, count) = splice_between(&old, self.model.rows());
        if !range.is_empty() || count > 0 {
            self.list.splice(range, count);
        }
        cx.notify();
        r
    }

    fn on_scrolled(&mut self, top: usize, cx: &mut Context<Self>) {
        if let Some(f) = self.model.file_of_row(top) {
            if f != self.current_file {
                self.current_file = f;
                self.files_scroll.scroll_to_item(f);
                cx.notify();
            }
        }
    }

    // ---- navigation ------------------------------------------------------------------------

    fn top_row(&self) -> usize {
        self.list.logical_scroll_top().item_ix
    }

    fn scroll_to_row(&mut self, row: usize, cx: &mut Context<Self>) {
        self.list.scroll_to(ListOffset { item_ix: row, offset_in_item: px(0.) });
        if let Some(f) = self.model.file_of_row(row) {
            self.current_file = f;
            self.files_scroll.scroll_to_item(f);
        }
        cx.notify();
    }

    fn go_file(&mut self, file: usize, cx: &mut Context<Self>) {
        if let Some(row) = self.model.file_row(file) {
            self.scroll_to_row(row, cx);
        }
    }

    fn step_file(&mut self, delta: isize, cx: &mut Context<Self>) {
        let n = self.model.files.len();
        if n == 0 {
            return;
        }
        let f = (self.current_file as isize + delta).clamp(0, n as isize - 1) as usize;
        self.go_file(f, cx);
    }

    /// Row of the hunk cursor, if it is set and its header is on screen.
    fn visible_cursor_row(&self) -> Option<usize> {
        let (file, hunk) = self.hunk_cursor?;
        let row = self.model.rows().iter().position(|r| *r == Row::Hunk { file, hunk })?;
        let b = self.list.bounds_for_item(row)?;
        let vp = self.list.viewport_bounds();
        (b.bottom() > vp.top() && b.top() < vp.bottom()).then_some(row)
    }

    /// The hunk cursor while visible, else the hunk the viewport starts in (or the first one below).
    fn current_hunk(&self) -> Option<(usize, usize)> {
        if self.visible_cursor_row().is_some() {
            return self.hunk_cursor;
        }
        let rows = self.model.rows();
        rows[self.top_row().min(rows.len().saturating_sub(1))..].iter().find_map(|r| match *r {
            Row::Hunk { file, hunk } | Row::Line { file, hunk, .. } | Row::Comment { file, hunk, .. } | Row::Composer { file, hunk } => Some((file, hunk)),
            _ => None,
        })
    }

    fn step_hunk(&mut self, forward: bool, cx: &mut Context<Self>) {
        let rows = self.model.rows();
        let from = self.visible_cursor_row().unwrap_or_else(|| self.top_row());
        if let Some(row) = hunk_target(rows, from, forward) {
            if let Row::Hunk { file, hunk } = rows[row] {
                self.hunk_cursor = Some((file, hunk));
            }
            // Keep the file header in view when jumping to a file's first hunk.
            let row = if row > 0 && matches!(rows[row - 1], Row::File { .. }) { row - 1 } else { row };
            self.scroll_to_row(row, cx);
        }
    }

    // ---- review guide ------------------------------------------------------------------------

    /// Fetches the stored guide quietly (a core without guides shows no panel). `fresh`: it
    /// was just written, so the tour starts at its first stop and the panel opens.
    fn fetch_guide(&mut self, fresh: bool, cx: &mut Context<Self>) {
        let fut = self.store.read(cx).core().review_guide(self.changeset_id.clone());
        cx.spawn(async move |this, cx| {
            if let Ok(g) = fut.await {
                this.update(cx, |this, cx| {
                    if fresh && g.guide.is_some() {
                        this.guide_stop = 0;
                        this.guide_open = true;
                    }
                    this.guide = Some(g);
                    this.clamp_guide_stop();
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn write_guide(&mut self, cx: &mut Context<Self>) {
        if self.guide.as_ref().is_some_and(|g| g.writing) {
            return;
        }
        self.guide_open = true;
        if let Some(g) = &mut self.guide {
            g.writing = true;
            g.error = None;
        }
        let fut = self.store.read(cx).core().write_review_guide(self.changeset_id.clone());
        store::call_or(
            &self.store,
            cx,
            "Writing the review guide",
            fut,
            |this: &mut Self, g, cx| {
                // A fast core may have finished already: keep what `review.guide_done` fetched.
                if this.guide.as_ref().is_none_or(|old| old.writing) {
                    this.guide = Some(g);
                }
                cx.notify();
            },
            |this: &mut Self, _, cx| {
                if let Some(g) = &mut this.guide {
                    g.writing = false;
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn toggle_guide(&mut self, cx: &mut Context<Self>) {
        if self.guide.as_ref().is_some_and(|g| g.guide.is_some() || g.writing || g.error.is_some()) {
            self.guide_open = !self.guide_open;
            cx.notify();
        } else {
            self.write_guide(cx);
        }
    }

    fn clamp_guide_stop(&mut self) {
        let n = self.guide.as_ref().and_then(|g| g.guide.as_ref()).map_or(0, |g| g.stops.len());
        self.guide_stop = self.guide_stop.min(n.saturating_sub(1));
    }

    fn current_stop(&self) -> Option<&GuideStop> {
        self.guide.as_ref()?.guide.as_ref()?.stops.get(self.guide_stop)
    }

    /// Shows stop `ix` and scrolls the diff to its first excerpt.
    fn go_stop(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.guide_stop = ix;
        self.clamp_guide_stop();
        if let Some(e) = self.current_stop().and_then(|s| s.excerpts.first()).cloned() {
            self.jump_to_line(&e.path, e.start_line, cx);
        }
        cx.notify();
    }

    fn step_stop(&mut self, delta: isize, cx: &mut Context<Self>) {
        let ix = (self.guide_stop as isize + delta).max(0) as usize;
        self.go_stop(ix, cx);
    }

    /// Scrolls the diff to `line` of `path`, with a few lines of context above it.
    fn jump_to_line(&mut self, path: &str, line: u32, cx: &mut Context<Self>) {
        let Some(row) = self.model.row_of_line(path, line) else {
            self.store.update(cx, |s, cx| s.notice(NoticeLevel::Info, format!("{path} is not in this diff any more."), cx));
            return;
        };
        let header = self.model.file_of_path(path).and_then(|f| self.model.file_row(f)).unwrap_or(0);
        self.scroll_to_row(row.saturating_sub(3).max(header), cx);
    }

    /// Whether the current stop covers this line (`Some(true)`: a note sits on it). Only while
    /// the guide panel is open.
    fn guide_mark(&self, file: usize, old_no: Option<u32>, new_no: Option<u32>) -> Option<bool> {
        if !self.guide_open {
            return None;
        }
        let f = self.model.files.get(file)?;
        let n = if f.new_path.is_none() { old_no } else { new_no }?;
        let stop = self.current_stop()?;
        stop.excerpts
            .iter()
            .filter(|e| f.new_path.as_deref() == Some(e.path.as_str()) || f.old_path.as_deref() == Some(e.path.as_str()))
            .filter(|e| (e.start_line..=e.end_line).contains(&n))
            .map(|e| e.notes.iter().any(|x| x.line == n))
            .reduce(|a, b| a || b)
    }

    fn render_guide(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let state = self.guide.clone().unwrap_or(ReviewGuideState { guide: None, stale: false, writing: false, error: None });
        let writing = state.writing;
        let mut body = v_flex().id("guide-body").flex_1().min_h_0().overflow_y_scroll().px_3().py_2().gap_2();
        if writing {
            body = body.child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .text_color(muted)
                    .child(Spinner::new().xsmall())
                    .child(if state.guide.is_some() { "Rewriting the guide…" } else { "Writing the guide… This reads the whole diff and takes a minute or two." }),
            );
        }
        if let Some(e) = &state.error {
            body = body.child(
                v_flex()
                    .gap_1()
                    .p_2()
                    .rounded(theme.radius)
                    .bg(theme.danger.opacity(0.1))
                    .text_xs()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("The guide could not be written"))
                    .child(div().text_color(muted).child(e.clone())),
            );
        }
        if state.stale && !writing {
            body = body.child(
                h_flex()
                    .gap_2()
                    .p_2()
                    .rounded(theme.radius)
                    .bg(theme.warning.opacity(0.12))
                    .text_xs()
                    .child(Icon::new(X::TriangleAlert).xsmall().text_color(theme.warning))
                    .child(div().flex_1().child("The changeset changed since this guide was written."))
                    .child(Button::new("guide-rewrite-stale").xsmall().outline().label("Rewrite guide").on_click(cx.listener(|this, _, _, cx| this.write_guide(cx)))),
            );
        }
        let guide = state.guide.clone();
        let stops = guide.as_ref().map_or(0, |g| g.stops.len());
        if let Some(stop) = guide.as_ref().and_then(|g| g.stops.get(self.guide_stop)).cloned() {
            let ix = self.guide_stop;
            let mut card = v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .text_color(muted)
                        .child(format!("STOP {} OF {stops}", ix + 1))
                        .when(stop.attention != Attention::None, |d| d.child(pill(stop.attention.as_str(), attention_color(stop.attention, cx), cx)))
                        .when(stop.mechanical, |d| d.child(pill("mechanical", muted, cx))),
                )
                .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(stop.title.clone()))
                .when(!stop.summary.is_empty(), |d| {
                    d.child(div().text_sm().child(TextView::markdown(SharedString::from(format!("guide-summary-{ix}")), stop.summary.clone()).selectable(true)))
                });
            for (ei, e) in stop.excerpts.iter().enumerate() {
                let (path, start) = (e.path.clone(), e.start_line);
                let range = if e.start_line == e.end_line { format!("{}", e.start_line) } else { format!("{}-{}", e.start_line, e.end_line) };
                let mut ex = v_flex().gap_1().child(
                    div()
                        .id(("guide-excerpt", ei))
                        .text_xs()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.link)
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .child(format!("{}:{range}", e.path))
                        .on_click(cx.listener(move |this, _, _, cx| this.jump_to_line(&path, start, cx))),
                );
                for (ni, n) in e.notes.iter().enumerate() {
                    let (path, line) = (e.path.clone(), n.line);
                    ex = ex.child(
                        h_flex()
                            .id(("guide-note", ei * 1000 + ni))
                            .items_start()
                            .gap_2()
                            .pl_2()
                            .text_xs()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.list_hover))
                            .child(div().flex_none().w(px(40.)).text_right().text_color(theme.link).child(format!("L{}", n.line)))
                            .child(div().flex_1().min_w_0().child(n.note.clone()))
                            .on_click(cx.listener(move |this, _, _, cx| this.jump_to_line(&path, line, cx))),
                    );
                }
                card = card.child(ex);
            }
            body = body.child(card);
        } else if guide.is_some() {
            body = body.child(div().text_sm().text_color(muted).child("The guide has no stops: the diff is empty."));
        }
        // Open questions close the tour.
        let questions = guide.as_ref().map(|g| g.questions.clone()).unwrap_or_default();
        if stops > 0 && self.guide_stop + 1 == stops && !questions.is_empty() {
            body = body.child(section_label("OPEN QUESTIONS", cx)).children(questions.into_iter().map(|q| div().text_sm().child(format!("• {q}"))));
        }
        let footer = guide.as_ref().map(|g| {
            h_flex()
                .px_3()
                .py_2()
                .gap_2()
                .border_t_1()
                .border_color(theme.border)
                .child(
                    Button::new("guide-prev")
                        .xsmall()
                        .ghost()
                        .icon(IconName::ChevronLeft)
                        .disabled(self.guide_stop == 0)
                        .tooltip("Previous stop")
                        .on_click(cx.listener(|this, _, _, cx| this.step_stop(-1, cx))),
                )
                .child(
                    Button::new("guide-next")
                        .xsmall()
                        .outline()
                        .icon(IconName::ChevronRight)
                        .label("Next stop")
                        .disabled(self.guide_stop + 1 >= stops)
                        .on_click(cx.listener(|this, _, _, cx| this.step_stop(1, cx))),
                )
                .child(div().flex_1())
                .child(div().text_xs().text_color(muted).child(format!("revision {} · ${:.2}", g.revision, g.cost_usd)))
        });
        v_flex()
            .id("review-guide")
            .w(px(340.))
            .flex_none()
            .h_full()
            .border_l_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .px_3()
                    .h(px(34.))
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(muted)
                    .child(Icon::new(X::BookOpen).xsmall())
                    .child("REVIEW GUIDE")
                    .child(div().flex_1())
                    .child(
                        Button::new("guide-rewrite")
                            .xsmall()
                            .ghost()
                            .icon(X::RotateCcw)
                            .tooltip(if guide.is_some() { "Rewrite guide" } else { "Write guide" })
                            .loading(writing)
                            .disabled(writing)
                            .on_click(cx.listener(|this, _, _, cx| this.write_guide(cx))),
                    )
                    .child(Button::new("guide-close").xsmall().ghost().icon(IconName::Close).tooltip("Hide the guide").on_click(cx.listener(|this, _, _, cx| {
                        this.guide_open = false;
                        cx.notify();
                    }))),
            )
            .child(body)
            .children(footer)
    }

    // ---- comments ----------------------------------------------------------------------------

    fn open_composer(&mut self, file: usize, hunk: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.hunk_cursor = Some((file, hunk));
        self.mutate(cx, |m| m.open_composer(file, hunk));
        self.comment_input.update(cx, |s, cx| s.set_value("", window, cx));
        let h = self.comment_input.focus_handle(cx);
        h.focus(window, cx);
        if let Some(row) = self.model.rows().iter().position(|r| *r == Row::Composer { file, hunk }) {
            self.list.scroll_to_reveal_item(row);
        }
    }

    fn comment_current_hunk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((f, h)) = self.current_hunk() {
            self.open_composer(f, h, window, cx);
        }
    }

    fn add_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((f, h)) = self.model.composer() else {
            return;
        };
        let text = self.comment_input.read(cx).value().to_string();
        if self.mutate(cx, |m| m.add_comment(f, h, &text)) {
            self.comment_input.update(cx, |s, cx| s.set_value("", window, cx));
            window.focus(&self.focus, cx);
        }
    }

    fn close_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mutate(cx, |m| m.close_composer());
        window.focus(&self.focus, cx);
    }

    // ---- in-place edits ----------------------------------------------------------------------

    fn start_edit(&mut self, file: usize, hunk: usize, line: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.model.files.get(file).and_then(|f| f.hunks.get(hunk)).and_then(|h| h.lines.get(line)).map(|l| l.text.clone()) else {
            return;
        };
        self.editing = Some((file, hunk, line));
        self.edit_input.update(cx, |s, cx| s.set_value(text, window, cx));
        let h = self.edit_input.focus_handle(cx);
        h.focus(window, cx);
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.take().is_some() {
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    fn save_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((f, h, l)) = self.editing.take() else {
            return;
        };
        let text = self.edit_input.read(cx).value().to_string();
        window.focus(&self.focus, cx);
        let Some(edit) = self.mutate(cx, |m| m.edit_line(f, h, l, &text)) else {
            cx.notify();
            return;
        };
        let mark = (edit.file.clone(), edit.new_line, edit.new_text.clone());
        let fut = self.store.read(cx).core().save_user_edit(self.changeset_id.clone(), edit);
        self.last_edit = Some(Instant::now());
        store::call_or(
            &self.store,
            cx,
            "Saving your edit",
            fut,
            move |this: &mut Self, (), cx| {
                this.edits_saved += 1;
                this.my_edits.push(mark);
                cx.notify();
            },
            // The local model now disagrees with the core (StaleEdit 1041 among others): start over
            // from its diff. The refusal itself is shown by the store.
            |this: &mut Self, _, cx| this.refresh(cx),
        );
    }

    fn on_cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.is_some() {
            self.cancel_edit(window, cx);
        } else if self.model.composer().is_some() {
            self.close_composer(window, cx);
        } else {
            cx.propagate();
        }
    }

    // ---- decisions ---------------------------------------------------------------------------

    fn style(&self, cx: &App) -> MergeStyle {
        self.merge_style
            .or_else(|| self.store.read(cx).project.as_ref().map(|p| p.settings.merge_style))
            .unwrap_or(MergeStyle::Squash)
    }

    fn request_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Ctrl+Enter in the comment box: keep the comment being written, then send.
        if self.model.composer().is_some() && !self.comment_input.read(cx).value().trim().is_empty() {
            self.add_comment(window, cx);
        }
        let comments = self.model.review_comments();
        if comments.is_empty() {
            self.store.update(cx, |s, cx| s.error("Add a comment to a hunk first (Alt+C, or the comment button on a hunk).".into(), cx));
            return;
        }
        let fut = self.store.read(cx).core().request_changes(self.changeset_id.clone(), comments, None);
        let session = self.store.read(cx).changeset(&self.changeset_id).and_then(|c| c.session_id.clone());
        store::call(&self.store, cx, "Requesting changes", fut, move |this: &mut Self, _, cx| {
            this.mutate(cx, |m| m.clear_comments());
            if let Some(s) = session {
                cx.emit(Nav::Go(Route::Session(s)));
            }
        });
    }

    /// "Run checks again": runs the project's checks on this changeset's current revision. The
    /// core reports progress with `checks.updated`; the running state is also set here so the
    /// button reacts at once (and is cleared if the call fails).
    fn run_checks(&mut self, cx: &mut Context<Self>) {
        let id = self.changeset_id.clone();
        if self.store.read(cx).changeset(&id).is_none_or(|c| c.checks_running) {
            return;
        }
        self.store.update(cx, |s, cx| {
            store::apply_checks(&mut s.changesets, &id, None, true, None);
            cx.notify();
        });
        let fut = self.store.read(cx).core().check_run(Some(id.clone()));
        let (ok_id, err_id) = (id.clone(), id);
        store::call_or(
            &self.store,
            cx,
            "Running the project checks",
            fut,
            move |this: &mut Self, results, cx| {
                this.store.update(cx, |s, cx| {
                    store::apply_checks(&mut s.changesets, &ok_id, None, false, Some(results));
                    cx.notify();
                });
            },
            move |this: &mut Self, _, cx| {
                this.store.update(cx, |s, cx| {
                    store::apply_checks(&mut s.changesets, &err_id, None, false, None);
                    cx.notify();
                });
            },
        );
    }

    /// The project's checks (`.driver/checks`) on this changeset: summary, a rerun, and the
    /// output of the ones that did not pass.
    fn render_project_checks(&self, cs: &Changeset, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let results = cs.audit_checks.as_deref();
        let running = cs.checks_running;
        let current = store::checks_current(cs);
        let state = if running {
            format!("running on revision {}", cs.revision)
        } else {
            match (results, current) {
                (None, _) => "not run on this changeset yet".to_string(),
                (Some([]), _) => "the project has no checks".to_string(),
                (Some(_), true) => format!("on revision {}", cs.revision),
                (Some(_), false) => format!("from revision {}; revision {} is not checked yet", cs.checks_revision.unwrap_or(0), cs.revision),
            }
        };
        let mut el = v_flex().gap_2().child(
            h_flex()
                .gap_2()
                .text_xs()
                .child(Icon::new(X::ListChecks).xsmall().text_color(muted))
                .child(div().font_weight(FontWeight::MEDIUM).child("Project checks"))
                .child(audit_checks_pill(results, running, cx))
                .child(div().flex_1().min_w_0().truncate().text_color(if !current && results.is_some_and(|r| !r.is_empty()) { warn_text(cx) } else { muted }).child(state))
                .child(
                    Button::new("checks-view")
                        .ghost()
                        .xsmall()
                        .label("Checks")
                        .tooltip("The project's checks (.driver/checks)")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Checks)))),
                )
                .child(
                    Button::new("checks-rerun")
                        .outline()
                        .xsmall()
                        .icon(X::RotateCcw)
                        .label(if running { "Running…" } else if results.is_none() { "Run checks" } else { "Run checks again" })
                        .loading(running)
                        .disabled(running)
                        .tooltip("Run the project's checks on this revision")
                        .on_click(cx.listener(|this, _, _, cx| this.run_checks(cx))),
                ),
        );
        if let Some(results) = results {
            let sorted = crate::model::catalog::sorted_results(results);
            let (bad, ok): (Vec<_>, Vec<_>) = sorted.into_iter().partition(|r| is_bad(r.status));
            if !bad.is_empty() {
                // Output for the first two failures only, so every failing check's name stays in
                // view above the diff (the Checks view has the rest).
                let mut list = v_flex().id("checks-bad").max_h(px(320.)).overflow_y_scroll().gap_2();
                for (i, r) in bad.into_iter().enumerate() {
                    list = list.child(check_result_row(r, i < 2, cx));
                }
                el = el.child(list);
            }
            if !ok.is_empty() {
                el = el.child(h_flex().gap_3().flex_wrap().children(ok.into_iter().map(|r| {
                    h_flex()
                        .gap_1p5()
                        .text_xs()
                        .child(dot(audit_check_color(r.status, cx)))
                        .child(div().child(r.name.clone()))
                        .child(div().text_color(muted).child(crate::model::catalog::check_word(r.status)))
                })));
            }
        }
        el
    }

    /// Opens the merge dialog: warnings (failing checks, unsent comments) and the commit message,
    /// prefilled with the core's default and editable before anything is merged.
    fn approve(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.deciding.is_some() {
            return;
        }
        let Some(cs) = self.store.read(cx).changeset(&self.changeset_id).cloned() else {
            return;
        };
        if self.session_busy(&cs, cx) {
            // Merging waits until the session's turn ends (the header says so).
            return;
        }
        if store::needs_update(&cs) {
            // The same dialog as the core's refusal, with "Resolve in session" as its primary button.
            let base = self.base_branch(cx);
            let resolving = self.store.read(cx).is_resolving(&cs);
            let message = if resolving {
                format!("{} no longer merges cleanly into {base}; nothing was merged. Its session is resolving the conflicts now: merge the new revision when it lands.", cs.branch)
            } else {
                format!("{} no longer merges cleanly into {base}; nothing was merged.", cs.branch)
            };
            let refusal = GitRefusal { kind: "conflicts".into(), message, paths: cs.conflicts.clone(), worktree: None, detail: None };
            self.store.update(cx, |s, cx| s.refusal("Approve & merge", refusal, Some(cs.id.clone()), cx));
            return;
        }
        let style = self.style(cx);
        let drafts = self.model.comment_count();
        let failed: Vec<String> = cs.checks.iter().filter(|c| c.status == CheckStatus::Failed).map(|c| c.name.clone()).collect();
        let mut warnings = Vec::new();
        if !failed.is_empty() {
            warnings.push(format!("Failed check(s): {}.", failed.join(", ")));
        }
        if cs.checks_running {
            warnings.push("The project checks are still running on this revision.".into());
        } else if let Some(results) = cs.audit_checks.as_ref().filter(|_| store::checks_current(&cs)) {
            let bad: Vec<String> = results.iter().filter(|r| is_bad(r.status)).map(|r| r.name.clone()).collect();
            if !bad.is_empty() {
                warnings.push(format!("Project check(s) not passing: {}.", bad.join(", ")));
            }
        } else if cs.audit_checks.as_ref().is_some_and(|r| !r.is_empty()) {
            warnings.push(format!("The project checks ran on an older revision, not on revision {}.", cs.revision));
        }
        if drafts > 0 {
            warnings.push(format!("You drafted {drafts} comment(s); merging discards them and the agent never sees them."));
        }
        let (default_message, base) = {
            let store = self.store.read(cx);
            let card = cs.card_id.as_ref().and_then(|c| store.card(c));
            let msg = default_merge_message(
                card.map(|c| c.title.as_str()).unwrap_or(""),
                &cs.title,
                card.map(|c| c.description_md.as_str()).unwrap_or(""),
            );
            (msg, store.project.as_ref().map(|p| p.base_branch.clone()).unwrap_or_else(|| "the base branch".into()))
        };
        let dialog = cx.new(|cx| MergeDialog::new(style, warnings, base, cs.branch.clone(), default_message, window, cx));
        let weak = cx.entity().downgrade();
        let first = std::cell::Cell::new(true);
        window.open_dialog(cx, move |d, window, cx| {
            if first.replace(false) {
                let h = dialog.read(cx).message.focus_handle(cx);
                h.focus(window, cx);
            }
            let anyway = !dialog.read(cx).warnings.is_empty();
            let ok_dialog = dialog.clone();
            let weak = weak.clone();
            d.title(if anyway { "Merge despite warnings?" } else { "Approve & merge" })
                .w(px(620.))
                .child(dialog.clone())
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().child(Button::new("merge-cancel").label("Cancel").outline()))
                        .child(DialogAction::new().child(Button::new("merge-ok").primary().label(if anyway { "Merge anyway" } else { "Merge" }))),
                )
                .on_ok(move |_, _, cx| {
                    let message = ok_dialog.read(cx).message.read(cx).value().to_string();
                    weak.update(cx, |this, cx| this.merge(style, Some(message), cx)).ok();
                    true
                })
        });
    }

    fn merge(&mut self, style: MergeStyle, message: Option<String>, cx: &mut Context<Self>) {
        if self.deciding.is_some() {
            return;
        }
        self.deciding = Some("Merging…");
        cx.notify();
        let done_cards = match self.store.read(cx).changeset(&self.changeset_id).and_then(|c| c.session_id.clone()) {
            Some(sid) => store::created_not_started(&self.store.read(cx).cards, &sid).filter(|c| self.done_with.contains(&c.id)).map(|c| c.id.clone()).collect(),
            None => Vec::new(),
        };
        let pending = store::PendingMerge { changeset: self.changeset_id.clone(), style, message: message.clone(), done_cards };
        self.store.update(cx, |s, _| s.last_merge = Some(pending.clone()));
        let fut = self.store.read(cx).core().approve_and_merge(self.changeset_id.clone(), style, message, false);
        // Not `store::call_or`: a refusal names the changeset, so a conflict offers "Resolve in session".
        let store = self.store.downgrade();
        let id = self.changeset_id.clone();
        cx.spawn(async move |this, cx| {
            let r = fut.await;
            if let Err(e) = &r {
                store.update(cx, |s, cx| s.report_for("Merging", e, Some(id), cx)).ok();
            }
            this.update(cx, |this, cx| {
                this.deciding = None;
                match r {
                    Ok(()) => {
                        store::finish_merge(&this.store, &pending, cx);
                        cx.emit(this.back_to_queue())
                    }
                    Err(_) => cx.notify(),
                }
            })
            .ok();
        })
        .detach();
    }

    /// The changeset's session is mid-turn: it may still commit to the branch, so merging waits.
    fn session_busy(&self, cs: &Changeset, cx: &App) -> bool {
        cs.session_id.as_deref().and_then(|s| self.store.read(cx).session(s)).is_some_and(|s| s.state.is_active())
    }

    /// Cards the session created that nobody started, each with a "done with this merge" box.
    fn render_created_cards(&self, cards: Vec<(CardId, String)>, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let mut list = v_flex().gap_1();
        for (id, title) in cards {
            let checked = self.done_with.contains(&id);
            let weak = cx.entity().downgrade();
            let toggle = id.clone();
            list = list.child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(Checkbox::new(SharedString::from(format!("done-with-{id}"))).small().checked(checked).on_click(move |on, _, cx| {
                        let toggle = toggle.clone();
                        let on = *on;
                        weak.update(cx, |this, cx| {
                            if on {
                                this.done_with.insert(toggle);
                            } else {
                                this.done_with.remove(&toggle);
                            }
                            cx.notify();
                        })
                        .ok();
                    }))
                    .child(div().text_xs().font_family(mono.clone()).text_color(muted).child(id.clone()))
                    .child(div().min_w_0().truncate().child(title)),
            );
        }
        v_flex()
            .gap_1()
            .child(section_label("CARDS THIS SESSION CREATED".to_string(), cx))
            .child(div().text_xs().text_color(muted).child("Still waiting on the board. Tick the ones this merge finishes: they move to done with it."))
            .child(list)
    }

    fn base_branch(&self, cx: &App) -> String {
        self.store.read(cx).project.as_ref().map(|p| p.base_branch.clone()).unwrap_or_else(|| "the base branch".into())
    }

    /// After a merge or discard: back to the queue, unless the user already went elsewhere.
    fn back_to_queue(&self) -> Nav {
        Nav::GoFrom { from: Route::Review(self.changeset_id.clone()), to: Route::ReviewQueue }
    }

    fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.deciding.is_some() {
            return;
        }
        let Some(cs) = self.store.read(cx).changeset(&self.changeset_id).cloned() else {
            return;
        };
        let weak = cx.entity().downgrade();
        // The user says where the card goes: back to Ready, Done (settled without merging) or
        // Backlog (parked).
        let card = cs.card_id.as_ref().and_then(|id| self.store.read(cx).card(id)).map(|c| c.title.clone());
        let choice = std::rc::Rc::new(std::cell::Cell::new(Column::Ready));
        // Optional: with a reason the discard counts as a correction the audit learns from.
        let reason = cx.new(|cx| InputState::new(window, cx).placeholder("Why? (optional; a reason lets the audit learn from it)"));
        let first = std::cell::Cell::new(true);
        window.open_alert_dialog(cx, move |alert, window, cx| {
            if first.replace(false) {
                reason.read(cx).focus_handle(cx).focus(window, cx);
            }
            let weak = weak.clone();
            let picked = choice.clone();
            let ask = card.is_some();
            let why = reason.clone();
            let alert = alert
                .title("Discard this changeset?")
                .description(format!(
                    "{} (+{} −{}) is dropped from the review queue. The branch is kept as a hidden ref for 7 days.",
                    cs.branch, cs.additions, cs.deletions
                ))
                .ok_text("Discard")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .child(div().mt_2().child(Input::new(&reason)))
                .on_ok(move |_, _, cx| {
                    let card_to = ask.then(|| picked.get());
                    let reason = Some(why.read(cx).value().trim().to_string()).filter(|r| !r.is_empty());
                    weak.update(cx, |this, cx| {
                        if this.deciding.is_some() {
                            return;
                        }
                        this.deciding = Some("Discarding…");
                        cx.notify();
                        let fut = this.store.read(cx).core().discard(this.changeset_id.clone(), card_to, reason);
                        store::call_or(
                            &this.store,
                            cx,
                            "Discarding",
                            fut,
                            |this: &mut Self, _, cx| {
                                this.deciding = None;
                                cx.emit(this.back_to_queue())
                            },
                            |this: &mut Self, _, cx| {
                                this.deciding = None;
                                cx.notify();
                            },
                        );
                    })
                    .ok();
                    true
                });
            match &card {
                Some(title) => alert.child(card_destination_picker(
                    "discard-card-to",
                    format!("\"{title}\" goes to"),
                    choice.clone(),
                    cx,
                )),
                None => alert,
            }
        });
    }

    /// "Resolve in session": the session merges the base branch and resolves the conflicts; the
    /// user lands in the session to watch it (the review shows "Resolving…" meanwhile).
    fn resolve(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cs) = self.store.read(cx).changeset(&self.changeset_id).cloned() else {
            return;
        };
        if !store::needs_update(&cs) || self.store.read(cx).is_resolving(&cs) {
            return;
        }
        if cs.session_id.is_none() {
            let base = self.base_branch(cx);
            self.store.update(cx, |s, cx| s.error(format!("{} has no session to resolve the conflicts; merge {base} into it by hand or discard it.", cs.branch), cx));
            return;
        }
        let from = Route::Review(self.changeset_id.clone());
        store::resolve_in_session(&self.store, cs.id.clone(), window, cx, move |_, session, _, cx| cx.emit(Nav::GoFrom { from, to: Route::Session(session) }));
    }

    // ---- rendering -----------------------------------------------------------------------------

    fn render_header(&self, cs: &Changeset, card_title: Option<String>, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let project_checks = self.render_project_checks(cs, cx);
        let created: Vec<(CardId, String)> = match &cs.session_id {
            Some(sid) => store::created_not_started(&self.store.read(cx).cards, sid).map(|c| (c.id.clone(), c.title.clone())).collect(),
            None => Vec::new(),
        };
        let created = (!created.is_empty()).then(|| self.render_created_cards(created, cx));
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let style = self.style(cx);
        let comments = self.model.comment_count();
        let needs_update = store::needs_update(cs);
        let session = cs.session_id.clone();
        let session_busy = self.session_busy(cs, cx);
        let resolving = self.store.read(cx).is_resolving(cs);
        let base = self.base_branch(cx);
        let deciding = self.deciding;
        let weak = cx.entity().downgrade();
        let style_menu = Button::new("merge-style").outline().small().label(style.label()).icon(IconName::ChevronDown).dropdown_menu(move |menu, _, _| {
            let mut menu = menu.label("Merge style");
            for s in MergeStyle::ALL {
                let w = weak.clone();
                menu = menu.item(PopupMenuItem::new(s.label()).checked(s == style).on_click(move |_, _, cx| {
                    w.update(cx, |this, cx| {
                        this.merge_style = Some(s);
                        cx.notify();
                    })
                    .ok();
                }));
            }
            menu
        });
        let checks = h_flex().gap_3().flex_wrap().children(cs.checks.iter().map(|c| {
            h_flex()
                .gap_1p5()
                .text_xs()
                .child(dot(check_color(c.status, cx)))
                .child(div().child(c.name.clone()))
                .child(div().text_color(muted).child(c.summary.clone()))
        }));

        v_flex()
            .flex_none()
            .px_5()
            .pt_3()
            .pb_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .min_w_0()
                                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).truncate().child(card_title.unwrap_or_else(|| cs.title.clone())))
                                    .child(merge_pill(cs.mergeable, resolving, cx))
                                    .when(cs.untested.is_some(), |d| d.child(pill("untested", cx.theme().warning, cx))),
                            )
                            // The agent said it did not test: in its own words.
                            .when_some(cs.untested.clone(), |d, note| {
                                d.child(div().text_xs().text_color(warn_text(cx)).child(format!("The agent said: “{note}”")))
                            })
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(Icon::new(X::GitBranch).xsmall())
                                    .child(cs.branch.clone())
                                    .child("·")
                                    .child(plus_minus(cs.additions, cs.deletions, cx))
                                    .child(format!("in {}", plural(cs.files_changed as usize, "file", "files")))
                                    .child("·")
                                    .child(cs.backend.label())
                                    .child("·")
                                    .child(format!("revision {}", cs.revision))
                                    .when_some(session, |d, session| {
                                        d.child("·").child(
                                            div()
                                                .id("open-session")
                                                .cursor_pointer()
                                                .text_color(cx.theme().link)
                                                .hover(|s| s.underline())
                                                .child("open session")
                                                .on_click(cx.listener(move |_, _, _, cx| cx.emit(Nav::Go(Route::Session(session.clone()))))),
                                        )
                                    })
                                    .when(self.fetching, |d| d.child(Spinner::new().xsmall()))
                                    .when(self.edits_saved > 0, |d| d.child("·").child(format!("{} edited by you", plural(self.edits_saved, "line", "lines")))),
                            ),
                    )
                    .child({
                        let has = self.guide.as_ref().is_some_and(|g| g.guide.is_some());
                        let stale = self.guide.as_ref().is_some_and(|g| g.stale);
                        Button::new("guide")
                            .ghost()
                            .small()
                            .icon(X::BookOpen)
                            .label(if has { "Guide" } else { "Write guide" })
                            .selected(self.guide_open)
                            .tooltip(if !has {
                                "Have the agent write a guided tour through this change"
                            } else if stale {
                                "The guide is older than the changeset: open it to rewrite"
                            } else {
                                "Show or hide the review guide"
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_guide(cx)))
                    })
                    .child(
                        Button::new("wrap")
                            .ghost()
                            .small()
                            .icon(X::TextWrap)
                            .selected(self.wrap)
                            .tooltip_with_action(if self.wrap { "Don't wrap long lines" } else { "Wrap long lines" }, &ToggleWrap, Some("Review"))
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_wrap(cx))),
                    )
                    .child(
                        Button::new("discard")
                            .ghost()
                            .small()
                            .icon(X::Trash)
                            .label(if deciding == Some("Discarding…") { "Discarding…" } else { "Discard" })
                            .loading(deciding == Some("Discarding…"))
                            .disabled(deciding.is_some())
                            .tooltip_with_action("Discard changeset", &Discard, Some("Review"))
                            .on_click(cx.listener(|this, _, window, cx| this.discard(window, cx))),
                    )
                    .when(needs_update, |d| {
                        d.child(
                            Button::new("resolve")
                                .primary()
                                .small()
                                .icon(X::GitCompare)
                                .label(if resolving { "Resolving…" } else { "Resolve in session" })
                                .loading(resolving)
                                .disabled(deciding.is_some() || cs.session_id.is_none())
                                .tooltip_with_action(
                                    if cs.session_id.is_some() { "Send the conflicts to the session to resolve" } else { "No session: merge the base branch by hand or discard" },
                                    &ResolveInSession,
                                    Some("Review"),
                                )
                                .on_click(cx.listener(|this, _, window, cx| this.resolve(window, cx))),
                        )
                    })
                    .child(
                        Button::new("request-changes")
                            .outline()
                            .small()
                            .icon(X::MessageSquare)
                            .label(if comments > 0 { format!("Request changes ({comments})") } else { "Request changes".into() })
                            .disabled(comments == 0)
                            .tooltip_with_action("Send the comments to the agent", &RequestChanges, Some("Review"))
                            .on_click(cx.listener(|this, _, window, cx| this.request_changes(window, cx))),
                    )
                    .child(style_menu)
                    .child(
                        Button::new("approve")
                            // While it conflicts, "Resolve in session" is the primary action.
                            .map(|b| if needs_update { b.outline() } else { b.primary() })
                            .small()
                            .icon(X::GitMerge)
                            .label(if deciding == Some("Merging…") { "Merging…" } else { "Approve & merge" })
                            .loading(deciding == Some("Merging…"))
                            .disabled(deciding.is_some() || needs_update || session_busy)
                            .tooltip_with_action(
                                if session_busy { "The session is mid-turn; merging waits until its turn ends" } else { "Approve and merge into the base branch" },
                                &ApproveMerge,
                                Some("Review"),
                            )
                            .on_click(cx.listener(|this, _, window, cx| this.approve(window, cx))),
                    ),
            )
            .child(project_checks)
            .when(!cs.checks.is_empty(), |d| d.child(checks))
            .when(needs_update, |d| d.child(self.render_conflict_banner(cs, &base, resolving, cx)))
            .when(session_busy, |d| {
                d.child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(Spinner::new().xsmall())
                        .child("The session is working on this branch; merging waits until its turn ends."),
                )
            })
            .children(created)
    }

    /// Why the changeset cannot merge, the conflicting files, and what "Resolve in session" does
    /// (or that the session is on it).
    fn render_conflict_banner(&self, cs: &Changeset, base: &str, resolving: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let mono = theme.mono_font_family.clone();
        let muted = theme.muted_foreground;
        let text = if resolving {
            format!("The session is merging {base} into {} and resolving the conflicts. A new revision lands here when its turn ends.", cs.branch)
        } else if cs.session_id.is_none() {
            format!("{} no longer merges cleanly into {base}, and it has no session to resolve that: merge {base} into it by hand, or discard it.", cs.branch)
        } else {
            format!(
                "{} no longer merges cleanly into {base}{}. Resolve in session sends the conflicts to the session: it merges {base}, resolves them keeping both sides' intent, runs the checks and ends its turn with a new revision.",
                cs.branch,
                match cs.conflicts.len() {
                    0 => String::new(),
                    n => format!(" ({} conflicting)", plural(n, "file", "files")),
                }
            )
        };
        let shown = cs.conflicts.len().min(8);
        let paths = v_flex().gap_0p5().children(cs.conflicts[..shown].iter().map(|p| {
            h_flex()
                .gap_1p5()
                .text_xs()
                .font_family(mono.clone())
                .child(Icon::new(IconName::File).xsmall().text_color(muted))
                .child(div().min_w_0().truncate().child(p.clone()))
        }));
        let (tint, icon) = if resolving {
            (theme.blue, Spinner::new().xsmall().into_any_element())
        } else {
            (theme.warning, Icon::new(IconName::TriangleAlert).small().text_color(warn_text(cx)).into_any_element())
        };
        let theme = cx.theme();
        h_flex()
            .id("conflict-banner")
            .items_start()
            .gap_2()
            .px_3()
            .py_2()
            .rounded(theme.radius)
            .bg(tint.opacity(0.12))
            .border_1()
            .border_color(tint.opacity(0.5))
            .text_sm()
            .child(div().pt_0p5().child(icon))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(div().whitespace_normal().child(text))
                    .when(shown > 0 && !resolving, |d| d.child(paths))
                    .when(cs.conflicts.len() > shown && !resolving, |d| d.child(div().text_xs().text_color(muted).child(format!("… and {} more", cs.conflicts.len() - shown)))),
            )
    }

    fn render_files(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (add, del) = self.model.totals();
        let mut list = v_flex().id("review-files").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.files_scroll).py_1();
        for (i, f) in self.model.files.iter().enumerate() {
            let selected = i == self.current_file;
            let path = f.path().to_string();
            let (dir, name) = match path.rsplit_once('/') {
                Some((d, n)) => (format!("{d}/"), n.to_string()),
                None => (String::new(), path.clone()),
            };
            let status_color = match f.status {
                FileStatus::Added => theme.green,
                FileStatus::Deleted => theme.red,
                FileStatus::Modified => theme.yellow,
                FileStatus::Renamed | FileStatus::Copied => theme.magenta,
            };
            let edited = f.hunks.iter().any(|h| h.lines.iter().any(|l| l.user_edited));
            list = list.child(
                h_flex()
                    .id(("review-file", i))
                    .mx_1()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .rounded(theme.radius)
                    .cursor_pointer()
                    .when(selected, |d| d.bg(theme.list_active))
                    .hover(|s| s.bg(theme.list_hover))
                    .child(div().w(px(12.)).text_xs().font_weight(FontWeight::BOLD).text_color(status_color).child(f.status.letter()))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(div().text_sm().truncate().child(name))
                                    .when(edited, |d| d.child(Icon::new(X::Pencil).xsmall().text_color(theme.magenta))),
                            )
                            .when(!dir.is_empty(), |d| d.child(div().text_xs().text_color(theme.muted_foreground).truncate().child(dir))),
                    )
                    .child(plus_minus(f.additions, f.deletions, cx))
                    .on_click(cx.listener(move |this, _, _, cx| this.go_file(i, cx))),
            );
        }
        v_flex()
            .w(px(280.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .px_3()
                    .h(px(34.))
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(plural(self.model.files.len(), "file", "files").to_uppercase())
                    .child(div().flex_1())
                    .child(plus_minus(add, del, cx)),
            )
            .child(list)
            .child(
                v_flex()
                    .px_3()
                    .py_2()
                    .gap_1()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(key_hint("alt-up alt-down", "file", cx))
                    .child(key_hint("alt-k alt-j", "hunk", cx))
                    .child(key_hint("alt-c", "comment on hunk", cx))
                    .child(key_hint("alt-z", "wrap long lines", cx)),
            )
    }

    fn render_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.model.row(ix) else {
            return div().into_any_element();
        };
        let theme = cx.theme().clone();
        let mono = theme.mono_font_family.clone();
        match row {
            Row::File { file } => {
                let f = &self.model.files[file];
                let collapsed = self.model.is_collapsed(file);
                let label = match (f.status, &f.old_path) {
                    (FileStatus::Renamed | FileStatus::Copied, Some(old)) => format!("{old} → {}", f.path()),
                    _ => f.path().to_string(),
                };
                div()
                    .when(file > 0, |d| d.pt_4())
                    .child(
                        h_flex()
                            .id(("file-row", file))
                            .h(px(36.))
                            .px_3()
                            .gap_2()
                            .bg(theme.secondary)
                            .border_1()
                            .border_color(theme.border)
                            .rounded_t(theme.radius)
                            .when(collapsed, |d| d.rounded_b(theme.radius))
                            .cursor_pointer()
                            .child(Icon::new(if collapsed { IconName::ChevronRight } else { IconName::ChevronDown }).xsmall().text_color(theme.muted_foreground))
                            .child(Icon::new(X::FileCode).small().text_color(theme.muted_foreground))
                            .child(div().text_sm().font_family(mono).font_weight(FontWeight::MEDIUM).truncate().child(label))
                            .child(div().text_xs().text_color(theme.muted_foreground).child(match f.status {
                                FileStatus::Added => "new file",
                                FileStatus::Deleted => "deleted",
                                FileStatus::Renamed => "renamed",
                                FileStatus::Copied => "copied",
                                FileStatus::Modified => "",
                            }))
                            .child(div().flex_1())
                            .child(plus_minus(f.additions, f.deletions, cx))
                            .on_click(cx.listener(move |this, _, _, cx| this.mutate(cx, |m| m.toggle_file(file)))),
                    )
                    .into_any_element()
            }
            Row::Binary { .. } => h_flex()
                .h(px(32.))
                .px_4()
                .border_x_1()
                .border_b_1()
                .border_color(theme.border)
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Binary file, not shown")
                .into_any_element(),
            Row::Hunk { file, hunk } => {
                let h = &self.model.files[file].hunks[hunk];
                let current = self.hunk_cursor == Some((file, hunk));
                h_flex()
                    .id(("hunk-row", ix))
                    .group("hunk")
                    .w_full()
                    .h(px(28.))
                    .pl(px(108.))
                    .pr_2()
                    .gap_3()
                    .bg(theme.blue.opacity(if current { 0.22 } else { 0.08 }))
                    .border_x_1()
                    .border_color(theme.border)
                    .text_xs()
                    .font_family(mono)
                    .text_color(if current { theme.foreground } else { theme.muted_foreground })
                    .child(h.header.clone())
                    .child(div().flex_1().min_w_0().truncate().child(h.section.clone()))
                    .child(
                        Button::new(("comment-hunk", ix))
                            .ghost()
                            .xsmall()
                            .icon(X::MessageSquare)
                            .label("Comment")
                            .on_click(cx.listener(move |this, _, window, cx| this.open_composer(file, hunk, window, cx))),
                    )
                    .into_any_element()
            }
            Row::Line { file, hunk, line } => self.render_line(ix, file, hunk, line, &theme, window, cx),
            Row::Comment { file, hunk, index } => {
                let text = self.model.comment(file, hunk, index).map(|c| c.text.clone()).unwrap_or_default();
                div()
                    .border_x_1()
                    .border_color(theme.border)
                    .pl(px(108.))
                    .pr_4()
                    .py_2()
                    .child(
                        v_flex()
                            .max_w(px(760.))
                            .p_3()
                            .gap_1()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(theme.primary.opacity(0.4))
                            .bg(theme.background)
                            .child(
                                h_flex()
                                    .gap_2()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(Icon::new(X::MessageSquare).xsmall())
                                    .child("Your comment · draft, sent with Request changes")
                                    .child(div().flex_1())
                                    .child(
                                        Button::new(("remove-comment", ix))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Close)
                                            .on_click(cx.listener(move |this, _, _, cx| this.mutate(cx, |m| m.remove_comment(file, hunk, index)))),
                                    ),
                            )
                            .child(div().text_sm().whitespace_normal().child(text)),
                    )
                    .into_any_element()
            }
            Row::Composer { .. } => div()
                .border_x_1()
                .border_color(theme.border)
                .pl(px(108.))
                .pr_4()
                .py_2()
                .child(
                    v_flex()
                        .max_w(px(760.))
                        .gap_2()
                        .p_2()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.ring)
                        .bg(theme.background)
                        .child(Textarea::new(&self.comment_input).appearance(false))
                        .child(
                            h_flex()
                                .gap_2()
                                .justify_end()
                                .child(
                                    Button::new("cancel-comment")
                                        .ghost()
                                        .xsmall()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, window, cx| this.close_composer(window, cx))),
                                )
                                .child(
                                    Button::new("add-comment")
                                        .primary()
                                        .xsmall()
                                        .label("Add comment")
                                        .on_click(cx.listener(|this, _, window, cx| this.add_comment(window, cx))),
                                ),
                        ),
                )
                .into_any_element(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_line(&mut self, ix: usize, file: usize, hunk: usize, line: usize, theme: &gpui_kit::component::Theme, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let l = &self.model.files[file].hunks[hunk].lines[line];
        let mono = theme.mono_font_family.clone();
        let (bg, sign, sign_color, gutter_bg) = match l.kind {
            LineKind::Added => (theme.green.opacity(0.13), "+", theme.green, theme.green.opacity(0.2)),
            LineKind::Removed => (theme.red.opacity(0.13), "-", theme.red, theme.red.opacity(0.2)),
            LineKind::Context => (theme.transparent, " ", theme.muted_foreground, theme.transparent),
            LineKind::NoNewline => (theme.transparent, " ", theme.muted_foreground, theme.transparent),
        };
        let gutter_bg = match self.guide_mark(file, l.old_no, l.new_no) {
            Some(true) => theme.yellow.opacity(0.45),
            Some(false) => theme.yellow.opacity(0.2),
            None => gutter_bg,
        };
        let num = |n: Option<u32>| div().w(px(48.)).flex_none().pr_2().text_right().child(n.map(|n| n.to_string()).unwrap_or_default());
        let wrap = self.wrap;
        let gutter = h_flex()
            .when(wrap, |d| d.h(px(LINE_H)))
            .when(!wrap, |d| d.h_full())
            .flex_none()
            .bg(gutter_bg)
            .text_color(theme.muted_foreground.opacity(0.8))
            .child(num(l.old_no))
            .child(num(l.new_no));
        let editable = l.new_no.is_some() && l.kind != LineKind::NoNewline;
        let editing = self.editing == Some((file, hunk, line));
        let row = h_flex()
            .id(("diff-line", ix))
            .group("diff-line")
            .when(!wrap, |d| d.h(px(LINE_H)))
            .when(wrap, |d| d.min_h(px(LINE_H)).items_start())
            .w_full()
            .bg(bg)
            .border_x_1()
            .border_color(theme.border)
            .font_family(mono)
            .text_size(px(12.5))
            .line_height(px(LINE_H))
            .child(gutter)
            .child(div().w(px(12.)).flex_none().pl_1().text_color(sign_color).child(sign));
        if editing {
            return row
                .h(px(LINE_H + 10.))
                .child(div().flex_1().min_w_0().pr_2().child(Input::new(&self.edit_input).xsmall()))
                .child(div().pr_3().text_xs().text_color(theme.muted_foreground).child("Enter saves · Esc cancels"))
                .into_any_element();
        }
        let text: SharedString = if l.kind == LineKind::NoNewline { l.text.clone().into() } else { l.text.replace('\t', "    ").into() };
        let code = if l.kind == LineKind::NoNewline {
            div().text_color(theme.muted_foreground).italic().child(text).into_any_element()
        } else {
            let lang = self.langs.get(file).copied().unwrap_or(Lang::Plain);
            let spans = tokenize(&text, lang);
            if spans.is_empty() {
                div().child(text).into_any_element()
            } else {
                let hl = spans
                    .into_iter()
                    .map(|(r, t)| {
                        let style = match t {
                            Tok::Keyword => HighlightStyle { color: Some(theme.magenta), ..Default::default() },
                            Tok::String => HighlightStyle { color: Some(theme.green), ..Default::default() },
                            Tok::Comment => HighlightStyle { color: Some(theme.muted_foreground), font_style: Some(FontStyle::Italic), ..Default::default() },
                            Tok::Number => HighlightStyle { color: Some(theme.yellow), ..Default::default() },
                        };
                        (r, style)
                    })
                    .collect::<Vec<_>>();
                StyledText::new(text).with_highlights(hl).into_any_element()
            }
        };
        let code = if wrap {
            div().flex_1().min_w_0().pr_2().whitespace_normal().child(code)
        } else {
            div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().child(code)
        };
        row.child(code)
            .when(l.user_edited, |d| {
                d.child(div().px_2().text_xs().text_color(theme.magenta).child("edited by you"))
            })
            .when(editable, |d| {
                d.child(
                    div()
                        .id(("edit-line", ix))
                        .px_2()
                        .when(wrap, |d| d.h(px(LINE_H)))
                        .when(!wrap, |d| d.h_full())
                        .flex()
                        .items_center()
                        .opacity(0.)
                        .group_hover("diff-line", |s| s.opacity(1.))
                        .cursor_pointer()
                        .child(Icon::new(X::Pencil).xsmall().text_color(theme.muted_foreground))
                        .on_click(cx.listener(move |this, _, window, cx| this.start_edit(file, hunk, line, window, cx))),
                )
                .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                    if ev.click_count() >= 2 {
                        this.start_edit(file, hunk, line, window, cx);
                    }
                }))
            })
            .into_any_element()
    }

    /// `--scroll-test`: scroll the diff top to bottom at a fixed step per frame and record the
    /// intervals between frames. Runs from `render`, once per frame (not during list layout, where
    /// the list state is borrowed).
    fn scroll_test_tick(&mut self, window: &mut Window) {
        let Some(t) = self.scroll_test.as_mut() else {
            return;
        };
        if self.loading {
            return;
        }
        let ix = self.list.logical_scroll_top().item_ix;
        let now = Instant::now();
        if t.started.elapsed().as_millis() < 1500 {
            // Let the window settle first.
            window.request_animation_frame();
            return;
        }
        if let Some(last) = t.last {
            t.frames.push(now.duration_since(last).as_secs_f32() * 1000.);
        }
        t.last = Some(now);
        let rows = self.model.rows().len();
        if ix + 60 >= rows {
            let mut f = t.frames.clone();
            f.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let n = f.len().max(1);
            let pct = |p: f32| f[((n as f32 - 1.) * p) as usize];
            let avg = f.iter().sum::<f32>() / n as f32;
            let slow = f.iter().filter(|&&x| x > 33.4).count();
            let line = format!(
                "scroll_test rows={rows} lines={} frames={} step_px={} avg_ms={avg:.2} p50_ms={:.2} p95_ms={:.2} p99_ms={:.2} max_ms={:.2} frames_over_33ms={slow}",
                self.model.line_count(),
                f.len(),
                t.step,
                pct(0.5),
                pct(0.95),
                pct(0.99),
                f[n - 1]
            );
            println!("{line}");
            if let Ok(p) = std::env::var("DRIVER_PROBE_OUT") {
                let _ = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .and_then(|mut file| std::io::Write::write_all(&mut file, format!("{line}\n").as_bytes()));
            }
            self.scroll_test = None;
            window.defer_quit();
            return;
        }
        self.list.scroll_by(px(t.step));
        window.request_animation_frame();
    }
}

/// The hunk row to jump to from a viewport whose first row is `top`. A file header at the top counts
/// as being at its first hunk, so "next" from the top of a file goes to its second hunk.
pub fn hunk_target(rows: &[Row], top: usize, forward: bool) -> Option<usize> {
    let at = match rows.get(top) {
        Some(Row::File { .. }) if matches!(rows.get(top + 1), Some(Row::Hunk { .. })) => top + 1,
        _ => top,
    };
    if forward {
        (at + 1..rows.len()).find(|&i| matches!(rows[i], Row::Hunk { .. }))
    } else {
        (0..at).rev().find(|&i| matches!(rows[i], Row::Hunk { .. }))
    }
}

trait DeferQuit {
    fn defer_quit(&mut self);
}

impl DeferQuit for Window {
    fn defer_quit(&mut self) {
        self.on_next_frame(|_, cx| cx.quit());
    }
}

impl Render for ReviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.scroll_test_tick(window);
        let store = self.store.read(cx);
        let Some(cs) = store.changeset(&self.changeset_id).cloned() else {
            return v_flex()
                .size_full()
                .child(empty_state(X::GitPullRequest, "Not in review any more", "This changeset was merged, discarded or sent back to its session.", cx))
                .into_any_element();
        };
        let card_title = cs.card_id.as_ref().and_then(|c| store.card(c)).map(|c| c.title.clone());
        let header = self.render_header(&cs, card_title, cx);
        let theme = cx.theme();
        let body = if self.loading {
            h_flex().size_full().justify_center().items_center().gap_2().text_color(theme.muted_foreground).child(Spinner::new()).child("Loading diff…").into_any_element()
        } else if self.model.files.is_empty() {
            empty_state(X::FileDiff, "Empty diff", "This changeset has no file changes.", cx).into_any_element()
        } else {
            let files = self.render_files(cx);
            h_flex()
                .size_full()
                .child(files)
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(
                            list(self.list.clone(), cx.processor(|this, ix: usize, window, cx| this.render_row(ix, window, cx)))
                                .size_full()
                                .px_4()
                                .pt_3()
                                .pb_8(),
                        )
                        .vertical_scrollbar(&self.list),
                )
                .when(self.guide_open, |d| d.child(self.render_guide(cx)))
                .into_any_element()
        };
        let _ = window;
        v_flex()
            .id("review-view")
            .key_context("Review")
            .track_focus(&self.focus)
            .size_full()
            .on_action(cx.listener(|this, _: &NextFile, _, cx| this.step_file(1, cx)))
            .on_action(cx.listener(|this, _: &PrevFile, _, cx| this.step_file(-1, cx)))
            .on_action(cx.listener(|this, _: &NextHunk, _, cx| this.step_hunk(true, cx)))
            .on_action(cx.listener(|this, _: &PrevHunk, _, cx| this.step_hunk(false, cx)))
            .on_action(cx.listener(|this, _: &CommentHunk, window, cx| this.comment_current_hunk(window, cx)))
            .on_action(cx.listener(|this, _: &CancelEdit, window, cx| this.on_cancel(window, cx)))
            .on_action(cx.listener(|this, _: &RequestChanges, window, cx| this.request_changes(window, cx)))
            .on_action(cx.listener(|this, _: &ApproveMerge, window, cx| this.approve(window, cx)))
            .on_action(cx.listener(|this, _: &Discard, window, cx| this.discard(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleWrap, _, cx| this.toggle_wrap(cx)))
            .on_action(cx.listener(|this, _: &ResolveInSession, window, cx| this.resolve(window, cx)))
            .child(header)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }
}


/// Default merge commit message, the same rule the core applies when `review.approve` gets no
/// message: the card title (else the changeset title), a blank line and the first paragraph of
/// the card description, cut at 600 characters.
pub fn default_merge_message(card_title: &str, changeset_title: &str, description: &str) -> String {
    let title = Some(card_title.trim()).filter(|t| !t.is_empty()).unwrap_or(changeset_title.trim());
    let para: Vec<&str> = description
        .lines()
        .map(str::trim_end)
        .skip_while(|l| l.trim().is_empty())
        .take_while(|l| !l.trim().is_empty())
        .collect();
    let text = para.join("\n");
    let summary = if text.chars().count() <= 600 {
        text
    } else {
        let cut: String = text.chars().take(599).collect();
        format!("{}…", cut.trim_end())
    };
    if summary.is_empty() { title.to_string() } else { format!("{title}\n\n{summary}") }
}

/// Body of the Approve & merge dialog: warnings, then the editable commit message.
struct MergeDialog {
    style: MergeStyle,
    warnings: Vec<String>,
    base: String,
    branch: String,
    message: Entity<TextareaState>,
}

impl MergeDialog {
    fn new(style: MergeStyle, warnings: Vec<String>, base: String, branch: String, message: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let message = cx.new(|cx| TextareaState::new(window, cx).default_value(message).soft_wrap(true).rows(6));
        Self { style, warnings, base, branch, message }
    }
}

impl Render for MergeDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let what = match self.style {
            MergeStyle::Squash => format!("{} is squashed into one commit on {}.", self.branch, self.base),
            MergeStyle::MergeCommit => format!("{} is merged into {} with a merge commit.", self.branch, self.base),
        };
        let label = match self.style {
            MergeStyle::Squash => "Commit message",
            MergeStyle::MergeCommit => "Merge commit message",
        };
        let warn = warn_text(cx);
        v_flex()
            .gap_3()
            .px_1()
            .when(!self.warnings.is_empty(), |d| {
                d.child(
                    v_flex()
                        .gap_1()
                        .p_2()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.warning.opacity(0.6))
                        .bg(theme.warning.opacity(0.07))
                        .text_sm()
                        .children(self.warnings.iter().map(|w| h_flex().gap_2().child(Icon::new(X::ShieldAlert).small().text_color(warn)).child(w.clone()))),
                )
            })
            .child(div().text_sm().text_color(theme.muted_foreground).child(what))
            .child(
                v_flex()
                    .gap_1p5()
                    .child(section_label(label, cx))
                    .child(Textarea::new(&self.message).h(px(150.)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("The first line is the subject. Left empty, the default (card title and description summary) is used."),
                    ),
            )
    }
}

/// A project check result that blocks or needs a look (failed, timed out, could not run).
/// Color of a review guide stop's attention tag.
fn attention_color(a: Attention, cx: &App) -> Hsla {
    let t = cx.theme();
    match a {
        Attention::Risk => t.red,
        Attention::Contract => t.magenta,
        Attention::Tradeoff => t.yellow,
        Attention::Product => t.blue,
        Attention::Accessibility => t.green,
        Attention::None => t.muted_foreground,
    }
}

fn is_bad(s: audit::CheckStatus) -> bool {
    matches!(s, audit::CheckStatus::Failed | audit::CheckStatus::TimedOut | audit::CheckStatus::Error)
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui_kit::*` brings GPUI's own `test` attribute into scope; use the standard one.
    use std::prelude::v1::test;

    #[test]
    fn merge_message_defaults_to_card_title_and_first_paragraph() {
        assert_eq!(default_merge_message("Add calc", "cs title", ""), "Add calc");
        assert_eq!(default_merge_message("  ", "cs title", "x"), "cs title\n\nx");
        assert_eq!(
            default_merge_message("Add calc", "", "\n\nFirst line\nsecond line\n\nLater paragraph"),
            "Add calc\n\nFirst line\nsecond line"
        );
        let long = "a".repeat(700);
        let m = default_merge_message("T", "", &long);
        assert_eq!(m.chars().count(), "T\n\n".len() + 600);
        assert!(m.ends_with('…'));
    }

    fn rows() -> Vec<Row> {
        vec![
            Row::File { file: 0 },
            Row::Hunk { file: 0, hunk: 0 },
            Row::Line { file: 0, hunk: 0, line: 0 },
            Row::Hunk { file: 0, hunk: 1 },
            Row::Line { file: 0, hunk: 1, line: 0 },
            Row::File { file: 1 },
            Row::Hunk { file: 1, hunk: 0 },
            Row::Line { file: 1, hunk: 0, line: 0 },
        ]
    }

    #[test]
    fn next_hunk_from_file_top_skips_its_first_hunk() {
        assert_eq!(hunk_target(&rows(), 0, true), Some(3));
        assert_eq!(hunk_target(&rows(), 3, true), Some(6));
        assert_eq!(hunk_target(&rows(), 4, true), Some(6));
        assert_eq!(hunk_target(&rows(), 6, true), None);
    }

    #[test]
    fn prev_hunk() {
        assert_eq!(hunk_target(&rows(), 5, false), Some(3));
        assert_eq!(hunk_target(&rows(), 4, false), Some(3));
        assert_eq!(hunk_target(&rows(), 3, false), Some(1));
        assert_eq!(hunk_target(&rows(), 0, false), None);
    }
}
