//! Web panels: plugin UIs (MCP Apps views) shown in WebView2 child windows docked into the GPUI
//! window, or popped out into a window of their own.
//!
//! Layers, from the outside in:
//!
//! * `host` - the `PanelHost` entity: tabs, dock, pop-out, visibility and bounds, the bridge to
//!   the core (every call scoped to the panel's own plugin), the log.
//! * `web` (Windows) - one wry/WebView2 child web view per open panel: the `drv` protocol that
//!   serves the host and proxy pages, IPC, navigation/new-window/download/permission blocking,
//!   app shortcuts while the web view has the keyboard.
//! * `bridge` / `csp` - pure protocol and policy logic, unit tested.
//!
//! Page structure (sandbox proxy pattern, MCP Apps): the web view's only top-level document is
//! `https://drv.host/host.html` (holds the IPC token, talks to the native side); it frames
//! `https://drv.p-<plugin>/proxy.html` (served with the panel's CSP), which writes the panel's
//! HTML into a sandboxed child frame. The panel never shares an origin with the host page.
//!
//! This module holds the platform-neutral helpers so they can be tested anywhere.

pub mod bridge;
pub mod csp;
mod host;
#[cfg(windows)]
mod web;

pub use host::{DockSide, HostEvent, PanelHost};

use gpui_kit::{Bounds, Hsla, Pixels};

/// The custom scheme. With `https` mapping, `https://drv.<host>/...` reaches the handler.
pub const SCHEME: &str = "drv";
pub const HOST_ORIGIN: &str = "https://drv.host";
pub const HOST_URL: &str = "https://drv.host/host.html";

const HOST_HTML: &str = include_str!("host.html");
const PROXY_HTML: &str = include_str!("proxy.html");

/// Anything a panel sends larger than this is dropped (and logged).
pub const MAX_IPC_BYTES: usize = 16 * 1024 * 1024;

/// The host-name label for a plugin's proxy origin (`drv.p-<slug>`): lowercase letters, digits
/// and '-'. A name that does not map cleanly gets a hash suffix, so two plugins never share an
/// origin (and with it storage and frame access).
pub fn slug(plugin: &str) -> String {
    let clean: String = plugin.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    let trimmed = clean.trim_matches('-');
    let exact = !trimmed.is_empty() && trimmed == plugin && !trimmed.contains("--") && trimmed.len() <= 48;
    if exact {
        return trimmed.to_string();
    }
    // FNV-1a: stable across runs and platforms.
    let mut h: u32 = 0x811c9dc5;
    for b in plugin.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(0x01000193);
    }
    let base: String = trimmed.chars().take(40).collect::<String>().trim_matches('-').to_string();
    if base.is_empty() { format!("x-{h:08x}") } else { format!("{base}-{h:08x}") }
}

pub fn proxy_origin(slug: &str) -> String {
    format!("https://drv.p-{slug}")
}

pub fn proxy_url(slug: &str) -> String {
    format!("{}/proxy.html", proxy_origin(slug))
}

/// A fresh per-page token (the host page sends it with every IPC message). It only has to be
/// unguessable for code that cannot read the host page, which is everything but the host page.
pub fn new_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut out = String::with_capacity(32);
    for i in 0..2u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(n);
        h.write_u64(i);
        h.write_u128(t);
        h.write_usize(&out as *const String as usize);
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

