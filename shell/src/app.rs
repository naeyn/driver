//! The window frame: sidebar, routed main view, bottom terminal dock, status bar, command palette,
//! notifications and theme.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, Theme, ThemeMode, WindowExt as _,
    button::ButtonVariant,
    h_flex,
    notification::Notification,
    h_resizable, resizable_panel, v_flex, v_resizable, ResizableState,
};
use gpui_kit::*;
use gpui_kit::prelude::*;

use crate::Opts;
use crate::actions::*;
use crate::assets::X;
use crate::core::*;
use crate::panels::{AppChord, DockSide, HostEvent, PanelHost};
use crate::store::{Store, StoreEvent};
use crate::terminal::{PaneEvent, TerminalPane};
use crate::ui_state::UiPrefs;
use crate::views::agreement::AgreementView;
use crate::views::board::BoardView;
use crate::views::common::*;
use crate::views::connections::ConnectionsView;
use crate::views::import::ImportView;
use crate::views::inbox::InboxView;
use crate::views::instructions::{InstrKind, InstructionsView};
use crate::views::manager::ManagerView;
use crate::views::plugins::PluginsView;
use crate::views::skills::SkillsView;
use crate::views::usage::UsageView;
use crate::views::palette::{self, Cmd};
use crate::views::plan::PlanView;
use crate::views::quick::{QuickChatView, QuickEvent};
use crate::views::start_session::StartSessionForm;
use crate::views::project::{SettingsView, WelcomeView};
use crate::views::review::ReviewView;
use crate::views::review_queue::ReviewQueueView;
use crate::views::session::SessionView;
use crate::views::sessions::SessionsView;
use crate::views::sidebar::Sidebar;

pub struct Workspace {
    store: Entity<Store>,
    route: Route,
    sidebar: Entity<Sidebar>,
    board: Entity<BoardView>,
    plan: Entity<PlanView>,
    sessions: Entity<SessionsView>,
    session_views: HashMap<SessionId, Entity<SessionView>>,
    review_queue: Entity<ReviewQueueView>,
    inbox: Entity<InboxView>,
    welcome: Entity<WelcomeView>,
    settings: Entity<SettingsView>,
    agreement: Entity<AgreementView>,
    plugins: Entity<PluginsView>,
    connections: Entity<ConnectionsView>,
    skills: Entity<SkillsView>,
    usage: Entity<UsageView>,
    guidelines: Entity<InstructionsView>,
    checks: Entity<InstructionsView>,
    manual: Entity<InstructionsView>,
    manager: Entity<ManagerView>,
    import: Entity<ImportView>,
    palette: Entity<gpui_kit::component::command::CommandState>,
    review_views: HashMap<ChangesetId, Entity<ReviewView>>,
    terminal: Entity<TerminalPane>,
    terminal_open: bool,
    split: Entity<ResizableState>,
    /// Web panels (created empty: no web view until a panel opens).
    panels: Entity<PanelHost>,
    dock_h: Entity<ResizableState>,
    dock_v: Entity<ResizableState>,
    /// The quick chat drawer (Ctrl+J), docked below or beside the main view.
    quick: Entity<QuickChatView>,
    quick_open: bool,
    quick_h: Entity<ResizableState>,
    quick_v: Entity<ResizableState>,
    focus: FocusHandle,
    started: Instant,
    first_frame_seen: bool,
    /// The window title last set (see [`Store::window_title`]).
    title: String,
    /// Whether the first frame showing an open project has been scheduled (startup probe).
    content_frame_seen: bool,
    /// Reopen the most recent project once the recent list arrives (normal start).
    auto_open: bool,
    /// Route requested on the command line, applied once the project is open.
    initial_route: Option<Route>,
    /// Debounced write of the window placement and last view.
    ui_save: Option<Task<()>>,
    _subs: Vec<Subscription>,
    _tasks: Vec<Task<()>>,
}

fn parse_route(s: &str) -> Option<Route> {
    Some(match s {
        "board" => Route::Board,
        "sessions" => Route::Sessions,
        "review-queue" | "reviews" => Route::ReviewQueue,
        "inbox" => Route::Inbox,
        "welcome" => Route::Welcome,
        "settings" => Route::Settings,
        "agreement" => Route::Agreement,
        "plugins" => Route::Plugins,
        "connections" => Route::Connections,
        "skills" => Route::Skills,
        "usage" => Route::Usage,
        "guidelines" => Route::Guidelines,
        "checks" => Route::Checks,
        "manual" => Route::Manual,
        "manager" => Route::Manager,
        "import" => Route::Import,
        _ => {
            if let Some(id) = s.strip_prefix("session:") {
                Route::Session(id.to_string())
            } else if let Some(id) = s.strip_prefix("plan:") {
                Route::Plan(id.to_string())
            } else {
                let id = s.strip_prefix("review:")?;
                Route::Review(id.to_string())
            }
        }
    })
}

/// The inverse of [`parse_route`]: how the last view is remembered.
fn route_name(r: &Route) -> String {
    match r {
        Route::Board => "board".into(),
        Route::Sessions => "sessions".into(),
        Route::ReviewQueue => "review-queue".into(),
        Route::Inbox => "inbox".into(),
        Route::Welcome => "welcome".into(),
        Route::Settings => "settings".into(),
        Route::Agreement => "agreement".into(),
        Route::Plugins => "plugins".into(),
        Route::Connections => "connections".into(),
        Route::Skills => "skills".into(),
        Route::Guidelines => "guidelines".into(),
        Route::Checks => "checks".into(),
        Route::Manual => "manual".into(),
        Route::Manager => "manager".into(),
        Route::Import => "import".into(),
        Route::Usage => "usage".into(),
        Route::Session(id) => format!("session:{id}"),
        Route::Review(id) => format!("review:{id}"),
        Route::Plan(id) => format!("plan:{id}"),
    }
}

