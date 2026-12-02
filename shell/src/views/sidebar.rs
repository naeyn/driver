//! Left sidebar: project switcher, navigation with count badges, active sessions, footer toggles.

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::*;
use gpui_kit::prelude::*;

use super::common::*;
use crate::assets::X;
use crate::core::*;
use crate::store::Store;

pub struct Sidebar {
    store: Entity<Store>,
    pub route: Route,
    pub terminal_open: bool,
    pub quick_open: bool,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for Sidebar {}

impl Sidebar {
    pub fn new(store: Entity<Store>, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.observe(&store, |_, _, cx| cx.notify())];
        Self { store, route: Route::Board, terminal_open: false, quick_open: false, _subs: subs }
    }

    fn nav_item(
        &self,
        id: &'static str,
        icon: Icon,
        label: &'static str,
        route: Route,
        badge: Option<Div>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let active = match (&self.route, &route) {
            (Route::Session(_), Route::Sessions) => true,
            (Route::Review(_), Route::ReviewQueue) => true,
            (Route::Plan(_), Route::Board) => true,
            (a, b) => a == b,
        };
        let theme = cx.theme();
        let (bg, fg) = if active { (theme.sidebar_accent, theme.sidebar_accent_foreground) } else { (theme.transparent, theme.sidebar_foreground) };
        h_flex()
            .id(id)
            .h(px(32.))
            .px_2()
            .gap_2()
            .rounded(theme.radius)
            .bg(bg)
            .text_color(fg)
            .text_sm()
            .when(active, |d| d.font_weight(FontWeight::MEDIUM))
            .cursor_pointer()
            .hover(|s| s.bg(theme.sidebar_accent.opacity(0.7)))
            .child(icon.small().text_color(if active { theme.sidebar_primary } else { theme.muted_foreground }))
            .child(div().flex_1().child(label))
            .children(badge)
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(Nav::Go(route.clone()))))
    }

    fn session_item(&self, s: &Session, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let active = self.route == Route::Session(s.id.clone());
        let theme = cx.theme();
        let id = s.id.clone();
        h_flex()
            .id(SharedString::from(format!("sb-{}", s.id)))
            .h(px(28.))
            .pl(px(30.))
            .pr_2()
            .gap_2()
            .rounded(theme.radius)
            .text_xs()
            .when(active, |d| d.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground))
            .when(!active, |d| d.text_color(theme.sidebar_foreground.opacity(0.85)))
            .cursor_pointer()
            .hover(|st| st.bg(theme.sidebar_accent.opacity(0.7)))
            .child(dot(state_color(s.state, cx)).size(px(7.)))
            .child(div().flex_1().min_w_0().truncate().child(s.title.clone()))
            .when(s.pending_permission.is_some(), |d| {
                d.child(Icon::new(IconName::TriangleAlert).xsmall().text_color(warn_text(cx)))
            })
            // The agent asked a question and waits for the answer.
            .when(s.state == SessionState::WaitingAnswer, |d| {
                d.child(Icon::new(X::MessageCircleQuestionMark).xsmall().text_color(warn_text(cx)))
            })
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(Nav::Go(Route::Session(id.clone())))))
    }
}

fn group_label(text: &'static str, cx: &App) -> Div {
    div().pt_3().pb_1().px_2().text_xs().font_weight(FontWeight::MEDIUM).text_color(cx.theme().muted_foreground).child(text)
}