/// What the `drv` protocol serves for one panel web view.
#[derive(Clone, Debug, Default)]
pub struct Pages {
    pub token: String,
    pub slug: String,
    /// The panel's policy (`csp::policy`), sent with the proxy page.
    pub proxy_csp: String,
    /// Background of the host page (`#rrggbb`), so a loading panel does not flash white.
    pub bg: String,
    /// The panel's validated `frame-src` sources: nested frames may navigate there.
    pub frame_sources: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Served {
    pub status: u16,
    pub csp: Option<String>,
    pub body: String,
}

/// `drv://<host>/<path>` or `https://drv.<host>/<path>` -> (host, path); query and fragment are
/// dropped.
fn split_uri(uri: &str) -> Option<(String, String)> {
    let lower = uri.to_ascii_lowercase();
    let start = if lower.starts_with("drv://") {
        "drv://".len()
    } else if lower.starts_with("https://drv.") {
        "https://drv.".len()
    } else {
        return None;
    };
    let rest = &uri[start..];
    let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    Some((host.to_ascii_lowercase(), path.to_string()))
}

fn safe_color(c: &str) -> &str {
    let ok = c.len() >= 4 && c.len() <= 9 && c.starts_with('#') && c[1..].chars().all(|ch| ch.is_ascii_hexdigit());
    if ok { c } else { "transparent" }
}

/// The `drv` protocol: the host page and this panel's proxy page, nothing else.
pub fn serve(p: &Pages, method: &str, uri: &str) -> Served {
    let not_found = || Served { status: 404, csp: Some("default-src 'none'".into()), body: String::new() };
    if !method.eq_ignore_ascii_case("GET") {
        return Served { status: 405, csp: Some("default-src 'none'".into()), body: String::new() };
    }
    let Some((host, path)) = split_uri(uri) else { return not_found() };
    let proxy_origin = proxy_origin(&p.slug);
    if host == "host" && path == "/host.html" {
        let body = HOST_HTML
            .replace("__TOKEN__", &p.token)
            .replace("__PROXY_URL__", &proxy_url(&p.slug))
            .replace("__PROXY_ORIGIN__", &proxy_origin)
            .replace("__BG__", safe_color(&p.bg));
        return Served { status: 200, csp: Some(csp::host_policy(&proxy_origin)), body };
    }
    if host == format!("p-{}", p.slug) && path == "/proxy.html" {
        let body = PROXY_HTML.replace("__HOST_ORIGIN__", HOST_ORIGIN);
        return Served { status: 200, csp: Some(p.proxy_csp.clone()), body };
    }
    not_found()
}

/// The top-level document may only ever be the host page.
pub fn is_host_url(url: &str) -> bool {
    url == HOST_URL || url.strip_prefix(HOST_URL).is_some_and(|r| r.starts_with('?') || r.starts_with('#'))
}

/// Frames may only be the proxy page, the blank documents panels write into, and the frame
/// sources the panel declared (which its CSP allows too).
pub fn frame_nav_allowed(url: &str, slug: &str, frame_sources: &[String]) -> bool {
    if url == "about:blank" || url == "about:srcdoc" || url == proxy_url(slug) {
        return true;
    }
    let refs: Vec<&str> = frame_sources.iter().map(String::as_str).collect();
    csp::allows(&refs, url)
}

/// A message from the host page through the native IPC, after checks.
#[derive(Clone, Debug, PartialEq)]
pub enum Ipc {
    Hello { locale: Option<String>, time_zone: Option<String>, webgpu: bool },
    /// JSON-RPC from the proxy frame (the panel).
    Rpc(serde_json::Value),
    /// Something posted to the host page by a window other than the proxy frame.
    Rejected { origin: String, from_proxy_window: bool, data: String },
    ProxyLoad,
}

/// Checks an IPC message: it must come from the host page (WebView2 reports the sender
/// document) and carry the current token. Anything else is an error string for the log.
pub fn parse_ipc(source: &str, body: &str, token: &str) -> Result<Ipc, String> {
    if !is_host_url(source) {
        return Err(format!("from {source}, not the host page"));
    }
    if body.len() > MAX_IPC_BYTES {
        return Err(format!("{} bytes, over the limit", body.len()));
    }
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| format!("not JSON: {e}"))?;
    if token.is_empty() || v.get("token").and_then(|t| t.as_str()) != Some(token) {
        return Err("wrong or missing token".into());
    }
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    match v.get("kind").and_then(|k| k.as_str()) {
        Some("rpc") => Ok(Ipc::Rpc(v.get("msg").cloned().unwrap_or(serde_json::Value::Null))),
        Some("hello") => Ok(Ipc::Hello {
            locale: s("locale").filter(|l| l.len() <= 64),
            time_zone: s("timeZone").filter(|l| l.len() <= 64),
            webgpu: v.get("webgpu").and_then(|x| x.as_bool()).unwrap_or(false),
        }),
        Some("rejected") => Ok(Ipc::Rejected {
            origin: s("origin").unwrap_or_default(),
            from_proxy_window: v.get("fromProxyWindow").and_then(|x| x.as_bool()).unwrap_or(false),
            data: s("data").unwrap_or_default(),
        }),
        Some("proxy-load") => Ok(Ipc::ProxyLoad),
        other => Err(format!("unknown kind {other:?}")),
    }
}

