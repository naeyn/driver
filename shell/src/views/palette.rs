//! Command palette (Ctrl+Shift+P): go-to, common actions, and every session, changeset, inbox
//! item and recent project by name. The entry list is a pure function of the store so it can be
//! tested; the workspace runs the chosen [`Cmd`].

use std::path::PathBuf;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, IndexPath, WindowExt as _,
    command::{Command, CommandGroup, CommandItem, CommandState},
    h_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::assets::X;
use crate::core::*;
use crate::store::Store;

#[derive(Clone, Debug, PartialEq)]
pub enum Cmd {
    Go(Route),
    NewCard,
    StartFreeSession,
    /// "New session" (reverse mode): a prompt; the agent writes its own cards.
    NewSession,
    /// "Run an audit" dialog.
    StartAudit,
    /// Open a plugin's web panel in the dock.
    OpenPanel { plugin: String, panel: String },
    TogglePanelDock,
    PopOutPanel,
    ReloadPanel,
    ToggleTerminal,
    NewTerminalTab,
    /// Show or hide the quick chat drawer.
    ToggleQuickChat,
    ToggleTheme,
    OpenFolder,
    OpenProject(PathBuf),
    /// Hidden: only listed with `DRIVER_SHELL_DEBUG=1` (see `CoreClient::debug_drop_connection`).
    DebugDropConnection,
    QuitAll,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub label: String,
    pub keys: Option<&'static str>,
    pub icon: IconKind,
    pub keywords: Vec<String>,
    pub cmd: Cmd,
}

/// Icons as data so `entries` stays free of GPUI types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconKind {
    Board,
    Bot,
    Review,
    Inbox,
    Settings,
    Plus,
    Play,
    Terminal,
    Theme,
    Folder,
    Permission,
    Question,
    Failed,
    Leftover,
    Notice,
    Agreement,
    Plugin,
    Skill,
    Hint,
    Proposal,
    Guideline,
    Check,
    Manual,
    Manager,
    Import,
    Panel,
    Usage,
    Power,
    Chat,
}

impl IconKind {
    fn icon(self) -> Icon {
        match self {
            IconKind::Board => IconName::LayoutDashboard.into(),
            IconKind::Bot => IconName::Bot.into(),
            IconKind::Review => Icon::new(X::GitPullRequest),
            IconKind::Inbox => IconName::Inbox.into(),
            IconKind::Settings => IconName::Settings.into(),
            IconKind::Plus => IconName::Plus.into(),
            IconKind::Play => Icon::new(X::CirclePlay),
            IconKind::Terminal => Icon::new(X::Terminal),
            IconKind::Theme => IconName::Sun.into(),
            IconKind::Power => Icon::new(X::Power),
            IconKind::Folder => IconName::FolderOpen.into(),
            IconKind::Permission => Icon::new(X::ShieldAlert),
            IconKind::Question => Icon::new(X::MessageCircleQuestionMark),
            IconKind::Failed => Icon::new(X::OctagonX),
            IconKind::Leftover => Icon::new(X::FolderGit2),
            IconKind::Notice => Icon::new(X::Info),
            IconKind::Agreement => Icon::new(X::Handshake),
            IconKind::Plugin => Icon::new(X::Puzzle),
            IconKind::Skill => Icon::new(X::Blocks),
            IconKind::Hint => Icon::new(X::Lightbulb),
            IconKind::Proposal => Icon::new(X::FilePen),
            IconKind::Guideline => Icon::new(X::BookOpen),
            IconKind::Check => Icon::new(X::ListChecks),
            IconKind::Manual => Icon::new(X::FileText),
            IconKind::Manager => Icon::new(X::Briefcase),
            IconKind::Import => Icon::new(X::Import),
            IconKind::Usage => Icon::new(X::Gauge),
            IconKind::Panel => Icon::new(X::AppWindow),
            IconKind::Chat => Icon::new(X::MessageSquare),
        }
    }
}

fn e(label: impl Into<String>, keys: Option<&'static str>, icon: IconKind, cmd: Cmd) -> Entry {
    Entry { label: label.into(), keys, icon, keywords: Vec::new(), cmd }
}

/// What the palette lists; borrowed from the store.
pub struct Source<'a> {
    pub project: Option<&'a ProjectInfo>,
    pub sessions: &'a [Session],
    pub changesets: &'a [Changeset],
    pub inbox: &'a [InboxItem],
    pub recent: &'a [RecentProject],
    /// Panels of active plugins: (plugin, panel id, title).
    pub panels: Vec<(String, String, String)>,
    /// A panel is open in the dock (offers pop out, reload, hide).
    pub panel_open: bool,
    /// `DRIVER_SHELL_DEBUG=1`: list the debug actions.
    pub debug: bool,
}