impl Render for Sidebar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let project = store.project.clone();
        let recent = store.recent.clone();
        let review = store.review_count();
        let inbox = store.inbox_count();
        // Permissions and questions both block an agent on you: the inbox badge turns urgent.
        let perms = store.permission_count() + store.question_count();
        // An import is running or has results to look at.
        let import_badge = match store.init_status.state {
            InitState::Running => Some(dot(cx.theme().blue).size(px(7.))),
            InitState::OutcomeReady => Some(dot(cx.theme().warning).size(px(7.))),
            _ => None,
        };
        // Store order (the order the core listed them, new ones appended), never by state: a row
        // must not jump while the user is about to click it. The state dot shows what needs you.
        let live: Vec<Session> = store
            .sessions
            .iter()
            .filter(|s| {
                matches!(
                    s.state,
                    SessionState::Starting
                        | SessionState::Running
                        | SessionState::WaitingPermission
                        | SessionState::WaitingAnswer
                        | SessionState::Idle
                        | SessionState::Interrupted
                        | SessionState::TakenOver
                )
            })
            .cloned()
            .collect();
        let has_project = project.is_some();
        let (name, path) = project
            .as_ref()
            .map(|p| (p.name.clone(), shorten_path(&p.root)))
            .unwrap_or_else(|| ("No project".into(), "Open a folder to start".into()));

        let switcher = Button::new("project-switcher")
            .ghost()
            .w_full()
            .h(px(48.))
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .size(px(28.))
                            .flex_none()
                            .rounded(cx.theme().radius)
                            .bg(cx.theme().primary)
                            .text_color(cx.theme().primary_foreground)
                            .text_sm()
                            .font_weight(FontWeight::BOLD)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(name.chars().next().unwrap_or('?').to_uppercase().to_string()),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .items_start()
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).truncate().child(name))
                            .child(div().text_xs().text_color(cx.theme().muted_foreground).truncate().max_w_full().child(path)),
                    )
                    .child(Icon::new(IconName::ChevronDown).xsmall().text_color(cx.theme().muted_foreground)),
            )
            .dropdown_menu({
                let weak = cx.weak_entity();
                move |menu, _, _| {
                    let mut menu = menu.min_w(px(280.)).label("Recent projects");
                    for r in &recent {
                        let w = weak.clone();
                        let path = r.path.clone();
                        menu = menu.item(
                            PopupMenuItem::new(format!("{}   {}", r.name, r.last_opened))
                                .icon(IconName::Folder)
                                .on_click(move |_, _, cx| {
                                    w.update(cx, |this, cx| {
                                        this.store.update(cx, |s, cx| s.open_project(path.clone(), cx));
                                    })
                                    .ok();
                                }),
                        );
                    }
                    let w = weak.clone();
                    menu.separator().item(
                        PopupMenuItem::new("Open folder…")
                            .icon(IconName::FolderOpen)
                            .on_click(move |_, _, cx| {
                                w.update(cx, |_, cx| cx.emit(Nav::OpenFolder)).ok();
                            }),
                    )
                }
            });

        let mut nav = v_flex()
            .gap_0p5()
            .px_2()
            .child(self.nav_item("nav-board", Icon::new(IconName::LayoutDashboard), "Board", Route::Board, None, cx))
            .child(self.nav_item("nav-sessions", Icon::new(IconName::Bot), "Sessions", Route::Sessions, None, cx));
        for s in &live {
            nav = nav.child(self.session_item(s, cx));
        }
        nav = nav
            .child(self.nav_item(
                "nav-review",
                Icon::new(IconName::GalleryVerticalEnd),
                "Review queue",
                Route::ReviewQueue,
                (review > 0).then(|| count_badge(review, false, cx)),
                cx,
            ))
            .child(self.nav_item(
                "nav-inbox",
                Icon::new(IconName::Inbox),
                "Inbox",
                Route::Inbox,
                (inbox > 0).then(|| count_badge(inbox, perms > 0, cx)),
                cx,
            ))
            .child(group_label("PROJECT", cx))
            .child(self.nav_item("nav-skills", Icon::new(X::Blocks), "Skills", Route::Skills, None, cx))
            .child(self.nav_item("nav-plugins", Icon::new(X::Puzzle), "Plugins", Route::Plugins, None, cx))
            .child(self.nav_item("nav-connections", Icon::new(X::Plug), "Connections", Route::Connections, None, cx))
            .child(self.nav_item("nav-guidelines", Icon::new(X::BookOpen), "Guidelines", Route::Guidelines, None, cx))
            .child(self.nav_item("nav-checks", Icon::new(X::ListChecks), "Checks", Route::Checks, None, cx))
            .child(self.nav_item("nav-usage", Icon::new(X::Gauge), "Usage", Route::Usage, None, cx))
            .child(self.nav_item("nav-manual", Icon::new(X::FileText), "Manual guide", Route::Manual, None, cx))
            .child(self.nav_item("nav-manager", Icon::new(X::Briefcase), "Project manager", Route::Manager, None, cx))
            .child(self.nav_item("nav-agreement", Icon::new(X::Handshake), "Working agreement", Route::Agreement, None, cx))
            .child(group_label("HISTORY", cx))
            .child(self.nav_item("nav-import", Icon::new(X::Import), "Import from Claude Code", Route::Import, import_badge, cx));

        let new_session = Button::new("sb-new-session")
            .outline()
            .small()
            .w_full()
            .icon(X::SquarePlus)
            .label("New session")
            .tooltip("Describe the work; the agent writes the cards (Ctrl+Shift+N)")
            .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::NewSession)));
        let is_dark = cx.theme().is_dark();
        let theme = cx.theme();
        v_flex()
            .w(px(240.))
            .flex_none()
            .h_full()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(div().p_2().child(switcher))
            .when(has_project, |d| {
                d.child(div().px_2().pb_2().child(new_session))
                .child(div().id("sb-nav").flex_1().min_h_0().overflow_y_scroll().pb_2().child(nav))
            })
            .when(!has_project, |d| d.child(div().flex_1()))
            .child(
                h_flex()
                    .p_2()
                    .gap_1()
                    .border_t_1()
                    .border_color(theme.sidebar_border)
                    .child(
                        Button::new("sb-settings")
                            .ghost()
                            .small()
                            .icon(IconName::Settings)
                            .label("Settings")
                            .selected(self.route == Route::Settings)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Settings)))),
                    )
                    .child(div().flex_1())
                    .when(has_project, |d| {
                        d.child(
                            Button::new("sb-quick")
                                .ghost()
                                .small()
                                .icon(X::MessageSquare)
                                .selected(self.quick_open)
                                .tooltip("Quick chat in the checkout (Ctrl+J)")
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::ToggleQuickChat))),
                        )
                    })
                    .child(
                        Button::new("sb-theme")
                            .ghost()
                            .small()
                            .icon(if is_dark { IconName::Sun } else { IconName::Moon })
                            .tooltip("Toggle light / dark")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::ToggleTheme))),
                    )
                    .child(
                        Button::new("sb-terminal")
                            .ghost()
                            .small()
                            .icon(IconName::SquareTerminal)
                            .selected(self.terminal_open)
                            .tooltip(format!("Terminal ({})", crate::actions::keys_label(crate::actions::terminal_keys(cx))))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::ToggleTerminal))),
                    )
                    .child(
                        Button::new("sb-quit")
                            .ghost()
                            .small()
                            .icon(X::Power)
                            .tooltip("Quit Driver and stop the core (Ctrl+Shift+Q)")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::QuitAll))),
                    ),
            )
    }
}