/// App shortcuts that still work while a web view has the keyboard. Everything else stays with
/// the panel (typing, its own shortcuts, AltGr characters).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppChord {
    CommandPalette,
    NewSession,
    TogglePanelDock,
    FocusPanel,
    ToggleTerminal,
    NewTerminalTab,
    GoBoard,
    GoSessions,
    GoReviewQueue,
    GoInbox,
    GoPlugins,
    GoSkills,
    GoSettings,
    OpenProject,
}

/// Maps a key-down in a web view (Windows virtual key and modifier state) to an app shortcut.
/// The terminal keys use VK_OEM_3, the physical key left of 1 (backtick on US, Ö on German),
/// the same key the app binds per layout.
pub fn app_chord(ctrl: bool, shift: bool, alt: bool, vk: u32) -> Option<AppChord> {
    use AppChord::*;
    const VK_OEM_3: u32 = 0xC0;
    const VK_OEM_COMMA: u32 = 0xBC;
    if !ctrl {
        return None;
    }
    if alt {
        // ctrl+alt is AltGr on many layouts: only the one app chord, never with shift.
        return (!shift && vk == 0x4F).then_some(OpenProject);
    }
    Some(match (shift, vk) {
        (true, 0x50) => CommandPalette,
        (true, 0x4E) => NewSession,
        (true, 0x44) => TogglePanelDock,
        (true, 0x4A) => FocusPanel,
        (true, VK_OEM_3) => NewTerminalTab,
        (false, VK_OEM_3) => ToggleTerminal,
        (false, 0x31) => GoBoard,
        (false, 0x32) => GoSessions,
        (false, 0x33) => GoReviewQueue,
        (false, 0x34) => GoInbox,
        (false, 0x35) => GoPlugins,
        (false, 0x36) => GoSkills,
        (false, VK_OEM_COMMA) => GoSettings,
        _ => return None,
    })
}

/// `#rrggbb` (or `#rrggbbaa` when not opaque).
pub fn hex(c: Hsla) -> String {
    let rgb = c.to_rgb();
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    if rgb.a >= 0.999 {
        format!("#{:02x}{:02x}{:02x}", b(rgb.r), b(rgb.g), b(rgb.b))
    } else {
        format!("#{:02x}{:02x}{:02x}{:02x}", b(rgb.r), b(rgb.g), b(rgb.b), b(rgb.a))
    }
}

pub fn rgb8(c: Hsla) -> (u8, u8, u8) {
    let rgb = c.to_rgb();
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    (b(rgb.r), b(rgb.g), b(rgb.b))
}

/// The theme colors a view gets, under MCP Apps style variable names.
pub struct ThemeInput {
    pub background: Hsla,
    pub secondary: Hsla,
    pub muted: Hsla,
    pub foreground: Hsla,
    pub muted_foreground: Hsla,
    pub border: Hsla,
    pub ring: Hsla,
    pub info: Hsla,
    pub danger: Hsla,
    pub success: Hsla,
    pub warning: Hsla,
    pub primary: Hsla,
    pub primary_foreground: Hsla,
    pub font_sans: String,
    pub font_mono: String,
    pub radius: f32,
}

pub fn theme_variables(t: &ThemeInput) -> Vec<(&'static str, String)> {
    vec![
        ("--color-background-primary", hex(t.background)),
        ("--color-background-secondary", hex(t.secondary)),
        ("--color-background-tertiary", hex(t.muted)),
        ("--color-background-inverse", hex(t.foreground)),
        ("--color-background-info", hex(t.info)),
        ("--color-background-danger", hex(t.danger)),
        ("--color-background-success", hex(t.success)),
        ("--color-background-warning", hex(t.warning)),
        ("--color-text-primary", hex(t.foreground)),
        ("--color-text-secondary", hex(t.muted_foreground)),
        ("--color-text-tertiary", hex(t.muted_foreground)),
        ("--color-text-inverse", hex(t.background)),
        ("--color-text-info", hex(t.info)),
        ("--color-text-danger", hex(t.danger)),
        ("--color-text-success", hex(t.success)),
        ("--color-text-warning", hex(t.warning)),
        ("--color-border-primary", hex(t.border)),
        ("--color-border-secondary", hex(t.border)),
        ("--color-ring-primary", hex(t.ring)),
        ("--color-accent-primary", hex(t.primary)),
        ("--color-accent-primary-foreground", hex(t.primary_foreground)),
        ("--font-sans", format!("\"{}\", system-ui, sans-serif", t.font_sans.replace('"', ""))),
        ("--font-mono", format!("\"{}\", ui-monospace, monospace", t.font_mono.replace('"', ""))),
        ("--border-radius-sm", format!("{}px", (t.radius * 0.5).round())),
        ("--border-radius-md", format!("{}px", t.radius.round())),
        ("--border-radius-lg", format!("{}px", (t.radius * 1.5).round())),
    ]
}

