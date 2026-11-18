//! `PanelHost`: the web panels of the app window. Tabs in a dock beside or below the main view,
//! pop-out windows, the MCP Apps bridge (host side) and the panel log.
//!
//! A native web view covers everything GPUI draws in its area, so the docked web view is hidden
//! whenever GPUI shows something that can overlap it (a dialog or a sheet: the command palette,
//! confirmations) and a placeholder stands in until it is gone. Toasts move left of a right-hand
//! dock. Popovers and menus of the main view that reach into the dock are not handled (see
//! SPIKE.md, "Web panels").
//!
//! Re-entrancy: building, reparenting, focusing and dropping a web view send window messages that
//! can reach GPUI's window procedure, so those only happen in spawned task bodies, never inside an
//! entity or window update. Placing and showing only touch the web view's own child window and
//! run during prepaint.
//!
//! The bridge: every call a panel makes goes to its own plugin (`panel_*` calls carry the tab's
//! plugin, never anything the page says), `ui/message` becomes a draft, links need a click.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::Write as _;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use futures::channel::{mpsc, oneshot};
use futures::{FutureExt as _, StreamExt as _};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, Theme, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    spinner::Spinner,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::bridge::{self, Bridge, FromView, HostContext, Phase, code};
use super::{
    AppChord, Ipc, Pages, PanelWeb, PhysRect, ThemeInput, WebEvent, WebSpec, csp, hex, hwnd_of, new_token, parse_ipc, rgb8,
    set_focus_hwnd, slug, theme_variables,
};
use crate::Opts;
use crate::actions::{ClosePanel, FocusPanel, ReloadPanel};
use crate::assets::X;
use crate::core::{CoreError, CoreResult, NoticeLevel, PanelContent, PanelToolResult, PluginState, SessionId};
use crate::store::{Store, StoreEvent};

/// Answers a pending panel request (`true`: approved).
type Reply = Rc<dyn Fn(bool, &mut App)>;

/// Lines kept per panel for the log strip (the file gets everything).
const LOG_CAP: usize = 200;
/// `ui/message` longer than this is refused (it would only be a draft, but a huge one).
const MAX_MESSAGE_CHARS: usize = 20_000;
/// Message bodies in the log are cut to this many characters.
const LOG_DATA_CHARS: usize = 600;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DockSide {
    #[default]
    Right,
    Bottom,
}

#[derive(Clone, Debug, PartialEq)]
enum Status {
    Loading,
    Ready,
    Failed(String),
}

#[derive(Clone, Copy)]
struct Popout {
    window: AnyWindowHandle,
    hwnd: isize,
}

type Sink = Rc<RefCell<Option<File>>>;

/// What the workspace has to act on.
pub enum HostEvent {
    /// An app shortcut pressed while a panel had the keyboard (the keyboard is back already).
    Chord(AppChord),
    /// ctrl-shift-j in a panel: the keyboard went back to the app.
    FocusReturned,
}

struct Tab {
    id: u64,
    plugin: String,
    panel: String,
    title: SharedString,
    uri: String,
    status: Status,
    web: Option<Rc<PanelWeb>>,
    web_theme: Option<(bool, (u8, u8, u8))>,
    pages: Arc<Mutex<Pages>>,
    html: String,
    bridge: Bridge,
    /// Bumped on every page load: answers for an older page are dropped.
    generation: u64,
    /// Bumped on every fetch: a slower older fetch never wins.
    load_seq: u64,
    locale: Option<String>,
    time_zone: Option<String>,
    last_result: Option<PanelToolResult>,
    log: VecDeque<SharedString>,
    sink: Sink,
    popout: Option<Popout>,
    want_popout: bool,
    /// Logical size of the area the web view fills.
    size: Rc<Cell<(f32, f32)>>,
    closing: bool,
    teardown_done: Option<oneshot::Sender<()>>,
    events: Option<Task<()>>,
    browser_pid: u32,
    /// Times the panel was put back after navigating its own frame away (since the last load).
    nav_restores: u32,
}

impl Tab {
    fn label(&self) -> String {
        format!("{}/{}", self.plugin, self.panel)
    }

    fn log(&mut self, kind: &str, text: impl Into<String>, data: Value) {
        let text = text.into();
        let ms = now_ms();
        if self.log.len() >= LOG_CAP {
            self.log.pop_front();
        }
        self.log.push_back(format!("{} {kind}: {text}", clock(ms)).into());
        if let Some(f) = self.sink.borrow_mut().as_mut() {
            let line = json!({ "t": ms as u64, "panel": self.label(), "kind": kind, "text": text, "data": data });
            let _ = writeln!(f, "{line}");
        }
    }

    /// Host -> view message, through the host page and the proxy.
    fn send(&mut self, msg: Value) {
        let delivered = self.web.as_ref().is_some_and(|w| w.deliver(&msg));
        let what = describe(&msg);
        let text = if delivered { what } else { format!("{what} (no web view)") };
        self.log("out", text, clip(&msg));
    }

    fn queue_result(&mut self, r: &PanelToolResult) {
        if let Some(m) = self.bridge.notify("ui/notifications/tool-input", json!({ "arguments": r.arguments })) {
            self.send(m);
        }
        if let Some(m) = self.bridge.notify("ui/notifications/tool-result", r.result.clone()) {
            self.send(m);
        }
    }

    fn fail(&mut self, why: String) {
        self.log("error", why.clone(), Value::Null);
        self.status = Status::Failed(why);
    }

    /// Gives the proxy the panel's document (again): a fresh frame, a fresh handshake.
    fn deliver_resource(&mut self) {
        self.bridge.reset();
        self.bridge.phase = Phase::AwaitingInit;
        self.generation += 1;
        self.status = Status::Ready;
        let html = self.html.clone();
        self.send(bridge::notification("ui/notifications/sandbox-resource-ready", json!({ "html": html })));
        if let Some(r) = self.last_result.clone() {
            self.queue_result(&r);
        }
    }
}

pub struct PanelHost {
    store: Entity<Store>,
    tabs: Vec<Tab>,
    active: Option<u64>,
    pub dock_open: bool,
    pub side: DockSide,
    /// The session shown (or last shown): drafts from `ui/message` go there, tool calls carry it.
    pub current_session: Option<SessionId>,
    show_log: bool,
    selftest: bool,
    sink: Sink,
    main_window: AnyWindowHandle,
    main_hwnd: Option<isize>,
    /// A web view has the keyboard (a click into the app hands it back).
    pub web_focused: bool,
    data_dir: PathBuf,
    next_id: u64,
    ctx_task: Option<Task<()>>,
    /// Tool results for panels that are not open: (plugin, resource uri or "").
    pending_results: HashMap<(String, String), PanelToolResult>,
    hover_hint: Option<SharedString>,
    default_margin: Pixels,
    shut_down: bool,
    _subs: Vec<Subscription>,
}

impl EventEmitter<HostEvent> for PanelHost {}

