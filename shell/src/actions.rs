//! Actions and key bindings. Global bindings have no context; view bindings are scoped by the
//! view's key context so plain letters only act where they make sense.

use gpui_kit::*;

gpui_kit::actions!(
    driver,
    [
        // global
        ToggleTerminal,
        NewTerminalTab,
        CommandPalette,
        GoBoard,
        GoSessions,
        GoReviewQueue,
        GoInbox,
        GoSettings,
        GoPlugins,
        GoSkills,
        NewSession,
        OpenProject,
        ToggleTheme,
        ToggleQuickChat,
        Quit,
        /// Quit Driver completely: stop the core too (sessions detach and resume later).
        QuitAll,
        // quick chat drawer
        CloseQuickChat,
        NewQuickChat,
        // message fields that Tab leaves (views::common::tab_leaves)
        NextField,
        PrevField,
        // board
        NewCard,
        EditCard,
        StartSession,
        OpenCardSession,
        SelectUp,
        SelectDown,
        SelectLeft,
        SelectRight,
        MoveCardUp,
        MoveCardDown,
        MoveCardLeft,
        MoveCardRight,
        DeleteCard,
        // lists (sessions, review queue, inbox)
        OpenSelected,
        // session
        FocusPrompt,
        // the `/` skill picker over the message field
        PickerUp,
        PickerDown,
        PickerAccept,
        PickerClose,
        Interrupt,
        TakeOver,
        HandBack,
        OpenEditor,
        ExpandAll,
        CollapseAll,
        // review
        NextFile,
        PrevFile,
        NextHunk,
        PrevHunk,
        CommentHunk,
        CancelEdit,
        ApproveMerge,
        Discard,
        RequestChanges,
        ToggleWrap,
        // review, review queue, inbox: send a conflicting changeset back to its session
        ResolveInSession,
        // inbox
        Allow,
        AllowForSession,
        Deny,
        // detail panes (proposals, hints, activation requests)
        AcceptItem,
        EditItem,
        RejectItem,
        DismissItem,
        RunItem,
        Back,
        // a question the agent asked (option lists of the question form)
        PickOption1,
        PickOption2,
        PickOption3,
        PickOption4,
        PickOption5,
        PickOption6,
        PickOption7,
        PickOption8,
        PickOption9,
        SendAnswer,
        SkipQuestion,
        // catalog views (plugins, skills, guidelines, checks, manual, import)
        ItemActivate,
        ItemDisable,
        ItemRestart,
        ItemPromote,
        ItemUpdate,
        ItemAdd,
        ItemRemove,
        ItemOpenPanel,
        ItemTerminal,
        ItemEditor,
        ItemNew,
        ItemRun,
        ItemToggle,
        // web panels
        TogglePanelDock,
        FocusPanel,
        PopOutPanel,
        ReloadPanel,
        ClosePanel,
        // terminal
        TermCopy,
        TermPaste,
        CloseTerminalTab,
        NextTerminalTab,
        PrevTerminalTab,
    ]
);

