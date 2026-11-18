//! Skills: the project's skills and the library skills it does not have. Per skill: what it
//! costs (the description every session pays, the body when used), whether it is used, problems,
//! how it stands against the library copy, its files, and the proposals waiting on it.
//!
//! The list pane carries the "Skills" key context (p promote, u update from library, l add to
//! project, delete remove, n new skill, t terminal, e editor). Library updates are explicit: the
//! project copy never changes by itself.

use std::path::PathBuf;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputState},
    text::TextView,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use super::proposal::{ProposalEvent, ProposalView};
use crate::actions::*;
use crate::assets::X;
use crate::core::*;
use crate::model::catalog;
use crate::store::{self, Store};

type ProposalSlot = (String, Entity<ProposalView>, [Subscription; 2]);

pub struct SkillsView {
    store: Entity<Store>,
    skills: Vec<audit::SkillInfo>,
    /// `Store::instructions_rev` the list was fetched at.
    loaded_rev: Option<u64>,
    loaded: bool,
    selected: usize,
    focus: FocusHandle,
    scroll: ScrollHandle,
    /// Files of the selected skill: (key, files); `file_ix` is the one shown.
    files: Option<(String, Vec<audit::ProposalFile>)>,
    files_loading: Option<String>,
    file_ix: usize,
    proposals: Vec<ProposalSlot>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for SkillsView {}

impl Focusable for SkillsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn key(s: &audit::SkillInfo) -> String {
    format!("{}:{}", if s.scope == audit::SkillScope::Project { "p" } else { "l" }, s.name)
}

impl SkillsView {
    pub fn new(store: Entity<Store>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.observe(&store, |this: &mut Self, store, cx| {
            let rev = store.read(cx).instructions_rev;
            if this.loaded_rev.is_some_and(|r| r != rev) {
                this.reload(cx);
            }
            cx.notify();
        })];
        Self {
            store,
            skills: Vec::new(),
            loaded_rev: None,
            loaded: false,
            selected: 0,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            files: None,
            files_loading: None,
            file_ix: 0,
            proposals: Vec::new(),
            _subs: subs,
        }
    }

