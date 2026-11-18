//! "Run an audit" dialog: a read-only audit session over the project's instruction files, or,
//! with a reference repository, one that extracts rules from that repository's instruction
//! files (`audit.start {reference_repo}`). What it finds arrives as proposals in the inbox.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputState},
    v_flex, WindowExt as _,
};
use gpui_kit::*;

use super::common::*;
use super::run_picker::RunPicker;
use crate::assets::X;
use crate::core::*;
use crate::store::Store;

type Started = Rc<dyn Fn(SessionId, &mut App)>;

pub struct AuditForm {
    store: Entity<Store>,
    repo: Entity<InputState>,
    label: Entity<InputState>,
    run: Entity<RunPicker>,
    starting: bool,
    on_started: Started,
}

impl AuditForm {
    pub fn open<V: 'static>(store: Entity<Store>, on_started: impl Fn(SessionId, &mut App) + 'static, window: &mut Window, cx: &mut Context<V>) {
        let form = cx.new(|cx| {
            let repo = cx.new(|cx| InputState::new(window, cx).placeholder("Optional: absolute path of another repository"));
            let label = cx.new(|cx| InputState::new(window, cx).placeholder("Label (optional; default: the folder name)"));
            let run = cx.new(|cx| RunPicker::new(&store, window, cx));
            AuditForm { store, repo, label, run, starting: false, on_started: Rc::new(on_started) }
        });
        let first = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if first.replace(false) {
                let h = form.read(cx).repo.focus_handle(cx);
                h.focus(window, cx);
            }
            let ok = form.clone();
            let starting = form.read(cx).starting;
            dialog
                .title("Run an audit")
                .w(px(560.))
                .child(form.clone())
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().child(Button::new("audit-cancel").label("Cancel").outline()))
                        .child(DialogAction::new().child(Button::new("audit-start").primary().icon(X::Lightbulb).label("Start audit").loading(starting))),
                )
                .on_ok(move |_, window, cx| ok.update(cx, |f, cx| f.submit(window, cx)))
        });
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions { files: false, directories: true, multiple: false, prompt: Some("Reference repository".into()) });
        let repo = self.repo.clone();
        let handle = window.window_handle();
        cx.spawn(async move |_, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(path) = paths.into_iter().next() {
                    let text = path.to_string_lossy().to_string();
                    handle.update(cx, |_, window, cx| repo.update(cx, |r, cx| r.set_value(text, window, cx))).ok();
                }
            }
        })
        .detach();
    }

    fn submit(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.starting {
            return false;
        }
        let repo = self.repo.read(cx).value().trim().to_string();
        let label = self.label.read(cx).value().trim().to_string();
        if !repo.is_empty() && !(Path::new(&repo).is_absolute() && Path::new(&repo).is_dir()) {
            self.store.update(cx, |s, cx| s.notice(NoticeLevel::Warning, format!("The reference repository must be an existing folder, given by its full path: {repo}"), cx));
            return false;
        }
        let request = AuditStart {
            reference_repo: (!repo.is_empty()).then_some(repo),
            reference_label: (!label.is_empty()).then_some(label),
            ..AuditStart::general(self.run.read(cx).spec(cx))
        };
        self.starting = true;
        let fut = self.store.read(cx).core().audit_start(request);
        let on_started = self.on_started.clone();
        // Not bound to the form: the dialog closes at once, the start lands in the session view.
        let store = self.store.downgrade();
        let app: &mut App = cx;
        app.spawn(async move |cx| match fut.await {
            Ok(id) => cx.update(|cx| on_started(id, cx)),
            Err(e) => {
                store.update(cx, |s, cx| s.report("Starting the audit", &e, cx)).ok();
            }
        })
        .detach();
        true
    }
}

impl Render for AuditForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        v_flex()
            .gap_4()
            .px_1()
            .child(div().text_sm().whitespace_normal().text_color(muted).child(
                "A read-only session reads the project's instruction files (CLAUDE.md, guidelines, skills, checks) and its recent sessions, and proposes changes. Nothing changes until you accept a proposal in the inbox.",
            ))
            .child(
                v_flex()
                    .gap_1p5()
                    .child(section_label("Reference repository", cx))
                    .child(h_flex().gap_2().child(div().flex_1().min_w_0().child(Input::new(&self.repo).small())).child(Button::new("audit-browse").small().outline().icon(IconName::FolderOpen).label("Browse…").on_click(cx.listener(|this, _, w, cx| this.browse(w, cx)))))
                    .child(div().text_xs().whitespace_normal().text_color(muted).child("With a reference repository the audit reads that repository's instruction files instead and proposes the rules worth adopting here, citing its files.")),
            )
            .child(v_flex().gap_1p5().child(section_label("Reference label", cx)).child(Input::new(&self.label).small()))
            .child(v_flex().gap_1p5().child(section_label("Backend and model", cx)).child(self.run.clone()))
    }
}
