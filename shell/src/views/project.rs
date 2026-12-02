//! Project open (welcome screen with recent projects) and project settings.

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, IndexPath, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    radio::{Radio, RadioGroup},
    select::{Select, SelectEvent, SelectState},
    spinner::Spinner,
    switch::Switch,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use super::start_session::{advisor_at, advisor_index, advisor_options, effort_at, effort_index, effort_options, MODELS};
use crate::actions::*;
use crate::assets::X;
use crate::core::*;
use crate::model::manager::{CARDS, DISPATCH, NEW_CARDS};
use crate::model::settings::{NumSpec, fmt_number, parse_number};
use crate::store::{self, Store};

// ---------------------------------------------------------------------------------------------
// Welcome

pub struct WelcomeView {
    store: Entity<Store>,
    selected: usize,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for WelcomeView {}

impl Focusable for WelcomeView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl WelcomeView {
    pub fn new(store: Entity<Store>, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.observe(&store, |_, _, cx| cx.notify())];
        Self { store, selected: 0, focus: cx.focus_handle(), _subs: subs }
    }

    fn select(&mut self, delta: isize, cx: &mut Context<Self>) {
        let n = self.store.read(cx).recent.len();
        if n > 0 {
            self.selected = (self.selected as isize + delta).clamp(0, n as isize - 1) as usize;
            cx.notify();
        }
    }

    fn open(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(r) = self.store.read(cx).recent.get(ix).cloned() else { return };
        self.store.update(cx, |s, cx| s.open_project(r.path, cx));
    }
}

impl Render for WelcomeView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let recent = store.recent.clone();
        let opening = store.opening;
        let current = store.project.as_ref().map(|p| p.root.clone());
        let theme = cx.theme();
        let focused = self.focus.is_focused(window);
        self.selected = self.selected.min(recent.len().saturating_sub(1));

        let mut rows = v_flex().gap_0p5();
        for (i, r) in recent.iter().enumerate() {
            let selected = i == self.selected;
            let is_current = current.as_ref() == Some(&r.path);
            rows = rows.child(
                h_flex()
                    .id(("recent", i))
                    .relative()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .rounded(theme.radius)
                    .cursor_pointer()
                    .when(selected && focused, |d| d.bg(theme.list_active))
                    .hover(|s| s.bg(theme.list_hover))
                    .child(Icon::new(IconName::Folder).text_color(theme.muted_foreground))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(r.name.clone()))
                                    .when(is_current, |d| d.child(pill("open", theme.success, cx))),
                            )
                            .child(div().text_xs().text_color(theme.muted_foreground).truncate().child(r.path.display().to_string())),
                    )
                    .child(div().flex_none().text_xs().text_color(theme.muted_foreground).child(r.last_opened.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = i;
                        this.open(i, cx);
                    })),
            );
        }

        let recent_section = v_flex()
            .gap_2()
            .child(h_flex().px_3().child(section_label(if recent.is_empty() { "GETTING STARTED" } else { "RECENT PROJECTS" }, cx)))
            .child(if recent.is_empty() {
                let step = |n: &'static str, title: &'static str, text: &'static str, cx: &App| {
                    h_flex()
                        .gap_3()
                        .items_start()
                        .child(
                            div()
                                .flex_none()
                                .size(px(22.))
                                .rounded_full()
                                .border_1()
                                .border_color(cx.theme().border)
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .child(n),
                        )
                        .child(
                            v_flex()
                                .min_w_0()
                                .gap_0p5()
                                .child(div().text_sm().font_weight(FontWeight::MEDIUM).text_color(cx.theme().foreground).child(title))
                                .child(div().text_xs().child(text)),
                        )
                };
                v_flex()
                    .gap_3()
                    .px_4()
                    .py_4()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_dashed()
                    .border_color(theme.border)
                    .text_color(theme.muted_foreground)
                    .child(step("1", "Open a project folder", "A git repository you work on. A folder without git can be set up from here (git init).", cx))
                    .child(step("2", "Put the work on the board", "One card per task: what should be done and how you will know it is done.", cx))
                    .child(step("3", "Start a session on a card", "An agent works on it in its own worktree; nothing reaches your branch until you review and merge it.", cx))
                    .into_any_element()
            } else {
                rows.into_any_element()
            });

        let not_git = store.not_git.clone().map(|path| {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
            let init_path = path.clone();
            v_flex()
                .gap_3()
                .p_4()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.warning.opacity(0.6))
                .bg(theme.warning.opacity(0.07))
                .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(format!("\"{name}\" is not a git repository yet")))
                .child(div().text_sm().text_color(theme.muted_foreground).child(
                    "Agentic Driver needs git: each agent works in its own git worktree, and you review its changes as a diff before they are merged. Initializing runs `git init` in this folder; your files stay as they are and nothing is committed.",
                ))
                .child(div().text_xs().font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).truncate().child(path.display().to_string()))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("init-git")
                                .primary()
                                .small()
                                .label("Initialize git here")
                                .disabled(opening)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let p = init_path.clone();
                                    this.store.update(cx, |s, cx| s.init_git(p, cx));
                                })),
                        )
                        .child(
                            Button::new("not-git-other")
                                .outline()
                                .small()
                                .label("Choose another folder…")
                                .disabled(opening)
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::OpenFolder))),
                        )
                        .child(
                            Button::new("not-git-dismiss")
                                .ghost()
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| this.store.update(cx, |s, cx| s.dismiss_not_git(cx)))),
                        ),
                )
        });
        let backend_problem = store.backend_problem.clone().map(|p| {
            v_flex()
                .gap_1()
                .p_4()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.danger.opacity(0.6))
                .bg(theme.danger.opacity(0.07))
                .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("Claude Code cannot run sessions yet"))
                .child(div().text_sm().text_color(theme.muted_foreground).child(p))
        });

        let card = v_flex()
            .w(px(560.))
            .max_w_full()
            .gap_6()
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        div()
                            .size(px(44.))
                            .rounded(theme.radius_lg)
                            .bg(theme.primary)
                            .text_color(theme.primary_foreground)
                            .text_xl()
                            .font_weight(FontWeight::BOLD)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child("D"),
                    )
                    .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).child("Agentic Driver"))
                    .child(div().text_sm().text_color(theme.muted_foreground).child(
                        "Plan work on a board, let agents run it in their own worktrees, and review every change before it lands.",
                    )),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        Button::new("open-folder")
                            .primary()
                            .icon(IconName::FolderOpen)
                            .label("Open folder…")
                            .disabled(opening)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::OpenFolder))),
                    )
                    .child(key_hint("ctrl-alt-o", "", cx))
                    .when(opening, |d| {
                        d.child(h_flex().gap_2().text_sm().text_color(cx.theme().muted_foreground).child(Spinner::new().small()).child("Opening project…"))
                    }),
            )
            .children(backend_problem)
            .children(not_git)
            .child(recent_section)
            .when(!recent.is_empty(), |d| {
                d.child(h_flex().px_3().gap_3().child(key_hint("up down", "select", cx)).child(key_hint("enter", "open", cx)))
            });

        div()
            .id("welcome")
            .key_context("List")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.select(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.select(1, cx)))
            .on_action(cx.listener(|this, _: &OpenSelected, _, cx| {
                let ix = this.selected;
                this.open(ix, cx)
            }))
            .size_full()
            .overflow_y_scroll()
            .flex()
            .justify_center()
            .pt(px(96.))
            .pb_8()
            .px_6()
            .child(card)
    }
}