    /// The view is shown: fetch the list (again).
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reload(cx);
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        if self.store.read(cx).project.is_none() {
            return;
        }
        self.loaded_rev = Some(self.store.read(cx).instructions_rev);
        let fut = self.store.read(cx).core().skill_list();
        store::call(&self.store, cx, "Loading skills", fut, |this: &mut Self, list, cx| {
            let keep = this.current().map(key);
            let order = catalog::skill_order(&list);
            this.skills = order.into_iter().map(|i| list[i].clone()).collect();
            this.loaded = true;
            if let Some(k) = keep {
                if let Some(i) = this.skills.iter().position(|s| key(s) == k) {
                    this.selected = i;
                }
            }
            // Content may have changed: fetch the files of the selected skill again.
            this.files = None;
            this.ensure_files(cx);
            cx.notify();
        });
    }

    fn current(&self) -> Option<&audit::SkillInfo> {
        self.skills.get(self.selected.min(self.skills.len().saturating_sub(1)))
    }

    fn select(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.selected = step_index(self.selected, delta, self.skills.len());
        self.scroll.scroll_to_item(self.selected);
        self.ensure_files(cx);
        cx.notify();
    }

    fn select_name(&mut self, name: &str, scope: audit::SkillScope, cx: &mut Context<Self>) {
        if let Some(i) = self.skills.iter().position(|s| s.name == name && s.scope == scope) {
            self.selected = i;
            self.ensure_files(cx);
        }
    }

    fn ensure_files(&mut self, cx: &mut Context<Self>) {
        let Some(s) = self.current().cloned() else { return };
        let k = key(&s);
        if self.files.as_ref().is_some_and(|(f, _)| *f == k) || self.files_loading.as_deref() == Some(k.as_str()) {
            return;
        }
        self.files_loading = Some(k.clone());
        let fut = self.store.read(cx).core().skill_get(s.name.clone(), Some(s.scope));
        store::call_or(
            &self.store,
            cx,
            "Reading the skill",
            fut,
            move |this: &mut Self, files, cx| {
                if this.files_loading.as_deref() == Some(k.as_str()) {
                    this.files_loading = None;
                }
                this.files = Some((k.clone(), files));
                this.file_ix = 0;
                cx.notify();
            },
            |this: &mut Self, _, cx| {
                this.files_loading = None;
                cx.notify();
            },
        );
    }

    /// One embedded proposal view per pending proposal of the selected skill.
    fn sync_proposals(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wanted: Vec<audit::Proposal> = match self.current() {
            Some(s) if !s.pending_proposals.is_empty() => {
                let ids = s.pending_proposals.clone();
                self.store
                    .read(cx)
                    .inbox
                    .iter()
                    .filter_map(|i| match &i.kind {
                        InboxKind::Proposal(p) if ids.contains(&p.id) => Some((**p).clone()),
                        _ => None,
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        if wanted.len() == self.proposals.len() && wanted.iter().zip(&self.proposals).all(|(p, (id, _, _))| p.id == *id) {
            return;
        }
        let mut old = std::mem::take(&mut self.proposals);
        for p in wanted {
            if let Some(pos) = old.iter().position(|(id, _, _)| *id == p.id) {
                self.proposals.push(old.remove(pos));
                continue;
            }
            let id = p.id.clone();
            let view = cx.new(|cx| ProposalView::new(self.store.clone(), p, window, cx));
            let subs = [
                cx.subscribe(&view, |_, _, nav: &Nav, cx| cx.emit(nav.clone())),
                cx.subscribe_in(&view, window, |this, _, ev: &ProposalEvent, window, cx| match ev {
                    ProposalEvent::Back => window.focus(&this.focus, cx),
                    ProposalEvent::Decided => {
                        window.focus(&this.focus, cx);
                        this.reload(cx);
                    }
                }),
            ];
            self.proposals.push((id, view, subs));
        }
    }

    // ---- actions -------------------------------------------------------------------------------

    fn promote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.current().cloned() else { return };
        let acts = catalog::skill_actions(&s);
        if !acts.promote {
            return;
        }
        let run = move |this: &mut Self, cx: &mut Context<Self>| {
            let fut = this.store.read(cx).core().skill_promote(s.name.clone());
            store::call(&this.store, cx, "Promoting the skill", fut, |this: &mut Self, _, cx| this.reload(cx));
        };
        if !acts.promote_overwrites && s.library != audit::LibraryStatus::ProjectNewer {
            return run(self, cx);
        }
        let weak = cx.entity().downgrade();
        let name = self.current().map(|s| s.name.clone()).unwrap_or_default();
        let overwrites = acts.promote_overwrites;
        let run = std::rc::Rc::new(run);
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (weak, run) = (weak.clone(), run.clone());
            alert
                .title(format!("Replace the library copy of {name}?"))
                .description(if overwrites {
                    "The library copy changed too. Promoting replaces it with the project's version; the library's own changes are lost."
                } else {
                    "Promoting replaces the library copy with the project's newer version. Other projects see an update offer; they keep their copy until they take it."
                })
                .ok_text("Replace library copy")
                .ok_variant(if overwrites { ButtonVariant::Danger } else { ButtonVariant::Primary })
                .show_cancel(true)
                .centered()
                .on_ok(move |_, _, cx| {
                    let run = run.clone();
                    weak.update(cx, |this, cx| run(this, cx)).ok();
                    true
                })
        });
    }

    fn add_from_library(&mut self, cx: &mut Context<Self>) {
        let Some(s) = self.current().cloned() else { return };
        if !catalog::skill_actions(&s).add {
            return;
        }
        let name = s.name.clone();
        let fut = self.store.read(cx).core().skill_library_add(s.name);
        store::call(&self.store, cx, "Adding the skill to the project", fut, move |this: &mut Self, _, cx| {
            // Follow it to its project row once the list is back.
            let fut = this.store.read(cx).core().skill_list();
            let name = name.clone();
            store::call(&this.store, cx, "Loading skills", fut, move |this: &mut Self, list, cx| {
                this.skills = catalog::skill_order(&list).into_iter().map(|i| list[i].clone()).collect();
                this.loaded_rev = Some(this.store.read(cx).instructions_rev);
                this.files = None;
                this.select_name(&name, audit::SkillScope::Project, cx);
                cx.notify();
            });
        });
    }

    fn update_from_library(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.current().cloned() else { return };
        let acts = catalog::skill_actions(&s);
        if !acts.update {
            return;
        }
        let weak = cx.entity().downgrade();
        let name = s.name.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (weak, name) = (weak.clone(), name.clone());
            alert
                .title(format!("Update {name} from your library?"))
                .description(if acts.update_overwrites {
                    "The project copy changed since it came from the library. Updating replaces it with the library version; the project's changes are lost (git still has them if they were committed)."
                } else {
                    "The project copy is replaced by the newer library version."
                })
                .ok_text("Update project copy")
                .ok_variant(if acts.update_overwrites { ButtonVariant::Danger } else { ButtonVariant::Primary })
                .show_cancel(true)
                .centered()
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| {
                        let fut = this.store.read(cx).core().skill_library_update(name.clone());
                        store::call(&this.store, cx, "Updating the skill", fut, |this: &mut Self, _, cx| this.reload(cx));
                    })
                    .ok();
                    true
                })
        });
    }

    fn remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.current().cloned() else { return };
        if !catalog::skill_actions(&s).remove {
            return;
        }
        let weak = cx.entity().downgrade();
        let name = s.name.clone();
        let lib = s.library != audit::LibraryStatus::NotInLibrary;
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (weak, name) = (weak.clone(), name.clone());
            alert
                .title(format!("Remove the {name} skill?"))
                .description(format!(
                    "Deletes .driver/skills/{name}/ from the project. Sessions stop seeing it.{}",
                    if lib { " The copy in your library stays." } else { " It is not in your library; git has it if it was committed." }
                ))
                .ok_text("Remove")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .centered()
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| {
                        let fut = this.store.read(cx).core().skill_remove(name.clone());
                        store::call(&this.store, cx, "Removing the skill", fut, |this: &mut Self, _, cx| this.reload(cx));
                    })
                    .ok();
                    true
                })
        });
    }

    fn new_skill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) || self.store.read(cx).project.is_none() {
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. release-notes"));
        let weak = cx.entity().downgrade();
        let first = std::cell::Cell::new(true);
        window.open_dialog(cx, move |d, window, cx| {
            if first.replace(false) {
                input.focus_handle(cx).focus(window, cx);
            }
            let name = input.read(cx).value().trim().to_string();
            let problem = if name.is_empty() { None } else { catalog::valid_skill_name(&name).err() };
            let (input2, weak) = (input.clone(), weak.clone());
            d.title("New skill")
                .w(px(520.))
                .child(
                    v_flex()
                        .gap_2()
                        .child(Input::new(&input))
                        .child(div().text_xs().text_color(cx.theme().muted_foreground).child(
                            "Creates .driver/skills/<name>/SKILL.md from a template: a front matter description (every session pays for it) and the steps (loaded when used).",
                        ))
                        .children(problem.map(|p| div().text_xs().text_color(cx.theme().danger).child(p))),
                )
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().child(Button::new("skill-new-cancel").label("Cancel").outline()))
                        .child(DialogAction::new().child(Button::new("skill-new-ok").primary().label("Create"))),
                )
                .on_ok(move |_, window, cx| {
                    let name = input2.read(cx).value().trim().to_string();
                    if let Err(e) = catalog::valid_skill_name(&name) {
                        window.push_notification(e, cx);
                        return false;
                    }
                    weak.update(cx, |this, cx| this.create(name, cx)).ok();
                    true
                })
        });
    }

    fn create(&mut self, name: String, cx: &mut Context<Self>) {
        if self.skills.iter().any(|s| s.name == name && s.scope == audit::SkillScope::Project) {
            self.store.update(cx, |s, cx| s.error(format!("The project already has a skill named {name}."), cx));
            return;
        }
        let fut = self.store.read(cx).core().skill_save(name.clone(), catalog::skill_template(&name), None);
        store::call(&self.store, cx, "Creating the skill", fut, move |this: &mut Self, _, cx| {
            let fut = this.store.read(cx).core().skill_list();
            let name = name.clone();
            store::call(&this.store, cx, "Loading skills", fut, move |this: &mut Self, list, cx| {
                this.skills = catalog::skill_order(&list).into_iter().map(|i| list[i].clone()).collect();
                this.loaded_rev = Some(this.store.read(cx).instructions_rev);
                this.files = None;
                this.select_name(&name, audit::SkillScope::Project, cx);
                cx.notify();
            });
        });
    }

    fn terminal(&mut self, cx: &mut Context<Self>) {
        if let Some(s) = self.current() {
            cx.emit(Nav::Terminal { cwd: PathBuf::from(&s.path), title: format!("skill {}", s.name) });
        }
    }

    fn editor(&mut self, cx: &mut Context<Self>) {
        if let Some(s) = self.current() {
            let file = self.files.as_ref().and_then(|(_, f)| f.get(self.file_ix)).map(|f| f.path.clone()).unwrap_or_else(|| "SKILL.md".into());
            cx.emit(Nav::Editor { cwd: PathBuf::from(&s.path), files: vec![file] });
        }
    }

    // ---- rendering -----------------------------------------------------------------------------

    fn threshold(&self, cx: &App) -> u32 {
        self.store.read(cx).project.as_ref().map(|p| p.settings.audit.skill_unused_sessions).unwrap_or(30)
    }

    fn render_list(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let focused = self.focus.is_focused(window);
        let threshold = self.threshold(cx);
        let n_project = self.skills.iter().filter(|s| s.scope == audit::SkillScope::Project).count();
        let mut list = v_flex().id("skills-rows").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.scroll).pb_2();
        if n_project > 0 {
            list = list.child(list_group("IN THIS PROJECT", n_project, cx));
        }
        for (i, s) in self.skills.iter().enumerate() {
            if i == n_project && i < self.skills.len() {
                list = list.child(list_group("IN YOUR LIBRARY", self.skills.len() - n_project, cx));
            }
            let project = s.scope == audit::SkillScope::Project;
            let unused = catalog::unused_for(s, threshold);
            let color = if !s.problems.is_empty() {
                theme.danger
            } else if unused.is_some() {
                warn_text(cx)
            } else if project {
                theme.primary
            } else {
                theme.muted_foreground
            };
            let sub = if let Some(p) = s.problems.first() {
                p.clone()
            } else if let Some(n) = unused {
                format!("unused for {n} sessions")
            } else if !s.pending_proposals.is_empty() {
                format!("{} · {}", plural(s.pending_proposals.len(), "proposal waits", "proposals wait"), catalog::usage_line(s))
            } else if project {
                let mut line = catalog::usage_line(s);
                if matches!(s.library, audit::LibraryStatus::LibraryNewer | audit::LibraryStatus::Diverged) {
                    line = format!("{} · {line}", catalog::library_label(s.library));
                }
                line
            } else {
                s.description.clone()
            };
            let row = list_row(("skill-row", i), Icon::new(X::Sparkles), color, s.name.clone(), format!("{} tok", fmt_tokens(s.standing_tokens)), sub, i == self.selected, focused, cx)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.selected = i;
                    window.focus(&this.focus, cx);
                    this.ensure_files(cx);
                    cx.notify();
                }));
            list = list.child(row);
        }
        v_flex()
            .id("skills-list")
            .key_context("List Skills")
            .track_focus(&self.focus)
            .w(px(360.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.select(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.select(1, cx)))
            .on_action(cx.listener(|this, _: &OpenSelected, _, cx| this.editor(cx)))
            .on_action(cx.listener(|this, _: &ItemPromote, w, cx| this.promote(w, cx)))
            .on_action(cx.listener(|this, _: &ItemUpdate, w, cx| this.update_from_library(w, cx)))
            .on_action(cx.listener(|this, _: &ItemAdd, _, cx| this.add_from_library(cx)))
            .on_action(cx.listener(|this, _: &ItemRemove, w, cx| this.remove(w, cx)))
            .on_action(cx.listener(|this, _: &ItemNew, w, cx| this.new_skill(w, cx)))
            .on_action(cx.listener(|this, _: &ItemTerminal, _, cx| this.terminal(cx)))
            .on_action(cx.listener(|this, _: &ItemEditor, _, cx| this.editor(cx)))
            .child(list)
    }

    fn render_detail(&self, s: &audit::SkillInfo, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let project = s.scope == audit::SkillScope::Project;
        let acts = catalog::skill_actions(s);
        let threshold = self.threshold(cx);

        let lib_color = match s.library {
            audit::LibraryStatus::Same => theme.green,
            audit::LibraryStatus::NotInLibrary => muted,
            audit::LibraryStatus::OnlyInLibrary => theme.blue,
            audit::LibraryStatus::Diverged | audit::LibraryStatus::Differs => theme.danger,
            _ => warn_text(cx),
        };
        let header = h_flex()
            .gap_3()
            .items_start()
            .child(div().pt_0p5().child(Icon::new(X::Sparkles).text_color(if project { theme.primary } else { muted })))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_3()
                            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(s.name.clone()))
                            .child(pill(if project { "project" } else { "library" }, if project { theme.primary } else { theme.blue }, cx))
                            .when(project, |d| d.child(pill(catalog::library_label(s.library), lib_color, cx))),
                    )
                    .child(div().text_sm().text_color(muted).child(if s.description.is_empty() { "(no description)".to_string() } else { s.description.clone() })),
            );

        let mut bar = h_flex().gap_2().flex_wrap();
        if acts.add {
            bar = bar.child(
                Button::new("skill-add")
                    .small()
                    .primary()
                    .icon(IconName::Plus)
                    .label("Add to project")
                    .tooltip("Copies it into .driver/skills/")
                    .on_click(cx.listener(|this, _, _, cx| this.add_from_library(cx))),
            );
        }
        if acts.update {
            bar = bar.child(
                Button::new("skill-update")
                    .small()
                    .outline()
                    .icon(X::Import)
                    .label("Update from library")
                    .on_click(cx.listener(|this, _, w, cx| this.update_from_library(w, cx))),
            );
        }
        if acts.promote {
            bar = bar.child(
                Button::new("skill-promote")
                    .small()
                    .outline()
                    .icon(X::Blocks)
                    .label(if s.library == audit::LibraryStatus::NotInLibrary { "Promote to library" } else { "Promote again" })
                    .on_click(cx.listener(|this, _, w, cx| this.promote(w, cx))),
            );
        }
        bar = bar
            .child(Button::new("skill-terminal").small().ghost().icon(X::Terminal).label("Terminal").on_click(cx.listener(|this, _, _, cx| this.terminal(cx))))
            .child(Button::new("skill-editor").small().ghost().icon(X::FilePen).label("Editor").on_click(cx.listener(|this, _, _, cx| this.editor(cx))));
        if acts.remove {
            bar = bar.child(Button::new("skill-remove").small().ghost().icon(X::Trash).label("Remove").on_click(cx.listener(|this, _, w, cx| this.remove(w, cx))));
        }

        let mut body = v_flex().gap_5().child(header).child(bar);

        if !s.problems.is_empty() {
            let mut b = tinted_box(theme.danger, cx).child(section_label("PROBLEMS", cx));
            for p in &s.problems {
                b = b.child(div().text_sm().child(p.clone()));
            }
            body = body.child(b);
        }
        if let Some(n) = catalog::unused_for(s, threshold) {
            body = body.child(tinted_box(warn_text(cx), cx).child(div().text_sm().whitespace_normal().child(format!(
                "Not used in the last {n} sessions (the threshold is {threshold}, in Settings). Every session still pays its {} tokens of description. Remove it, or sharpen the description so the agent knows when to use it.",
                fmt_tokens(s.standing_tokens)
            ))));
        }

        let facts = detail_box(cx)
            .child(fact("Every session", format!("{} tokens (name and description)", fmt_tokens(s.standing_tokens)), cx))
            .child(fact("When used", format!("{} tokens ({} bytes of SKILL.md)", fmt_tokens(s.body_tokens), s.body_bytes), cx))
            .child(fact("Files", plural(s.files as usize, "file", "files"), cx))
            .when(project, |d| d.child(fact("Usage", catalog::usage_line(s), cx)))
            .child(fact("Folder", s.path.clone(), cx));
        body = body.child(facts);

        if !self.proposals.is_empty() {
            let mut sec = detail_section(format!("PENDING PROPOSALS ({})", self.proposals.len()), Some("nothing changes until you decide".into()), cx);
            for (_, v, _) in &self.proposals {
                sec = sec.child(div().p_3().rounded(theme.radius_lg).border_1().border_color(warn_text(cx).opacity(0.5)).child(v.clone()));
            }
            body = body.child(sec);
        } else if !s.pending_proposals.is_empty() {
            body = body.child(div().text_sm().text_color(muted).child(format!("{} in the inbox.", plural(s.pending_proposals.len(), "proposal waits", "proposals wait"))));
        }

        body.child(self.render_files(s, cx))
    }

    fn render_files(&self, s: &audit::SkillInfo, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let files = match &self.files {
            Some((k, f)) if *k == key(s) => f,
            _ => return detail_section("FILES", Some("loading…".into()), cx),
        };
        let ix = self.file_ix.min(files.len().saturating_sub(1));
        let mut tabs = h_flex().gap_1().flex_wrap();
        for (i, f) in files.iter().enumerate() {
            tabs = tabs.child(
                Button::new(("skill-file", i))
                    .xsmall()
                    .ghost()
                    .selected(i == ix)
                    .label(f.path.clone())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.file_ix = i;
                        cx.notify();
                    })),
            );
        }
        let mut sec = detail_section("FILES", None, cx).child(tabs);
        let Some(f) = files.get(ix) else { return sec };
        if f.path.ends_with(".md") {
            let (front, md) = catalog::split_front_matter(&f.text);
            if let Some(front) = front {
                sec = sec.child(code_block(front.to_string(), cx));
            }
            sec = sec.child(
                div()
                    .px_4()
                    .py_3()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .text_sm()
                    .child(TextView::markdown(SharedString::from(format!("skill-md-{}-{ix}", key(s))), md.to_string()).selectable(true)),
            );
        } else {
            sec = sec.child(code_block(f.text.clone(), cx));
        }
        sec
    }
}