/// Global bindings avoid keys a shell or editor in the terminal pane needs (ctrl-k, ctrl-o, ...).
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-`", ToggleTerminal, None),
        KeyBinding::new("ctrl-shift-`", NewTerminalTab, None),
        KeyBinding::new("ctrl-shift-p", CommandPalette, None),
        KeyBinding::new("ctrl-shift-q", QuitAll, None),
        KeyBinding::new("ctrl-1", GoBoard, None),
        KeyBinding::new("ctrl-2", GoSessions, None),
        KeyBinding::new("ctrl-3", GoReviewQueue, None),
        KeyBinding::new("ctrl-4", GoInbox, None),
        KeyBinding::new("ctrl-,", GoSettings, None),
        KeyBinding::new("ctrl-5", GoPlugins, None),
        KeyBinding::new("ctrl-6", GoSkills, None),
        KeyBinding::new("ctrl-shift-n", NewSession, None),
        // web panel dock
        KeyBinding::new("ctrl-shift-d", TogglePanelDock, None),
        KeyBinding::new("ctrl-shift-j", FocusPanel, None),
        KeyBinding::new("ctrl-alt-o", OpenProject, None),
        // quick chat drawer (ctrl-` is the terminal)
        KeyBinding::new("ctrl-j", ToggleQuickChat, None),
        // board
        KeyBinding::new("n", NewCard, Some("Board")),
        KeyBinding::new("ctrl-l", FocusPrompt, Some("Board")),
        KeyBinding::new("e", EditCard, Some("Board")),
        KeyBinding::new("enter", EditCard, Some("Board")),
        KeyBinding::new("s", StartSession, Some("Board")),
        KeyBinding::new("o", OpenCardSession, Some("Board")),
        KeyBinding::new("up", SelectUp, Some("Board")),
        KeyBinding::new("down", SelectDown, Some("Board")),
        KeyBinding::new("left", SelectLeft, Some("Board")),
        KeyBinding::new("right", SelectRight, Some("Board")),
        KeyBinding::new("k", SelectUp, Some("Board")),
        KeyBinding::new("j", SelectDown, Some("Board")),
        KeyBinding::new("h", SelectLeft, Some("Board")),
        KeyBinding::new("l", SelectRight, Some("Board")),
        KeyBinding::new("alt-up", MoveCardUp, Some("Board")),
        KeyBinding::new("alt-down", MoveCardDown, Some("Board")),
        KeyBinding::new("alt-left", MoveCardLeft, Some("Board")),
        KeyBinding::new("alt-right", MoveCardRight, Some("Board")),
        KeyBinding::new("shift-k", MoveCardUp, Some("Board")),
        KeyBinding::new("shift-j", MoveCardDown, Some("Board")),
        KeyBinding::new("shift-h", MoveCardLeft, Some("Board")),
        KeyBinding::new("shift-l", MoveCardRight, Some("Board")),
        KeyBinding::new("delete", DeleteCard, Some("Board")),
        // lists
        KeyBinding::new("up", SelectUp, Some("List")),
        KeyBinding::new("down", SelectDown, Some("List")),
        KeyBinding::new("k", SelectUp, Some("List")),
        KeyBinding::new("j", SelectDown, Some("List")),
        KeyBinding::new("enter", OpenSelected, Some("List")),
        KeyBinding::new("ctrl-shift-r", ResolveInSession, Some("List")),
        // session
        KeyBinding::new("ctrl-l", FocusPrompt, Some("Session")),
        KeyBinding::new("ctrl-.", Interrupt, Some("Session")),
        KeyBinding::new("ctrl-shift-o", TakeOver, Some("Session")),
        KeyBinding::new("ctrl-shift-h", HandBack, Some("Session")),
        KeyBinding::new("ctrl-e", OpenEditor, Some("Session")),
        KeyBinding::new("ctrl-shift-]", ExpandAll, Some("Session")),
        KeyBinding::new("ctrl-shift-[", CollapseAll, Some("Session")),
        // quick chat: Esc closes (interrupts while the agent works); ctrl-c interrupts outside a
        // selection (the message field copies a selection first)
        KeyBinding::new("escape", CloseQuickChat, Some("QuickChat")),
        KeyBinding::new("ctrl-c", Interrupt, Some("QuickChat")),
        KeyBinding::new("alt-a", Allow, Some("QuickChat")),
        KeyBinding::new("alt-s", AllowForSession, Some("QuickChat")),
        KeyBinding::new("alt-d", Deny, Some("QuickChat")),
        KeyBinding::new("alt-n", NewQuickChat, Some("QuickChat")),
        // Tab / Shift+Tab leave a message field instead of indenting, so the pickers next to it
        // (model, effort) can be reached from the keyboard. Bound after the kit's own Input
        // bindings, so these win at the same depth.
        KeyBinding::new("tab", NextField, Some("TabLeaves > Input")),
        // While the `/` skill picker is open (bound after TabLeaves so Tab picks a skill).
        KeyBinding::new("up", PickerUp, Some("SkillPicker > Input")),
        KeyBinding::new("down", PickerDown, Some("SkillPicker > Input")),
        KeyBinding::new("tab", PickerAccept, Some("SkillPicker > Input")),
        KeyBinding::new("enter", PickerAccept, Some("SkillPicker > Input")),
        KeyBinding::new("escape", PickerClose, Some("SkillPicker > Input")),
        KeyBinding::new("shift-tab", PrevField, Some("TabLeaves > Input")),
        // review
        KeyBinding::new("alt-down", NextFile, Some("Review")),
        KeyBinding::new("alt-up", PrevFile, Some("Review")),
        KeyBinding::new("alt-j", NextHunk, Some("Review")),
        KeyBinding::new("alt-k", PrevHunk, Some("Review")),
        KeyBinding::new("alt-c", CommentHunk, Some("Review")),
        KeyBinding::new("escape", CancelEdit, Some("Review")),
        KeyBinding::new("ctrl-shift-enter", ApproveMerge, Some("Review")),
        KeyBinding::new("ctrl-enter", RequestChanges, Some("Review")),
        KeyBinding::new("ctrl-shift-backspace", Discard, Some("Review")),
        KeyBinding::new("alt-z", ToggleWrap, Some("Review")),
        KeyBinding::new("ctrl-shift-r", ResolveInSession, Some("Review")),
        // inbox
        KeyBinding::new("a", Allow, Some("Inbox")),
        KeyBinding::new("shift-a", AllowForSession, Some("Inbox")),
        KeyBinding::new("d", Deny, Some("Inbox")),
        KeyBinding::new("up", SelectUp, Some("Inbox")),
        KeyBinding::new("down", SelectDown, Some("Inbox")),
        KeyBinding::new("k", SelectUp, Some("Inbox")),
        KeyBinding::new("j", SelectDown, Some("Inbox")),
        KeyBinding::new("enter", OpenSelected, Some("Inbox")),
        KeyBinding::new("ctrl-shift-r", ResolveInSession, Some("Inbox")),
        // detail panes: chords only, so inputs inside them keep their letters
        KeyBinding::new("ctrl-enter", AcceptItem, Some("Proposal")),
        KeyBinding::new("alt-e", EditItem, Some("Proposal")),
        KeyBinding::new("alt-r", RejectItem, Some("Proposal")),
        KeyBinding::new("escape", Back, Some("Proposal")),
        KeyBinding::new("ctrl-enter", AcceptItem, Some("Activation")),
        KeyBinding::new("alt-r", RejectItem, Some("Activation")),
        KeyBinding::new("escape", Back, Some("Activation")),
        KeyBinding::new("ctrl-enter", RunItem, Some("Hint")),
        KeyBinding::new("alt-d", DismissItem, Some("Hint")),
        KeyBinding::new("escape", Back, Some("Hint")),
        KeyBinding::new("ctrl-enter", AcceptItem, Some("TokenGate")),
        KeyBinding::new("alt-r", RejectItem, Some("TokenGate")),
        KeyBinding::new("escape", Back, Some("TokenGate")),
        // a question the agent asked: plain keys on the focused option list (the free-text
        // fields sit outside the "Question" context, so they keep their digits); Esc in a
        // free-text field goes back to its options
        KeyBinding::new("1", PickOption1, Some("Question")),
        KeyBinding::new("2", PickOption2, Some("Question")),
        KeyBinding::new("3", PickOption3, Some("Question")),
        KeyBinding::new("4", PickOption4, Some("Question")),
        KeyBinding::new("5", PickOption5, Some("Question")),
        KeyBinding::new("6", PickOption6, Some("Question")),
        KeyBinding::new("7", PickOption7, Some("Question")),
        KeyBinding::new("8", PickOption8, Some("Question")),
        KeyBinding::new("9", PickOption9, Some("Question")),
        KeyBinding::new("up", SelectUp, Some("Question")),
        KeyBinding::new("down", SelectDown, Some("Question")),
        KeyBinding::new("enter", SendAnswer, Some("Question")),
        KeyBinding::new("escape", SkipQuestion, Some("Question")),
        KeyBinding::new("escape", Back, Some("QuestionOther")),
        // a paused audit or import session: continue / stop
        KeyBinding::new("alt-c", AcceptItem, Some("Session")),
        KeyBinding::new("alt-s", RejectItem, Some("Session")),
        // plugins (list pane; no inputs there, so plain letters)
        KeyBinding::new("a", ItemActivate, Some("Plugins")),
        KeyBinding::new("d", ItemDisable, Some("Plugins")),
        KeyBinding::new("r", ItemRestart, Some("Plugins")),
        KeyBinding::new("p", ItemPromote, Some("Plugins")),
        KeyBinding::new("u", ItemUpdate, Some("Plugins")),
        KeyBinding::new("l", ItemAdd, Some("Plugins")),
        KeyBinding::new("delete", ItemRemove, Some("Plugins")),
        KeyBinding::new("o", ItemOpenPanel, Some("Plugins")),
        KeyBinding::new("t", ItemTerminal, Some("Plugins")),
        KeyBinding::new("e", ItemEditor, Some("Plugins")),
        // connections (list pane)
        KeyBinding::new("n", ItemNew, Some("Connections")),
        KeyBinding::new("e", EditItem, Some("Connections")),
        KeyBinding::new("a", ItemActivate, Some("Connections")),
        KeyBinding::new("d", ItemDisable, Some("Connections")),
        KeyBinding::new("r", ItemRestart, Some("Connections")),
        KeyBinding::new("delete", ItemRemove, Some("Connections")),
        // skills
        KeyBinding::new("p", ItemPromote, Some("Skills")),
        KeyBinding::new("u", ItemUpdate, Some("Skills")),
        KeyBinding::new("l", ItemAdd, Some("Skills")),
        KeyBinding::new("delete", ItemRemove, Some("Skills")),
        KeyBinding::new("n", ItemNew, Some("Skills")),
        KeyBinding::new("t", ItemTerminal, Some("Skills")),
        KeyBinding::new("e", ItemEditor, Some("Skills")),
        // guidelines, checks, manual guide
        KeyBinding::new("r", ItemRun, Some("Instructions")),
        KeyBinding::new("n", ItemNew, Some("Instructions")),
        KeyBinding::new("t", ItemTerminal, Some("Instructions")),
        KeyBinding::new("e", ItemEditor, Some("Instructions")),
        // import: space ticks the list row (list pane only, so it never eats a typed space);
        // ctrl-enter starts / confirms and alt-c / alt-s answer the pause from anywhere in the view
        KeyBinding::new("space", ItemToggle, Some("Import")),
        KeyBinding::new("ctrl-enter", AcceptItem, Some("ImportForm")),
        KeyBinding::new("alt-c", ItemActivate, Some("ImportForm")),
        KeyBinding::new("alt-s", ItemDisable, Some("ImportForm")),
        // terminal (everything else goes to the PTY)
        KeyBinding::new("ctrl-shift-c", TermCopy, Some("Terminal")),
        KeyBinding::new("ctrl-shift-v", TermPaste, Some("Terminal")),
        KeyBinding::new("ctrl-shift-w", CloseTerminalTab, Some("Terminal")),
        KeyBinding::new("ctrl-tab", NextTerminalTab, Some("Terminal")),
        KeyBinding::new("ctrl-shift-tab", PrevTerminalTab, Some("Terminal")),
    ]);
    // Where ` is a dead key or sits elsewhere (German: Ctrl+` would need Shift+´), also bind the key
    // in the US ` position, which is Ctrl+Ö on a German layout -- the VS Code convention.
    let toggle = bind_layout_equivalent("ctrl-`", Box::new(ToggleTerminal), cx);
    let new_tab = bind_layout_equivalent("ctrl-shift-`", Box::new(NewTerminalTab), cx);
    cx.set_global(TerminalKeys(toggle, new_tab));
}