// ---------------------------------------------------------------------------------------------
// Settings

/// The number fields of Settings. Empty text means the default (or no cap).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NumKey {
    SessionCap,
    PlanParallel,
    MaxToolResult,
    HintEvery,
    SkillUnused,
    TokenLimit,
    ManagerParallel,
    ManagerBudget,
    ManagerCheckEvery,
}

impl NumKey {
    const ALL: [NumKey; 9] = [
        NumKey::SessionCap,
        NumKey::PlanParallel,
        NumKey::MaxToolResult,
        NumKey::HintEvery,
        NumKey::SkillUnused,
        NumKey::TokenLimit,
        NumKey::ManagerParallel,
        NumKey::ManagerBudget,
        NumKey::ManagerCheckEvery,
    ];

    fn spec(self) -> NumSpec {
        match self {
            NumKey::SessionCap => NumSpec { min: 1, max: 64 },
            NumKey::PlanParallel => NumSpec { min: 1, max: 64 },
            NumKey::MaxToolResult => NumSpec { min: 0, max: 1_000_000 },
            NumKey::HintEvery => NumSpec { min: 0, max: 1_000 },
            NumKey::SkillUnused => NumSpec { min: 1, max: 10_000 },
            NumKey::TokenLimit => NumSpec { min: 10_000, max: 10_000_000 },
            NumKey::ManagerParallel => NumSpec { min: 1, max: 64 },
            NumKey::ManagerBudget => NumSpec { min: 0, max: 100 },
            NumKey::ManagerCheckEvery => NumSpec { min: 0, max: 1_440 },
        }
    }

    fn placeholder(self) -> String {
        let d = AuditSettings::default();
        let m = ManagerSettings::default();
        match self {
            NumKey::SessionCap => "No cap".into(),
            NumKey::PlanParallel => fmt_number(DEFAULT_PLAN_PARALLEL as u64),
            NumKey::MaxToolResult => fmt_number(DEFAULT_MAX_TOOL_RESULT_TOKENS as u64),
            NumKey::HintEvery => fmt_number(d.hint_every_sessions as u64),
            NumKey::SkillUnused => fmt_number(d.skill_unused_sessions as u64),
            NumKey::TokenLimit => fmt_number(d.audit_token_limit),
            NumKey::ManagerParallel => fmt_number(m.parallel as u64),
            NumKey::ManagerBudget => fmt_number(m.budget_percent as u64),
            NumKey::ManagerCheckEvery => fmt_number(m.check_every_minutes as u64),
        }
    }

    fn get(self, s: &ProjectSettings) -> Option<u64> {
        match self {
            NumKey::SessionCap => s.session_cap.map(u64::from),
            NumKey::PlanParallel => s.plan_parallel.map(u64::from),
            NumKey::MaxToolResult => s.max_tool_result_tokens.map(u64::from),
            NumKey::HintEvery => Some(s.audit.hint_every_sessions.into()),
            NumKey::SkillUnused => Some(s.audit.skill_unused_sessions.into()),
            NumKey::TokenLimit => Some(s.audit.audit_token_limit),
            NumKey::ManagerParallel => Some(s.manager.parallel.into()),
            NumKey::ManagerBudget => Some(s.manager.budget_percent.into()),
            NumKey::ManagerCheckEvery => Some(s.manager.check_every_minutes.into()),
        }
    }

    /// Stores a parsed value (already within `spec`); `None` goes back to the default.
    fn set(self, s: &mut ProjectSettings, v: Option<u64>) {
        let d = AuditSettings::default();
        let m = ManagerSettings::default();
        let small = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
        match self {
            NumKey::SessionCap => s.session_cap = v.map(small),
            NumKey::PlanParallel => s.plan_parallel = v.map(small),
            NumKey::MaxToolResult => s.max_tool_result_tokens = v.map(small),
            NumKey::HintEvery => s.audit.hint_every_sessions = v.map(small).unwrap_or(d.hint_every_sessions),
            NumKey::SkillUnused => s.audit.skill_unused_sessions = v.map(small).unwrap_or(d.skill_unused_sessions),
            NumKey::TokenLimit => s.audit.audit_token_limit = v.unwrap_or(d.audit_token_limit),
            NumKey::ManagerParallel => s.manager.parallel = v.map(small).unwrap_or(m.parallel),
            NumKey::ManagerBudget => s.manager.budget_percent = v.map(|v| v.min(100) as u8).unwrap_or(m.budget_percent),
            NumKey::ManagerCheckEvery => s.manager.check_every_minutes = v.map(small).unwrap_or(m.check_every_minutes),
        }
    }