impl<'a> Source<'a> {
    pub fn of(store: &'a Store) -> Self {
        Self {
            project: store.project.as_ref(),
            sessions: &store.sessions,
            changesets: &store.changesets,
            inbox: &store.inbox,
            recent: &store.recent,
            panels: store.panels().into_iter().map(|(plugin, d)| (plugin, d.id, d.title)).collect(),
            panel_open: false,
            debug: std::env::var("DRIVER_SHELL_DEBUG").is_ok_and(|v| v == "1"),
        }
    }
}

/// The palette's groups, in display order. Empty groups are dropped.
pub fn entries(store: &Source, dark: bool) -> Vec<(&'static str, Vec<Entry>)> {
    let has_project = store.project.is_some();
    let mut groups = Vec::new();
    if has_project {
        groups.push((
            "Go to",
            vec![
                e("Board", Some("ctrl-1"), IconKind::Board, Cmd::Go(Route::Board)),
                e("Sessions", Some("ctrl-2"), IconKind::Bot, Cmd::Go(Route::Sessions)),
                e(format!("Review queue ({})", store.changesets.len()), Some("ctrl-3"), IconKind::Review, Cmd::Go(Route::ReviewQueue)),
                e(format!("Inbox ({})", store.inbox.len()), Some("ctrl-4"), IconKind::Inbox, Cmd::Go(Route::Inbox)),
                e("Settings", Some("ctrl-,"), IconKind::Settings, Cmd::Go(Route::Settings)),
                e("Working agreement", None, IconKind::Agreement, Cmd::Go(Route::Agreement)),
                e("Plugins", Some("ctrl-5"), IconKind::Plugin, Cmd::Go(Route::Plugins)),
                e("Connections (MCP servers)", None, IconKind::Plugin, Cmd::Go(Route::Connections)),
                e("Skills", Some("ctrl-6"), IconKind::Skill, Cmd::Go(Route::Skills)),
                e("Guidelines", None, IconKind::Guideline, Cmd::Go(Route::Guidelines)),
                e("Checks", None, IconKind::Check, Cmd::Go(Route::Checks)),
                e("Usage (where context tokens went)", None, IconKind::Usage, Cmd::Go(Route::Usage)),
                e("Manual guide (manual.md)", None, IconKind::Manual, Cmd::Go(Route::Manual)),
                e("Project manager (reports, instructions)", None, IconKind::Manager, Cmd::Go(Route::Manager)),
            ],
        ));
    }
    let mut actions = Vec::new();
    if has_project {
        actions.push(e("New card", None, IconKind::Plus, Cmd::NewCard));
        actions.push(e("New session (the agent writes the cards)", Some("ctrl-shift-n"), IconKind::Play, Cmd::NewSession));
        actions.push(e("Start a session without a card", None, IconKind::Play, Cmd::StartFreeSession));
        actions.push(Entry {
            keywords: vec!["audit".into(), "reference repository".into(), "guidelines".into(), "proposals".into()],
            ..e("Run an audit…", None, IconKind::Hint, Cmd::StartAudit)
        });
        actions.push(Entry {
            keywords: vec!["init".into(), "claude code".into(), "history".into(), "cli".into()],
            ..e("Import from Claude Code history", None, IconKind::Import, Cmd::Go(Route::Import))
        });
        for (plugin, panel, title) in &store.panels {
            actions.push(Entry {
                keywords: vec![plugin.clone(), "panel".into(), "plugin".into()],
                ..e(format!("Open panel: {title} ({plugin})"), None, IconKind::Panel, Cmd::OpenPanel { plugin: plugin.clone(), panel: panel.clone() })
            });
        }
        if store.panel_open {
            let kw = |k: &[&str]| k.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            actions.push(Entry { keywords: kw(&["panel dock", "hide panel", "show panel"]), ..e("Show or hide the panel dock", Some("ctrl-shift-d"), IconKind::Panel, Cmd::TogglePanelDock) });
            actions.push(Entry { keywords: kw(&["pop out panel", "panel window", "undock panel"]), ..e("Pop out the panel into its own window", None, IconKind::Panel, Cmd::PopOutPanel) });
            actions.push(Entry { keywords: kw(&["reload panel", "refresh panel"]), ..e("Reload the panel", None, IconKind::Panel, Cmd::ReloadPanel) });
        }
    }
    if has_project {
        actions.push(Entry {
            keywords: vec!["quick chat".into(), "devops".into(), "checkout".into(), "ask".into()],
            ..e("Quick chat in the checkout", Some("ctrl-j"), IconKind::Chat, Cmd::ToggleQuickChat)
        });
    }
    actions.push(e("Toggle terminal", Some("ctrl-`"), IconKind::Terminal, Cmd::ToggleTerminal));
    actions.push(e("New terminal tab", Some("ctrl-shift-`"), IconKind::Terminal, Cmd::NewTerminalTab));
    actions.push(e(if dark { "Switch to light theme" } else { "Switch to dark theme" }, None, IconKind::Theme, Cmd::ToggleTheme));
    actions.push(e("Open project folder…", Some("ctrl-alt-o"), IconKind::Folder, Cmd::OpenFolder));
    actions.push(Entry {
        keywords: ["quit", "exit", "stop core", "shutdown", "close everything"].map(Into::into).to_vec(),
        ..e("Quit Driver (stop the core too)", Some("ctrl-shift-q"), IconKind::Power, Cmd::QuitAll)
    });
    if store.debug {
        actions.push(e("Debug: drop the core connection (reconnect + resync)", None, IconKind::Notice, Cmd::DebugDropConnection));
    }
    groups.push(("Actions", actions));

    let sessions: Vec<Entry> = store
        .sessions
        .iter()
        .map(|s| Entry {
            label: s.title.clone(),
            keys: None,
            icon: IconKind::Bot,
            keywords: vec![s.id.clone(), s.state.label().to_string(), "session".into()],
            cmd: Cmd::Go(Route::Session(s.id.clone())),
        })
        .collect();
    groups.push(("Sessions", sessions));

    let reviews: Vec<Entry> = store
        .changesets
        .iter()
        .map(|c| Entry {
            label: format!("Review: {}", c.title),
            keys: None,
            icon: IconKind::Review,
            keywords: vec![c.id.clone(), c.branch.clone(), "changeset".into()],
            cmd: Cmd::Go(Route::Review(c.id.clone())),
        })
        .collect();
    groups.push(("Reviews", reviews));

    let inbox: Vec<Entry> = store
        .inbox
        .iter()
        .map(|i| {
            let (label, icon) = match &i.kind {
                InboxKind::Permission(p) => (format!("Allow {}? ({})", p.tool, p.session_title), IconKind::Permission),
                InboxKind::Question(q) => (format!("Answer: {}", q.summary()), IconKind::Question),
                InboxKind::FailedSession(f) => (format!("Failed: {}", f.session_title), IconKind::Failed),
                InboxKind::Leftover(l) => (format!("Leftover workspace {}", shorten_path(&l.path)), IconKind::Leftover),
                InboxKind::Notice(n) => (n.title.clone(), IconKind::Notice),
                InboxKind::PluginActivation(r) => (format!("Activate plugin {}?", r.name), IconKind::Plugin),
                InboxKind::McpApproval(r) => (format!("Connect MCP server {}?", r.name), IconKind::Plugin),
                InboxKind::Hint(h) => (format!("Audit hint: {}", h.title), IconKind::Hint),
                InboxKind::Proposal(p) => (format!("Proposal: {}", p.title), IconKind::Proposal),
                InboxKind::TokenGate(g) => (format!("Paused at token limit: {}", g.session_title), IconKind::Notice),
                InboxKind::InitOutcome { title, .. } => (title.clone(), IconKind::Import),
            };
            let cmd = match &i.kind {
                InboxKind::InitOutcome { .. } => Cmd::Go(Route::Import),
                // The session shows the question inline, with the conversation that led to it.
                InboxKind::Question(q) => Cmd::Go(Route::Session(q.session_id.0.clone())),
                _ => Cmd::Go(Route::Inbox),
            };
            Entry { label, keys: None, icon, keywords: vec!["inbox".into()], cmd }
        })
        .collect();
    groups.push(("Inbox", inbox));

    let current = store.project.map(|p| p.root.clone());
    let recent: Vec<Entry> = store
        .recent
        .iter()
        .filter(|r| Some(&r.path) != current.as_ref())
        .map(|r| Entry {
            label: format!("Open {}", r.name),
            keys: None,
            icon: IconKind::Folder,
            keywords: vec![r.path.display().to_string(), "project".into()],
            cmd: Cmd::OpenProject(r.path.clone()),
        })
        .collect();
    groups.push(("Recent projects", recent));

    groups.retain(|(_, v)| !v.is_empty());
    groups
}

