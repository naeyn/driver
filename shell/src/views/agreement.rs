//! Working agreement: the project's preset plus the user's own permission rules, and what they
//! compile into (docs/RPC.md `agreement.get` / `agreement.set`). The preset follows the project's
//! default preset (Settings); the user's rules and review waivers are edited here and saved with
//! `agreement.set` on every change.

use driver_proto::agreement::{PermissionRule, RuleAction, RuleSource, WorkingAgreement};
use driver_proto::methods::AgreementView as Compiled;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::assets::X;
use crate::store::{self, Store, StoreEvent};

pub struct AgreementView {
    store: Entity<Store>,
    view: Option<Compiled>,
    /// Project the shown agreement belongs to.
    loaded_for: Option<String>,
    loading: bool,
    saving: usize,
    action: RuleAction,
    tool: Entity<InputState>,
    pattern: Entity<InputState>,
    reason: Entity<InputState>,
    waiver: Entity<InputState>,
    /// Index into the user's rules being edited in the form.
    editing: Option<usize>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for AgreementView {}

impl Focusable for AgreementView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn action_label(a: RuleAction) -> &'static str {
    match a {
        RuleAction::Allow => "allow",
        RuleAction::Ask => "ask",
        RuleAction::Deny => "deny",
    }
}

fn action_color(a: RuleAction, cx: &App) -> Hsla {
    match a {
        RuleAction::Allow => cx.theme().success,
        RuleAction::Ask => cx.theme().warning,
        RuleAction::Deny => cx.theme().danger,
    }
}

fn source_label(s: RuleSource) -> &'static str {
    match s {
        RuleSource::Preset => "preset",
        RuleSource::User => "yours",
        RuleSource::Card => "card",
        RuleSource::Protected => "protected",
        RuleSource::Session => "session",
    }
}