/// Binds `keys` as the key in the same physical position on this layout and returns how it reads.
fn bind_layout_equivalent(keys: &'static str, action: Box<dyn Action>, cx: &mut App) -> &'static str {
    let mut hint = keys;
    if let Ok(b) = KeyBinding::load(keys, action, None, true, None, cx) {
        if let Some(k) = b.keystrokes().first() {
            // Leaked once at startup so hints can keep taking `&'static str`.
            // The display form: on Windows it keeps the shift that `inner()` folds into the key.
            hint = Box::leak(k.unparse(cx.platform_info().os).to_lowercase().into_boxed_str());
        }
        cx.bind_keys([b]);
    }
    hint
}

/// The terminal toggle and new-tab keys as they read on this keyboard layout (`ctrl-`` on US,
/// `ctrl-ö` on German).
pub struct TerminalKeys(pub &'static str, pub &'static str);

impl Global for TerminalKeys {}

pub fn terminal_keys(cx: &App) -> &'static str {
    cx.try_global::<TerminalKeys>().map(|k| k.0).unwrap_or("ctrl-`")
}

pub fn new_terminal_tab_keys(cx: &App) -> &'static str {
    cx.try_global::<TerminalKeys>().map(|k| k.1).unwrap_or("ctrl-shift-`")
}

/// "ctrl-shift-ö" -> "Ctrl+Shift+Ö", for tooltips.
pub fn keys_label(keys: &str) -> String {
    let mut parts: Vec<&str> = keys.split('-').collect();
    // A trailing "-" key ("ctrl--") splits into two empty parts.
    if keys.ends_with("--") {
        parts.truncate(parts.len() - 2);
        parts.push("-");
    }
    parts
        .iter()
        .map(|p| {
            let mut c = p.chars();
            match c.next() {
                Some(f) => f.to_uppercase().chain(c).collect(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

#[cfg(test)]
mod tests {
    use super::keys_label;

    #[test]
    fn labels() {
        assert_eq!(keys_label("ctrl-`"), "Ctrl+`");
        assert_eq!(keys_label("ctrl-ö"), "Ctrl+Ö");
        assert_eq!(keys_label("ctrl-shift-p"), "Ctrl+Shift+P");
        assert_eq!(keys_label("ctrl--"), "Ctrl+-");
    }
}
