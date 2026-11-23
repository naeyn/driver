//! Connections: the external MCP servers the project sees (its own and the global ones), what
//! each costs, the secrets they need, and the requests agents made that wait for approval.
//!
//! The list pane carries the "Connections" key context (n new, e edit, a approve, d on/off,
//! r reconnect, delete remove). Secret values go from a masked field straight to the core's
//! keychain call and the field is cleared; the view never keeps or shows a value.

use std::collections::{BTreeMap, HashMap};

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    radio::{Radio, RadioGroup},
    switch::Switch,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::actions::*;
use crate::assets::X;
use crate::core::*;
use crate::store::{self, Store};

/// The add / edit form, shown in the detail pane.
struct Form {
    /// The server being edited (name and scope as saved), or `None` for a new one.
    editing: Option<(String, McpScope)>,
    scope: McpScope,
    http: bool,
    /// Kept from the edited server (a project server switched off stays off).
    enabled: bool,
    name: Entity<InputState>,
    description: Entity<InputState>,
    command: Entity<InputState>,
    args: Entity<TextareaState>,
    env: Entity<TextareaState>,
    cwd: Entity<InputState>,
    url: Entity<InputState>,
    headers: Entity<TextareaState>,
    problem: Option<String>,
    _subs: Vec<Subscription>,
}

pub struct ConnectionsView {
    store: Entity<Store>,
    selected: usize,
    focus: FocusHandle,
    scroll: ScrollHandle,
    form: Option<Form>,
    /// Masked value fields by secret name. Cleared as soon as a value is sent.
    secret_inputs: HashMap<String, Entity<InputState>>,
    /// Select this server once the store has it (after a save).
    follow: Option<String>,
    busy: bool,
    _subs: Vec<Subscription>,
}

impl EventEmitter<Nav> for ConnectionsView {}

impl Focusable for ConnectionsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn state_color(s: McpState, cx: &App) -> Hsla {
    let t = cx.theme();
    match s {
        McpState::Connected => t.green,
        McpState::Connecting => t.blue,
        McpState::Idle => t.muted_foreground,
        McpState::Error => t.danger,
        McpState::Pending => warn_text(cx),
        McpState::Disabled => t.muted_foreground,
    }
}

fn scope_label(s: McpScope) -> &'static str {
    match s {
        McpScope::Project => "this project",
        McpScope::Global => "all projects",
    }
}

/// List order: requests waiting for approval, then the project's servers, then the global ones.
fn ordered(servers: &[McpServerInfo]) -> Vec<McpServerInfo> {
    let rank = |s: &McpServerInfo| match (s.state, s.scope) {
        (McpState::Pending, _) => 0,
        (_, McpScope::Project) => 1,
        (_, McpScope::Global) => 2,
    };
    let mut v = servers.to_vec();
    v.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.name.cmp(&b.name)));
    v
}

/// What a server adds to every session of the project: its tool definitions, when it is on.
fn session_cost(s: &McpServerInfo) -> u64 {
    if s.enabled && s.state != McpState::Pending {
        s.est_tokens as u64
    } else {
        0
    }
}

// ---- form parsing (pure) -----------------------------------------------------------------------

/// The text of the form fields.
pub struct FormValues {
    pub name: String,
    pub description: String,
    pub http: bool,
    pub command: String,
    /// One argument per line.
    pub args: String,
    /// `KEY=value` per line.
    pub env: String,
    pub cwd: String,
    pub url: String,
    /// `Name: value` per line.
    pub headers: String,
}

/// `KEY=value` (sep `=`) or `Name: value` (sep `:`) lines; blank lines and `#` comments are
/// skipped.
pub fn parse_pairs(text: &str, sep: char, what: &str) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once(sep) else {
            let form = if sep == '=' { "KEY=value" } else { "Name: value" };
            return Err(format!("{what}, line {}: expected {form}", i + 1));
        };
        let k = k.trim();
        if k.is_empty() {
            return Err(format!("{what}, line {}: the name is empty", i + 1));
        }
        out.insert(k.to_string(), v.trim().to_string());
    }
    Ok(out)
}

/// The inverse of [`parse_pairs`] for filling the form.
pub fn pairs_text(map: &BTreeMap<String, String>, sep: &str) -> String {
    map.iter().map(|(k, v)| format!("{k}{sep}{v}")).collect::<Vec<_>>().join("\n")
}