impl AgreementView {
    pub fn new(store: Entity<Store>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let tool = cx.new(|cx| InputState::new(window, cx).placeholder("Tool: Bash, Edit, @edit, @shell, @read, *"));
        let pattern = cx.new(|cx| InputState::new(window, cx).placeholder("Pattern: cargo test:* or src/**/*.rs (optional)"));
        let reason = cx.new(|cx| InputState::new(window, cx).placeholder("Why (optional; denies tell the agent)"));
        let waiver = cx.new(|cx| InputState::new(window, cx).placeholder("Path glob, e.g. docs/**"));
        let mut subs = vec![
            cx.observe(&store, |this: &mut Self, _, cx| {
                this.sync(cx);
                cx.notify();
            }),
            cx.subscribe(&store, |this: &mut Self, _, ev: &StoreEvent, cx| {
                if matches!(ev, StoreEvent::AgreementUpdated | StoreEvent::Resynced) && this.saving == 0 {
                    this.fetch(cx);
                }
            }),
        ];
        for input in [&tool, &pattern, &reason] {
            subs.push(cx.subscribe_in(input, window, |this: &mut Self, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.submit_rule(window, cx);
                }
            }));
        }
        subs.push(cx.subscribe_in(&waiver, window, |this: &mut Self, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.add_waiver(window, cx);
            }
        }));
        let mut this = Self {
            store,
            view: None,
            loaded_for: None,
            loading: false,
            saving: 0,
            action: RuleAction::Allow,
            tool,
            pattern,
            reason,
            waiver,
            editing: None,
            focus: cx.focus_handle(),
            _subs: subs,
        };
        this.sync(cx);
        this
    }

    /// Fetch the agreement when the open project changes.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let project = self.store.read(cx).project.as_ref().map(|p| p.id.clone());
        if project == self.loaded_for {
            return;
        }
        self.loaded_for = project.clone();
        self.view = None;
        self.editing = None;
        if project.is_some() {
            self.fetch(cx);
        }
    }

    fn fetch(&mut self, cx: &mut Context<Self>) {
        if self.loaded_for.is_none() {
            return;
        }
        self.loading = true;
        let fut = self.store.read(cx).core().agreement();
        store::call_or(
            &self.store,
            cx,
            "Loading the working agreement",
            fut,
            |this: &mut Self, view, cx| {
                this.loading = false;
                this.view = Some(view);
                cx.notify();
            },
            |this: &mut Self, _, cx| {
                this.loading = false;
                cx.notify();
            },
        );
        cx.notify();
    }

    fn save(&mut self, change: impl FnOnce(&mut WorkingAgreement), cx: &mut Context<Self>) {
        let Some(view) = self.view.as_mut() else { return };
        let mut agreement = view.agreement.clone();
        change(&mut agreement);
        if agreement == view.agreement {
            return;
        }
        // Show the change at once; the compiled part follows with the core's answer.
        view.agreement = agreement.clone();
        self.saving += 1;
        let fut = self.store.read(cx).core().set_agreement(agreement);
        store::call_or(
            &self.store,
            cx,
            "Saving the working agreement",
            fut,
            |this: &mut Self, view, cx| {
                this.saving = this.saving.saturating_sub(1);
                this.view = Some(view);
                cx.notify();
            },
            |this: &mut Self, _, cx| {
                this.saving = this.saving.saturating_sub(1);
                // Show what the core really has.
                this.fetch(cx);
            },
        );
        cx.notify();
    }

    fn value(input: &Entity<InputState>, cx: &App) -> Option<String> {
        let v = input.read(cx).value().trim().to_string();
        (!v.is_empty()).then_some(v)
    }

    fn submit_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tool) = Self::value(&self.tool, cx) else {
            self.store.update(cx, |s, cx| s.error("A rule needs a tool (for example Bash, Edit, @edit or *).".into(), cx));
            return;
        };
        let rule = PermissionRule {
            action: self.action,
            tool,
            pattern: Self::value(&self.pattern, cx),
            reason: Self::value(&self.reason, cx),
            source: RuleSource::User,
        };
        let editing = self.editing.take();
        self.save(
            move |a| match editing {
                Some(ix) if ix < a.rules.len() => a.rules[ix] = rule,
                _ => a.rules.push(rule),
            },
            cx,
        );
        self.clear_form(window, cx);
    }

    fn clear_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = None;
        self.action = RuleAction::Allow;
        for i in [self.tool.clone(), self.pattern.clone(), self.reason.clone()] {
            i.update(cx, |s, cx| s.set_value("", window, cx));
        }
        cx.notify();
    }

    fn edit_rule(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rule) = self.view.as_ref().and_then(|v| v.agreement.rules.get(ix)).cloned() else { return };
        self.editing = Some(ix);
        self.action = rule.action;
        self.tool.update(cx, |s, cx| s.set_value(rule.tool.clone(), window, cx));
        self.pattern.update(cx, |s, cx| s.set_value(rule.pattern.clone().unwrap_or_default(), window, cx));
        self.reason.update(cx, |s, cx| s.set_value(rule.reason.clone().unwrap_or_default(), window, cx));
        self.tool.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn remove_rule(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing == Some(ix) {
            self.clear_form(window, cx);
        }
        self.save(
            move |a| {
                if ix < a.rules.len() {
                    a.rules.remove(ix);
                }
            },
            cx,
        );
    }

    fn move_rule(&mut self, ix: usize, up: bool, cx: &mut Context<Self>) {
        self.editing = None;
        self.save(
            move |a| {
                let other = if up { ix.checked_sub(1) } else { Some(ix + 1).filter(|j| *j < a.rules.len()) };
                if let Some(j) = other {
                    a.rules.swap(ix, j);
                }
            },
            cx,
        );
    }

    fn add_waiver(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(glob) = Self::value(&self.waiver, cx) else { return };
        self.save(
            move |a| {
                if !a.review_waivers.contains(&glob) {
                    a.review_waivers.push(glob);
                }
            },
            cx,
        );
        self.waiver.update(cx, |s, cx| s.set_value("", window, cx));
    }

    fn remove_waiver(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.save(
            move |a| {
                if ix < a.review_waivers.len() {
                    a.review_waivers.remove(ix);
                }
            },
            cx,
        );
    }

    // ---- rendering -----------------------------------------------------------------------------

    fn rule_line(id: (&'static str, usize), rule: &PermissionRule, show_source: bool, cx: &App) -> Stateful<Div> {
        let theme = cx.theme();
        h_flex()
            .id(id)
            .min_h(px(30.))
            .px_2()
            .gap_2()
            .rounded(theme.radius)
            .text_sm()
            .when(show_source, |d| {
                let c = match rule.source {
                    RuleSource::Protected => theme.danger,
                    RuleSource::User => theme.blue,
                    RuleSource::Card => theme.magenta,
                    RuleSource::Session => theme.cyan,
                    RuleSource::Preset => theme.muted_foreground,
                };
                d.child(div().w(px(76.)).flex_none().child(pill(source_label(rule.source), c, cx)))
            })
            .child(div().w(px(48.)).flex_none().child(pill(action_label(rule.action), action_color(rule.action, cx), cx)))
            .child(div().flex_none().font_family(theme.mono_font_family.clone()).font_weight(FontWeight::SEMIBOLD).child(rule.tool.clone()))
            .child(
                div()
                    .flex_none()
                    .max_w(px(280.))
                    .truncate()
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.muted_foreground)
                    .child(rule.pattern.clone().unwrap_or_else(|| "(any)".into())),
            )
            .child(div().flex_1().min_w_0().truncate().text_xs().text_color(theme.muted_foreground).child(rule.reason.clone().unwrap_or_default()))
    }

    fn render_form(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let editing = self.editing.is_some();
        let mut actions = h_flex().gap_0p5().flex_none();
        for (i, a) in [RuleAction::Allow, RuleAction::Ask, RuleAction::Deny].into_iter().enumerate() {
            actions = actions.child(
                Button::new(("form-action", i))
                    .small()
                    .ghost()
                    .label(action_label(a))
                    .selected(self.action == a)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.action = a;
                        cx.notify();
                    })),
            );
        }
        v_flex()
            .gap_2()
            .p_3()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(if editing { theme.ring } else { theme.border })
            .child(
                h_flex()
                    .gap_2()
                    .child(actions)
                    .child(div().w(px(200.)).flex_none().child(Input::new(&self.tool).small()))
                    .child(div().flex_1().min_w_0().child(Input::new(&self.pattern).small())),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(Input::new(&self.reason).small()))
                    .when(editing, |d| {
                        d.child(Button::new("form-cancel").small().ghost().label("Cancel").on_click(cx.listener(|this, _, window, cx| this.clear_form(window, cx))))
                    })
                    .child(
                        Button::new("form-submit")
                            .small()
                            .primary()
                            .icon(if editing { IconName::Check } else { IconName::Plus })
                            .label(if editing { "Update rule" } else { "Add rule" })
                            .disabled(self.view.is_none())
                            .on_click(cx.listener(|this, _, window, cx| this.submit_rule(window, cx))),
                    ),
            )
    }
}