    /// What the field shows for the stored settings.
    fn text(self, s: &ProjectSettings) -> String {
        self.get(s).map(fmt_number).unwrap_or_default()
    }
}

pub struct SettingsView {
    store: Entity<Store>,
    backend: Entity<SelectState<Vec<SharedString>>>,
    model: Entity<SelectState<Vec<SharedString>>>,
    /// Default reasoning effort ("Default": no `--effort`).
    effort: Entity<SelectState<Vec<SharedString>>>,
    /// Default advisor tool model ("No advisor": no `--advisor`).
    advisor: Entity<SelectState<Vec<SharedString>>>,
    /// Number fields; saved on Enter or when they lose focus.
    nums: Vec<(NumKey, Entity<InputState>)>,
    /// Fields whose text did not parse, with the reason.
    num_errors: Vec<(NumKey, String)>,
    /// Worktree setup command; saved on Enter or when it loses focus.
    setup: Entity<InputState>,
    /// The project manager's card filter (title text); saved like `setup`.
    pm_filter: Entity<InputState>,
    /// The project manager's model and effort, and those of the sessions it starts. Row 0 is
    /// "Project default" (`None`).
    pm_model: Entity<SelectState<Vec<SharedString>>>,
    pm_effort: Entity<SelectState<Vec<SharedString>>>,
    pm_session_model: Entity<SelectState<Vec<SharedString>>>,
    pm_session_effort: Entity<SelectState<Vec<SharedString>>>,
    /// Project id the selects were last synced from.
    synced_for: Option<String>,
    saving: usize,
    saved: bool,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for SettingsView {}

impl Focusable for SettingsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn model_label(m: &str) -> SharedString {
    if m == "default" { "Backend default".into() } else { m.to_string().into() }
}

/// The project manager's model pickers: "Project default", then the models.
fn pm_model_options() -> Vec<SharedString> {
    std::iter::once(SharedString::from("Project default")).chain(MODELS.iter().skip(1).map(|m| SharedString::from(*m))).collect()
}

/// The model at row `ix` of [`pm_model_options`] (row 0: the project default).
fn pm_model_at(ix: usize) -> Option<String> {
    ix.checked_sub(1).and_then(|i| MODELS.get(i + 1)).map(|m| m.to_string())
}

/// The row of `model` in [`pm_model_options`]; a model not listed shows as the default.
fn pm_model_index(model: Option<&str>) -> usize {
    model.and_then(|m| MODELS.iter().skip(1).position(|x| *x == m)).map_or(0, |i| i + 1)
}

/// The project manager's effort pickers: "Project default", then the efforts. Rows match
/// [`effort_at`] and [`effort_index`].
fn pm_effort_options() -> Vec<SharedString> {
    let mut o = effort_options();
    o[0] = "Project default".into();
    o
}

/// The usage-limit setting's choices, in order.
const LIMIT_ACTIONS: [(LimitAction, &str); 3] = [
    (LimitAction::Off, "Only offer it"),
    (LimitAction::Resume, "Resume at the reset"),
    (LimitAction::Snooze, "Snooze until the reset"),
];

fn merge_blurb(style: MergeStyle, base: &str) -> String {
    match style {
        MergeStyle::Squash => format!("One commit on {base} per changeset. The agent's commit history is dropped."),
        MergeStyle::MergeCommit => format!("Keeps the agent's commits and adds a merge commit on {base}."),
    }
}

impl SettingsView {
    pub fn new(store: Entity<Store>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let backends: Vec<SharedString> = Backend::ALL.iter().map(|b| b.label().into()).collect();
        let backend = cx.new(|cx| SelectState::new(backends, Some(IndexPath::new(0)), window, cx));
        let models: Vec<SharedString> = MODELS.iter().map(|m| model_label(m)).collect();
        let model = cx.new(|cx| SelectState::new(models, Some(IndexPath::new(0)), window, cx));
        let effort = cx.new(|cx| SelectState::new(effort_options(), Some(IndexPath::new(0)), window, cx));
        let advisor = cx.new(|cx| SelectState::new(advisor_options(), Some(IndexPath::new(0)), window, cx));
        let nums: Vec<(NumKey, Entity<InputState>)> =
            NumKey::ALL.iter().map(|k| (*k, cx.new(|cx| InputState::new(window, cx).placeholder(k.placeholder())))).collect();
        let setup = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. npm ci --prefer-offline"));
        let pm_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Title contains, e.g. [auto]"));
        let pm_model = cx.new(|cx| SelectState::new(pm_model_options(), Some(IndexPath::new(0)), window, cx));
        let pm_effort = cx.new(|cx| SelectState::new(pm_effort_options(), Some(IndexPath::new(0)), window, cx));
        let pm_session_model = cx.new(|cx| SelectState::new(pm_model_options(), Some(IndexPath::new(0)), window, cx));
        let pm_session_effort = cx.new(|cx| SelectState::new(pm_effort_options(), Some(IndexPath::new(0)), window, cx));
        let mut subs = vec![
            cx.subscribe_in(&setup, window, |this: &mut Self, setup, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let cmd = setup.read(cx).value().trim().to_string();
                    this.save(cx, move |s| s.worktree_setup = (!cmd.is_empty()).then_some(cmd));
                }
            }),
            cx.subscribe_in(&pm_filter, window, |this: &mut Self, filter, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let text = filter.read(cx).value().trim().to_string();
                    this.save(cx, move |s| s.manager.card_filter = (!text.is_empty()).then_some(text));
                }
            }),
            cx.subscribe(&pm_model, |this, st, ev: &SelectEvent<Vec<SharedString>>, cx| {
                let SelectEvent::Confirm(Some(_)) = ev else { return };
                let m = pm_model_at(st.read(cx).selected_index(cx).map_or(0, |i| i.row));
                this.save(cx, move |s| s.manager.model = m);
            }),
            cx.subscribe(&pm_effort, |this, st, ev: &SelectEvent<Vec<SharedString>>, cx| {
                let SelectEvent::Confirm(Some(_)) = ev else { return };
                let e = effort_at(st.read(cx).selected_index(cx).map_or(0, |i| i.row));
                this.save(cx, move |s| s.manager.effort = e);
            }),
            cx.subscribe(&pm_session_model, |this, st, ev: &SelectEvent<Vec<SharedString>>, cx| {
                let SelectEvent::Confirm(Some(_)) = ev else { return };
                let m = pm_model_at(st.read(cx).selected_index(cx).map_or(0, |i| i.row));
                this.save(cx, move |s| s.manager.session_model = m);
            }),
            cx.subscribe(&pm_session_effort, |this, st, ev: &SelectEvent<Vec<SharedString>>, cx| {
                let SelectEvent::Confirm(Some(_)) = ev else { return };
                let e = effort_at(st.read(cx).selected_index(cx).map_or(0, |i| i.row));
                this.save(cx, move |s| s.manager.session_effort = e);
            }),
            cx.observe_in(&store, window, |this, _, window, cx| {
                this.sync(window, cx);
                cx.notify();
            }),
            cx.subscribe(&backend, |this, _, ev: &SelectEvent<Vec<SharedString>>, cx| {
                let SelectEvent::Confirm(Some(v)) = ev else { return };
                if let Some(b) = Backend::ALL.iter().find(|b| b.label() == v.as_ref()) {
                    let b = *b;
                    this.save(cx, |s| s.default_backend = b);
                }
            }),
            cx.subscribe(&model, |this, _, ev: &SelectEvent<Vec<SharedString>>, cx| {
                let SelectEvent::Confirm(Some(v)) = ev else { return };
                if let Some(m) = MODELS.iter().find(|m| model_label(m) == *v) {
                    let m = m.to_string();
                    this.save(cx, move |s| s.default_model = m);
                }
            }),
            cx.subscribe(&effort, |this, effort, ev: &SelectEvent<Vec<SharedString>>, cx| {
                let SelectEvent::Confirm(Some(_)) = ev else { return };
                let e = effort_at(effort.read(cx).selected_index(cx).map_or(0, |i| i.row));
                this.save(cx, move |s| s.default_effort = e);
            }),
            cx.subscribe(&advisor, |this, advisor, ev: &SelectEvent<Vec<SharedString>>, cx| {
                let SelectEvent::Confirm(Some(_)) = ev else { return };
                let a = advisor_at(advisor.read(cx).selected_index(cx).map_or(0, |i| i.row));
                this.save(cx, move |s| s.default_advisor_model = a);
            }),
        ];
        for (key, state) in &nums {
            let key = *key;
            subs.push(cx.subscribe_in(state, window, move |this: &mut Self, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.commit_num(key, window, cx);
                }
            }));
        }
        let mut this = Self {
            store,
            backend,
            model,
            effort,
            advisor,
            nums,
            num_errors: Vec::new(),
            setup,
            pm_filter,
            pm_model,
            pm_effort,
            pm_session_model,
            pm_session_effort,
            synced_for: None,
            saving: 0,
            saved: false,
            focus: cx.focus_handle(),
            _subs: subs,
        };
        this.sync(window, cx);
        this
    }

    /// Point the selects at the open project's settings when the project changes. Number fields
    /// follow the stored settings whenever they are not being edited (so a change from elsewhere,
    /// like an edited `project.toml`, shows up).
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.store.read(cx).project.clone() else {
            self.synced_for = None;
            return;
        };
        let new_project = self.synced_for.as_ref() != Some(&p.id);
        if new_project {
            self.num_errors.clear();
        }
        for (key, state) in self.nums.clone() {
            let editing = state.focus_handle(cx).is_focused(window) || self.num_errors.iter().any(|(k, _)| *k == key);
            let text = key.text(&p.settings);
            if (new_project || !editing) && state.read(cx).value().as_ref() != text {
                state.update(cx, |s, cx| s.set_value(text, window, cx));
            }
        }
        let setup = p.settings.worktree_setup.clone().unwrap_or_default();
        let editing = self.setup.focus_handle(cx).is_focused(window);
        if (new_project || !editing) && self.setup.read(cx).value().as_ref() != setup {
            self.setup.update(cx, |s, cx| s.set_value(setup, window, cx));
        }
        let filter = p.settings.manager.card_filter.clone().unwrap_or_default();
        let editing = self.pm_filter.focus_handle(cx).is_focused(window);
        if (new_project || !editing) && self.pm_filter.read(cx).value().as_ref() != filter {
            self.pm_filter.update(cx, |s, cx| s.set_value(filter, window, cx));
        }
        if !new_project {
            return;
        }
        self.synced_for = Some(p.id.clone());
        self.saved = false;
        let b = Backend::ALL.iter().position(|b| *b == p.settings.default_backend).unwrap_or(0);
        let m = MODELS.iter().position(|m| *m == p.settings.default_model).unwrap_or(0);
        self.backend.update(cx, |s, cx| s.set_selected_index(Some(IndexPath::new(b)), window, cx));
        self.model.update(cx, |s, cx| s.set_selected_index(Some(IndexPath::new(m)), window, cx));
        let e = effort_index(p.settings.default_effort);
        self.effort.update(cx, |s, cx| s.set_selected_index(Some(IndexPath::new(e)), window, cx));
        let a = advisor_index(p.settings.default_advisor_model.as_deref());
        self.advisor.update(cx, |s, cx| s.set_selected_index(Some(IndexPath::new(a)), window, cx));
        let m = &p.settings.manager;
        for (state, row) in [
            (&self.pm_model, pm_model_index(m.model.as_deref())),
            (&self.pm_effort, effort_index(m.effort)),
            (&self.pm_session_model, pm_model_index(m.session_model.as_deref())),
            (&self.pm_session_effort, effort_index(m.session_effort)),
        ] {
            state.update(cx, |s, cx| s.set_selected_index(Some(IndexPath::new(row)), window, cx));
        }
    }

    fn save(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut ProjectSettings)) {
        let Some(mut settings) = self.store.read(cx).project.as_ref().map(|p| p.settings.clone()) else { return };
        let before = settings.clone();
        change(&mut settings);
        if settings == before {
            return;
        }
        self.saving += 1;
        self.saved = false;
        cx.notify();
        let fut = self.store.read(cx).core().update_project_settings(settings);
        store::call(&self.store, cx, "Saving settings", fut, |this: &mut Self, _, cx| {
            this.saving = this.saving.saturating_sub(1);
            this.saved = this.saving == 0;
            cx.notify();
        });
    }

    /// Parses a number field and saves it; a bad value stays in the field with the reason under it.
    fn commit_num(&mut self, key: NumKey, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.nums.iter().find(|(k, _)| *k == key).map(|(_, s)| s.clone()) else { return };
        let Some(mut settings) = self.store.read(cx).project.as_ref().map(|p| p.settings.clone()) else { return };
        let text = state.read(cx).value().to_string();
        self.num_errors.retain(|(k, _)| *k != key);
        match parse_number(&text, key.spec()) {
            Err(e) => self.num_errors.push((key, e)),
            Ok(v) => {
                self.save(cx, move |s| key.set(s, v));
                key.set(&mut settings, v);
                let shown = key.text(&settings);
                if shown != text {
                    state.update(cx, |s, cx| s.set_value(shown, window, cx));
                }
            }
        }
        cx.notify();
    }

    /// A number field with its unit, and the parse error under it.
    fn num_field(&self, key: NumKey, unit: &'static str, cx: &App) -> Div {
        let error = self.num_errors.iter().find(|(k, _)| *k == key).map(|(_, e)| e.clone());
        let mut field = h_flex().gap_2().text_sm().text_color(cx.theme().muted_foreground);
        if let Some((_, state)) = self.nums.iter().find(|(k, _)| *k == key) {
            field = field.child(div().w(px(140.)).flex_none().child(Input::new(state).small()));
        }
        v_flex()
            .gap_1()
            .child(field.child(unit))
            .children(error.map(|e| div().text_xs().text_color(cx.theme().danger).child(e)))
    }

    /// The PROJECT MANAGER section: how the autopilot session starts sessions, which cards, its
    /// budget and models. Kept out of `render` (one long chain there overflowed the debug stack).
    fn manager_section(&self, s: &ProjectSettings, cx: &Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let note = move |text: String| div().text_xs().text_color(muted).child(text);
        let m = &s.manager;
        let dispatch = RadioGroup::vertical("manager-dispatch")
            .children(DISPATCH.iter().enumerate().map(|(i, (_, label, _))| Radio::new(SharedString::from(format!("set-pm-dispatch-{i}"))).label(*label)))
            .selected_index(DISPATCH.iter().position(|(d, _, _)| *d == m.dispatch))
            .on_change(cx.listener(|this, ix: &usize, _, cx| {
                if let Some((d, _, _)) = DISPATCH.get(*ix).copied() {
                    this.save(cx, move |s| s.manager.dispatch = d);
                }
            }));
        let dispatch_note = match m.dispatch {
            ManagerDispatch::Auto => "It starts a session on a ready card when one fits, within the limits below, and tells you in its reports.",
            ManagerDispatch::Confirm => "It proposes each start; the request comes to your Inbox like a permission request.",
            ManagerDispatch::Off => "It starts nothing. It follows the board and the running sessions and reports what needs you.",
        };
        let cards = RadioGroup::vertical("manager-cards")
            .children(CARDS.iter().enumerate().map(|(i, (_, label))| Radio::new(SharedString::from(format!("set-pm-cards-{i}"))).label(*label)))
            .selected_index(CARDS.iter().position(|(c, _)| *c == m.cards))
            .on_change(cx.listener(|this, ix: &usize, _, cx| {
                if let Some((c, _)) = CARDS.get(*ix).copied() {
                    this.save(cx, move |s| s.manager.cards = c);
                }
            }));
        let new_cards = RadioGroup::vertical("manager-new-cards")
            .children(NEW_CARDS.iter().enumerate().map(|(i, (_, label))| Radio::new(SharedString::from(format!("set-pm-new-{i}"))).label(*label)))
            .selected_index(NEW_CARDS.iter().position(|(c, _)| *c == m.new_cards))
            .on_change(cx.listener(|this, ix: &usize, _, cx| {
                if let Some((c, _)) = NEW_CARDS.get(*ix).copied() {
                    this.save(cx, move |s| s.manager.new_cards = c);
                }
            }));
        let pickers = |model: &Entity<SelectState<Vec<SharedString>>>, effort: &Entity<SelectState<Vec<SharedString>>>| {
            h_flex().gap_2().child(div().w(px(200.)).child(Select::new(model).small())).child(div().w(px(160.)).child(Select::new(effort).small()))
        };
        let instructions = Button::new("settings-pm-instructions")
            .small()
            .outline()
            .icon(X::FilePen)
            .label("Edit its instructions…")
            .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Manager))));
        v_flex()
            .child(section_label("PROJECT MANAGER", cx))
            .child(div().pt_1().child(note(
                "An advisor session in your checkout that starts sessions on ready cards, follows them and reports to you. Start it from the board's header; its reports are under Project manager in the sidebar.".into(),
            )))
            .child(Self::row("Starting sessions", Some("What it may do with a ready card.".into()), v_flex().gap_1p5().child(dispatch).child(note(dispatch_note.into())), cx))
            .child(Self::row(
                "Its sessions at once",
                Some(format!("Most sessions it runs at once; work in review does not count. They also count against the project's Sessions at once. Empty: {}.", NumKey::ManagerParallel.placeholder())),
                self.num_field(NumKey::ManagerParallel, "sessions", cx),
                cx,
            ))
            .child(Self::row(
                "Cards it may start",
                Some("Who wrote the card, and an optional text its title must contain (any case).".into()),
                v_flex().gap_2().child(cards).child(div().w(px(260.)).child(Input::new(&self.pm_filter).small())),
                cx,
            ))
            .child(Self::row("Cards it writes", Some("Where the cards it creates go.".into()), new_cards, cx))
            .child(Self::row(
                "Usage budget",
                Some(format!("It starts nothing while a plan limit of your account is at or above this share. Empty: {}; 0: no check.", NumKey::ManagerBudget.placeholder())),
                self.num_field(NumKey::ManagerBudget, "% of a limit", cx),
                cx,
            ))
            .child(Self::row(
                "Look again every",
                Some("Wakes it while idle to look at the board again. 0: only when something happens.".into()),
                self.num_field(NumKey::ManagerCheckEvery, "minutes", cx),
                cx,
            ))
            .child(Self::row("Its model", Some("The manager's own model and effort. \"Project default\": New sessions' defaults.".into()), pickers(&self.pm_model, &self.pm_effort), cx))
            .child(Self::row(
                "Sessions it starts",
                Some("Model and effort for cards that name none. \"Project default\": New sessions' defaults.".into()),
                pickers(&self.pm_session_model, &self.pm_session_effort),
                cx,
            ))
            .child(Self::row(
                "Instructions",
                Some(format!("{MANAGER_INSTRUCTIONS_FILE}: which cards to prefer, when to report, what never to touch.")),
                h_flex().child(instructions),
                cx,
            ))
            .into_any_element()
    }

    fn row(label: &'static str, help: Option<String>, control: impl IntoElement, cx: &App) -> Div {
        h_flex()
            .gap_6()
            .items_start()
            .py_3()
            .border_b_1()
            .border_color(cx.theme().border.opacity(0.6))
            .child(
                v_flex()
                    .w(px(220.))
                    .flex_none()
                    .gap_0p5()
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(label))
                    .children(help.map(|h| div().text_xs().text_color(cx.theme().muted_foreground).child(h))),
            )
            .child(div().flex_1().min_w_0().child(control))
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(project) = self.store.read(cx).project.clone() else {
            return v_flex()
                .id("settings")
                .track_focus(&self.focus)
                .size_full()
                .child(page_header("Settings", None, cx))
                .child(empty_state(IconName::Settings, "No project open", "Settings belong to a project. Open one first.", cx))
                .into_any_element();
        };
        let s = project.settings.clone();
        let init_state = self.store.read(cx).init_status.state;
        let import_button = Button::new("settings-import")
            .small()
            .outline()
            .icon(X::Import)
            .label(if init_state == InitState::NotStarted { "Import from Claude Code history…" } else { "Open import…" })
            .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::Go(Route::Import))));
        let theme = cx.theme();
        let status = if self.saving > 0 {
            "Saving…"
        } else if self.saved {
            "All changes saved"
        } else {
            "Changes save immediately"
        };
        let header = page_header("Settings", Some(format!("{} · {}", project.name, status).into()), cx);

        let presets = RadioGroup::vertical("default-preset")
            .children(Preset::ALL.iter().map(|p| Radio::new(SharedString::from(format!("set-preset-{}", p.label()))).label(p.label())))
            .selected_index(Preset::ALL.iter().position(|p| *p == s.default_preset))
            .on_change(cx.listener(|this, ix: &usize, _, cx| {
                if let Some(p) = Preset::ALL.get(*ix).copied() {
                    this.save(cx, |s| s.default_preset = p);
                }
            }));
        let merge = RadioGroup::vertical("merge-style")
            .children(MergeStyle::ALL.iter().map(|m| Radio::new(SharedString::from(format!("set-merge-{}", m.label()))).label(m.label())))
            .selected_index(MergeStyle::ALL.iter().position(|m| *m == s.merge_style))
            .on_change(cx.listener(|this, ix: &usize, _, cx| {
                if let Some(m) = MergeStyle::ALL.get(*ix).copied() {
                    this.save(cx, |s| s.merge_style = m);
                }
            }));
        let blurb = |text: String, cx: &App| {
            div()
                .flex_1()
                .min_w_0()
                .px_3()
                .py_2()
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(cx.theme().border)
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(text)
        };
        let fact = |label: &'static str, value: String, cx: &App| {
            h_flex()
                .gap_3()
                .text_sm()
                .child(div().w(px(110.)).flex_none().text_color(cx.theme().muted_foreground).child(label))
                .child(div().flex_1().min_w_0().truncate().font_family(cx.theme().mono_font_family.clone()).child(value))
        };

        let body = v_flex()
            .max_w(px(820.))
            .px_6()
            .py_5()
            .gap_8()
            .child(
                v_flex()
                    .gap_2()
                    .child(section_label("PROJECT", cx))
                    .child(
                        v_flex()
                            .gap_1p5()
                            .p_3()
                            .rounded(theme.radius_lg)
                            .border_1()
                            .border_color(theme.border)
                            .child(fact("Name", project.name.clone(), cx))
                            .child(fact("Folder", project.root.display().to_string(), cx))
                            .child(fact("Merges into", project.base_branch.clone(), cx)),
                    )
                    .child(
                        v_flex()
                            .gap_1p5()
                            .py_2()
                            .child(
                                Switch::new("settings-commit-rule")
                                    .checked(s.keep_driver_local)
                                    .label("Keep .driver/ out of this repo's commits (local exclude)")
                                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                                        let on = *on;
                                        this.save(cx, move |s| s.keep_driver_local = on);
                                    })),
                            )
                            .child(div().text_xs().text_color(theme.muted_foreground).child(if s.keep_driver_local {
                                "On: .driver/ (board, agreement, settings) is listed in .git/info/exclude, so it stays on this machine and is never committed."
                            } else {
                                "Off: .driver/ (board, agreement, settings) is meant to be committed with the project, so the team shares it. Agentic Driver never commits it for you."
                            })),
                    )
                    .child(
                        h_flex().child(
                            Button::new("settings-open")
                                .small()
                                .outline()
                                .icon(IconName::FolderOpen)
                                .label("Open another project…")
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::OpenFolder))),
                        ),
                    ),
            )
            .child(
                v_flex()
                    .child(section_label("NEW SESSIONS", cx))
                    // The wrapper sets the width: on the select itself it only sizes the field, and
                    // the menu would take the whole row.
                    .child(Self::row("Default backend", Some("Preselected in Start session.".into()), div().w(px(260.)).child(Select::new(&self.backend).small()), cx))
                    .child(Self::row(
                        "Default model",
                        Some("\"Backend default\" lets the backend pick.".into()),
                        div().w(px(260.)).child(Select::new(&self.model).small()),
                        cx,
                    ))
                    .child(Self::row(
                        "Default effort",
                        Some("How hard the agent thinks (--effort). \"Default\" lets the backend pick.".into()),
                        div().w(px(260.)).child(Select::new(&self.effort).small()),
                        cx,
                    ))
                    .child(Self::row(
                        "Default advisor",
                        Some("A stronger model the agent consults at key moments (Claude Code's advisor tool, --advisor). It must be stronger than the session's model.".into()),
                        div().w(px(260.)).child(Select::new(&self.advisor).small()),
                        cx,
                    ))
                    .child(Self::row(
                        "Default preset",
                        Some("How much the agent may do on its own.".into()),
                        h_flex().w_full().gap_4().items_start().child(div().w(px(140.)).flex_none().child(presets)).child(blurb(s.default_preset.blurb().to_string(), cx)),
                        cx,
                    ))
                    .child(Self::row(
                        "Your MCP servers",
                        Some("Trade-off: start time and context.".into()),
                        v_flex()
                            .gap_1p5()
                            .child(
                                Switch::new("settings-mcp")
                                    .checked(s.inherit_user_mcp)
                                    .label("Also start your global Claude Code MCP servers")
                                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                                        let on = *on;
                                        this.save(cx, move |s| s.inherit_user_mcp = on);
                                    })),
                            )
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                "On: sessions can use them, but each one starts slower and their tools take up context. Off: only Agentic Driver's own server (--strict-mcp-config). Applies to sessions started from now on.",
                            )),
                        cx,
                    ))
                    .child(Self::row(
                        "Permission asks",
                        Some("Pair and Implementer sessions.".into()),
                        v_flex()
                            .gap_1p5()
                            .child(
                                Switch::new("settings-classifier")
                                    .checked(s.permission_classifier)
                                    .label("Let Claude Code's classifier decide instead of asking")
                                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                                        let on = *on;
                                        this.save(cx, move |s| s.permission_classifier = on);
                                    })),
                            )
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                "Deny rules still apply and review is unchanged; edits still follow the working agreement. Can be changed per session in Start session.",
                            )),
                        cx,
                    )),
            )
            .child(
                v_flex()
                    .child(section_label("CONTEXT", cx))
                    .child(Self::row(
                        "Sessions at once",
                        Some("Most sessions of this project with a running agent. Empty: no cap.".into()),
                        self.num_field(NumKey::SessionCap, "sessions", cx),
                        cx,
                    ))
                    .child(Self::row(
                        "Steps at once",
                        Some(format!(
                            "Most steps an orchestrator keeps in progress; steps in review do not count. Empty: {}.",
                            DEFAULT_PLAN_PARALLEL
                        )),
                        self.num_field(NumKey::PlanParallel, "steps", cx),
                        cx,
                    ))
                    .child(Self::row(
                        "Large tool results",
                        Some(format!(
                            "A tool result bigger than this goes to a file; the agent gets a summary and the path. Empty: {}; 0: never.",
                            fmt_number(DEFAULT_MAX_TOOL_RESULT_TOKENS as u64)
                        )),
                        self.num_field(NumKey::MaxToolResult, "tokens", cx),
                        cx,
                    )),
            )
            .child(
                v_flex()
                    .child(section_label("WORKTREES", cx))
                    .child(Self::row(
                        "Setup command",
                        Some("Runs in every new session worktree before the agent starts. Empty: nothing runs.".into()),
                        v_flex()
                            .gap_1p5()
                            .child(div().w(px(360.)).child(Input::new(&self.setup).small()))
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                "For what a fresh checkout lacks: dependencies, generated files. Runs with cmd.exe on Windows, bash elsewhere. A failure does not stop the session; the agent is told. The timeout is worktree_setup_timeout_secs in .driver/project.toml.",
                            )),
                        cx,
                    )),
            )
            .child(
                v_flex()
                    .child(section_label("REVIEW", cx))
                    .child(Self::row(
                        "Merge style",
                        Some("Used by Approve & merge; can be changed per changeset.".into()),
                        h_flex().w_full().gap_4().items_start().child(div().w(px(140.)).flex_none().child(merge)).child(blurb(merge_blurb(s.merge_style, &project.base_branch), cx)),
                        cx,
                    ))
                    .child(Self::row(
                        "Conflicts after a merge",
                        Some("When a merge leaves another changeset conflicting.".into()),
                        v_flex()
                            .gap_1p5()
                            .child(
                                Switch::new("settings-auto-resolve")
                                    .checked(s.auto_resolve_conflicts)
                                    .label("Send it back to its idle session to resolve")
                                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                                        let on = *on;
                                        this.save(cx, move |s| s.auto_resolve_conflicts = on);
                                    })),
                            )
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                "On: the session gets the same request as Resolve in session, without you pressing it. Off: only the Inbox item.",
                            )),
                        cx,
                    ))
                    .child(Self::row(
                        "Accepted proposals",
                        Some("When you accept an audit proposal.".into()),
                        v_flex()
                            .gap_1p5()
                            .child(
                                Switch::new("settings-commit-proposals")
                                    .checked(s.commit_accepted_proposals)
                                    .label("Commit them and update the sessions' branches")
                                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                                        let on = *on;
                                        this.save(cx, move |s| s.commit_accepted_proposals = on);
                                    })),
                            )
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                "On: only the proposal's files are committed on the checked-out branch, and running sessions get them merged in at their next pause. Off: the files stay uncommitted in your checkout.",
                            )),
                        cx,
                    ))
                    .child(Self::row(
                        "Usage limit",
                        Some("When Claude Code's usage limit stops a session's turn.".into()),
                        v_flex()
                            .gap_1p5()
                            .child(
                                RadioGroup::vertical("usage-limit-action")
                                    .children(LIMIT_ACTIONS.iter().map(|(a, label)| Radio::new(SharedString::from(format!("set-limit-{}", a.as_str()))).label(*label)))
                                    .selected_index(LIMIT_ACTIONS.iter().position(|(a, _)| *a == s.usage_limit_action))
                                    .on_change(cx.listener(|this, ix: &usize, _, cx| {
                                        if let Some((a, _)) = LIMIT_ACTIONS.get(*ix).copied() {
                                            this.save(cx, move |s| s.usage_limit_action = a);
                                        }
                                    })),
                            )
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                "The session always offers Resume at reset and Snooze until reset; this picks one for you. Resume sends a short continue note once the limit resets.",
                            )),
                        cx,
                    ))
                    .child(Self::row(
                        "Sleep",
                        Some("While this project's sessions work.".into()),
                        v_flex()
                            .gap_1p5()
                            .child(
                                Switch::new("settings-keep-awake")
                                    .checked(s.keep_awake)
                                    .label("Keep the computer awake")
                                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                                        let on = *on;
                                        this.save(cx, move |s| s.keep_awake = on);
                                    })),
                            )
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                "Windows does not go to sleep while a session runs or waits to resume at a usage-limit reset, and for two minutes after. The screen can still turn off.",
                            )),
                        cx,
                    )),
            )
            .child(self.manager_section(&s, cx))
            .child(
                v_flex()
                    .child(section_label("AUDIT", cx))
                    .child(Self::row(
                        "Suggest an audit",
                        Some(format!("A hint in the Inbox after this many finished sessions. Empty: {}; 0: never.", NumKey::HintEvery.placeholder())),
                        self.num_field(NumKey::HintEvery, "finished sessions", cx),
                        cx,
                    ))
                    .child(Self::row(
                        "Unused skills",
                        Some(format!("Proposes removing a skill no session used in this many sessions. Empty: {}.", NumKey::SkillUnused.placeholder())),
                        self.num_field(NumKey::SkillUnused, "sessions", cx),
                        cx,
                    ))
                    .child(Self::row(
                        "Token limit",
                        Some(format!(
                            "Audit and import sessions pause here and ask before they go on. Empty: {}.",
                            NumKey::TokenLimit.placeholder()
                        )),
                        self.num_field(NumKey::TokenLimit, "tokens", cx),
                        cx,
                    )),
            )
            .child(
                v_flex().child(section_label("IMPORT", cx)).child(Self::row(
                    "Claude Code history",
                    Some("Earlier Claude Code sessions in this folder become cards, skills and guidelines. You pick what is created.".into()),
                    v_flex()
                        .gap_1p5()
                        .child(h_flex().child(import_button))
                        .children(match init_state {
                            InitState::Running => Some("An import is running."),
                            InitState::OutcomeReady => Some("An import finished and waits for you to pick what to keep."),
                            InitState::Done => Some("Imported before; running it again only adds what is new."),
                            InitState::NotStarted => None,
                        }
                        .map(|t| div().text_xs().text_color(theme.muted_foreground).child(t))),
                    cx,
                )),
            )
            .child(
                v_flex().child(section_label("APPEARANCE", cx)).child(Self::row(
                    "Theme",
                    Some("Follows the operating system.".into()),
                    h_flex().gap_3().child(
                        Button::new("settings-theme")
                            .small()
                            .outline()
                            .icon(if theme.is_dark() { IconName::Sun } else { IconName::Moon })
                            .label(if theme.is_dark() { "Use light for now" } else { "Use dark for now" })
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Nav::ToggleTheme))),
                    ),
                    cx,
                )),
            );

        v_flex()
            .id("settings")
            .track_focus(&self.focus)
            .size_full()
            .child(header)
            .child(div().id("settings-body").flex_1().min_h_0().overflow_y_scroll().child(body))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui_kit::*` brings GPUI's own `test` attribute into scope; use the standard one.
    use std::prelude::v1::test;

    #[test]
    fn model_labels_round_trip() {
        for m in MODELS {
            let l = model_label(m);
            assert_eq!(MODELS.iter().find(|x| model_label(x) == l), Some(&m));
        }
    }

    #[test]
    fn manager_pickers_round_trip() {
        assert_eq!(pm_model_at(0), None, "row 0 is the project default");
        assert_eq!(pm_model_index(None), 0);
        for (ix, label) in pm_model_options().iter().enumerate().skip(1) {
            let m = pm_model_at(ix).expect("a model");
            assert_eq!(m, label.as_ref());
            assert_eq!(pm_model_index(Some(&m)), ix);
        }
        assert_eq!(pm_effort_options().len(), effort_options().len());
        assert_eq!(pm_effort_options()[0].as_ref(), "Project default");
    }

    #[test]
    fn manager_numbers_keep_their_ranges() {
        let mut s = crate::core::fixtures::project(std::path::Path::new("C:/p")).settings;
        NumKey::ManagerBudget.set(&mut s, Some(100));
        assert_eq!(s.manager.budget_percent, 100);
        NumKey::ManagerBudget.set(&mut s, None);
        assert_eq!(s.manager.budget_percent, ManagerSettings::default().budget_percent);
        NumKey::ManagerParallel.set(&mut s, Some(5));
        NumKey::ManagerCheckEvery.set(&mut s, Some(30));
        assert_eq!((s.manager.parallel, s.manager.check_every_minutes), (5, 30));
        assert_eq!(NumKey::ManagerParallel.text(&s), "5");
    }
}