/// The definition the form describes, or what is wrong with it.
pub fn build_config(v: &FormValues, enabled: bool) -> Result<McpServerConfig, String> {
    let name = v.name.trim();
    if !valid_mcp_name(name) {
        return Err("Name: lowercase letters, digits, - and _ (at most 64), starting with a letter or digit.".into());
    }
    let transport = if v.http {
        let url = v.url.trim();
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err("URL: http:// or https://".into());
        }
        if url.contains("${secret:") {
            return Err("Secrets go into header values, not the URL.".into());
        }
        McpTransport::Http { url: url.to_string(), headers: parse_pairs(&v.headers, ':', "Headers")? }
    } else {
        let command = v.command.trim();
        if command.is_empty() {
            return Err("Command: the program to start, e.g. npx".into());
        }
        let args: Vec<String> = v.args.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).map(String::from).collect();
        if command.contains("${secret:") || args.iter().any(|a| a.contains("${secret:")) {
            return Err("Secrets go into environment values, not the command line.".into());
        }
        let cwd = v.cwd.trim();
        McpTransport::Stdio {
            command: command.to_string(),
            args,
            env: parse_pairs(&v.env, '=', "Environment")?,
            cwd: (!cwd.is_empty()).then(|| cwd.to_string()),
        }
    };
    Ok(McpServerConfig { name: name.to_string(), description: v.description.trim().to_string(), transport, enabled })
}

fn text_input(value: String, placeholder: &'static str, window: &mut Window, cx: &mut Context<ConnectionsView>) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
}

fn text_area(value: String, placeholder: &'static str, rows: usize, window: &mut Window, cx: &mut Context<ConnectionsView>) -> Entity<TextareaState> {
    cx.new(|cx| TextareaState::new(window, cx).placeholder(placeholder).default_value(value).rows(rows))
}

fn form_field(label: &'static str, note: Option<&'static str>, cx: &App) -> Div {
    v_flex()
        .gap_1()
        .child(h_flex().gap_2().child(div().text_sm().font_weight(FontWeight::MEDIUM).child(label)).children(note.map(|n| div().text_xs().text_color(cx.theme().muted_foreground).child(n))))
}