/// A rectangle in physical pixels of the parent window's client area.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhysRect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl PhysRect {
    /// Edges are rounded (not the size), so neighbouring elements meet without a gap.
    pub fn from_bounds(b: Bounds<Pixels>, scale: f32) -> Self {
        let x0 = (b.origin.x.as_f32() * scale).round() as i32;
        let y0 = (b.origin.y.as_f32() * scale).round() as i32;
        let x1 = ((b.origin.x + b.size.width).as_f32() * scale).round() as i32;
        let y1 = ((b.origin.y + b.size.height).as_f32() * scale).round() as i32;
        Self { x: x0, y: y0, w: (x1 - x0).max(0) as u32, h: (y1 - y0).max(0) as u32 }
    }
}

/// What a web view reports, from its own callbacks (which only queue this).
#[derive(Clone, Debug)]
pub enum WebEvent {
    Ipc { source: String, body: String },
    Key(AppChord),
    Blocked { what: &'static str, url: String },
    ProcessFailed(i32),
    Focus(bool),
}

/// Everything needed to create a panel's web view.
pub struct WebSpec {
    pub parent: isize,
    pub data_dir: std::path::PathBuf,
    pub pages: std::sync::Arc<parking_lot::Mutex<Pages>>,
    pub events: futures::channel::mpsc::UnboundedSender<WebEvent>,
    pub dark: bool,
    pub bg: (u8, u8, u8),
    pub bounds: PhysRect,
    pub visible: bool,
}

#[cfg(windows)]
pub use web::{PanelWeb, hwnd_of, set_focus_hwnd};

#[cfg(not(windows))]
mod web_stub {
    use super::*;
    /// Web panels are implemented for Windows (WebView2) only in this build.
    pub struct PanelWeb {
        pub browser_pid: u32,
    }
    impl PanelWeb {
        pub fn build(_: WebSpec) -> anyhow::Result<Self> {
            anyhow::bail!("web panels are only implemented on Windows in this build")
        }
        pub fn place(&self, _: PhysRect) {}
        pub fn show(&self, _: bool) {}
        pub fn parent_moved(&self) {}
        pub fn deliver(&self, _: &serde_json::Value) -> bool {
            false
        }
        pub fn reload(&self) {}
        pub fn set_theme(&self, _: bool, _: (u8, u8, u8)) {}
        pub fn reparent(&self, _: isize) -> anyhow::Result<()> {
            Ok(())
        }
        pub fn focus(&self) {}
    }
    pub fn hwnd_of(_: &gpui_kit::Window) -> Option<isize> {
        None
    }
    pub fn set_focus_hwnd(_: isize) {}
}
#[cfg(not(windows))]
pub use web_stub::{PanelWeb, hwnd_of, set_focus_hwnd};

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{point, px, size};

    fn pages() -> Pages {
        Pages {
            token: "t0k".into(),
            slug: "bridge-test".into(),
            proxy_csp: "default-src 'none'; connect-src https://example.com".into(),
            bg: "#101012".into(),
            frame_sources: vec!["https://maps.example.net".into()],
        }
    }