impl PanelHost {
    /// Creates no web view: that waits for the first panel (no cost at startup).
    pub fn new(store: Entity<Store>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let opts = cx.global::<Opts>().clone();
        let data_dir = match (&opts.data_dir, opts.mock) {
            (Some(d), _) => d.join("webview2"),
            (None, true) => std::env::temp_dir().join("agentic-driver-shell-mock").join("webview2"),
            (None, false) => dirs::data_local_dir().unwrap_or_else(std::env::temp_dir).join("agentic-driver").join("webview2"),
        };
        let file = opts.panel_log.as_ref().and_then(|p| {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            std::fs::OpenOptions::new().create(true).append(true).open(p).ok()
        });
        let subs = vec![
            cx.observe_global::<Theme>(|this, cx| this.context_changed(cx)),
            cx.subscribe(&store, |this, _, ev: &StoreEvent, cx| match ev {
                StoreEvent::PanelReload { plugin } => this.reload_plugin(plugin, cx),
                StoreEvent::PanelToolResult(r) => this.on_tool_result(r.clone(), cx),
                _ => {}
            }),
            cx.observe(&store, |this, _, cx| this.plugins_changed(cx)),
            cx.on_app_quit(|this, cx| {
                this.shutdown(cx);
                async {}
            }),
        ];
        Self {
            store,
            tabs: Vec::new(),
            active: None,
            dock_open: false,
            side: DockSide::Right,
            current_session: None,
            show_log: false,
            selftest: opts.panel_selftest,
            sink: Rc::new(RefCell::new(file)),
            main_window: window.window_handle(),
            main_hwnd: hwnd_of(window),
            web_focused: false,
            data_dir,
            next_id: 1,
            ctx_task: None,
            pending_results: HashMap::new(),
            hover_hint: None,
            default_margin: cx.theme().notification.margins.right,
            shut_down: false,
            _subs: subs,
        }
    }