impl Workspace {
    pub fn new(core: Arc<dyn CoreClient>, started: Instant, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let opts = cx.global::<Opts>().clone();
        let store = cx.new(|cx| Store::new(core, cx));
        let sidebar = cx.new(|cx| Sidebar::new(store.clone(), cx));
        let board = cx.new(|cx| BoardView::new(store.clone(), cx));
        let plan = cx.new(|cx| PlanView::new(store.clone(), window, cx));
        let sessions = cx.new(|cx| SessionsView::new(store.clone(), cx));
        let review_queue = cx.new(|cx| ReviewQueueView::new(store.clone(), cx));
        let inbox = cx.new(|cx| InboxView::new(store.clone(), window, cx));
        let welcome = cx.new(|cx| WelcomeView::new(store.clone(), cx));
        let settings = cx.new(|cx| SettingsView::new(store.clone(), window, cx));
        let agreement = cx.new(|cx| AgreementView::new(store.clone(), window, cx));
        let plugins = cx.new(|cx| PluginsView::new(store.clone(), window, cx));
        let connections = cx.new(|cx| ConnectionsView::new(store.clone(), window, cx));
        let skills = cx.new(|cx| SkillsView::new(store.clone(), window, cx));
        let usage = cx.new(|cx| UsageView::new(store.clone(), None, cx));
        let guidelines = cx.new(|cx| InstructionsView::new(store.clone(), InstrKind::Guidelines, window, cx));
        let checks = cx.new(|cx| InstructionsView::new(store.clone(), InstrKind::Checks, window, cx));
        let manual = cx.new(|cx| InstructionsView::new(store.clone(), InstrKind::Manual, window, cx));
        let manager = cx.new(|cx| ManagerView::new(store.clone(), window, cx));
        let import = cx.new(|cx| ImportView::new(store.clone(), window, cx));
        let palette = cx.new(|cx| gpui_kit::component::command::CommandState::new(window, cx));
        let terminal = cx.new(|cx| TerminalPane::new(window, cx));
        let split = cx.new(|_| ResizableState::default());
        let panels = cx.new(|cx| PanelHost::new(store.clone(), window, cx));
        let dock_h = cx.new(|_| ResizableState::default());
        let dock_v = cx.new(|_| ResizableState::default());
        let quick = cx.new(|cx| QuickChatView::new(store.clone(), window, cx));
        let quick_h = cx.new(|_| ResizableState::default());
        let quick_v = cx.new(|_| ResizableState::default());

        let mut subs = Vec::new();
        // Theme: follow the OS unless forced on the command line.
        match opts.theme.as_deref() {
            Some("light") => Theme::change(ThemeMode::Light, Some(window), cx),
            Some("dark") => Theme::change(ThemeMode::Dark, Some(window), cx),
            _ => {
                Theme::sync_system_appearance(Some(window), cx);
                subs.push(cx.observe_window_appearance(window, |_, window, cx| {
                    Theme::sync_system_appearance(Some(window), cx);
                }));
            }
        }
        subs.push(cx.subscribe_in(&store, window, Self::on_store_event));
        subs.push(cx.observe_window_bounds(window, |this, window, cx| {
            let wb = window.window_bounds();
            cx.update_global::<UiPrefs, _>(|p, _| p.remember_bounds(wb));
            this.panels.read(cx).parent_moved();
            this.schedule_ui_save(cx);
        }));
        subs.push(cx.subscribe_in(&panels, window, Self::on_panel_event));
        subs.push(cx.observe(&panels, |_, _, cx| cx.notify()));
        subs.push(cx.on_app_quit(|_, cx| {
            cx.update_global::<UiPrefs, _>(|p, _| p.flush());
            async {}
        }));
        let host = panels.downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let wb = window.window_bounds();
            cx.update_global::<UiPrefs, _>(|p, _| {
                p.remember_bounds(wb);
                p.flush();
            });
            // Pop-out windows close with the main window (the app quits with its last window).
            let _ = host.update(cx, |h, cx| h.shutdown(cx));
            true
        });
        subs.push(cx.observe_in(&store, window, |this, store, window, cx| {
            // Normal start: reopen the most recent project.
            if this.auto_open && store.read(cx).project.is_none() {
                if let Some(r) = store.read(cx).recent.first().cloned() {
                    this.auto_open = false;
                    store.update(cx, |s, cx| s.open_project(r.path, cx));
                }
            }
            // The window title says whether the sessions need you (taskbar, Alt+Tab).
            let title = store.read(cx).window_title();
            if title != this.title {
                window.set_window_title(&title);
                this.title = title;
            }
        }));
        subs.push(cx.subscribe_in(&sidebar, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&board, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&plan, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&sessions, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&review_queue, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&inbox, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&welcome, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&settings, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&agreement, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&plugins, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&connections, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&skills, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&usage, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        for v in [&guidelines, &checks, &manual] {
            subs.push(cx.subscribe_in(v, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        }
        subs.push(cx.subscribe_in(&manager, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&import, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&quick, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        subs.push(cx.subscribe_in(&quick, window, |this, _, ev: &QuickEvent, window, cx| match ev {
            QuickEvent::Close => this.hide_quick(window, cx),
            QuickEvent::Dock(_) => cx.notify(),
        }));
        subs.push(cx.subscribe_in(&terminal, window, |this, _, ev: &PaneEvent, window, cx| match ev {
            PaneEvent::Empty | PaneEvent::Hide => this.hide_terminal(window, cx),
        }));

        let initial_route = opts
            .view
            .as_deref()
            .and_then(parse_route)
            .or_else(|| cx.global::<UiPrefs>().state.view.as_deref().and_then(parse_route));
        let mut this = Self {
            store,
            route: Route::Welcome,
            sidebar,
            board,
            plan,
            sessions,
            session_views: HashMap::new(),
            review_queue,
            inbox,
            welcome,
            settings,
            agreement,
            plugins,
            connections,
            skills,
            usage,
            guidelines,
            checks,
            manual,
            manager,
            import,
            palette,
            review_views: HashMap::new(),
            terminal,
            terminal_open: false,
            split,
            panels,
            dock_h,
            dock_v,
            quick,
            quick_open: false,
            quick_h,
            quick_v,
            focus: cx.focus_handle(),
            started,
            first_frame_seen: false,
            title: crate::store::APP_TITLE.to_string(),
            content_frame_seen: false,
            auto_open: !opts.first_start,
            initial_route,
            ui_save: None,
            _subs: subs,
            _tasks: Vec::new(),
        };
        this.sync_sidebar(cx);
        window.focus(&this.focus, cx);
        // The probe quits on the content frame; this only guards a start with nothing to reopen.
        let exit_after = opts.exit_after_ms.or(opts.probe_startup.then_some(10_000));
        if let Some(ms) = exit_after {
            this._tasks.push(cx.spawn(async move |_, cx| {
                cx.background_executor().timer(std::time::Duration::from_millis(ms)).await;
                cx.update(|cx| cx.quit());
            }));
        }
        this
    }

    fn on_store_event(&mut self, _: &Entity<Store>, ev: &StoreEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            StoreEvent::ProjectOpened => {
                // A remembered session or review may be gone (or belong to another project).
                let route = match self.initial_route.take() {
                    Some(Route::Session(id)) if self.store.read(cx).session(&id).is_none() => Route::Board,
                    Some(Route::Review(id)) if !self.store.read(cx).changesets.iter().any(|c| c.id == id) => Route::Board,
                    Some(Route::Plan(id)) if self.store.read(cx).card(&id).is_none() => Route::Board,
                    None => Route::Board,
                    Some(r) => r,
                };
                self.go(route, window, cx);
                self.apply_startup_options(window, cx);
            }
            StoreEvent::Notice { level, text } => {
                let n = match level {
                    NoticeLevel::Info => Notification::info(text.clone()),
                    NoticeLevel::Success => Notification::success(text.clone()),
                    NoticeLevel::Warning => Notification::warning(text.clone()),
                    NoticeLevel::Error => Notification::error(text.clone()),
                };
                window.push_notification(n, cx);
            }
            StoreEvent::GitRefusal { what, message, refusal, changeset } => self.show_refusal(what, message, refusal, changeset.clone(), window, cx),
            // Shown on the welcome view, which offers `git init`.
            StoreEvent::NotAGitRepo => self.go(Route::Welcome, window, cx),
            StoreEvent::SessionDraft { session_id, plugin, panel, text } => self.place_draft(session_id.clone(), plugin, panel.as_deref(), text, window, cx),
            StoreEvent::Transcript { .. }
            | StoreEvent::Resynced
            | StoreEvent::AgreementUpdated
            | StoreEvent::PanelReload { .. }
            | StoreEvent::PanelToolResult(_)
            | StoreEvent::InstructionsChanged
            | StoreEvent::InitOutcome
            | StoreEvent::ReviewGuideDone { .. } => {}
        }
    }

    /// A shortcut pressed while a web panel had the keyboard (the keyboard is back already).
    fn on_panel_event(&mut self, _: &Entity<PanelHost>, ev: &HostEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            HostEvent::FocusReturned => {
                let h = self.view_focus(cx);
                window.focus(&h, cx);
            }
            HostEvent::Chord(chord) => {
                window.activate_window();
                let h = self.view_focus(cx);
                window.focus(&h, cx);
                match chord {
                    AppChord::CommandPalette => self.open_palette(window, cx),
                    AppChord::NewSession => self.new_session(window, cx),
                    AppChord::TogglePanelDock => self.panels.update(cx, |p, cx| p.toggle_dock(cx)),
                    AppChord::FocusPanel => {}
                    AppChord::ToggleTerminal => self.toggle_terminal(window, cx),
                    AppChord::NewTerminalTab => {
                        let cwd = self.project_root(cx);
                        self.open_terminal(cwd, "shell".into(), None, window, cx);
                    }
                    AppChord::GoBoard => self.go(Route::Board, window, cx),
                    AppChord::GoSessions => self.go(Route::Sessions, window, cx),
                    AppChord::GoReviewQueue => self.go(Route::ReviewQueue, window, cx),
                    AppChord::GoInbox => self.go(Route::Inbox, window, cx),
                    AppChord::GoPlugins => self.go(Route::Plugins, window, cx),
                    AppChord::GoSkills => self.go(Route::Skills, window, cx),
                    AppChord::GoSettings => self.go(Route::Settings, window, cx),
                    AppChord::OpenProject => self.open_folder(window, cx),
                }
            }
        }
    }

    /// ctrl-shift-j: into the panel, or back out of it.
    fn focus_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panels.read(cx).web_focused {
            self.panels.update(cx, |p, cx| p.return_focus(cx));
            let h = self.view_focus(cx);
            window.focus(&h, cx);
        } else {
            self.panels.update(cx, |p, cx| p.focus_panel(cx));
        }
    }

    /// `ui/message` from a panel: the text goes into a session's message field as a draft. It is
    /// never sent; the user reads, edits and sends it (or not).
    fn place_draft(&mut self, session_id: Option<SessionId>, plugin: &str, panel: Option<&str>, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let target = session_id.or_else(|| match &self.route {
            Route::Session(id) => Some(id.clone()),
            _ => None,
        });
        let from = panel.map(|p| format!("{plugin} / {p}")).unwrap_or_else(|| plugin.to_string());
        let Some(id) = target.filter(|id| self.store.read(cx).session(id).is_some()) else {
            window.push_notification(Notification::warning(format!("{from} offered a message, but no session is open. Open a session and try again.")), cx);
            return;
        };
        let view = self.ensure_session_view(&id, window, cx);
        view.update(cx, |v, cx| v.insert_draft(text, window, cx));
        if self.route != Route::Session(id.clone()) {
            self.go(Route::Session(id), window, cx);
        }
        window.push_notification(Notification::info(format!("{from} put a draft in the message field. It is not sent until you send it.")), cx);
    }

    /// A git operation the core refused: what was refused, why, and the paths in the way. A
    /// changeset that conflicts with the base branch gets "Resolve in session" as the primary
    /// button; a merge refused for the user's own uncommitted edits gets "Stash, merge, restore".
    fn show_refusal(&mut self, what: &str, message: &str, r: &GitRefusal, changeset: Option<ChangesetId>, window: &mut Window, cx: &mut Context<Self>) {
        let title = format!("{what} was refused");
        let resolve = changeset.clone().filter(|_| r.kind == "conflicts").filter(|id| {
            let store = self.store.read(cx);
            store.changeset(id).is_some_and(|cs| cs.session_id.is_some() && !store.resolving.contains(id) && !store.is_resolving(cs))
        });
        let stash = changeset
            .as_ref()
            .filter(|_| r.kind == "dirty_overlap")
            .and_then(|id| self.store.read(cx).last_merge.clone().filter(|m| &m.changeset == id));
        let base = self.store.read(cx).project.as_ref().map(|p| p.base_branch.clone()).unwrap_or_else(|| "the base branch".into());
        let weak = cx.entity().downgrade();
        // The core's sentence carries the full worktree path, which the dialog shows on its
        // own line; name it instead so the sentence stays readable.
        let message = match r.worktree.as_deref() {
            Some(w) => {
                let norm = |p: &str| p.replace('\\', "/").trim_end_matches('/').to_lowercase();
                let root = self.store.read(cx).project.as_ref().map(|p| p.root.display().to_string());
                let name = if root.is_some_and(|root| norm(&root) == norm(w)) { "your checkout" } else { "the session worktree" };
                name_workspace(message, std::path::Path::new(w), name)
            }
            None => message.to_string(),
        };
        let r = r.clone();
        window.open_alert_dialog(cx, move |alert, _, cx| {
            let theme = cx.theme();
            let mono = theme.mono_font_family.clone();
            let muted = theme.muted_foreground;
            let shown = r.paths.len().min(30);
            let mut paths = v_flex().gap_0p5();
            for p in &r.paths[..shown] {
                paths = paths.child(
                    h_flex()
                        .gap_1p5()
                        .text_xs()
                        .font_family(mono.clone())
                        .child(Icon::new(IconName::File).xsmall().text_color(muted))
                        .child(div().min_w_0().truncate().child(p.clone())),
                );
            }
            if r.paths.len() > shown {
                paths = paths.child(div().text_xs().text_color(muted).child(format!("… and {} more", r.paths.len() - shown)));
            }
            let body = v_flex()
                .gap_3()
                .child(div().text_sm().child(message.clone()))
                .child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .text_color(muted)
                        .child(pill(r.kind.replace('_', " "), theme.warning, cx))
                        .child("Nothing was changed."),
                )
                .when(!r.paths.is_empty(), |d| {
                    d.child(
                        v_flex()
                            .gap_1()
                            .child(section_label(plural(r.paths.len(), "path", "paths").to_uppercase(), cx))
                            .child(
                                div()
                                    .id("refusal-paths")
                                    .max_h(px(240.))
                                    .overflow_y_scroll()
                                    .p_2()
                                    .rounded(theme.radius)
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(theme.muted.opacity(0.4))
                                    .child(paths),
                            ),
                    )
                })
                .children(r.worktree.clone().map(|w| {
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .child(div().text_color(muted).child("In"))
                        .child(div().min_w_0().truncate().font_family(mono.clone()).child(w))
                }))
                .children(r.detail.clone().map(|d| code_block(d, cx)))
                .when(resolve.is_some(), |d| {
                    d.child(div().text_xs().text_color(muted).child(format!(
                        "Resolve in session sends these files to the session: it merges {base} into its branch, resolves the conflicts keeping both sides' intent, runs the checks and ends its turn with a new revision."
                    )))
                })
                .when(stash.is_some(), |d| {
                    d.child(div().text_xs().text_color(muted).child(
                        "Stash, merge, restore puts your uncommitted edits to these paths aside, merges, and puts them back. If they clash with the merge, git leaves conflict markers in the files, keeps the stash and the inbox says so.",
                    ))
                });
            let alert = alert.title(title.clone()).description(body).centered();
            match (resolve.clone(), stash.clone()) {
                (Some(id), _) => {
                    let weak = weak.clone();
                    alert.ok_text("Resolve in session").show_cancel(true).cancel_text("Close").on_ok(move |_, window, cx| {
                        weak.update(cx, |this, cx| this.resolve_in_session(id.clone(), window, cx)).ok();
                        true
                    })
                }
                (None, Some(merge)) => {
                    let weak = weak.clone();
                    alert.ok_text("Stash, merge, restore").show_cancel(true).cancel_text("Close").on_ok(move |_, window, cx| {
                        weak.update(cx, |this, cx| this.merge_stashing(merge.clone(), window, cx)).ok();
                        true
                    })
                }
                (None, None) => alert.ok_text("Close"),
            }
        });
    }

    /// "Stash, merge, restore" from a refusal dialog: the same merge again with the user's
    /// overlapping edits stashed around it; back to the queue once it went through.
    fn merge_stashing(&mut self, merge: crate::store::PendingMerge, window: &mut Window, cx: &mut Context<Self>) {
        let fut = self.store.read(cx).core().approve_and_merge(merge.changeset.clone(), merge.style, merge.message.clone(), true);
        let store = self.store.downgrade();
        cx.spawn_in(window, async move |this, cx| {
            let r = fut.await;
            let id = merge.changeset.clone();
            match r {
                Err(e) => {
                    store.update(cx, |s, cx| s.report_for("Merging", &e, Some(id), cx)).ok();
                }
                Ok(()) => {
                    this.update_in(cx, |this, window, cx| {
                        crate::store::finish_merge(&this.store, &merge, cx);
                        this.handle_nav(Nav::GoFrom { from: Route::Review(id), to: Route::ReviewQueue }, window, cx)
                    })
                    .ok();
                }
            }
        })
        .detach();
    }

    /// "Resolve in session" from a refusal dialog: lands in the session once the core took it.
    fn resolve_in_session(&mut self, changeset: ChangesetId, window: &mut Window, cx: &mut Context<Self>) {
        let from = self.route.clone();
        crate::store::resolve_in_session(&self.store, changeset, window, cx, move |this, session, window, cx| {
            this.handle_nav(Nav::GoFrom { from, to: Route::Session(session) }, window, cx)
        });
    }

    /// Status bar: which core this window talks to.
    fn connection_pill(&self, cx: &App) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (icon, color, text, tip): (X, Hsla, String, String) = match &self.store.read(cx).connection {
            Connection::Mock => (X::Plug, theme.muted_foreground, "mock core".into(), "Built-in fake core (--mock)".into()),
            Connection::Connecting { detail } => (X::Plug, theme.warning, "connecting…".into(), detail.clone()),
            Connection::Connected { core_version, pid, spawned } => (
                X::Plug,
                theme.success,
                format!("core {core_version}"),
                format!("driver-core pid {pid}{}", if *spawned { ", started by this window; it keeps running when the window closes" } else { "" }),
            ),
            Connection::Disconnected { reason } => (X::Unplug, theme.danger, "core disconnected".into(), reason.clone()),
        };
        h_flex()
            .id("connection")
            .gap_1()
            .px_1p5()
            .rounded(px(3.))
            .bg(theme.muted)
            .child(Icon::new(icon).xsmall().text_color(color))
            .child(text)
            .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
    }

    /// Command-line driven state for screenshots (dialogs, terminal, take over).
    fn apply_startup_options(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let opts = cx.global::<Opts>().clone();
        if opts.terminal {
            let cwd = self.project_root(cx);
            self.open_terminal(cwd, "shell".into(), opts.term_cmd.clone(), window, cx);
        }
        match opts.dialog.as_deref() {
            Some("new-card") => self.board.update(cx, |b, cx| b.new_card(Column::Backlog, window, cx)),
            Some("edit-card") => self.board.update(cx, |b, cx| b.edit_card("c-101", window, cx)),
            Some("start-session") => self.board.update(cx, |b, cx| b.start_session("c-107", window, cx)),
            Some("delete-card") => self.board.update(cx, |b, cx| b.delete_card("c-101", window, cx)),
            Some("git-refusal") => {
                // A merge refused for conflicts, through the same path as a real core error.
                let e = anyhow::Error::new(CoreError {
                    code: 1033,
                    message: "The branch conflicts with main in 3 file(s); nothing was merged.".into(),
                    refusal: Some(GitRefusal {
                        kind: "conflicts".into(),
                        message: "The branch conflicts with main in 3 file(s); nothing was merged.".into(),
                        paths: vec!["crates/driver-core/src/session.rs".into(), "crates/driver-core/src/rpc.rs".into(), "docs/RPC.md".into()],
                        worktree: Some(r"C:\Users\nikla\AppData\Local\agentic-driver\worktrees\cs-5".into()),
                        detail: None,
                    }),
                });
                self.store.update(cx, |s, cx| s.report_for("Approve & merge", &e, Some("cs-5".into()), cx));
            }
            _ => {}
        }
        if let Some((plugin, panel)) = opts.panel.as_deref().and_then(|p| p.split_once('/')) {
            let (plugin, panel) = (plugin.to_string(), panel.to_string());
            self.panels.update(cx, |p, cx| p.open_when_ready(plugin, panel, opts.panel_popout, cx));
        }
        if opts.trails {
            if let Route::Session(id) = self.route.clone() {
                let view = self.ensure_session_view(&id, window, cx);
                view.update(cx, |v, cx| v.set_trails(true, cx));
            }
        }
        if opts.takeover {
            if let Route::Session(id) = self.route.clone() {
                let view = self.ensure_session_view(&id, window, cx);
                // Wait for the transcript so the brief lands on a loaded view.
                let task = cx.spawn_in(window, async move |_, cx| {
                    cx.background_executor().timer(std::time::Duration::from_millis(300)).await;
                    view.update(cx, |v, cx| v.take_over(cx));
                });
                self._tasks.push(task);
            }
        }
    }

    fn project_root(&self, cx: &App) -> PathBuf {
        self.store
            .read(cx)
            .project
            .as_ref()
            .map(|p| p.root.clone())
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn sync_sidebar(&mut self, cx: &mut Context<Self>) {
        let route = self.route.clone();
        let open = self.terminal_open;
        let quick = self.quick_open;
        self.sidebar.update(cx, |s, cx| {
            s.route = route;
            s.terminal_open = open;
            s.quick_open = quick;
            cx.notify();
        });
    }

    pub fn go(&mut self, route: Route, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.read(cx).project.is_none() && !matches!(route, Route::Welcome | Route::Settings) {
            return;
        }
        // Drop review views of changesets that left the queue; a later changeset for the same work
        // starts a fresh review.
        let live: Vec<ChangesetId> = self.store.read(cx).changesets.iter().map(|c| c.id.clone()).collect();
        self.review_views.retain(|id, _| live.contains(id));
        // Quick chats have no session page: their links (inbox, palette) open the drawer.
        if let Route::Session(id) = &route {
            if self.store.read(cx).is_quick_chat(id) {
                self.show_quick(window, cx);
                return;
            }
        }
        match &route {
            Route::Session(id) => {
                self.ensure_session_view(id, window, cx);
            }
            Route::Review(id) => {
                self.ensure_review_view(id, window, cx);
            }
            Route::Plan(id) => self.plan.update(cx, |v, cx| v.show(id.clone(), cx)),
            // Views over core state that is not pushed: fetch it again when shown.
            Route::Plugins => self.plugins.update(cx, |v, cx| v.refresh(cx)),
            Route::Connections => self.connections.update(cx, |v, cx| v.refresh(cx)),
            Route::Skills => self.skills.update(cx, |v, cx| v.refresh(cx)),
            Route::Guidelines => self.guidelines.update(cx, |v, cx| v.refresh(cx)),
            Route::Checks => self.checks.update(cx, |v, cx| v.refresh(cx)),
            Route::Manual => self.manual.update(cx, |v, cx| v.refresh(cx)),
            Route::Manager => self.manager.update(cx, |v, cx| v.refresh(cx)),
            Route::Import => self.import.update(cx, |v, cx| v.refresh(cx)),
            Route::Usage => self.usage.update(cx, |v, cx| v.refresh(cx)),
            _ => {}
        }
        if !matches!(route, Route::Welcome) {
            let name = route_name(&route);
            cx.update_global::<UiPrefs, _>(|p, _| p.state.view = Some(name));
            self.schedule_ui_save(cx);
        }
        if let Route::Session(id) = &route {
            let id = id.clone();
            self.panels.update(cx, |p, _| p.current_session = Some(id));
        }
        self.route = route;
        let handle = self.view_focus(cx);
        window.focus(&handle, cx);
        self.sync_sidebar(cx);
        cx.notify();
    }

    fn schedule_ui_save(&mut self, cx: &mut Context<Self>) {
        self.ui_save = Some(cx.spawn(async move |_, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(500)).await;
            cx.update(|cx| cx.update_global::<UiPrefs, _>(|p, _| p.flush()));
        }));
    }

    /// Session views are created on first visit and kept, so transcript state and scroll position
    /// survive navigation.
    fn ensure_session_view(&mut self, id: &SessionId, window: &mut Window, cx: &mut Context<Self>) -> Entity<SessionView> {
        if let Some(v) = self.session_views.get(id) {
            return v.clone();
        }
        let store = self.store.clone();
        let view = cx.new(|cx| SessionView::new(store, id.clone(), window, cx));
        self._subs.push(cx.subscribe_in(&view, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        self.session_views.insert(id.clone(), view.clone());
        view
    }

    fn ensure_review_view(&mut self, id: &ChangesetId, window: &mut Window, cx: &mut Context<Self>) -> Entity<ReviewView> {
        if let Some(v) = self.review_views.get(id) {
            return v.clone();
        }
        let store = self.store.clone();
        let view = cx.new(|cx| ReviewView::new(store, id.clone(), window, cx));
        self._subs.push(cx.subscribe_in(&view, window, |this, _, nav: &Nav, window, cx| this.handle_nav(nav.clone(), window, cx)));
        self.review_views.insert(id.clone(), view.clone());
        view
    }

    fn view_focus(&self, cx: &App) -> FocusHandle {
        match &self.route {
            Route::Board => self.board.focus_handle(cx),
            Route::Plan(_) => self.plan.focus_handle(cx),
            Route::Sessions => self.sessions.focus_handle(cx),
            Route::Session(id) => match self.session_views.get(id) {
                Some(v) => v.focus_handle(cx),
                None => self.focus.clone(),
            },
            Route::ReviewQueue => self.review_queue.focus_handle(cx),
            Route::Inbox => self.inbox.focus_handle(cx),
            Route::Welcome => self.welcome.focus_handle(cx),
            Route::Settings => self.settings.focus_handle(cx),
            Route::Agreement => self.agreement.focus_handle(cx),
            Route::Review(id) => match self.review_views.get(id) {
                Some(v) => v.focus_handle(cx),
                None => self.focus.clone(),
            },
            Route::Plugins => self.plugins.focus_handle(cx),
            Route::Connections => self.connections.focus_handle(cx),
            Route::Skills => self.skills.focus_handle(cx),
            Route::Guidelines => self.guidelines.focus_handle(cx),
            Route::Checks => self.checks.focus_handle(cx),
            Route::Manual => self.manual.focus_handle(cx),
            Route::Manager => self.manager.focus_handle(cx),
            Route::Import => self.import.focus_handle(cx),
            Route::Usage => self.usage.focus_handle(cx),
        }
    }

    fn handle_nav(&mut self, nav: Nav, window: &mut Window, cx: &mut Context<Self>) {
        match nav {
            Nav::Go(route) => self.go(route, window, cx),
            Nav::GoFrom { from, to } => {
                if self.route == from {
                    self.go(to, window, cx)
                }
            }
            Nav::Terminal { cwd, title } => self.open_terminal(cwd, title, None, window, cx),
            Nav::Editor { cwd, files } => {
                let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "code".into());
                let line = format!("{editor} {}", files.join(" "));
                self.open_terminal(cwd, "editor".into(), Some(line), window, cx);
            }
            Nav::ToggleTerminal => self.toggle_terminal(window, cx),
            Nav::ToggleQuickChat => self.toggle_quick(window, cx),
            Nav::ToggleTheme => self.toggle_theme(window, cx),
            Nav::QuitAll => self.quit_all(window, cx),
            Nav::OpenFolder => self.open_folder(window, cx),
            Nav::SessionEvent { session_id, seq } => {
                self.go(Route::Session(session_id.clone()), window, cx);
                if let Some(v) = self.session_views.get(&session_id).cloned() {
                    v.update(cx, |v, cx| v.reveal_seq(seq, cx));
                }
            }
            Nav::OpenPanel { plugin, panel } => {
                self.panels.update(cx, |p, cx| p.open(&plugin, &panel, cx));
            }
            Nav::NewSession => self.new_session(window, cx),
            Nav::StartAudit => self.start_audit(window, cx),
        }
    }

    /// "New session": a prompt, no card; the agent may create cards (reverse mode).
    fn new_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.read(cx).project.is_none() || window.has_active_dialog(cx) {
            return;
        }
        let weak = cx.weak_entity();
        let handle = window.window_handle();
        StartSessionForm::open_new(
            self.store.clone(),
            None,
            move |id, cx| {
                let weak = weak.clone();
                handle
                    .update(cx, |_, window, cx| {
                        weak.update(cx, |this, cx| this.go(Route::Session(id), window, cx)).ok();
                    })
                    .ok();
            },
            window,
            cx,
        );
    }

    /// "Run an audit": the dialog, then the new audit session.
    fn start_audit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.read(cx).project.is_none() || window.has_active_dialog(cx) {
            return;
        }
        let weak = cx.weak_entity();
        let handle = window.window_handle();
        crate::views::audit_start::AuditForm::open(
            self.store.clone(),
            move |id, cx| {
                let weak = weak.clone();
                handle
                    .update(cx, |_, window, cx| {
                        weak.update(cx, |this, cx| this.go(Route::Session(id), window, cx)).ok();
                    })
                    .ok();
            },
            window,
            cx,
        );
    }

    pub fn open_terminal(&mut self, cwd: PathBuf, title: String, cmd: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        // A session workspace may not exist on disk (mock data, or already cleaned up).
        let cwd = if cwd.is_dir() {
            cwd
        } else {
            let root = self.project_root(cx);
            window.push_notification(
                Notification::warning(format!("{} does not exist; opened the terminal in {}.", cwd.display(), root.display())),
                cx,
            );
            root
        };
        self.terminal.update(cx, |t, cx| t.open_tab(cwd, title, cmd, window, cx));
        self.terminal_open = true;
        let h = self.terminal.focus_handle(cx);
        window.focus(&h, cx);
        self.sync_sidebar(cx);
        cx.notify();
    }

    fn hide_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.terminal_open {
            return;
        }
        self.terminal_open = false;
        let h = self.view_focus(cx);
        window.focus(&h, cx);
        self.sync_sidebar(cx);
        cx.notify();
    }

    fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.terminal_open {
            self.hide_terminal(window, cx);
            return;
        } else if self.terminal.read(cx).tab_count() == 0 {
            let cwd = self.project_root(cx);
            self.open_terminal(cwd, "shell".into(), None, window, cx);
            return;
        } else {
            self.terminal_open = true;
            let h = self.terminal.focus_handle(cx);
            window.focus(&h, cx);
        }
        self.sync_sidebar(cx);
        cx.notify();
    }

    fn show_quick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.read(cx).project.is_none() {
            return;
        }
        self.quick_open = true;
        self.quick.update(cx, |q, cx| q.focus_input(window, cx));
        self.sync_sidebar(cx);
        cx.notify();
    }

    fn hide_quick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.quick_open {
            return;
        }
        self.quick_open = false;
        let h = self.view_focus(cx);
        window.focus(&h, cx);
        self.sync_sidebar(cx);
        cx.notify();
    }

    /// Ctrl+J: opens the drawer, moves the keyboard into it when it is open elsewhere, and closes
    /// it when it already has the keyboard.
    fn toggle_quick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quick_open && self.quick.read(cx).has_focus(window, cx) {
            self.hide_quick(window, cx);
        } else {
            self.show_quick(window, cx);
        }
    }

    /// The main view with the quick chat drawer below or beside it.
    fn with_quick(&mut self, main: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        if !self.quick_open || self.store.read(cx).project.is_none() {
            return main;
        }
        let main = resizable_panel().child(div().size_full().child(main));
        let drawer = self.quick.clone();
        match self.quick.read(cx).side {
            DockSide::Right => h_resizable("quick-h")
                .with_state(&self.quick_h)
                .child(main)
                .child(resizable_panel().size(px(460.)).size_range(px(320.)..px(1400.)).child(drawer))
                .into_any_element(),
            DockSide::Bottom => v_resizable("quick-v")
                .with_state(&self.quick_v)
                .child(main)
                .child(resizable_panel().size(px(340.)).size_range(px(180.)..px(1200.)).child(drawer))
                .into_any_element(),
        }
    }

    fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mode = if cx.theme().is_dark() { ThemeMode::Light } else { ThemeMode::Dark };
        Theme::change(mode, Some(window), cx);
        window.refresh();
    }

    /// "Quit Driver": stops the core as well as the window. Working sessions are named first;
    /// they are detached, not lost, and resume with the next core.
    fn quit_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let busy: Vec<String> = self.store.read(cx).sessions.iter().filter(|s| s.state.is_active()).map(|s| s.title.clone()).collect();
        if busy.is_empty() {
            self.stop_and_quit(window, cx);
            return;
        }
        let weak = cx.weak_entity();
        let detail = match busy.as_slice() {
            [one] => format!("\"{one}\" is still working. It stops now and can be resumed after the next start."),
            many => format!("{} sessions are still working. They stop now and can be resumed after the next start.", many.len()),
        };
        window.open_alert_dialog(cx, move |alert, _, _| {
            let weak = weak.clone();
            alert
                .title("Quit Driver and stop the core?")
                .description(detail.clone())
                .ok_text("Quit")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .centered()
                .on_ok(move |_, window, cx| {
                    weak.update(cx, |this, cx| this.stop_and_quit(window, cx)).ok();
                    true
                })
        });
    }

    fn stop_and_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // What closing the window would save; `cx.quit()` skips that path.
        let wb = window.window_bounds();
        cx.update_global::<UiPrefs, _>(|p, _| {
            p.remember_bounds(wb);
            p.flush();
        });
        self.panels.update(cx, |h, cx| h.shutdown(cx));
        let stop = self.store.read(cx).core().stop_core();
        self._tasks.push(cx.spawn(async move |_, cx| {
            // Quit even if the core does not answer (not running, or stuck).
            let timeout = cx.background_executor().timer(std::time::Duration::from_secs(3));
            let _ = futures::future::select(stop, Box::pin(timeout)).await;
            cx.update(|cx| cx.quit());
        }));
    }

    fn open_folder(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open project".into()),
        });
        let store = self.store.clone();
        cx.spawn(async move |_, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(path) = paths.into_iter().next() {
                    store.update(cx, |s, cx| s.open_project(path, cx));
                }
            }
        })
        .detach();
    }

    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let weak = cx.weak_entity();
        let panel_open = self.panels.read(cx).has_tabs();
        palette::open(
            self.palette.clone(),
            self.store.clone(),
            panel_open,
            move |cmd, window, cx| {
                weak.update(cx, |this, cx| this.run_command(cmd, window, cx)).ok();
            },
            window,
            cx,
        );
    }

    fn run_command(&mut self, cmd: Cmd, window: &mut Window, cx: &mut Context<Self>) {
        match cmd {
            Cmd::Go(route) => self.go(route, window, cx),
            Cmd::NewCard => {
                self.go(Route::Board, window, cx);
                self.board.update(cx, |b, cx| b.new_card(Column::Backlog, window, cx));
            }
            Cmd::StartFreeSession => {
                let weak = cx.weak_entity();
                let handle = window.window_handle();
                StartSessionForm::open(
                    self.store.clone(),
                    None,
                    move |id, cx| {
                        let weak = weak.clone();
                        handle
                            .update(cx, |_, window, cx| {
                                weak.update(cx, |this, cx| this.go(Route::Session(id), window, cx)).ok();
                            })
                            .ok();
                    },
                    window,
                    cx,
                );
            }
            Cmd::NewSession => self.new_session(window, cx),
            Cmd::StartAudit => self.start_audit(window, cx),
            Cmd::OpenPanel { plugin, panel } => self.handle_nav(Nav::OpenPanel { plugin, panel }, window, cx),
            Cmd::TogglePanelDock => self.panels.update(cx, |p, cx| p.toggle_dock(cx)),
            Cmd::PopOutPanel => self.panels.update(cx, |p, cx| p.pop_out(None, cx)),
            Cmd::ReloadPanel => self.panels.update(cx, |p, cx| p.reload(None, cx)),
            Cmd::ToggleTerminal => self.toggle_terminal(window, cx),
            Cmd::ToggleQuickChat => self.toggle_quick(window, cx),
            Cmd::NewTerminalTab => {
                let cwd = self.project_root(cx);
                self.open_terminal(cwd, "shell".into(), None, window, cx);
            }
            Cmd::ToggleTheme => self.toggle_theme(window, cx),
            Cmd::QuitAll => self.quit_all(window, cx),
            Cmd::OpenFolder => self.open_folder(window, cx),
            Cmd::OpenProject(path) => self.store.update(cx, |s, cx| s.open_project(path, cx)),
            Cmd::DebugDropConnection => self.store.read(cx).core().debug_drop_connection(),
        }
    }

    /// The routed view, cached: while the terminal streams output the window redraws every few
    /// milliseconds, and a cached view replays its last layout and paint unless it was notified
    /// (every view observes the store) or the window is refreshed (hover, focus, theme).
    fn render_main(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        fn c<V: Render>(v: &Entity<V>) -> AnyElement {
            v.clone().cached(StyleRefinement::default().size_full()).into_any_element()
        }
        match self.route.clone() {
            Route::Board => c(&self.board),
            Route::Plan(_) => c(&self.plan),
            Route::Sessions => c(&self.sessions),
            Route::Session(id) => match self.session_views.get(&id) {
                Some(v) => c(v),
                None => empty_state(IconName::Bot, "Session not found", id, cx).into_any_element(),
            },
            Route::ReviewQueue => c(&self.review_queue),
            Route::Inbox => c(&self.inbox),
            Route::Welcome => c(&self.welcome),
            Route::Settings => c(&self.settings),
            Route::Agreement => c(&self.agreement),
            Route::Review(id) => match self.review_views.get(&id) {
                Some(v) => c(v),
                None => empty_state(X::GitPullRequest, "Changeset not found", id, cx).into_any_element(),
            },
            Route::Plugins => c(&self.plugins),
            Route::Connections => c(&self.connections),
            Route::Skills => c(&self.skills),
            Route::Guidelines => c(&self.guidelines),
            Route::Checks => c(&self.checks),
            Route::Manual => c(&self.manual),
            Route::Manager => c(&self.manager),
            Route::Import => c(&self.import),
            Route::Usage => c(&self.usage),
        }
    }

    /// The main view with the panel dock beside or below it. The dock is in the layout only while
    /// it is open, so a closed dock costs nothing and its web views are hidden.
    fn with_dock(&mut self, main: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        let (open, side) = {
            let p = self.panels.read(cx);
            (p.dock_open, p.side)
        };
        if !open {
            self.panels.update(cx, |p, cx| p.sync_hidden(cx));
            return div().size_full().child(main).into_any_element();
        }
        let main = resizable_panel().child(div().size_full().child(main));
        let dock = self.panels.clone();
        match side {
            DockSide::Right => h_resizable("dock-h")
                .with_state(&self.dock_h)
                .child(main)
                .child(resizable_panel().size(px(440.)).size_range(px(260.)..px(1400.)).child(dock))
                .into_any_element(),
            DockSide::Bottom => v_resizable("dock-v")
                .with_state(&self.dock_v)
                .child(main)
                .child(resizable_panel().size(px(320.)).size_range(px(160.)..px(1200.)).child(dock))
                .into_any_element(),
        }
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let store = self.store.read(cx);
        let running = store.sessions.iter().filter(|s| s.is_running()).count();
        let perms = store.permission_count();
        let questions = store.question_count();
        let branch = store.project.as_ref().map(|p| p.base_branch.clone());
        let theme = cx.theme();
        h_flex()
            .flex_none()
            .h(px(26.))
            .px_3()
            .gap_4()
            .bg(theme.status_bar)
            .border_t_1()
            .border_color(theme.status_bar_border)
            .text_xs()
            .text_color(theme.muted_foreground)
            .children(branch.map(|b| h_flex().gap_1().child(Icon::new(X::GitBranch).xsmall()).child(b)))
            .child(format!("{running} running"))
            .when(perms > 0, |d| {
                d.child(div().text_color(warn_text(cx)).child(format!("{perms} waiting for permission")))
            })
            .when(questions > 0, |d| {
                d.child(div().text_color(warn_text(cx)).child(if questions == 1 {
                    "1 question for you".to_string()
                } else {
                    format!("{questions} questions for you")
                }))
            })
            .child(div().flex_1())
            .child(key_hint("ctrl-shift-p", "commands", cx))
            .child(key_hint(crate::actions::terminal_keys(cx), "terminal", cx))
            .child(key_hint("ctrl-j", "quick chat", cx))
            .child(self.connection_pill(cx))
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Startup probe: two marks. `first_frame` is the window's first presented frame;
        // `content_frame` is the first frame that shows the reopened project (board etc.).
        let (has_project, opening) = {
            let s = self.store.read(cx);
            (s.project.is_some(), s.opening)
        };
        let first = !self.first_frame_seen;
        // Content: the project is shown, or there is none coming (first start: Welcome is the content).
        let content = !self.content_frame_seen && (has_project || (!self.auto_open && !opening));
        if first || content {
            self.first_frame_seen = true;
            self.content_frame_seen |= content;
            let started = self.started;
            window.on_next_frame(move |_, cx| {
                let (ms, from) = crate::startup::elapsed_since_process_start(started);
                let opts = cx.global::<Opts>().clone();
                let label = if first && !content { "first_frame" } else if first { "first_frame+content_frame" } else { "content_frame" };
                eprintln!("{label}: {ms:.1} ms since {from}");
                if opts.probe_startup {
                    println!("{label}_ms={ms:.1} from={from}");
                    crate::startup::probe_mark(label, started);
                    if content {
                        cx.quit();
                    }
                }
            });
        }
        let main = self.render_main(window, cx);
        let main = self.with_dock(main, cx);
        let main = self.with_quick(main, cx);
        let theme = cx.theme();
        h_flex()
            .id("workspace")
            .key_context("Workspace")
            .track_focus(&self.focus)
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .font_family(theme.font_family.clone())
            .on_action(cx.listener(|this, _: &ToggleTerminal, window, cx| this.toggle_terminal(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleQuickChat, window, cx| this.toggle_quick(window, cx)))
            .on_action(cx.listener(|this, _: &NewTerminalTab, window, cx| {
                let cwd = this.project_root(cx);
                this.open_terminal(cwd, "shell".into(), None, window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoBoard, window, cx| this.go(Route::Board, window, cx)))
            .on_action(cx.listener(|this, _: &GoSessions, window, cx| this.go(Route::Sessions, window, cx)))
            .on_action(cx.listener(|this, _: &GoReviewQueue, window, cx| this.go(Route::ReviewQueue, window, cx)))
            .on_action(cx.listener(|this, _: &GoInbox, window, cx| this.go(Route::Inbox, window, cx)))
            .on_action(cx.listener(|this, _: &GoSettings, window, cx| this.go(Route::Settings, window, cx)))
            .on_action(cx.listener(|this, _: &GoPlugins, window, cx| this.go(Route::Plugins, window, cx)))
            .on_action(cx.listener(|this, _: &GoSkills, window, cx| this.go(Route::Skills, window, cx)))
            .on_action(cx.listener(|this, _: &NewSession, window, cx| this.new_session(window, cx)))
            .on_action(cx.listener(|this, _: &OpenProject, window, cx| this.open_folder(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleTheme, window, cx| this.toggle_theme(window, cx)))
            .on_action(cx.listener(|this, _: &QuitAll, window, cx| this.quit_all(window, cx)))
            .on_action(cx.listener(|this, _: &CommandPalette, window, cx| this.open_palette(window, cx)))
            .on_action(cx.listener(|this, _: &TogglePanelDock, _, cx| this.panels.update(cx, |p, cx| p.toggle_dock(cx))))
            .on_action(cx.listener(|this, _: &FocusPanel, window, cx| this.focus_panel(window, cx)))
            .on_action(cx.listener(|this, _: &PopOutPanel, _, cx| this.panels.update(cx, |p, cx| p.pop_out(None, cx))))
            .on_action(cx.listener(|this, _: &ReloadPanel, _, cx| this.panels.update(cx, |p, cx| p.reload(None, cx))))
            .on_action(cx.listener(|this, _: &ClosePanel, _, cx| this.panels.update(cx, |p, cx| p.close(None, cx))))
            // A click on something that takes no keyboard itself (a detail pane, a header, empty
            // space) keeps the keyboard in the current view, so its keys (the hints top right)
            // keep working. Without this the frame took the keyboard and only global keys worked.
            // Inner focusable elements (lists, inputs, the terminal) handle the click first.
            .on_any_mouse_down(cx.listener(|this, _, window, cx| {
                if !window.default_prevented() {
                    let h = this.view_focus(cx);
                    window.focus(&h, cx);
                    window.prevent_default();
                }
            }))
            // A click into the app takes the keyboard back from a web panel.
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| {
                if this.panels.read(cx).web_focused {
                    this.panels.update(cx, |p, cx| p.return_focus(cx));
                }
            }))
            .child(self.sidebar.clone().cached(StyleRefinement::default().flex_none().w(px(240.)).h_full()))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        div().flex_1().min_h_0().child(
                            v_resizable("main-split")
                                .with_state(&self.split)
                                .child(resizable_panel().child(main))
                                .child(
                                    resizable_panel()
                                        .size(px(300.))
                                        .size_range(px(120.)..px(1600.))
                                        .visible(self.terminal_open)
                                        .child(self.terminal.clone()),
                                ),
                        ),
                    )
                    .child(self.render_status_bar(cx)),
            )
    }
}