    #[test]
    fn slugs_are_host_labels_and_distinct() {
        assert_eq!(slug("bridge-test"), "bridge-test");
        assert_eq!(slug("webgl-demo"), "webgl-demo");
        let a = slug("My_Plugin");
        let b = slug("my-plugin");
        assert_ne!(a, b);
        assert!(a.starts_with("my-plugin-"), "{a}");
        for s in [a, slug("../evil"), slug(""), slug("x.y"), slug(&"long".repeat(40))] {
            assert!(!s.is_empty() && s.len() <= 63, "{s}");
            assert!(s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'), "{s}");
            assert!(!s.starts_with('-') && !s.ends_with('-'), "{s}");
        }
    }

    #[test]
    fn tokens_differ() {
        let a = new_token();
        let b = new_token();
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
    }

    #[test]
    fn serves_host_and_proxy_pages_only() {
        let p = pages();
        for uri in ["drv://host/host.html", "https://drv.host/host.html", "https://drv.host/host.html?x=1#y"] {
            let s = serve(&p, "GET", uri);
            assert_eq!(s.status, 200, "{uri}");
            assert!(s.body.contains("\"t0k\""));
            assert!(s.body.contains("https://drv.p-bridge-test/proxy.html"));
            assert!(s.body.contains("background: #101012"));
            for ph in ["__TOKEN__", "__PROXY_URL__", "__PROXY_ORIGIN__", "__BG__"] {
                assert!(!s.body.contains(ph), "placeholder {ph} left in host page");
            }
            assert_eq!(csp::directive(s.csp.as_deref().unwrap(), "frame-src"), Some(vec!["https://drv.p-bridge-test"]));
        }
        let s = serve(&p, "GET", "drv://p-bridge-test/proxy.html");
        assert_eq!(s.status, 200);
        assert_eq!(s.csp.as_deref(), Some(p.proxy_csp.as_str()));
        assert!(s.body.contains("\"https://drv.host\""));
        assert!(!s.body.contains("__HOST_ORIGIN__"));
        // Another plugin's proxy, other paths, other schemes: nothing.
        for uri in ["drv://p-webgl-demo/proxy.html", "drv://host/proxy.html", "drv://host/", "drv://host/host.html/..", "file:///C:/Windows/win.ini", "https://example.com/host.html"] {
            assert_eq!(serve(&p, "GET", uri).status, 404, "{uri}");
        }
        assert_eq!(serve(&p, "POST", "drv://host/host.html").status, 405);
        // A strange background never reaches the page.
        let s = serve(&Pages { bg: "red;}</style><script>".into(), ..pages() }, "GET", "drv://host/host.html");
        assert!(s.body.contains("background: transparent"));
    }

    #[test]
    fn navigation_rules() {
        assert!(is_host_url("https://drv.host/host.html"));
        assert!(is_host_url("https://drv.host/host.html#x"));
        assert!(!is_host_url("https://drv.host/host.html.evil.com/"));
        assert!(!is_host_url("https://drv.p-x/proxy.html"));
        assert!(!is_host_url("https://example.com/"));
        let declared = pages().frame_sources;
        assert!(frame_nav_allowed("https://drv.p-bridge-test/proxy.html", "bridge-test", &[]));
        assert!(frame_nav_allowed("about:blank", "bridge-test", &[]));
        assert!(!frame_nav_allowed("https://drv.p-webgl-demo/proxy.html", "bridge-test", &declared));
        assert!(!frame_nav_allowed("https://example.com/", "bridge-test", &declared));
        assert!(!frame_nav_allowed("https://drv.host/host.html", "bridge-test", &declared));
        assert!(frame_nav_allowed("https://maps.example.net/embed?x=1", "bridge-test", &declared));
        assert!(!frame_nav_allowed("https://maps.example.net/", "bridge-test", &[]));
    }

    #[test]
    fn ipc_needs_host_page_and_token() {
        let ok = r#"{"kind":"rpc","token":"t0k","msg":{"jsonrpc":"2.0","method":"ping","id":1}}"#;
        assert!(matches!(parse_ipc(HOST_URL, ok, "t0k"), Ok(Ipc::Rpc(_))));
        assert!(parse_ipc("https://drv.p-bridge-test/proxy.html", ok, "t0k").is_err());
        assert!(parse_ipc("about:blank", ok, "t0k").is_err());
        assert!(parse_ipc(HOST_URL, ok, "other").is_err());
        assert!(parse_ipc(HOST_URL, ok, "").is_err());
        assert!(parse_ipc(HOST_URL, r#"{"kind":"rpc","msg":{}}"#, "t0k").is_err());
        assert!(parse_ipc(HOST_URL, "forged", "t0k").is_err());
        assert!(parse_ipc(HOST_URL, r#"{"kind":"x","token":"t0k"}"#, "t0k").is_err());
        assert_eq!(
            parse_ipc(HOST_URL, r#"{"kind":"hello","token":"t0k","locale":"de-DE","timeZone":"Europe/Berlin","webgpu":true}"#, "t0k"),
            Ok(Ipc::Hello { locale: Some("de-DE".into()), time_zone: Some("Europe/Berlin".into()), webgpu: true })
        );
        assert_eq!(
            parse_ipc(HOST_URL, r#"{"kind":"rejected","token":"t0k","origin":"https://drv.p-x","fromProxyWindow":false,"data":"{}"}"#, "t0k"),
            Ok(Ipc::Rejected { origin: "https://drv.p-x".into(), from_proxy_window: false, data: "{}".into() })
        );
    }

    #[test]
    fn app_chords_while_a_panel_has_the_keyboard() {
        assert_eq!(app_chord(true, true, false, 0x50), Some(AppChord::CommandPalette));
        assert_eq!(app_chord(true, true, false, 0x44), Some(AppChord::TogglePanelDock));
        assert_eq!(app_chord(true, true, false, 0x4A), Some(AppChord::FocusPanel));
        assert_eq!(app_chord(true, false, false, 0xC0), Some(AppChord::ToggleTerminal));
        assert_eq!(app_chord(true, true, false, 0xC0), Some(AppChord::NewTerminalTab));
        assert_eq!(app_chord(true, false, false, 0x31), Some(AppChord::GoBoard));
        assert_eq!(app_chord(true, false, false, 0x36), Some(AppChord::GoSkills));
        assert_eq!(app_chord(true, false, false, 0xBC), Some(AppChord::GoSettings));
        assert_eq!(app_chord(true, false, true, 0x4F), Some(AppChord::OpenProject));
        // The panel keeps typing, its own shortcuts and AltGr characters.
        assert_eq!(app_chord(false, false, false, 0x50), None);
        assert_eq!(app_chord(false, true, false, 0x50), None);
        assert_eq!(app_chord(true, false, false, 0x43), None, "ctrl+c");
        assert_eq!(app_chord(true, false, false, 0x56), None, "ctrl+v");
        assert_eq!(app_chord(true, false, false, 0x50), None, "ctrl+p");
        assert_eq!(app_chord(true, false, true, 0x51), None, "AltGr+q (@ on German)");
        assert_eq!(app_chord(true, true, true, 0x4F), None);
    }

    #[test]
    fn colors_and_variables() {
        assert_eq!(hex(gpui_kit::hsla(0., 0., 1., 1.)), "#ffffff");
        assert_eq!(hex(gpui_kit::hsla(0., 0., 0., 1.)), "#000000");
        assert_eq!(hex(gpui_kit::hsla(0., 0., 0., 0.5)), "#00000080");
        let t = ThemeInput {
            background: gpui_kit::hsla(0., 0., 1., 1.),
            secondary: gpui_kit::hsla(0., 0., 0.95, 1.),
            muted: gpui_kit::hsla(0., 0., 0.9, 1.),
            foreground: gpui_kit::hsla(0., 0., 0.1, 1.),
            muted_foreground: gpui_kit::hsla(0., 0., 0.4, 1.),
            border: gpui_kit::hsla(0., 0., 0.85, 1.),
            ring: gpui_kit::hsla(0.6, 0.5, 0.5, 1.),
            info: gpui_kit::hsla(0.6, 0.5, 0.5, 1.),
            danger: gpui_kit::hsla(0., 0.6, 0.5, 1.),
            success: gpui_kit::hsla(0.33, 0.5, 0.4, 1.),
            warning: gpui_kit::hsla(0.1, 0.8, 0.5, 1.),
            primary: gpui_kit::hsla(0., 0., 0.1, 1.),
            primary_foreground: gpui_kit::hsla(0., 0., 1., 1.),
            font_sans: "Inter\"".into(),
            font_mono: "JetBrains Mono".into(),
            radius: 6.,
        };
        let v = theme_variables(&t);
        let get = |k: &str| v.iter().find(|(n, _)| *n == k).map(|(_, x)| x.clone()).unwrap();
        assert_eq!(get("--color-background-primary"), "#ffffff");
        assert_eq!(get("--color-text-inverse"), "#ffffff");
        assert_eq!(get("--font-sans"), "\"Inter\", system-ui, sans-serif");
        assert_eq!(get("--border-radius-md"), "6px");
    }

    #[test]
    fn physical_rect_rounds_edges() {
        let b = Bounds { origin: point(px(100.25), px(10.5)), size: size(px(300.5), px(200.)) };
        let r = PhysRect::from_bounds(b, 1.5);
        assert_eq!(r, PhysRect { x: 150, y: 16, w: 451, h: 300 });
        let r = PhysRect::from_bounds(b, 1.0);
        assert_eq!((r.x, r.w), (100, 301));
    }
}