impl ConnectionsView {
    pub fn new(store: Entity<Store>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.observe(&store, |this: &mut Self, _, cx| {
            this.follow_saved(cx);
            cx.notify()
        })];
        Self {
            store,
            selected: 0,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            form: None,
            secret_inputs: HashMap::new(),
            follow: None,
            busy: false,
            _subs: subs,
        }
    }

    /// Refetch the servers (the view is shown).
    pub fn refresh(&self, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.refresh_mcp(cx));
    }

    fn rows(&self, cx: &App) -> Vec<McpServerInfo> {
        ordered(&self.store.read(cx).mcp)
    }

    fn current(&self, cx: &App) -> Option<McpServerInfo> {
        let rows = self.rows(cx);
        rows.get(self.selected.min(rows.len().saturating_sub(1))).cloned()
    }

    fn select(&mut self, delta: isize, cx: &mut Context<Self>) {
        let n = self.rows(cx).len();
        self.selected = step_index(self.selected, delta, n);
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn follow_saved(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.follow.clone() else { return };
        if let Some(i) = self.rows(cx).iter().position(|s| s.name == name) {
            self.selected = i;
            self.follow = None;
        }
    }

    fn done(&mut self, cx: &mut Context<Self>) {
        self.busy = false;
        cx.notify();
    }

    fn refetch(&mut self, cx: &mut Context<Self>) {
        self.busy = false;
        self.store.update(cx, |s, cx| s.refresh_mcp(cx));
        cx.notify();
    }

    // ---- actions -------------------------------------------------------------------------------

    /// Approves the definition on screen: a server whose definition changed since is refused
    /// (`McpChanged`) and the list is refetched so the new one shows.
    fn approve(&mut self, cx: &mut Context<Self>) {
        let Some(s) = self.current(cx) else { return };
        if s.state != McpState::Pending || self.busy {
            return;
        }
        self.busy = true;
        let fut = self.store.read(cx).core().mcp_approve(s.name.clone(), Some(s.fingerprint.clone()));
        store::call_or(&self.store, cx, "Approving the MCP server", fut, |this: &mut Self, _, cx| this.done(cx), |this: &mut Self, _, cx| this.refetch(cx));
        cx.notify();
    }

    fn set_enabled(&mut self, name: String, on: bool, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        let fut = self.store.read(cx).core().mcp_set_enabled(name, on);
        store::call_or(&self.store, cx, "Switching the MCP server", fut, |this: &mut Self, _, cx| this.done(cx), |this: &mut Self, _, cx| this.refetch(cx));
        cx.notify();
    }

    fn toggle(&mut self, cx: &mut Context<Self>) {
        let Some(s) = self.current(cx) else { return };
        if s.state != McpState::Pending {
            self.set_enabled(s.name.clone(), !s.enabled, cx);
        }
    }

    fn reconnect(&mut self, cx: &mut Context<Self>) {
        let Some(s) = self.current(cx) else { return };
        if !s.enabled || s.state == McpState::Pending || self.busy {
            return;
        }
        self.busy = true;
        let fut = self.store.read(cx).core().mcp_reconnect(s.name.clone());
        store::call_or(&self.store, cx, "Reconnecting the MCP server", fut, |this: &mut Self, _, cx| this.done(cx), |this: &mut Self, _, cx| this.refetch(cx));
        cx.notify();
    }

    fn remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.current(cx) else { return };
        let (name, scope) = (s.name.clone(), s.scope);
        let what = match (s.state, scope) {
            (McpState::Pending, _) => "The agent's request is dropped; it can ask again.",
            (_, McpScope::Global) => "It is a global server: it goes away in every project. Its secrets stay in the keychain.",
            (_, McpScope::Project) => "The server stops and its definition is deleted from this project. Its secrets stay in the keychain.",
        };
        let weak = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (weak, name) = (weak.clone(), name.clone());
            alert
                .title(format!("Remove MCP server {name}?"))
                .description(what)
                .ok_text("Remove")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .centered()
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| {
                        let fut = this.store.read(cx).core().mcp_remove(name.clone(), Some(scope));
                        store::call_or(&this.store, cx, "Removing the MCP server", fut, |this: &mut Self, _, cx| this.refetch(cx), |this: &mut Self, _, cx| this.refetch(cx));
                    })
                    .ok();
                    true
                })
        });
    }

    /// Sends the typed value to the keychain and clears the field at once.
    fn set_secret(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.secret_inputs.get(&name).cloned() else { return };
        let value = input.read(cx).value().to_string();
        if value.is_empty() {
            return;
        }
        input.update(cx, |s, cx| s.set_value("", window, cx));
        let fut = self.store.read(cx).core().mcp_secret_set(name, value);
        store::call(&self.store, cx, "Saving the secret", fut, |this: &mut Self, _, cx| this.refetch(cx));
    }

    fn delete_secret(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (weak, name) = (weak.clone(), name.clone());
            alert
                .title(format!("Delete secret {name}?"))
                .description("It is removed from the keychain. Every server that uses it fails to connect until it is set again.")
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .centered()
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| {
                        let fut = this.store.read(cx).core().mcp_secret_delete(name.clone());
                        store::call(&this.store, cx, "Deleting the secret", fut, |this: &mut Self, _, cx| this.refetch(cx));
                    })
                    .ok();
                    true
                })
        });
    }

    /// One masked field per secret name the servers need (created on first sight).
    fn ensure_secret_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let names: Vec<String> = self.store.read(cx).mcp.iter().flat_map(|s| s.secrets.iter().map(|x| x.name.clone())).collect();
        for name in names {
            if self.secret_inputs.contains_key(&name) {
                continue;
            }
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("value").masked(true));
            let n = name.clone();
            self._subs.push(cx.subscribe_in(&input, window, move |this: &mut Self, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.set_secret(n.clone(), window, cx);
                }
            }));
            self.secret_inputs.insert(name, input);
        }
    }

    fn open_form(&mut self, edit: Option<McpServerInfo>, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.read(cx).project.is_none() {
            return;
        }
        let (mut command, mut args, mut env, mut cwd, mut url, mut headers) = Default::default();
        let mut http = false;
        if let Some(s) = &edit {
            match &s.transport {
                McpTransport::Stdio { command: c, args: a, env: e, cwd: w } => {
                    command = c.clone();
                    args = a.join("\n");
                    env = pairs_text(e, "=");
                    cwd = w.clone().unwrap_or_default();
                }
                McpTransport::Http { url: u, headers: h } => {
                    http = true;
                    url = u.clone();
                    headers = pairs_text(h, ": ");
                }
            }
        }
        let name = text_input(edit.as_ref().map(|s| s.name.clone()).unwrap_or_default(), "e.g. github", window, cx);
        let description = text_input(edit.as_ref().map(|s| s.description.clone()).unwrap_or_default(), "What agents use it for (they see this)", window, cx);
        let command = text_input(command, "e.g. npx", window, cx);
        let args = text_area(args, "-y\n@modelcontextprotocol/server-postgres", 3, window, cx);
        let env = text_area(env, "API_KEY=${secret:MY_API_KEY}", 3, window, cx);
        let cwd = text_input(cwd, "(project root)", window, cx);
        let url = text_input(url, "https://example.com/mcp", window, cx);
        let headers = text_area(headers, "Authorization: Bearer ${secret:MY_TOKEN}", 3, window, cx);
        // The detected secret names follow what is typed.
        let mut subs = Vec::new();
        for area in [&env, &headers] {
            subs.push(cx.subscribe_in(area, window, |_: &mut Self, _, ev: &InputEvent, _, cx| {
                if let InputEvent::Change = ev {
                    cx.notify();
                }
            }));
        }
        let first = name.clone();
        self.form = Some(Form {
            editing: edit.as_ref().map(|s| (s.name.clone(), s.scope)),
            scope: edit.as_ref().map(|s| s.scope).unwrap_or(McpScope::Project),
            http,
            enabled: edit.as_ref().map(|s| s.scope == McpScope::Global || s.enabled).unwrap_or(true),
            name,
            description,
            command,
            args,
            env,
            cwd,
            url,
            headers,
            problem: None,
            _subs: subs,
        });
        first.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    fn edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(s) = self.current(cx) {
            self.open_form(Some(s), window, cx);
        }
    }

    fn cancel_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.form = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn form_values(f: &Form, cx: &App) -> FormValues {
        FormValues {
            name: f.name.read(cx).value().to_string(),
            description: f.description.read(cx).value().to_string(),
            http: f.http,
            command: f.command.read(cx).value().to_string(),
            args: f.args.read(cx).value().to_string(),
            env: f.env.read(cx).value().to_string(),
            cwd: f.cwd.read(cx).value().to_string(),
            url: f.url.read(cx).value().to_string(),
            headers: f.headers.read(cx).value().to_string(),
        }
    }

    /// Saves the form. A rename or a move to the other scope saves the new definition and then
    /// removes the old one.
    fn save_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = &self.form else { return };
        if self.busy {
            return;
        }
        let built = build_config(&Self::form_values(f, cx), f.enabled);
        let (scope, old) = (f.scope, f.editing.clone());
        let cfg = match built {
            Ok(c) => c,
            Err(p) => {
                if let Some(f) = &mut self.form {
                    f.problem = Some(p);
                }
                cx.notify();
                return;
            }
        };
        if old.as_ref().is_none_or(|(n, _)| *n != cfg.name) && self.store.read(cx).mcp.iter().any(|s| s.name == cfg.name && s.scope == scope) {
            if let Some(f) = &mut self.form {
                f.problem = Some(format!("There already is a server named {} in {}.", cfg.name, scope_label(scope)));
            }
            cx.notify();
            return;
        }
        self.busy = true;
        let fut = self.store.read(cx).core().mcp_save(scope, cfg);
        store::call_or(
            &self.store,
            cx,
            "Saving the MCP server",
            fut,
            move |this: &mut Self, info, cx| {
                if let Some((old_name, old_scope)) = old {
                    if old_name != info.name || old_scope != scope {
                        let fut = this.store.read(cx).core().mcp_remove(old_name, Some(old_scope));
                        store::fire(&this.store, cx, "Removing the old definition", fut);
                    }
                }
                this.form = None;
                this.follow = Some(info.name.clone());
                this.refetch(cx);
            },
            |this: &mut Self, _, cx| this.done(cx),
        );
        window.focus(&self.focus, cx);
        cx.notify();
    }

    // ---- rendering -----------------------------------------------------------------------------

    fn render_list(&self, rows: &[McpServerInfo], window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let focused = self.focus.is_focused(window);
        let mut list = v_flex().id("mcp-rows").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.scroll).pb_2();
        let mut group = None;
        for (i, s) in rows.iter().enumerate() {
            let g = match (s.state, s.scope) {
                (McpState::Pending, _) => "WAITING FOR APPROVAL",
                (_, McpScope::Project) => "THIS PROJECT",
                (_, McpScope::Global) => "ALL PROJECTS",
            };
            if group != Some(g) {
                group = Some(g);
                let n = rows.iter().filter(|r| match g {
                    "WAITING FOR APPROVAL" => r.state == McpState::Pending,
                    "THIS PROJECT" => r.state != McpState::Pending && r.scope == McpScope::Project,
                    _ => r.state != McpState::Pending && r.scope == McpScope::Global,
                });
                list = list.child(list_group(g, n.count(), cx));
            }
            let trailing = if s.tools.is_empty() { String::new() } else { format!("{} tok", fmt_tokens(s.est_tokens as u64)) };
            let sub = match s.state {
                McpState::Error => s.error.clone().unwrap_or_default().lines().next().unwrap_or_default().to_string(),
                McpState::Pending => format!("asked by an agent · {}", s.transport.summary()),
                _ => {
                    let mut parts = vec![s.state.as_str().to_string()];
                    if !s.tools.is_empty() {
                        parts.push(plural(s.tools.len(), "tool", "tools"));
                    }
                    if s.calls > 0 {
                        parts.push(plural(s.calls as usize, "call", "calls"));
                    }
                    parts.join(" · ")
                }
            };
            let mut row = list_row(("mcp-row", i), Icon::new(X::Plug), state_color(s.state, cx), s.name.clone(), trailing, sub, i == self.selected, focused, cx);
            if s.state != McpState::Pending {
                let name = s.name.clone();
                row = row.child(
                    div().pt_0p5().child(
                        Switch::new(SharedString::from(format!("mcp-on-{}", s.name)))
                            .checked(s.enabled)
                            .tooltip(if s.enabled { "On in this project" } else { "Off in this project" })
                            .on_click(cx.listener(move |this, on: &bool, _, cx| this.set_enabled(name.clone(), *on, cx))),
                    ),
                );
            }
            list = list.child(row.on_click(cx.listener(move |this, _, window, cx| {
                this.selected = i;
                window.focus(&this.focus, cx);
                cx.notify();
            })));
        }
        v_flex()
            .id("mcp-list")
            .key_context("List Connections")
            .track_focus(&self.focus)
            .w(px(360.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.select(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.select(1, cx)))
            .on_action(cx.listener(|this, _: &OpenSelected, w, cx| this.edit(w, cx)))
            .on_action(cx.listener(|this, _: &ItemNew, w, cx| this.open_form(None, w, cx)))
            .on_action(cx.listener(|this, _: &EditItem, w, cx| this.edit(w, cx)))
            .on_action(cx.listener(|this, _: &ItemActivate, _, cx| this.approve(cx)))
            .on_action(cx.listener(|this, _: &ItemDisable, _, cx| this.toggle(cx)))
            .on_action(cx.listener(|this, _: &ItemRestart, _, cx| this.reconnect(cx)))
            .on_action(cx.listener(|this, _: &ItemRemove, w, cx| this.remove(w, cx)))
            .child(list)
            .child(
                h_flex().p_2().border_t_1().border_color(theme.border).child(
                    Button::new("mcp-new")
                        .small()
                        .ghost()
                        .icon(X::SquarePlus)
                        .label("Add server")
                        .on_click(cx.listener(|this, _, w, cx| this.open_form(None, w, cx))),
                ),
            )
    }

    fn render_secrets(&self, s: &McpServerInfo, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let mut rows = v_flex().gap_2();
        for sec in &s.secrets {
            let mut row = h_flex()
                .gap_2()
                .child(div().w(px(180.)).flex_none().text_sm().font_family(theme.mono_font_family.clone()).truncate().child(sec.name.clone()))
                .child(if sec.set { pill("set", theme.success, cx) } else { pill("not set", warn_text(cx), cx) });
            if let Some(input) = self.secret_inputs.get(&sec.name) {
                let (n1, n2) = (sec.name.clone(), sec.name.clone());
                row = row
                    .child(div().flex_1().min_w_0().child(Input::new(input).small().mask_toggle()))
                    .child(
                        Button::new(SharedString::from(format!("mcp-secret-set-{}", sec.name)))
                            .small()
                            .outline()
                            .icon(X::KeyRound)
                            .label(if sec.set { "Replace" } else { "Set" })
                            .on_click(cx.listener(move |this, _, w, cx| this.set_secret(n1.clone(), w, cx))),
                    );
                if sec.set {
                    row = row.child(
                        Button::new(SharedString::from(format!("mcp-secret-del-{}", sec.name)))
                            .small()
                            .ghost()
                            .icon(X::Trash)
                            .tooltip("Delete from the keychain")
                            .on_click(cx.listener(move |this, _, w, cx| this.delete_secret(n2.clone(), w, cx))),
                    );
                }
            }
            rows = rows.child(row);
        }
        detail_section("SECRETS", Some("stored in the Windows Credential Manager as driver/mcp/<name>; shared by every server that names them; never shown again".into()), cx)
            .child(detail_box(cx).child(rows))
    }

    fn render_server(&self, s: &McpServerInfo, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let color = state_color(s.state, cx);
        let pending = s.state == McpState::Pending;

        let mut pills = h_flex().gap_1p5().child(pill(s.state.as_str(), color, cx)).child(pill(scope_label(s.scope), theme.blue, cx));
        if s.tools_cached {
            pills = pills.child(pill("tools from cache", muted, cx));
        }
        let header = h_flex()
            .gap_3()
            .items_start()
            .child(div().pt_0p5().child(Icon::new(X::Plug).text_color(color)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(h_flex().gap_3().child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(s.name.clone())).child(pills))
                    .when(!s.description.is_empty(), |d| d.child(div().text_sm().text_color(muted).child(s.description.clone())))
                    .child(div().text_xs().text_color(muted).child(format!(
                        "{}{}",
                        match &s.transport {
                            McpTransport::Stdio { .. } => "stdio",
                            McpTransport::Http { .. } => "Streamable HTTP",
                        },
                        s.pid.map(|pid| format!(" · pid {pid}")).unwrap_or_default()
                    ))),
            );

        let mut bar = h_flex().gap_2().flex_wrap().items_center();
        if pending {
            bar = bar.child(
                Button::new("mcp-approve")
                    .small()
                    .primary()
                    .icon(IconName::Check)
                    .label("Approve and connect")
                    .loading(self.busy)
                    .tooltip("Approves exactly the definition shown below")
                    .on_click(cx.listener(|this, _, _, cx| this.approve(cx))),
            );
        } else {
            let name = s.name.clone();
            bar = bar.child(
                Switch::new("mcp-enabled")
                    .checked(s.enabled)
                    .label(if s.scope == McpScope::Global { "On in this project" } else { "On" })
                    .on_click(cx.listener(move |this, on: &bool, _, cx| this.set_enabled(name.clone(), *on, cx))),
            );
            if s.enabled {
                bar = bar.child(
                    Button::new("mcp-reconnect")
                        .small()
                        .outline()
                        .icon(X::RotateCcw)
                        .label("Reconnect")
                        .loading(self.busy && s.state == McpState::Connecting)
                        .on_click(cx.listener(|this, _, _, cx| this.reconnect(cx))),
                );
            }
        }
        bar = bar
            .child(Button::new("mcp-edit").small().ghost().icon(X::Pencil).label("Edit").on_click(cx.listener(|this, _, w, cx| this.edit(w, cx))))
            .child(Button::new("mcp-remove").small().ghost().icon(X::Trash).label(if pending { "Reject" } else { "Remove" }).on_click(cx.listener(|this, _, w, cx| this.remove(w, cx))));

        let mut body = v_flex().gap_5().child(header).child(bar);

        if pending {
            let who = s.requested_by.as_ref().map(|id| format!("session {}", id.0)).unwrap_or_else(|| "an agent".into());
            let what = match &s.transport {
                McpTransport::Stdio { .. } => "Approving starts the command below as you, outside any sandbox, when an agent first calls one of its tools.",
                McpTransport::Http { .. } => "Approving lets agents call this server's tools over HTTP, with the headers below on every request.",
            };
            body = body.child(
                tinted_box(warn_text(cx), cx)
                    .child(section_label("WAITING FOR YOUR APPROVAL", cx))
                    .child(div().text_sm().whitespace_normal().child(format!("Added by {who}. {what} Nothing runs until you approve.")))
                    .child(fact("Fingerprint", s.fingerprint.clone(), cx)),
            );
        }

        if let Some(e) = &s.error {
            let mut b = tinted_box(theme.danger, cx).child(section_label("CONNECTING FAILED", cx)).child(div().text_sm().whitespace_normal().child(e.clone()));
            if let Some(tail) = s.stderr_tail.as_ref().filter(|t| !t.trim().is_empty()) {
                b = b.child(code_block(tail.clone(), cx));
            }
            body = body.child(b);
        }

        // What it costs.
        let in_sessions = if pending {
            "nothing until approved".to_string()
        } else if !s.enabled {
            "nothing (off)".to_string()
        } else if s.tools.is_empty() {
            "unknown until the first connection".to_string()
        } else {
            format!("~{} tokens of tool definitions, only when an agent describes them", fmt_tokens(s.est_tokens as u64))
        };
        body = body.child(
            detail_section("COST", None, cx).child(
                detail_box(cx)
                    .child(fact("Tools", if s.tools.is_empty() { "-".to_string() } else { plural(s.tools.len(), "tool", "tools") }, cx))
                    .child(fact("Per session", in_sessions, cx))
                    .child(fact("Calls here", s.calls.to_string(), cx))
                    .child(fact("Results", format!("~{} tokens returned into contexts", fmt_tokens(s.result_tokens)), cx)),
            ),
        );

        // The definition.
        let mut def = detail_box(cx);
        match &s.transport {
            McpTransport::Stdio { command, args, env, cwd } => {
                let line = std::iter::once(command.clone()).chain(args.iter().cloned()).collect::<Vec<_>>().join(" ");
                def = def.child(fact("Runs", line, cx)).child(fact("Working dir", cwd.clone().unwrap_or_else(|| "(project root)".into()), cx));
                for (k, v) in env {
                    def = def.child(fact("Env", format!("{k}={v}"), cx));
                }
            }
            McpTransport::Http { url, headers } => {
                def = def.child(fact("URL", url.clone(), cx));
                for (k, v) in headers {
                    def = def.child(fact("Header", format!("{k}: {v}"), cx));
                }
            }
        }
        if let Some(log) = &s.log {
            def = def.child(fact("Log", log.clone(), cx));
        }
        body = body.child(detail_section("DEFINITION", Some("placeholders only; secret values never appear here".into()), cx).child(def));

        if !s.secrets.is_empty() {
            body = body.child(self.render_secrets(s, cx));
        }

        if !s.tools.is_empty() {
            let mut tools = detail_box(cx);
            for t in &s.tools {
                tools = tools.child(
                    v_flex()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().min_w_0().text_sm().font_family(theme.mono_font_family.clone()).truncate().child(t.name.clone()))
                                .when(t.read_only, |d| d.child(pill("read-only", muted, cx)))
                                .child(div().text_xs().text_color(muted).child(format!("{} tok", fmt_tokens(t.est_tokens as u64)))),
                        )
                        .when(!t.summary.is_empty(), |d| d.child(div().text_xs().text_color(muted).child(t.summary.clone()))),
                );
            }
            let note = if s.tools_cached { "from the last connection" } else { "offered to agents through the gateway" };
            body = body.child(detail_section("TOOLS", Some(note.into()), cx).child(tools));
        }
        body
    }

    fn render_form(&self, f: &Form, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let title = match &f.editing {
            Some((n, _)) => format!("Edit {n}"),
            None => "Add an MCP server".to_string(),
        };
        let scope = RadioGroup::horizontal("mcp-form-scope")
            .child(Radio::new("mcp-form-project").label("This project"))
            .child(Radio::new("mcp-form-global").label("All projects"))
            .selected_index(Some(if f.scope == McpScope::Project { 0 } else { 1 }))
            .on_change(cx.listener(|this, ix: &usize, _, cx| {
                if let Some(f) = &mut this.form {
                    f.scope = if *ix == 0 { McpScope::Project } else { McpScope::Global };
                    cx.notify();
                }
            }));
        let transport = RadioGroup::horizontal("mcp-form-transport")
            .child(Radio::new("mcp-form-stdio").label("Command (stdio)"))
            .child(Radio::new("mcp-form-http").label("URL (Streamable HTTP)"))
            .selected_index(Some(if f.http { 1 } else { 0 }))
            .on_change(cx.listener(|this, ix: &usize, _, cx| {
                if let Some(f) = &mut this.form {
                    f.http = *ix == 1;
                    cx.notify();
                }
            }));
        let values = Self::form_values(f, cx);
        let detected = match build_config(&values, true) {
            Ok(c) => mcp_secret_names(&c.transport),
            Err(_) => {
                let pairs = if f.http { parse_pairs(&values.headers, ':', "") } else { parse_pairs(&values.env, '=', "") };
                let probe = McpTransport::Http { url: String::new(), headers: pairs.unwrap_or_default() };
                mcp_secret_names(&probe)
            }
        };

        let mut form = v_flex()
            .gap_4()
            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(title))
            .child(form_field("Name", Some("tools appear as mcp.<name>.<tool>"), cx).child(Input::new(&f.name)))
            .child(form_field("Description", None, cx).child(Input::new(&f.description)))
            .child(form_field("Scope", None, cx).child(scope))
            .child(form_field("Transport", None, cx).child(transport));
        if f.http {
            form = form
                .child(form_field("URL", None, cx).child(Input::new(&f.url)))
                .child(form_field("Headers", Some("one per line, Name: value"), cx).child(Textarea::new(&f.headers).h(px(80.))))
                .child(div().text_xs().text_color(muted).whitespace_normal().child("OAuth sign-in is not supported yet: use a server that takes a token in a header."));
        } else {
            form = form
                .child(form_field("Command", None, cx).child(Input::new(&f.command)))
                .child(form_field("Arguments", Some("one per line"), cx).child(Textarea::new(&f.args).h(px(80.))))
                .child(form_field("Environment", Some("one per line, KEY=value"), cx).child(Textarea::new(&f.env).h(px(80.))))
                .child(form_field("Working dir", None, cx).child(Input::new(&f.cwd)));
        }
        form = form.child(div().text_xs().text_color(muted).whitespace_normal().child(
            "Write secrets as ${secret:NAME} in environment or header values; set their values after saving. The definition and the agent only ever hold the name.",
        ));
        if !detected.is_empty() {
            form = form.child(fact("Secrets", detected.join(", "), cx));
        }
        if let Some(p) = &f.problem {
            form = form.child(div().text_sm().text_color(theme.danger).whitespace_normal().child(p.clone()));
        }
        // Saving is the user's own definition, so a pending request saved here is approved.
        let approves = f.editing.as_ref().is_some_and(|(n, sc)| self.store.read(cx).mcp.iter().any(|s| s.name == *n && s.scope == *sc && s.state == McpState::Pending));
        form.child(
            h_flex()
                .gap_2()
                .child(
                    Button::new("mcp-form-save")
                        .small()
                        .primary()
                        .icon(IconName::Check)
                        .label(if approves { "Save and approve" } else { "Save" })
                        .loading(self.busy)
                        .on_click(cx.listener(|this, _, w, cx| this.save_form(w, cx))),
                )
                .child(Button::new("mcp-form-cancel").small().outline().label("Cancel").on_click(cx.listener(|this, _, w, cx| this.cancel_form(w, cx)))),
        )
    }
}