impl Render for SkillsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.selected = self.selected.min(self.skills.len().saturating_sub(1));
        self.sync_proposals(window, cx);
        let threshold = self.threshold(cx);
        let project: Vec<&audit::SkillInfo> = self.skills.iter().filter(|s| s.scope == audit::SkillScope::Project).collect();
        let standing: u64 = project.iter().map(|s| s.standing_tokens).sum();
        let unused = project.iter().filter(|s| catalog::unused_for(s, threshold).is_some()).count();
        let mut subtitle = format!("{} · {} tokens in every session", plural(project.len(), "skill", "skills"), fmt_tokens(standing));
        if unused > 0 {
            subtitle.push_str(&format!(" · {unused} unused"));
        }
        let header = page_header("Skills", Some(subtitle.into()), cx)
            .child(key_hint("n", "new", cx))
            .child(key_hint("p", "promote", cx))
            .child(key_hint("l", "add", cx))
            .child(key_hint("e", "edit", cx))
            .child(
                Button::new("skill-new")
                    .small()
                    .outline()
                    .icon(IconName::Plus)
                    .label("New skill")
                    .on_click(cx.listener(|this, _, w, cx| this.new_skill(w, cx))),
            );

        let body = if self.skills.is_empty() {
            empty_state(
                X::Sparkles,
                if self.loaded { "No skills" } else { "Loading skills…" },
                "A skill is a folder in .driver/skills/ with a SKILL.md: a description every session sees and steps the agent loads when it needs them. Audits propose skills; press n to write one yourself.",
                cx,
            )
            .into_any_element()
        } else {
            let list = self.render_list(window, cx);
            let detail = self.current().cloned().map(|s| self.render_detail(&s, cx)).unwrap_or_else(div);
            h_flex()
                .size_full()
                .child(list)
                .child(
                    div()
                        .id("skills-detail")
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_y_scroll()
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                if window.focused(cx).is_none() {
                                    window.focus(&this.focus, cx);
                                }
                            }),
                        )
                        .child(div().max_w(px(900.)).px_6().py_5().child(detail)),
                )
                .into_any_element()
        };
        // Plain-letter chords live on the list pane only, so they never swallow typing in the
        // proposal editors of the detail pane.
        v_flex()
            .id("skills")
            .size_full()
            .child(header)
            .child(div().flex_1().min_h_0().child(body))
    }
}