/// Opens the palette as a dialog. `run` receives the chosen command after the dialog closed.
pub fn open(
    state: Entity<CommandState>,
    store: Entity<Store>,
    panel_open: bool,
    run: impl Fn(Cmd, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    state.update(cx, |s, cx| s.set_query("", window, cx));
    let run = std::rc::Rc::new(run);
    let first = std::cell::Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if first.replace(false) {
            state.update(cx, |s, cx| s.focus(window, cx));
        }
        let mut src = Source::of(store.read(cx));
        src.panel_open = panel_open;
        let mut groups = entries(&src, cx.theme().is_dark());
        let term_keys = crate::actions::terminal_keys(cx);
        let tab_keys = crate::actions::new_terminal_tab_keys(cx);
        for e in groups.iter_mut().flat_map(|(_, v)| v.iter_mut()) {
            match e.cmd {
                Cmd::ToggleTerminal => e.keys = Some(term_keys),
                Cmd::NewTerminalTab => e.keys = Some(tab_keys),
                _ => {}
            }
        }
        let cmds: Vec<Vec<Cmd>> = groups.iter().map(|(_, v)| v.iter().map(|e| e.cmd.clone()).collect()).collect();
        let mut command = Command::new(&state).placeholder("Type a command, a session, a changeset…").bordered(false).max_h(px(440.));
        for (label, items) in groups {
            let mut g = CommandGroup::new().label(label);
            for entry in items {
                // Every row uses the same custom layout so icons line up whether or not a row
                // shows a shortcut. The label still drives filtering.
                let (icon, label, keys) = (entry.icon, entry.label.clone(), entry.keys);
                let item = CommandItem::new().label(entry.label.clone()).keywords(entry.keywords.clone()).child(move |_, cx| {
                    h_flex()
                        .w_full()
                        .gap_2()
                        .child(icon.icon().text_color(cx.theme().muted_foreground))
                        .child(div().flex_1().min_w_0().truncate().child(label.clone()))
                        .when_some(keys, |el, keys| el.child(key_hint(keys, "", cx)))
                });
                g = g.item(item);
            }
            command = command.group(g);
        }
        let run = run.clone();
        dialog
            .w(px(640.))
            .margin_top(px(90.))
            .close_button(false)
            .p_0()
            .child(command.on_confirm(move |ix: IndexPath, window, cx| {
                let Some(cmd) = cmds.get(ix.section).and_then(|g| g.get(ix.row)).cloned() else { return };
                window.close_dialog(cx);
                run(cmd, window, cx);
            }))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui_kit::*` brings GPUI's own `test` attribute into scope; use the standard one.
    use std::prelude::v1::test;

    use crate::core::fixtures;

    #[test]
    fn without_a_project_only_actions_and_projects() {
        let recent = fixtures::recent_projects();
        let src = Source { project: None, sessions: &[], changesets: &[], inbox: &[], recent: &recent, panels: vec![], panel_open: false, debug: false };
        let groups = entries(&src, true);
        let names: Vec<_> = groups.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, ["Actions", "Recent projects"]);
        assert!(!groups[0].1.iter().any(|e| e.cmd == Cmd::NewCard));
        assert_eq!(groups[1].1.len(), recent.len());
    }

    #[test]
    fn with_a_project_lists_everything_but_the_open_project() {
        let recent = fixtures::recent_projects();
        let project = fixtures::project(&recent[0].path);
        let (sessions, changesets, inbox) = (fixtures::sessions(), fixtures::changesets(), fixtures::inbox());
        let src = Source { project: Some(&project), sessions: &sessions, changesets: &changesets, inbox: &inbox, recent: &recent, panels: vec![], panel_open: false, debug: false };
        let groups = entries(&src, false);
        assert_eq!(groups[0].0, "Go to");
        let find = |name: &str| groups.iter().find(|(n, _)| *n == name).map(|(_, v)| v.len()).unwrap_or(0);
        assert_eq!(find("Sessions"), sessions.len());
        assert_eq!(find("Reviews"), changesets.len());
        assert_eq!(find("Inbox"), inbox.len());
        assert!(recent.iter().any(|r| r.path == project.root));
        assert_eq!(find("Recent projects"), recent.len() - 1);
        let theme = groups.iter().flat_map(|(_, v)| v).find(|e| e.cmd == Cmd::ToggleTheme).unwrap();
        assert_eq!(theme.label, "Switch to dark theme");
        assert!(!groups.iter().flat_map(|(_, v)| v).any(|e| e.cmd == Cmd::DebugDropConnection));
    }

    #[test]
    fn debug_actions_only_when_asked_for() {
        let src = Source { project: None, sessions: &[], changesets: &[], inbox: &[], recent: &[], panels: vec![], panel_open: false, debug: true };
        let groups = entries(&src, true);
        assert!(groups.iter().flat_map(|(_, v)| v).any(|e| e.cmd == Cmd::DebugDropConnection));
    }
}