impl Render for ConnectionsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_secret_inputs(window, cx);
        let rows = self.rows(cx);
        if !rows.is_empty() && self.selected >= rows.len() {
            self.selected = rows.len() - 1;
        }
        let n_on = rows.iter().filter(|s| s.enabled && s.state != McpState::Pending).count();
        let n_attention = rows.iter().filter(|s| matches!(s.state, McpState::Pending | McpState::Error)).count();
        let cost: u64 = rows.iter().map(session_cost).sum();
        let subtitle = if rows.is_empty() {
            "none".to_string()
        } else {
            let mut s = format!("{n_on} on · ~{} tokens of tool definitions available", fmt_tokens(cost));
            if n_attention > 0 {
                s.push_str(&format!(" · {n_attention} need you"));
            }
            s
        };
        let header = page_header("Connections", Some(subtitle.into()), cx)
            .child(key_hint("n", "new", cx))
            .child(key_hint("e", "edit", cx))
            .child(key_hint("a", "approve", cx))
            .child(key_hint("d", "on/off", cx))
            .child(key_hint("r", "reconnect", cx))
            .child(key_hint("delete", "remove", cx));

        let detail = match &self.form {
            Some(f) => Some(self.render_form(f, cx)),
            None => rows.get(self.selected).map(|s| self.render_server(s, cx)),
        };
        let body = if rows.is_empty() && detail.is_none() {
            v_flex()
                .size_full()
                .items_center()
                .gap_3()
                .child(empty_state(
                    X::Plug,
                    "No MCP servers",
                    "Connect an external MCP server (a command or a URL) and its tools reach every agent through the gateway, with their context cost shown here. Agents can ask for one too; you approve it here or in the inbox.",
                    cx,
                ))
                .child(Button::new("mcp-empty-new").small().primary().icon(X::SquarePlus).label("Add server").on_click(cx.listener(|this, _, w, cx| this.open_form(None, w, cx))))
                // There is no list to hold the keyboard: this keeps `n` working on an empty page.
                .child(
                    div()
                        .id("mcp-empty-keys")
                        .key_context("List Connections")
                        .track_focus(&self.focus)
                        .on_action(cx.listener(|this, _: &ItemNew, w, cx| this.open_form(None, w, cx))),
                )
                .into_any_element()
        } else {
            let list = self.render_list(&rows, window, cx);
            h_flex()
                .size_full()
                .child(list)
                .child(
                    div()
                        .id("mcp-detail")
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_y_scroll()
                        .child(div().max_w(px(900.)).px_6().py_5().children(detail)),
                )
                .into_any_element()
        };
        v_flex().id("connections").size_full().child(header).child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui_kit exports its own `test` attribute.
    use super::{build_config, pairs_text, parse_pairs, FormValues};
    use crate::core::{mcp_secret_names, McpTransport};

    fn values(http: bool) -> FormValues {
        FormValues {
            name: " github ".into(),
            description: "Issues".into(),
            http,
            command: "npx".into(),
            args: "-y\n\n  some-server  \n".into(),
            env: "# token\nTOKEN=${secret:GH_TOKEN}\nMODE = fast".into(),
            cwd: String::new(),
            url: "https://example.com/mcp".into(),
            headers: "Authorization: Bearer ${secret:GH_TOKEN}".into(),
        }
    }

    #[test]
    fn the_form_builds_a_stdio_definition() {
        let c = build_config(&values(false), true).unwrap();
        assert_eq!(c.name, "github");
        match &c.transport {
            McpTransport::Stdio { command, args, env, cwd } => {
                assert_eq!(command, "npx");
                assert_eq!(args, &vec!["-y".to_string(), "some-server".to_string()]);
                assert_eq!(env.get("MODE").map(String::as_str), Some("fast"));
                assert!(cwd.is_none());
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(mcp_secret_names(&c.transport), vec!["GH_TOKEN".to_string()]);
    }

    #[test]
    fn the_form_builds_an_http_definition_and_round_trips_headers() {
        let c = build_config(&values(true), false).unwrap();
        assert!(!c.enabled);
        let McpTransport::Http { headers, .. } = &c.transport else { panic!() };
        assert_eq!(parse_pairs(&pairs_text(headers, ": "), ':', "h").unwrap(), *headers);
    }

    #[test]
    fn the_form_refuses_bad_input() {
        let mut v = values(false);
        v.name = "GitHub".into();
        assert!(build_config(&v, true).is_err());
        let mut v = values(false);
        v.args = "--token=${secret:X}".into();
        assert!(build_config(&v, true).unwrap_err().contains("environment"));
        let mut v = values(true);
        v.url = "ftp://x".into();
        assert!(build_config(&v, true).is_err());
        let mut v = values(false);
        v.env = "no separator".into();
        assert!(build_config(&v, true).unwrap_err().contains("line 1"));
    }
}