    fn tab(&self, id: u64) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == id)
    }

    fn tab_mut(&mut self, id: u64) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.active.and_then(|id| self.tab(id))
    }

    /// Any panel open (docked or popped out).
    pub fn has_tabs(&self) -> bool {
        self.tabs.iter().any(|t| !t.closing)
    }

    // ---- opening and loading -------------------------------------------------------------------

    /// Shows a plugin's panel: the open tab if there is one, else a new tab that loads it.
    pub fn open(&mut self, plugin: &str, panel: &str, cx: &mut Context<Self>) -> Option<u64> {
        if let Some(t) = self.tabs.iter().find(|t| t.plugin == plugin && t.panel == panel && !t.closing) {
            let (id, popout) = (t.id, t.popout);
            self.active = Some(id);
            match popout {
                Some(p) => activate_later(p.window, cx),
                None => self.dock_open = true,
            }
            cx.notify();
            return Some(id);
        }
        let decl = self.store.read(cx).panels().into_iter().find(|(p, d)| p == plugin && d.id == panel).map(|(_, d)| d);
        let Some(decl) = decl else {
            self.store.update(cx, |s, cx| {
                s.notice(NoticeLevel::Warning, format!("There is no panel {plugin}/{panel}: the plugin is not active or does not declare it."), cx)
            });
            return None;
        };
        let id = self.next_id;
        self.next_id += 1;
        let pending = self
            .pending_results
            .remove(&(plugin.to_string(), decl.uri.clone()))
            .or_else(|| self.pending_results.remove(&(plugin.to_string(), String::new())));
        let mut tab = Tab {
            id,
            plugin: plugin.to_string(),
            panel: panel.to_string(),
            title: decl.title.clone().into(),
            uri: decl.uri.clone(),
            status: Status::Loading,
            web: None,
            web_theme: None,
            pages: Arc::new(Mutex::new(Pages::default())),
            html: String::new(),
            bridge: Bridge::default(),
            generation: 0,
            load_seq: 0,
            locale: None,
            time_zone: None,
            last_result: None,
            log: VecDeque::new(),
            sink: self.sink.clone(),
            popout: None,
            want_popout: false,
            size: Rc::new(Cell::new((0., 0.))),
            closing: false,
            teardown_done: None,
            events: None,
            browser_pid: 0,
            nav_restores: 0,
        };
        tab.log("open", format!("{} ({})", decl.title, decl.uri), Value::Null);
        if let Some(r) = pending {
            tab.queue_result(&r);
            tab.last_result = Some(r);
        }
        self.tabs.push(tab);
        self.active = Some(id);
        self.dock_open = true;
        self.load(id, cx);
        cx.notify();
        Some(id)
    }

    /// `--panel`: open once the plugin is active (the project and plugin list load first).
    pub fn open_when_ready(&mut self, plugin: String, panel: String, popout: bool, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            for _ in 0..50 {
                let ready = this
                    .read_with(cx, |this, cx| this.store.read(cx).panels().iter().any(|(p, d)| *p == plugin && d.id == panel))
                    .unwrap_or(false);
                if ready {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(200)).await;
            }
            let _ = this.update(cx, |this, cx| {
                if let Some(id) = this.open(&plugin, &panel, cx) {
                    if popout {
                        this.pop_out(Some(id), cx);
                    }
                }
            });
        })
        .detach();
    }

    fn load(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.tab_mut(id) else { return };
        tab.load_seq += 1;
        tab.nav_restores = 0;
        tab.status = Status::Loading;
        let (seq, plugin, uri) = (tab.load_seq, tab.plugin.clone(), tab.uri.clone());
        let fetch = self.store.read(cx).core().panel_fetch(plugin, uri);
        cx.spawn(async move |this, cx| {
            let res = fetch.await;
            let Ok(Some((spec, rx))) = this.update(cx, |this, cx| this.prepare(id, seq, res, cx)) else { return };
            let built = PanelWeb::build(spec);
            // A web view nobody wants any more is dropped here, outside any update.
            let leftover = this.update(cx, |this, cx| this.attach(id, seq, built, rx, cx));
            drop(leftover);
        })
        .detach();
        cx.notify();
    }

    /// Takes the fetched resource: the page set for the `drv` protocol, then either a reload of
    /// the existing web view or the spec for a new one.
    fn prepare(
        &mut self,
        id: u64,
        seq: u64,
        res: anyhow::Result<PanelContent>,
        cx: &mut Context<Self>,
    ) -> Option<(WebSpec, mpsc::UnboundedReceiver<WebEvent>)> {
        let dark = cx.theme().mode.is_dark();
        let bg = cx.theme().background;
        let main_hwnd = self.main_hwnd;
        let data_dir = self.data_dir.clone();
        let tab = self.tabs.iter_mut().find(|t| t.id == id)?;
        if tab.load_seq != seq || tab.closing {
            return None;
        }
        cx.notify();
        let content = match res {
            Ok(c) => c,
            Err(e) => {
                tab.fail(format!("Could not load the panel: {e:#}"));
                return None;
            }
        };
        if content.plugin != tab.plugin {
            tab.fail(format!("The core answered for plugin {}, not {}.", content.plugin, tab.plugin));
            return None;
        }
        if !content.mime_type.to_ascii_lowercase().starts_with("text/html") {
            tab.fail(format!("{} is {}, not an HTML view.", tab.uri, content.mime_type));
            return None;
        }
        let pol = csp::policy(&content.csp);
        for (src, why) in &pol.dropped {
            tab.log("csp-drop", format!("{src}: {why}"), Value::Null);
        }
        let frame_sources: Vec<String> =
            content.csp.frame_domains.iter().filter(|d| csp::reject_reason(d).is_none()).map(|d| d.trim().to_string()).collect();
        let proxy_csp = csp::merged(&pol.header, &content.csp_header);
        tab.log("csp", proxy_csp.clone(), json!({ "connect": csp::directive(&pol.header, "connect-src") }));
        *tab.pages.lock() = Pages { token: new_token(), slug: slug(&tab.plugin), proxy_csp, bg: hex(bg), frame_sources };
        tab.html = content.html;
        tab.bridge.reset();
        tab.generation += 1;
        if let Some(web) = &tab.web {
            let theme = (dark, rgb8(bg));
            if tab.web_theme != Some(theme) {
                web.set_theme(theme.0, theme.1);
                tab.web_theme = Some(theme);
            }
            web.reload();
            tab.log("load", "reloading the web view", Value::Null);
            return None;
        }
        let Some(parent) = tab.popout.map(|p| p.hwnd).or(main_hwnd) else {
            tab.fail("This window has no native handle to host a web view.".into());
            return None;
        };
        let (tx, rx) = mpsc::unbounded();
        tab.web_theme = Some((dark, rgb8(bg)));
        tab.log("load", "creating the web view", json!({ "data_dir": data_dir.display().to_string() }));
        Some((
            WebSpec {
                parent,
                data_dir,
                pages: tab.pages.clone(),
                events: tx,
                dark,
                bg: rgb8(bg),
                bounds: PhysRect { x: 0, y: 0, w: 1, h: 1 },
                visible: false,
            },
            rx,
        ))
    }

    fn attach(
        &mut self,
        id: u64,
        seq: u64,
        built: anyhow::Result<PanelWeb>,
        rx: mpsc::UnboundedReceiver<WebEvent>,
        cx: &mut Context<Self>,
    ) -> Option<PanelWeb> {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) else { return built.ok() };
        if tab.load_seq != seq || tab.closing || tab.web.is_some() {
            return built.ok();
        }
        cx.notify();
        let web = match built {
            Ok(w) => w,
            Err(e) => {
                tab.fail(format!("Could not create the web view: {e:#}"));
                return None;
            }
        };
        tab.browser_pid = web.browser_pid;
        tab.log("web", format!("WebView2 ready, browser process {}", web.browser_pid), json!({ "browser_pid": web.browser_pid }));
        tab.web = Some(Rc::new(web));
        tab.events = Some(cx.spawn(async move |this, cx| {
            let mut rx = rx;
            while let Some(ev) = rx.next().await {
                if let WebEvent::Key(_) = ev {
                    // The app acts on the shortcut; it needs the keyboard back first.
                    if let Ok(Some(hwnd)) = this.read_with(cx, |this, _| this.main_hwnd) {
                        set_focus_hwnd(hwnd);
                    }
                }
                if this.update(cx, |this, cx| this.on_web_event(id, ev, cx)).is_err() {
                    break;
                }
            }
        }));
        if tab.want_popout {
            tab.want_popout = false;
            self.pop_out(Some(id), cx);
        }
        None
    }

    // ---- the bridge -----------------------------------------------------------------------------

    fn on_web_event(&mut self, id: u64, ev: WebEvent, cx: &mut Context<Self>) {
        match ev {
            WebEvent::Ipc { source, body } => {
                let Some(tab) = self.tab_mut(id) else { return };
                let token = tab.pages.lock().token.clone();
                match parse_ipc(&source, &body, &token) {
                    Ok(Ipc::Rpc(msg)) => self.on_rpc(id, msg, cx),
                    Ok(Ipc::Hello { locale, time_zone, webgpu }) => {
                        tab.log("hello", format!("locale {locale:?}, time zone {time_zone:?}, WebGPU {webgpu}"), json!({ "webgpu": webgpu }));
                        tab.locale = locale;
                        tab.time_zone = time_zone;
                    }
                    Ok(Ipc::Rejected { origin, from_proxy_window, data }) => tab.log(
                        "rejected",
                        format!("message to the host page from {origin} (proxy window: {from_proxy_window})"),
                        json!({ "origin": origin, "fromProxyWindow": from_proxy_window, "data": clip_str(&data) }),
                    ),
                    Ok(Ipc::ProxyLoad) => tab.log("proxy-load", "proxy page loaded", Value::Null),
                    Err(why) => tab.log("rejected", format!("IPC {why}"), json!({ "source": source })),
                }
            }
            WebEvent::Key(AppChord::FocusPanel) => {
                self.web_focused = false;
                cx.emit(HostEvent::FocusReturned);
            }
            WebEvent::Key(chord) => {
                self.web_focused = false;
                cx.emit(HostEvent::Chord(chord));
            }
            WebEvent::Blocked { what, url } => {
                if let Some(tab) = self.tab_mut(id) {
                    tab.log("blocked", format!("{what}: {url}"), json!({ "what": what, "url": url }));
                }
            }
            WebEvent::ProcessFailed(kind) => {
                let Some(tab) = self.tab_mut(id) else { return };
                tab.fail(format!("The web view's process failed (kind {kind}). Reload to try again."));
                tab.events = None;
                if let Some(web) = tab.web.take() {
                    web.show(false);
                    cx.spawn(async move |_, _| drop(web)).detach();
                }
                cx.notify();
            }
            WebEvent::Focus(f) => {
                self.web_focused = f;
                cx.notify();
            }
        }
    }

    fn on_rpc(&mut self, id: u64, msg: Value, cx: &mut Context<Self>) {
        let ctx = self.host_context(id, cx);
        let session = self.current_session.clone();
        let core = self.store.read(cx).core();
        let Some(tab) = self.tab_mut(id) else { return };
        tab.log("in", describe(&msg), clip(&msg));
        let ready = tab.bridge.sent_context.is_some() && tab.bridge.phase != Phase::TearingDown;
        let generation = tab.generation;
        match bridge::classify(&msg) {
            FromView::ProxyReady => {
                tab.deliver_resource();
                cx.notify();
            }
            // The panel navigated its own frame. The navigation itself was refused (native
            // handler and CSP), but the frame now shows an error page: put the panel back, a
            // few times at most so a panel that always does this cannot spin.
            FromView::PanelNavigated => {
                tab.nav_restores += 1;
                if tab.nav_restores > 3 {
                    tab.fail("the panel keeps navigating away from its own page; reload it to try again".into());
                } else {
                    tab.log("blocked", "the panel navigated its own frame away; restoring it", Value::Null);
                    tab.deliver_resource();
                }
                cx.notify();
            }
            FromView::Initialize { id: rid, protocol_version, app_name } => {
                if !matches!(tab.bridge.phase, Phase::AwaitingInit | Phase::Initialized) {
                    tab.send(bridge::error(&rid, code::DENIED, "the view is not loaded"));
                    return;
                }
                tab.log("initialize", format!("{} asks for protocol {}", app_name.as_deref().unwrap_or("?"), protocol_version.as_deref().unwrap_or("?")), Value::Null);
                tab.send(bridge::response(&rid, bridge::initialize_result(&ctx)));
                tab.bridge.sent_context = Some(ctx);
            }
            FromView::Initialized => {
                for m in tab.bridge.initialized() {
                    tab.send(m);
                }
            }
            FromView::CallTool { id: rid, name, arguments } => {
                if !ready {
                    tab.send(bridge::error(&rid, code::DENIED, "the view has not initialized"));
                    return;
                }
                let fut = core.panel_call_tool(tab.plugin.clone(), name.clone(), arguments, session);
                self.answer_later(id, generation, rid, format!("tools/call {name}"), fut, cx);
            }
            FromView::ReadResource { id: rid, uri } => {
                if !ready {
                    tab.send(bridge::error(&rid, code::DENIED, "the view has not initialized"));
                    return;
                }
                let fut = core.panel_read_resource(tab.plugin.clone(), uri.clone());
                self.answer_later(id, generation, rid, format!("resources/read {uri}"), fut, cx);
            }
            FromView::Message { id: rid, text } => {
                if !ready {
                    tab.send(bridge::error(&rid, code::DENIED, "the view has not initialized"));
                    return;
                }
                if text.trim().is_empty() || text.chars().count() > MAX_MESSAGE_CHARS {
                    tab.send(bridge::error(&rid, code::INVALID_PARAMS, format!("a message needs 1 to {MAX_MESSAGE_CHARS} characters of text")));
                    return;
                }
                let fut = core.panel_message(tab.plugin.clone(), Some(tab.panel.clone()), session, text).map(|r| r.map(|()| json!({}))).boxed();
                self.answer_later(id, generation, rid, "ui/message (draft)".into(), fut, cx);
            }
            FromView::OpenLink { id: rid, url } => match bridge::checked_link(&url) {
                Err(why) => {
                    tab.log("open-link", format!("refused {url}: {why}"), Value::Null);
                    tab.send(bridge::error(&rid, code::DENIED, why));
                }
                Ok(url) => self.confirm_link(id, rid, url, cx),
            },
            FromView::RequestDisplayMode { id: rid, mode } => {
                tab.log("display-mode", format!("asked for {mode}; only inline"), Value::Null);
                tab.send(bridge::response(&rid, json!({ "mode": "inline" })));
            }
            FromView::Ping { id: rid } => tab.send(bridge::response(&rid, json!({}))),
            FromView::SizeChanged { width, height } => {
                tab.bridge.last_size = Some((width, height));
                tab.log("size", format!("view wants {width:?} x {height:?}"), Value::Null);
            }
            FromView::Log { level, logger, data } => {
                let kind = if data.get("check").is_some() {
                    "check"
                } else if data.get("done").is_some() {
                    "done"
                } else {
                    "view-log"
                };
                let text = match (data.get("check").and_then(|c| c.as_str()), data.get("ok").and_then(|o| o.as_bool())) {
                    (Some(check), Some(ok)) => {
                        let detail = data.get("detail").and_then(|d| d.as_str()).unwrap_or("");
                        format!("{} {check} - {detail}", if ok { "PASS" } else { "FAIL" })
                    }
                    _ => format!("[{level}] {}: {}", logger.as_deref().unwrap_or("view"), clip_str(&data.to_string())),
                };
                tab.log(kind, text, data);
            }
            FromView::Response { id: rid, ok } => {
                if tab.bridge.is_teardown_answer(&rid) {
                    tab.log("teardown", format!("view answered ({})", if ok { "ok" } else { "error" }), Value::Null);
                    if let Some(tx) = tab.teardown_done.take() {
                        let _ = tx.send(());
                    }
                }
            }
            FromView::UnknownRequest { id: rid, method } => tab.send(bridge::error(&rid, code::METHOD_NOT_FOUND, format!("{method} is not supported"))),
            FromView::UnknownNotification { method } => tab.log("ignored", format!("notification {method}"), Value::Null),
            FromView::Invalid { id: Some(rid), reason } => tab.send(bridge::error(&rid, code::INVALID_PARAMS, reason)),
            FromView::Invalid { id: None, reason } => tab.log("invalid", reason, Value::Null),
        }
    }

    /// Sends the core's answer when it arrives, unless the page was replaced meanwhile.
    fn answer_later(&mut self, id: u64, generation: u64, rid: Value, what: String, fut: CoreResult<Value>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let res = fut.await;
            let _ = this.update(cx, |this, _| {
                let Some(tab) = this.tab_mut(id) else { return };
                if tab.generation != generation || tab.bridge.phase == Phase::TearingDown {
                    tab.log("dropped", format!("{what}: the answer is for a page that is gone"), Value::Null);
                    return;
                }
                let msg = match res {
                    Ok(v) => bridge::response(&rid, v),
                    Err(e) => {
                        let core = e.downcast_ref::<CoreError>();
                        let code = bridge::view_error_code(core.map(|c| c.code));
                        // Policy refusals say why; anything else stays inside the app.
                        let text = match core {
                            Some(c) if code == code::DENIED || code == code::INVALID_PARAMS => c.message.clone(),
                            _ => "the request failed".to_string(),
                        };
                        tab.log("refused", format!("{what}: {e:#}"), json!({ "core_code": core.map(|c| c.code), "view_code": code }));
                        bridge::error(&rid, code, text)
                    }
                };
                tab.send(msg);
            });
        })
        .detach();
    }

    /// `ui/open-link`: the user confirms in the window that shows the panel.
    fn confirm_link(&mut self, id: u64, rid: Value, url: String, cx: &mut Context<Self>) {
        let selftest = self.selftest;
        let main_window = self.main_window;
        let Some(tab) = self.tab_mut(id) else { return };
        tab.log("open-link", format!("asking the user about {url}"), Value::Null);
        let (generation, plugin) = (tab.generation, tab.plugin.clone());
        let window = tab.popout.map_or(main_window, |p| p.window);
        let weak = cx.weak_entity();
        let answered = Rc::new(Cell::new(false));
        let reply: Reply = Rc::new({
            let answered = answered.clone();
            let url = url.clone();
            move |ok, cx| {
                if answered.replace(true) {
                    return;
                }
                let _ = weak.update(cx, |this, _| {
                    let Some(tab) = this.tab_mut(id) else { return };
                    if tab.generation != generation {
                        return;
                    }
                    tab.log("open-link", format!("{} {url}", if ok { "opened" } else { "declined" }), Value::Null);
                    tab.send(if ok { bridge::response(&rid, json!({})) } else { bridge::error(&rid, code::DENIED, "the user declined") });
                });
            }
        });
        let r = reply.clone();
        cx.defer(move |cx| {
            let rr = r.clone();
            let opened = window.update(cx, |_, window, cx| {
                let (url, plugin, r) = (url.clone(), plugin.clone(), rr);
                window.open_alert_dialog(cx, move |dialog, _, _| {
                    let (ok, cancel, close) = (r.clone(), r.clone(), r.clone());
                    let link = url.clone();
                    dialog
                        .title("Open link?")
                        .description(format!("The {plugin} panel wants to open {url} in your browser."))
                        .ok_text("Open")
                        .cancel_text("Cancel")
                        .show_cancel(true)
                        .on_ok(move |_, _, cx| {
                            cx.open_url(&link);
                            ok(true, cx);
                            true
                        })
                        .on_cancel(move |_, _, cx| {
                            cancel(false, cx);
                            true
                        })
                        .on_close(move |_, _, cx| close(false, cx))
                });
            });
            if opened.is_err() {
                r(false, cx);
            }
        });
        if selftest {
            // Unattended runs: decline after a moment so the test finishes.
            let r = reply;
            cx.spawn(async move |_, cx| {
                cx.background_executor().timer(Duration::from_secs(4)).await;
                if !answered.get() {
                    let _ = window.update(cx, |_, window, cx| window.close_dialog(cx));
                    cx.update(|cx| r(false, cx));
                }
            })
            .detach();
        }
    }

    fn on_tool_result(&mut self, r: PanelToolResult, cx: &mut Context<Self>) {
        let mut hit = false;
        for tab in self.tabs.iter_mut().filter(|t| !t.closing && t.plugin == r.plugin) {
            if r.resource_uri.as_ref().is_none_or(|u| *u == tab.uri) {
                tab.log("tool-result", format!("{} from the session", r.tool), Value::Null);
                tab.queue_result(&r);
                tab.last_result = Some(r.clone());
                hit = true;
            }
        }
        if !hit {
            self.pending_results.insert((r.plugin.clone(), r.resource_uri.clone().unwrap_or_default()), r);
        }
        cx.notify();
    }

    fn host_context(&self, id: u64, cx: &App) -> HostContext {
        let t = cx.theme();
        let input = ThemeInput {
            background: t.background,
            secondary: t.secondary,
            muted: t.muted,
            foreground: t.foreground,
            muted_foreground: t.muted_foreground,
            border: t.border,
            ring: t.ring,
            info: t.info,
            danger: t.danger,
            success: t.success,
            warning: t.warning,
            primary: t.primary,
            primary_foreground: t.primary_foreground,
            font_sans: t.font_family.to_string(),
            font_mono: t.mono_font_family.to_string(),
            radius: t.radius.as_f32(),
        };
        let tab = self.tab(id);
        let (w, h) = tab.map(|t| t.size.get()).unwrap_or((0., 0.));
        HostContext {
            dark: t.mode.is_dark(),
            variables: theme_variables(&input),
            width: w as f64,
            height: h as f64,
            locale: tab.and_then(|t| t.locale.clone()),
            time_zone: tab.and_then(|t| t.time_zone.clone()),
            selftest: self.selftest,
        }
    }

    /// Theme or size changed: tell the views (debounced, differences only).
    pub fn context_changed(&mut self, cx: &mut Context<Self>) {
        if self.tabs.is_empty() || self.shut_down {
            return;
        }
        self.ctx_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(150)).await;
            let _ = this.update(cx, |this, cx| this.push_context(cx));
        }));
    }

    fn push_context(&mut self, cx: &mut Context<Self>) {
        let theme = (cx.theme().mode.is_dark(), rgb8(cx.theme().background));
        let ids: Vec<u64> = self.tabs.iter().filter(|t| !t.closing).map(|t| t.id).collect();
        for id in ids {
            let ctx = self.host_context(id, cx);
            let Some(tab) = self.tab_mut(id) else { continue };
            if let Some(web) = &tab.web {
                if tab.web_theme != Some(theme) {
                    web.set_theme(theme.0, theme.1);
                    tab.web_theme = Some(theme);
                }
            }
            let Some(old) = &tab.bridge.sent_context else { continue };
            if let Some(changes) = ctx.changes_since(old) {
                tab.bridge.sent_context = Some(ctx);
                if let Some(m) = tab.bridge.notify("ui/notifications/host-context-changed", changes) {
                    tab.send(m);
                }
            }
        }
    }

    // ---- tabs, dock, pop-out --------------------------------------------------------------------

    pub fn activate(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.tab(id).is_some() {
            self.active = Some(id);
            cx.notify();
        }
    }

    pub fn toggle_dock(&mut self, cx: &mut Context<Self>) {
        self.dock_open = !self.dock_open;
        if !self.dock_open {
            self.return_focus(cx);
        }
        cx.notify();
    }

    pub fn toggle_side(&mut self, cx: &mut Context<Self>) {
        self.side = match self.side {
            DockSide::Right => DockSide::Bottom,
            DockSide::Bottom => DockSide::Right,
        };
        cx.notify();
    }

    fn toggle_log(&mut self, cx: &mut Context<Self>) {
        self.show_log = !self.show_log;
        cx.notify();
    }

    /// Reloads a panel (fetches the resource again; the dock position stays).
    pub fn reload(&mut self, id: Option<u64>, cx: &mut Context<Self>) {
        let Some(id) = id.or(self.active) else { return };
        let Some(tab) = self.tab_mut(id) else { return };
        if tab.closing {
            return;
        }
        if let Some(m) = tab.bridge.teardown("reload") {
            tab.send(m);
        }
        tab.log("reload", "reloading", Value::Null);
        self.load(id, cx);
    }

    /// `panel.reload` from the core (the plugin's resource changed).
    fn reload_plugin(&mut self, plugin: &str, cx: &mut Context<Self>) {
        let ids: Vec<u64> = self.tabs.iter().filter(|t| t.plugin == plugin && !t.closing).map(|t| t.id).collect();
        for id in ids {
            if let Some(tab) = self.tab_mut(id) {
                tab.log("panel.reload", "the core says the plugin changed", Value::Null);
            }
            self.reload(Some(id), cx);
        }
    }

    /// Plugins disabled, removed or waiting for approval again take their panels with them.
    fn plugins_changed(&mut self, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let gone: Vec<(u64, &'static str)> = self
            .tabs
            .iter()
            .filter(|t| !t.closing)
            .filter_map(|t| match store.plugin(&t.plugin).map(|p| &p.state) {
                None => Some((t.id, "the plugin was removed")),
                Some(PluginState::Disabled) => Some((t.id, "the plugin was disabled")),
                Some(PluginState::Invalid) => Some((t.id, "the plugin's manifest is invalid")),
                // A changed command or capability stops the server until the user approves it
                // again: the panel would show a stale page whose tool calls all fail.
                Some(PluginState::Pending) => Some((t.id, "the plugin waits for your approval again")),
                _ => None,
            })
            .collect();
        for (id, why) in gone {
            if let Some(tab) = self.tab_mut(id) {
                tab.log("close", why, Value::Null);
            }
            self.close(Some(id), cx);
        }
    }

    /// Closes a panel: `ui/resource-teardown` first (half a second to answer), then the web view
    /// goes.
    pub fn close(&mut self, id: Option<u64>, cx: &mut Context<Self>) {
        let Some(id) = id.or(self.active) else { return };
        let Some(tab) = self.tab_mut(id) else { return };
        if tab.closing {
            return;
        }
        tab.closing = true;
        let (tx, rx) = oneshot::channel();
        tab.teardown_done = Some(tx);
        match tab.bridge.teardown("closed") {
            Some(m) => tab.send(m),
            None => tab.teardown_done = None,
        }
        if let Some(w) = &tab.web {
            w.show(false);
        }
        tab.log("close", "closing", Value::Null);
        if self.active == Some(id) {
            self.active = self.tabs.iter().rev().find(|t| !t.closing).map(|t| t.id);
        }
        if !self.has_tabs() {
            self.dock_open = false;
            self.return_focus(cx);
        }
        cx.spawn(async move |this, cx| {
            let timer = cx.background_executor().timer(Duration::from_millis(500));
            let _ = futures::future::select(rx, timer).await;
            let removed = this.update(cx, |this, cx| this.finish_close(id, cx)).ok().flatten();
            if let Some((web, popout)) = removed {
                drop(web);
                if let Some(w) = popout {
                    let _ = w.update(cx, |_, window, _| window.remove_window());
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn finish_close(&mut self, id: u64, cx: &mut Context<Self>) -> Option<(Option<Rc<PanelWeb>>, Option<AnyWindowHandle>)> {
        let i = self.tabs.iter().position(|t| t.id == id)?;
        let mut tab = self.tabs.remove(i);
        tab.events = None;
        tab.log("closed", "web view released", Value::Null);
        cx.notify();
        Some((tab.web.take(), tab.popout.map(|p| p.window)))
    }

    /// Moves a panel into a window of its own.
    pub fn pop_out(&mut self, id: Option<u64>, cx: &mut Context<Self>) {
        let Some(id) = id.or(self.active) else { return };
        let dock = self.tab(id).map(|t| t.size.get()).unwrap_or((0., 0.));
        let Some(tab) = self.tab_mut(id) else { return };
        if tab.popout.is_some() || tab.closing {
            return;
        }
        let Some(web) = tab.web.clone() else {
            // Not loaded yet: pop out once it is.
            tab.want_popout = true;
            return;
        };
        let title = tab.title.clone();
        tab.log("popout", "opening a window", Value::Null);
        let host = cx.weak_entity();
        let (w, h) = (dock.0.max(720.), dock.1.max(560.));
        cx.spawn(async move |this, cx| {
            let opened = cx.update(|cx| {
                let options = WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(w), px(h)), cx))),
                    titlebar: Some(TitlebarOptions { title: Some(format!("{title} - Agentic Driver").into()), ..Default::default() }),
                    window_min_size: Some(size(px(320.), px(240.))),
                    ..Default::default()
                };
                let mut hwnd = None;
                let r = gpui_kit::open_window(options, cx, |window, cx| {
                    hwnd = hwnd_of(window);
                    cx.new(|cx| PopoutView::new(host, id, window, cx))
                });
                r.map(|(handle, _)| (handle, hwnd))
            });
            let (handle, hwnd) = match opened {
                Ok((handle, Some(hwnd))) => (handle, hwnd),
                Ok((handle, None)) => {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                    let _ = this.update(cx, |this, _| this.tab_mut(id).map(|t| t.log("error", "the new window has no native handle", Value::Null)));
                    return;
                }
                Err(e) => {
                    let _ = this.update(cx, |this, _| this.tab_mut(id).map(|t| t.log("error", format!("could not open a window: {e:#}"), Value::Null)));
                    return;
                }
            };
            web.show(false);
            let moved = web.reparent(hwnd);
            let ok = moved.is_ok();
            let _ = this.update(cx, |this, cx| {
                let Some(tab) = this.tab_mut(id) else { return };
                match moved {
                    Ok(()) => {
                        tab.popout = Some(Popout { window: handle, hwnd });
                        tab.log("popout", format!("in its own window (hwnd {hwnd:#x})"), Value::Null);
                    }
                    Err(e) => tab.log("error", format!("{e:#}"), Value::Null),
                }
                cx.notify();
            });
            if !ok {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        })
        .detach();
    }

    /// Moves a popped-out panel back into the dock and closes its window.
    pub fn dock_back(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.tab(id) else { return };
        let Some(popout) = tab.popout else { return };
        let web = tab.web.clone();
        let main = self.main_hwnd;
        cx.spawn(async move |this, cx| {
            if let (Some(web), Some(main)) = (&web, main) {
                web.show(false);
                if let Err(e) = web.reparent(main) {
                    let _ = this.update(cx, |this, _| this.tab_mut(id).map(|t| t.log("error", format!("{e:#}"), Value::Null)));
                }
            }
            drop(web);
            let _ = this.update(cx, |this, cx| {
                if let Some(tab) = this.tab_mut(id) {
                    tab.popout = None;
                    tab.log("dock", "back in the dock", Value::Null);
                }
                this.active = Some(id);
                this.dock_open = true;
                cx.notify();
            });
            let _ = popout.window.update(cx, |_, window, _| window.remove_window());
        })
        .detach();
    }

    /// Gives the active panel the keyboard (ctrl-shift-j).
    pub fn focus_panel(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else { return };
        let Some(web) = tab.web.clone() else { return };
        if let Some(p) = tab.popout {
            activate_later(p.window, cx);
        } else if !self.dock_open {
            self.dock_open = true;
            cx.notify();
        }
        cx.spawn(async move |_, cx| {
            // After the dock is drawn (the web view is shown on the next frame).
            cx.background_executor().timer(Duration::from_millis(40)).await;
            web.focus();
        })
        .detach();
    }

    /// The keyboard back to the app window (a click into the app while a panel had it).
    pub fn return_focus(&mut self, cx: &mut Context<Self>) {
        if !self.web_focused {
            return;
        }
        self.web_focused = false;
        let Some(main) = self.main_hwnd else { return };
        cx.spawn(async move |_, _| set_focus_hwnd(main)).detach();
    }

    /// The main window moved: web views place their popups from this.
    pub fn parent_moved(&self) {
        for t in &self.tabs {
            if let (Some(web), None) = (&t.web, t.popout) {
                web.parent_moved();
            }
        }
    }

    fn popout_moved(&self, id: u64) {
        if let Some(web) = self.tab(id).and_then(|t| t.web.as_ref()) {
            web.parent_moved();
        }
    }

    /// The dock is not drawn this frame: its web views must not stay on screen.
    pub fn sync_hidden(&mut self, cx: &mut Context<Self>) {
        for t in &self.tabs {
            if let (Some(web), None) = (&t.web, t.popout) {
                web.show(false);
            }
        }
        set_toast_margin(self.default_margin, cx);
    }

    /// The app is closing: web views are left to the process exit (dropping them while GPUI tears
    /// down its windows can block), pop-outs close so the app can quit.
    pub fn shutdown(&mut self, cx: &mut Context<Self>) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        let mut windows = Vec::new();
        for t in &mut self.tabs {
            t.events = None;
            if let Some(web) = t.web.take() {
                web.show(false);
                std::mem::forget(web);
            }
            if let Some(p) = t.popout.take() {
                windows.push(p.window);
            }
        }
        if !windows.is_empty() {
            cx.defer(move |cx| {
                for w in windows {
                    let _ = w.update(cx, |_, window, _| window.remove_window());
                }
            });
        }
    }

    // ---- rendering ------------------------------------------------------------------------------

    fn tool_button(
        &self,
        id: &'static str,
        icon: Icon,
        hint: &'static str,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Button {
        let weak = cx.weak_entity();
        Button::new(id)
            .xsmall()
            .ghost()
            .icon(icon)
            .on_hover(move |hovered, _, cx| {
                let _ = weak.update(cx, |this, cx| {
                    let next = hovered.then(|| SharedString::from(hint));
                    if this.hover_hint != next {
                        this.hover_hint = next;
                        cx.notify();
                    }
                });
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                // The button may change or go away (pop out, dock side); its hint goes with it.
                this.hover_hint = None;
                f(this, window, cx);
                cx.notify();
            }))
    }

    fn render_header(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (tab_bar, tab_active, hover_bg, fg, muted, border) =
            (theme.tab_bar, theme.tab_active, theme.list_hover, theme.foreground, theme.muted_foreground, theme.border);
        let (ok, bad, radius) = (theme.success, theme.danger, theme.radius);
        let active = self.active;
        let mut tabs = h_flex().id("panel-tabs").flex_1().min_w_0().h_full().gap_0p5().overflow_x_scroll();
        for t in self.tabs.iter().filter(|t| !t.closing) {
            let id = t.id;
            let is_active = Some(id) == active;
            let dot = match t.status {
                Status::Loading => muted,
                Status::Ready => ok,
                Status::Failed(_) => bad,
            };
            tabs = tabs.child(
                h_flex()
                    .id(("panel-tab", id))
                    .flex_none()
                    .h(px(24.))
                    .px_2()
                    .gap_1p5()
                    .rounded(radius)
                    .text_xs()
                    .cursor_pointer()
                    .when(is_active, |d| d.bg(tab_active).text_color(fg))
                    .when(!is_active, |d| d.text_color(muted).hover(move |s| s.bg(hover_bg)))
                    .child(div().size(px(6.)).rounded_full().bg(dot))
                    .child(div().max_w(px(160.)).truncate().child(t.title.clone()))
                    .when(t.popout.is_some(), |d| d.child(Icon::new(X::AppWindow).xsmall()))
                    .on_click(cx.listener(move |this, _, _, cx| this.activate(id, cx))),
            );
        }
        let has_active = self.active_tab().is_some();
        let popped = self.active_tab().is_some_and(|t| t.popout.is_some());
        let side_icon = match self.side {
            DockSide::Right => X::PanelBottom,
            DockSide::Bottom => X::PanelRight,
        };
        let side_hint = match self.side {
            DockSide::Right => "Dock at the bottom",
            DockSide::Bottom => "Dock on the right",
        };
        let hint = self.hover_hint.clone();
        h_flex()
            .flex_none()
            .h(px(32.))
            .px_1()
            .gap_0p5()
            .bg(tab_bar)
            .border_b_1()
            .border_color(border)
            .child(tabs)
            .children(hint.map(|h| div().flex_none().px_1().text_xs().text_color(muted).child(h)))
            .when(has_active, |d| {
                d.child(self.tool_button("panel-reload", Icon::new(X::RotateCcw), "Reload the panel", cx, |this, _, cx| this.reload(None, cx)))
                    .when(!popped, |d| {
                        d.child(self.tool_button("panel-popout", Icon::new(X::SquareArrowOutUpRight), "Pop out into a window", cx, |this, _, cx| {
                            this.pop_out(None, cx)
                        }))
                    })
                    .child(self.tool_button("panel-log", Icon::new(X::ScrollText), "Show the bridge log", cx, |this, _, cx| this.toggle_log(cx)))
                    .child(self.tool_button("panel-close", Icon::new(IconName::Close), "Close the panel", cx, |this, _, cx| this.close(None, cx)))
            })
            .child(self.tool_button("panel-side", Icon::new(side_icon), side_hint, cx, |this, _, cx| this.toggle_side(cx)))
            .child(self.tool_button("panel-hide", Icon::new(X::PanelRightClose), "Hide the dock (ctrl-shift-d)", cx, |this, _, cx| {
                this.toggle_dock(cx)
            }))
    }

    /// What GPUI shows where the web view is not (loading, failed, popped out, hidden by a dialog,
    /// no panel open).
    fn render_overlay(&self, overlay: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let (muted, danger) = (theme.muted_foreground, theme.danger);
        let center = || v_flex().absolute().inset_0().items_center().justify_center().gap_3().p_6().text_sm().text_color(muted);
        let Some(tab) = self.active_tab() else {
            let panels = self.store.read(cx).panels();
            let mut list = v_flex().gap_1().items_center();
            for (i, (plugin, d)) in panels.into_iter().enumerate() {
                let (p, pid) = (plugin.clone(), d.id.clone());
                list = list.child(
                    Button::new(("panel-open", i))
                        .small()
                        .outline()
                        .icon(Icon::new(X::Puzzle))
                        .label(format!("{} ({plugin})", d.title))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open(&p, &pid, cx);
                        })),
                );
            }
            return Some(
                center()
                    .child(Icon::new(X::PanelRight).text_color(muted))
                    .child("No panel open. Active plugins with panels:")
                    .child(list)
                    .into_any_element(),
            );
        };
        let id = tab.id;
        if tab.popout.is_some() {
            let window = tab.popout.map(|p| p.window);
            return Some(
                center()
                    .child(Icon::new(X::AppWindow).text_color(muted))
                    .child(format!("{} is in its own window.", tab.title))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Button::new("panel-show-window").small().outline().label("Show window").on_click(cx.listener(move |_, _, _, cx| {
                                if let Some(w) = window {
                                    activate_later(w, cx);
                                }
                            })))
                            .child(Button::new("panel-dock-here").small().label("Dock here").on_click(cx.listener(move |this, _, _, cx| this.dock_back(id, cx)))),
                    )
                    .into_any_element(),
            );
        }
        match &tab.status {
            Status::Loading => Some(center().child(Spinner::new().color(muted)).child(format!("Loading {}…", tab.title)).into_any_element()),
            Status::Failed(why) => Some(
                center()
                    .child(Icon::new(X::TriangleAlert).text_color(danger))
                    .child(div().max_w(px(420.)).text_center().child(why.clone()))
                    .child(Button::new("panel-retry").small().outline().icon(Icon::new(X::RotateCcw)).label("Reload").on_click(cx.listener(move |this, _, _, cx| this.reload(Some(id), cx))))
                    .into_any_element(),
            ),
            Status::Ready if overlay => Some(center().child(format!("{} is hidden while the dialog is open.", tab.title)).into_any_element()),
            Status::Ready => None,
        }
    }

    fn render_log(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let lines: Vec<SharedString> = self.active_tab().map(|t| t.log.iter().rev().take(60).rev().cloned().collect()).unwrap_or_default();
        div()
            .id("panel-log")
            .flex_none()
            .h(px(160.))
            .overflow_y_scroll()
            .px_2()
            .py_1()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .text_xs()
            .font_family(theme.mono_font_family.clone())
            .text_color(theme.muted_foreground)
            .children(lines.into_iter().map(|l| div().whitespace_nowrap().child(l)))
    }
}