impl Render for AgreementView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(project) = self.store.read(cx).project.clone() else {
            return v_flex()
                .id("agreement")
                .track_focus(&self.focus)
                .size_full()
                .child(page_header("Working agreement", None, cx))
                .child(empty_state(X::Handshake, "No project open", "The working agreement belongs to a project. Open one first.", cx))
                .into_any_element();
        };
        let Some(view) = self.view.clone() else {
            return v_flex()
                .id("agreement")
                .track_focus(&self.focus)
                .size_full()
                .child(page_header("Working agreement", Some(project.name.clone().into()), cx))
                .child(
                    h_flex()
                        .flex_1()
                        .justify_center()
                        .items_center()
                        .gap_2()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .when(self.loading, |d| d.child(Spinner::new().small()).child("Loading the working agreement"))
                        .when(!self.loading, |d| d.child("The working agreement could not be loaded.")),
                )
                .into_any_element();
        };
        let form = self.render_form(cx).into_any_element();
        let theme = cx.theme().clone();
        let theme = &theme;
        let muted = theme.muted_foreground;
        let status = if self.saving > 0 { "Saving…" } else { "Changes save immediately" };
        let a = &view.agreement;
        let c = &view.compiled;
        let header = page_header("Working agreement", Some(format!("{} · {} preset · {}", project.name, a.preset.as_str(), status).into()), cx);

        // Your rules
        let mut user_rules = v_flex().gap_0p5();
        let n_rules = a.rules.len();
        for (i, r) in a.rules.iter().enumerate() {
            let editing = self.editing == Some(i);
            user_rules = user_rules.child(
                Self::rule_line(("user-rule", i), r, false, cx)
                    .group("user-rule")
                    .when(editing, |d| d.bg(theme.list_active))
                    .hover(|s| s.bg(theme.list_hover))
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_0p5()
                            .child(
                                Button::new(("rule-up", i))
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::ChevronUp)
                                    .tooltip("Earlier (first matching rule decides; denies always win)")
                                    .disabled(i == 0)
                                    .on_click(cx.listener(move |this, _, _, cx| this.move_rule(i, true, cx))),
                            )
                            .child(
                                Button::new(("rule-down", i))
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::ChevronDown)
                                    .tooltip("Later")
                                    .disabled(i + 1 >= n_rules)
                                    .on_click(cx.listener(move |this, _, _, cx| this.move_rule(i, false, cx))),
                            )
                            .child(
                                Button::new(("rule-edit", i))
                                    .xsmall()
                                    .ghost()
                                    .icon(X::Pencil)
                                    .tooltip("Edit")
                                    .on_click(cx.listener(move |this, _, window, cx| this.edit_rule(i, window, cx))),
                            )
                            .child(
                                Button::new(("rule-remove", i))
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::Delete)
                                    .tooltip("Remove")
                                    .on_click(cx.listener(move |this, _, window, cx| this.remove_rule(i, window, cx))),
                            ),
                    ),
            );
        }
        if a.rules.is_empty() {
            user_rules = user_rules.child(div().px_2().py_1().text_sm().text_color(muted).child("No rules of your own. The preset decides."));
        }

        // Review waivers
        let mut waivers = h_flex().gap_2().flex_wrap();
        for (i, w) in a.review_waivers.iter().enumerate() {
            waivers = waivers.child(
                h_flex()
                    .gap_1()
                    .pl_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .text_sm()
                    .font_family(theme.mono_font_family.clone())
                    .child(w.clone())
                    .child(
                        Button::new(("waiver-remove", i))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Close)
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_waiver(i, cx))),
                    ),
            );
        }

        // Compiled
        let mut compiled = v_flex().gap_0p5();
        for (i, r) in c.rules.iter().enumerate() {
            compiled = compiled.child(Self::rule_line(("compiled-rule", i), r, true, cx));
        }
        let fact = |label: &'static str, value: String, cx: &App| {
            h_flex()
                .gap_3()
                .text_sm()
                .child(div().w(px(130.)).flex_none().text_color(cx.theme().muted_foreground).child(label))
                .child(div().flex_1().min_w_0().font_family(cx.theme().mono_font_family.clone()).child(value))
        };
        let baseline = format!("{:?}", c.baseline);
        let workspace = format!("{:?}", c.workspace);
        let mut flags = v_flex().gap_1();
        for (backend, args) in &c.backend_args {
            flags = flags
                .child(div().text_xs().text_color(muted).child(format!("Flags passed to {backend}")))
                .child(code_block(if args.is_empty() { "(none)".to_string() } else { args.join(" ") }, cx));
        }

        let body = v_flex()
            .max_w(px(980.))
            .px_6()
            .py_5()
            .gap_8()
            .child(
                v_flex()
                    .gap_2()
                    .child(section_label("YOUR RULES", cx))
                    .child(div().text_xs().text_color(muted).child(format!(
                        "Applied on top of the {} preset (change the preset in Settings). A matching deny always wins; otherwise the first matching rule decides: protected, session, card, yours, preset.",
                        a.preset.as_str()
                    )))
                    .child(user_rules)
                    .child(form),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(section_label("REVIEW WAIVERS", cx))
                    .child(div().text_xs().text_color(muted).child("Paths whose changes may merge without review. Stored; the core does not enforce them yet."))
                    .when(!a.review_waivers.is_empty(), |d| d.child(waivers))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().w(px(320.)).child(Input::new(&self.waiver).small()))
                            .child(Button::new("waiver-add").small().outline().icon(IconName::Plus).label("Add").on_click(cx.listener(|this, _, window, cx| this.add_waiver(window, cx)))),
                    ),
            )
            .when(!a.cards.is_empty(), |d| {
                d.child(
                    v_flex().gap_2().child(section_label("CARD OVERRIDES", cx)).children(a.cards.iter().map(|(card, o)| {
                        h_flex()
                            .gap_3()
                            .text_sm()
                            .child(div().font_family(cx.theme().mono_font_family.clone()).child(card.0.clone()))
                            .child(div().text_color(muted).child(format!(
                                "{}{} rule(s)",
                                o.preset.map(|p| format!("{} preset · ", p.as_str())).unwrap_or_default(),
                                o.rules.len()
                            )))
                    })),
                )
            })
            .child(
                v_flex()
                    .gap_2()
                    .child(section_label(format!("COMPILED FOR {} SESSIONS", a.preset.as_str().to_uppercase()), cx))
                    .child(
                        v_flex()
                            .gap_1()
                            .p_3()
                            .rounded(theme.radius_lg)
                            .border_1()
                            .border_color(theme.border)
                            .child(fact("Workspace", workspace, cx))
                            .child(fact("Baseline mode", baseline, cx))
                            .child(fact("Nothing matches", action_label(c.default_action).to_string(), cx))
                            .child(fact("Stored in", view.path.clone(), cx)),
                    )
                    .child(compiled)
                    .child(flags),
            );

        v_flex()
            .id("agreement")
            .track_focus(&self.focus)
            .size_full()
            .child(header)
            .child(div().id("agreement-body").flex_1().min_h_0().overflow_y_scroll().child(body))
            .into_any_element()
    }
}