impl Render for PanelHost {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let overlay = window.has_active_dialog(cx) || window.has_active_sheet(cx);
        let header = self.render_header(cx);
        let body_overlay = self.render_overlay(overlay, cx);
        let log = self.show_log.then(|| self.render_log(cx));

        // Placement: the active docked web view fills the body; every other docked one hides.
        let active = self.active_tab().filter(|t| t.popout.is_none());
        let web = active.and_then(|t| t.web.as_ref().map(Rc::downgrade));
        let ready = active.is_some_and(|t| t.status == Status::Ready);
        let size_cell = active.map(|t| t.size.clone());
        let others: Vec<Weak<PanelWeb>> = self
            .tabs
            .iter()
            .filter(|t| Some(t.id) != self.active && t.popout.is_none())
            .filter_map(|t| t.web.as_ref().map(Rc::downgrade))
            .collect();
        let dock_open = self.dock_open;
        let right = self.side == DockSide::Right;
        let default_margin = self.default_margin;
        let weak = cx.weak_entity();
        let place = canvas(
            move |bounds, window, cx| {
                for o in others.iter().filter_map(Weak::upgrade) {
                    o.show(false);
                }
                if let Some(cell) = &size_cell {
                    let s = (bounds.size.width.as_f32(), bounds.size.height.as_f32());
                    if cell.get() != s {
                        cell.set(s);
                        let weak = weak.clone();
                        cx.defer(move |cx| {
                            let _ = weak.update(cx, |this, cx| this.context_changed(cx));
                        });
                    }
                }
                let covered = window.has_active_dialog(cx) || window.has_active_sheet(cx);
                let mut shown = false;
                if let Some(web) = web.as_ref().and_then(Weak::upgrade) {
                    shown = dock_open && ready && !covered;
                    if shown {
                        web.place(PhysRect::from_bounds(bounds, window.scale_factor()));
                    }
                    web.show(shown);
                }
                // Toasts sit top right: keep them left of a right-hand dock that shows a web view.
                let margin = if shown && right { window.viewport_size().width - bounds.origin.x + px(12.) } else { default_margin };
                set_toast_margin(margin, cx);
            },
            |_, _, _, _| {},
        )
        .size_full();

        let theme = cx.theme();
        v_flex()
            .id("panel-host")
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .when(right, |d| d.border_l_1())
            .when(!right, |d| d.border_t_1())
            .border_color(theme.border)
            .child(header)
            .child(div().relative().flex_1().min_h_0().w_full().child(place).children(body_overlay))
            .children(log)
    }
}

/// A pop-out window: a header and the web view.
pub struct PopoutView {
    host: WeakEntity<PanelHost>,
    id: u64,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl PopoutView {
    fn new(host: WeakEntity<PanelHost>, id: u64, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subs = Vec::new();
        if let Some(h) = host.upgrade() {
            subs.push(cx.observe(&h, |_, _, cx| cx.notify()));
        }
        let h = host.clone();
        subs.push(cx.observe_window_bounds(window, move |_, _, cx| {
            if let Some(h) = h.upgrade() {
                h.read(cx).popout_moved(id);
            }
        }));
        // Closing the window docks the panel again; closing the panel is the tab's close button.
        let h = host.clone();
        window.on_window_should_close(cx, move |_, cx| {
            let _ = h.update(cx, |h, cx| h.dock_back(id, cx));
            false
        });
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self { host, id, focus, _subs: subs }
    }

    fn with_host(&self, cx: &mut Context<Self>, f: impl FnOnce(&mut PanelHost, u64, &mut Context<PanelHost>)) {
        let id = self.id;
        let _ = self.host.update(cx, |h, cx| f(h, id, cx));
    }
}

impl Render for PopoutView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (bg, fg, muted, border, bar, font) =
            (theme.background, theme.foreground, theme.muted_foreground, theme.border, theme.tab_bar, theme.font_family.clone());
        let base = v_flex().size_full().bg(bg).text_color(fg).font_family(font);
        let Some(host) = self.host.upgrade() else { return base.into_any_element() };
        let h = host.read(cx);
        let Some(tab) = h.tab(self.id) else { return base.into_any_element() };
        let title = tab.title.clone();
        let plugin = tab.plugin.clone();
        let web = tab.web.as_ref().map(Rc::downgrade);
        let mine = tab.popout.is_some();
        let ready = tab.status == Status::Ready;
        let size_cell = tab.size.clone();
        let loading = !ready;
        let covered = window.has_active_dialog(cx) || window.has_active_sheet(cx);
        let weak = self.host.clone();
        let place = canvas(
            move |bounds, window, cx| {
                if !mine {
                    return;
                }
                let s = (bounds.size.width.as_f32(), bounds.size.height.as_f32());
                if size_cell.get() != s {
                    size_cell.set(s);
                    let weak = weak.clone();
                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |this, cx| this.context_changed(cx));
                    });
                }
                if let Some(web) = web.as_ref().and_then(Weak::upgrade) {
                    let shown = ready && !(window.has_active_dialog(cx) || window.has_active_sheet(cx));
                    if shown {
                        web.place(PhysRect::from_bounds(bounds, window.scale_factor()));
                    }
                    web.show(shown);
                }
            },
            |_, _, _, _| {},
        )
        .size_full();
        base.id("panel-popout")
            .key_context("PanelPopout")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &FocusPanel, _, cx| this.with_host(cx, |h, _, cx| h.focus_panel(cx))))
            .on_action(cx.listener(|this, _: &ReloadPanel, _, cx| this.with_host(cx, |h, id, cx| h.reload(Some(id), cx))))
            .on_action(cx.listener(|this, _: &ClosePanel, _, cx| this.with_host(cx, |h, id, cx| h.close(Some(id), cx))))
            .child(
                h_flex()
                    .flex_none()
                    .h(px(34.))
                    .px_2()
                    .gap_2()
                    .bg(bar)
                    .border_b_1()
                    .border_color(border)
                    .child(div().text_sm().child(title.clone()))
                    .child(div().text_xs().text_color(muted).child(plugin))
                    .child(div().flex_1())
                    .child(Button::new("popout-reload").xsmall().ghost().icon(Icon::new(X::RotateCcw)).label("Reload").on_click(cx.listener(|this, _, _, cx| {
                        this.with_host(cx, |h, id, cx| h.reload(Some(id), cx))
                    })))
                    .child(Button::new("popout-dock").xsmall().ghost().icon(Icon::new(X::PanelRight)).label("Dock back").on_click(cx.listener(|this, _, _, cx| {
                        this.with_host(cx, |h, id, cx| h.dock_back(id, cx))
                    }))),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(place)
                    .when(loading, |d| {
                        d.child(v_flex().absolute().inset_0().items_center().justify_center().gap_3().text_sm().text_color(muted).child(Spinner::new().color(muted)).child("Loading…"))
                    })
                    .when(covered && ready, |d| {
                        d.child(
                            v_flex()
                                .absolute()
                                .inset_0()
                                .items_center()
                                .justify_center()
                                .text_sm()
                                .text_color(muted)
                                .child(format!("{title} is hidden while the dialog is open.")),
                        )
                    }),
            )
            .into_any_element()
    }
}

/// Brings a window to the front, after the current update.
fn activate_later(window: AnyWindowHandle, cx: &mut App) {
    cx.defer(move |cx| {
        let _ = window.update(cx, |_, window, _| window.activate_window());
    });
}

/// The right margin of toasts (`Theme.notification`), changed only when it differs.
fn set_toast_margin(m: Pixels, cx: &mut App) {
    if cx.theme().notification.margins.right != m {
        cx.defer(move |cx| {
            if Theme::global(cx).notification.margins.right != m {
                Theme::global_mut(cx).notification.margins.right = m;
                cx.refresh_windows();
            }
        });
    }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

/// `HH:MM:SS.mmm` (UTC) for the log strip.
fn clock(ms: u128) -> String {
    let s = (ms / 1000) % 86_400;
    format!("{:02}:{:02}:{:02}.{:03}", s / 3600, (s / 60) % 60, s % 60, ms % 1000)
}

/// One line for a JSON-RPC message: method and id, or the answer's id and outcome.
fn describe(m: &Value) -> String {
    let id = m.get("id").map(|i| format!(" #{i}")).unwrap_or_default();
    if let Some(method) = m.get("method").and_then(|x| x.as_str()) {
        format!("{method}{id}")
    } else if let Some(e) = m.get("error") {
        format!("error{id} {} {}", e.get("code").unwrap_or(&Value::Null), e.get("message").and_then(|x| x.as_str()).unwrap_or(""))
    } else if m.get("result").is_some() {
        format!("result{id}")
    } else {
        "message".into()
    }
}

fn clip_str(s: &str) -> String {
    if s.chars().count() <= LOG_DATA_CHARS { s.to_string() } else { format!("{}…", s.chars().take(LOG_DATA_CHARS).collect::<String>()) }
}

/// A message for the log: as is when short, else cut (a resource can be megabytes of HTML).
fn clip(m: &Value) -> Value {
    let s = m.to_string();
    if s.len() <= LOG_DATA_CHARS { m.clone() } else { Value::String(clip_str(&s)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui_kit::*` brings GPUI's own `test` attribute into scope; use the standard one.
    use std::prelude::v1::test;

    #[test]
    fn clock_formats_utc_time_of_day() {
        assert_eq!(clock(0), "00:00:00.000");
        assert_eq!(clock(3_723_004), "01:02:03.004");
        assert_eq!(clock(86_400_000 + 59_999), "00:00:59.999");
    }

    #[test]
    fn describes_messages() {
        assert_eq!(describe(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call" })), "tools/call #3");
        assert_eq!(describe(&json!({ "jsonrpc": "2.0", "method": "ui/notifications/initialized" })), "ui/notifications/initialized");
        assert_eq!(describe(&json!({ "jsonrpc": "2.0", "id": 3, "result": {} })), "result #3");
        assert_eq!(describe(&json!({ "jsonrpc": "2.0", "id": "a", "error": { "code": -32000, "message": "no" } })), "error #\"a\" -32000 no");
    }

    #[test]
    fn long_messages_are_clipped_for_the_log() {
        let small = json!({ "a": 1 });
        assert_eq!(clip(&small), small);
        let big = json!({ "html": "x".repeat(10_000) });
        let c = clip(&big);
        let s = c.as_str().unwrap();
        assert!(s.chars().count() == LOG_DATA_CHARS + 1 && s.ends_with('…'));
    }
}
