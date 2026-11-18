//! One panel's WebView2 web view (wry child web view inside the GPUI window or a pop-out).
//!
//! Everything WebView2 reports (IPC, blocked navigations, keys, focus, crashes) is only queued
//! as a `WebEvent`; the GPUI side handles it later. No callback here touches GPUI state, so a
//! WebView2 event that arrives while GPUI is busy cannot re-enter it.
//!
//! Threading: `build` pumps window messages while WebView2 starts, and `Drop`, `reparent` and
//! focus changes send messages that can reach GPUI's window procedure. The host only calls
//! those outside any GPUI entity update (from a spawned task). `place`, `show`, `deliver` and
//! `eval` only touch the web view's own child window or post asynchronously; they are safe
//! anywhere, including during prepaint.

use std::borrow::Cow;
use std::cell::Cell;
use std::num::NonZeroIsize;
use std::sync::Arc;

use anyhow::Context as _;
use futures::channel::mpsc::UnboundedSender;
use parking_lot::Mutex;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    AcceleratorKeyPressedEventHandler, FocusChangedEventHandler, NavigationStartingEventHandler, ProcessFailedEventHandler,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, SetFocus, VK_CONTROL, VK_MENU, VK_SHIFT};
use windows::core::{Interface, PWSTR};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::http::{Request, Response, header};
use wry::raw_window_handle::{self as rwh, HasWindowHandle, RawWindowHandle};
use wry::{
    NewWindowResponse, PermissionResponse, Rect, Theme, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows,
    WebViewExtWindows,
};

use super::{HOST_URL, PhysRect, SCHEME, WebEvent, WebSpec, app_chord, frame_nav_allowed, is_host_url, serve};

/// A borrowed parent window for `build_as_child`.
struct Parent(isize);

impl HasWindowHandle for Parent {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        let hwnd = NonZeroIsize::new(self.0).ok_or(rwh::HandleError::Unavailable)?;
        let raw = RawWindowHandle::Win32(rwh::Win32WindowHandle::new(hwnd));
        // SAFETY: the parent window outlives this call (it is the window being drawn).
        Ok(unsafe { rwh::WindowHandle::borrow_raw(raw) })
    }
}

pub struct PanelWeb {
    webview: WebView,
    controller: ICoreWebView2Controller,
    _context: WebContext,
    pub browser_pid: u32,
    placed: Cell<Option<PhysRect>>,
    shown: Cell<Option<bool>>,
}

fn rect(r: PhysRect) -> Rect {
    Rect { position: PhysicalPosition::new(r.x, r.y).into(), size: PhysicalSize::new(r.w.max(1), r.h.max(1)).into() }
}

fn rgba((r, g, b): (u8, u8, u8)) -> wry::RGBA {
    (r, g, b, 255)
}

impl PanelWeb {
    /// Creates the web view and starts loading the host page. Pumps window messages: call it
    /// outside GPUI updates.
    pub fn build(spec: WebSpec) -> anyhow::Result<Self> {
        let WebSpec { parent, data_dir, pages, events, dark, bg, bounds, visible } = spec;
        std::fs::create_dir_all(&data_dir).with_context(|| format!("creating {}", data_dir.display()))?;
        let mut context = WebContext::new(Some(data_dir));
        // Callbacks that must be Send + Sync get the sender behind a mutex.
        let shared_tx = Arc::new(Mutex::new(events.clone()));

        let protocol = {
            let pages = pages.clone();
            let tx = shared_tx.clone();
            move |_id: wry::WebViewId, req: Request<Vec<u8>>| -> Response<Cow<'static, [u8]>> {
                let uri = req.uri().to_string();
                let served = serve(&pages.lock(), req.method().as_str(), &uri);
                if served.status != 200 {
                    let _ = tx.lock().unbounded_send(WebEvent::Blocked { what: "protocol", url: format!("{} {uri} -> {}", req.method(), served.status) });
                }
                let mut b = Response::builder()
                    .status(served.status)
                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .header(header::CACHE_CONTROL, "no-store")
                    .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                    .header(header::REFERRER_POLICY, "no-referrer");
                if let Some(csp) = served.csp {
                    b = b.header(header::CONTENT_SECURITY_POLICY, csp);
                }
                b.body(Cow::Owned(served.body.into_bytes())).unwrap_or_else(|_| Response::new(Cow::Borrowed(&[][..])))
            }
        };

        let ipc_tx = events.clone();
        let nav_tx = events.clone();
        let win_tx = events.clone();
        let dl_tx = events.clone();
        let perm_tx = shared_tx.clone();

        let builder = WebViewBuilder::new_with_web_context(&mut context)
            .with_custom_protocol(SCHEME.to_string(), protocol)
            .with_url(HOST_URL)
            .with_ipc_handler(move |req: Request<String>| {
                let source = req.uri().to_string();
                let _ = ipc_tx.unbounded_send(WebEvent::Ipc { source, body: req.into_body() });
            })
            .with_navigation_handler(move |url: String| {
                let ok = is_host_url(&url);
                if !ok {
                    let _ = nav_tx.unbounded_send(WebEvent::Blocked { what: "nav", url });
                }
                ok
            })
            .with_new_window_req_handler(move |url, _features| {
                let _ = win_tx.unbounded_send(WebEvent::Blocked { what: "new-window", url });
                NewWindowResponse::Deny
            })
            .with_download_started_handler(move |url, _path| {
                let _ = dl_tx.unbounded_send(WebEvent::Blocked { what: "download", url });
                false
            })
            .with_permission_handler(move |kind| {
                let _ = perm_tx.lock().unbounded_send(WebEvent::Blocked { what: "permission", url: format!("{kind:?}") });
                PermissionResponse::Deny
            })
            .with_devtools(cfg!(debug_assertions))
            .with_hotkeys_zoom(false)
            .with_clipboard(false)
            .with_focused(false)
            .with_visible(visible)
            .with_bounds(rect(bounds))
            .with_background_color(rgba(bg))
            .with_https_scheme(true)
            .with_browser_accelerator_keys(cfg!(debug_assertions))
            .with_default_context_menus(cfg!(debug_assertions))
            .with_theme(if dark { Theme::Dark } else { Theme::Light });

        clip_children(parent);
        let webview = builder.build_as_child(&Parent(parent)).context("creating the WebView2 web view")?;
        let controller = webview.controller();
        let core = webview.webview();
        let mut browser_pid = 0u32;
        unsafe {
            let _ = core.BrowserProcessId(&mut browser_pid);
            harden(&core, &controller);
            watch(&core, &controller, pages, events).context("registering WebView2 events")?;
        }
        Ok(Self { webview, controller, _context: context, browser_pid, placed: Cell::new(Some(bounds)), shown: Cell::new(Some(visible)) })
    }

    /// Moves/resizes the web view (physical pixels in the parent's client area), if changed.
    pub fn place(&self, r: PhysRect) {
        if self.placed.get() != Some(r) {
            self.placed.set(Some(r));
            let _ = self.webview.set_bounds(rect(r));
        }
    }

    pub fn show(&self, visible: bool) {
        if self.shown.get() != Some(visible) {
            self.shown.set(Some(visible));
            let _ = self.webview.set_visible(visible);
        }
    }

    /// Hands one JSON-RPC message to the host page, which posts it to the proxy frame.
    pub fn deliver(&self, msg: &serde_json::Value) -> bool {
        let Ok(json) = serde_json::to_string(msg) else { return false };
        self.webview.evaluate_script(&format!("window.__drv && window.__drv.deliver({json})")).is_ok()
    }

    pub fn reload(&self) {
        let _ = self.webview.reload();
    }

    pub fn set_theme(&self, dark: bool, bg: (u8, u8, u8)) {
        let _ = self.webview.set_theme(if dark { Theme::Dark } else { Theme::Light });
        let _ = self.webview.set_background_color(rgba(bg));
    }

    /// Moves the web view into another window (dock <-> pop-out). Sends window messages: call
    /// outside GPUI updates. The next `place` sets the bounds for the new parent.
    pub fn reparent(&self, hwnd: isize) -> anyhow::Result<()> {
        clip_children(hwnd);
        self.webview.reparent(hwnd).context("reparenting the web view")?;
        self.placed.set(None);
        Ok(())
    }

    /// Gives the web view the keyboard. Call outside GPUI updates.
    pub fn focus(&self) {
        let _ = self.webview.focus();
    }

    /// The parent window moved: WebView2 places its own popups (select lists, tooltips) from this.
    pub fn parent_moved(&self) {
        unsafe {
            let _ = self.controller.NotifyParentWindowPositionChanged();
        }
    }
}

/// Settings wry does not expose. Each is best effort (older runtimes lack some interfaces).
unsafe fn harden(core: &ICoreWebView2, controller: &ICoreWebView2Controller) {
    unsafe {
        if let Ok(s) = core.Settings() {
            let _ = s.SetIsStatusBarEnabled(false);
            let _ = s.SetAreHostObjectsAllowed(false);
            let _ = s.SetAreDefaultScriptDialogsEnabled(false);
            if let Ok(s5) = s.cast::<ICoreWebView2Settings5>() {
                let _ = s5.SetIsPinchZoomEnabled(false);
            }
            if let Ok(s6) = s.cast::<ICoreWebView2Settings6>() {
                let _ = s6.SetIsSwipeNavigationEnabled(false);
            }
        }
        if let Ok(c4) = controller.cast::<ICoreWebView2Controller4>() {
            // No files dropped onto a panel (it would navigate or read them).
            let _ = c4.SetAllowExternalDrop(false);
        }
        if let Ok(p6) = core.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()).and_then(|p| p.cast::<ICoreWebView2Profile6>()) {
            let _ = p6.SetIsGeneralAutofillEnabled(false);
            let _ = p6.SetIsPasswordAutosaveEnabled(false);
        }
    }
}

unsafe fn watch(
    core: &ICoreWebView2,
    controller: &ICoreWebView2Controller,
    pages: Arc<Mutex<super::Pages>>,
    events: UnboundedSender<WebEvent>,
) -> windows::core::Result<()> {
    let mut token = 0i64;
    unsafe {
        // Frames: only the proxy page, blank documents and declared frame sources.
        let tx = events.clone();
        core.add_FrameNavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut uri = PWSTR::null();
                args.Uri(&mut uri)?;
                let uri = webview2_com::take_pwstr(uri);
                let allowed = {
                    let p = pages.lock();
                    frame_nav_allowed(&uri, &p.slug, &p.frame_sources)
                };
                if !allowed {
                    args.SetCancel(true)?;
                    let _ = tx.unbounded_send(WebEvent::Blocked { what: "frame-nav", url: uri });
                }
                Ok(())
            })),
            &mut token,
        )?;

        let tx = events.clone();
        core.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                args.ProcessFailedKind(&mut kind)?;
                let _ = tx.unbounded_send(WebEvent::ProcessFailed(kind.0));
                Ok(())
            })),
            &mut token,
        )?;

        // App shortcuts keep working while the panel has the keyboard; the rest stays with it.
        let tx = events.clone();
        controller.add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                args.KeyEventKind(&mut kind)?;
                if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN && kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN {
                    return Ok(());
                }
                let mut vk = 0u32;
                args.VirtualKey(&mut vk)?;
                let down = |k: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY| GetKeyState(k.0 as i32) < 0;
                if let Some(chord) = app_chord(down(VK_CONTROL), down(VK_SHIFT), down(VK_MENU), vk) {
                    args.SetHandled(true)?;
                    let mut status = COREWEBVIEW2_PHYSICAL_KEY_STATUS::default();
                    let repeat = args.PhysicalKeyStatus(&mut status).is_ok() && status.WasKeyDown.as_bool();
                    if !repeat {
                        let _ = tx.unbounded_send(WebEvent::Key(chord));
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;

        let tx = events.clone();
        controller.add_GotFocus(
            &FocusChangedEventHandler::create(Box::new(move |_, _| {
                let _ = tx.unbounded_send(WebEvent::Focus(true));
                Ok(())
            })),
            &mut token,
        )?;
        let tx = events;
        controller.add_LostFocus(
            &FocusChangedEventHandler::create(Box::new(move |_, _| {
                let _ = tx.unbounded_send(WebEvent::Focus(false));
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// The native window of a GPUI window.
pub fn hwnd_of(window: &gpui_kit::Window) -> Option<isize> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

/// Keeps the parent's repaints out of the web view's child windows. GPUI invalidates its windows
/// on every vblank (300 per second on a 300 Hz display). Without `WS_CLIPCHILDREN` each of those
/// also invalidates the docked web view's windows, whose paint messages run on the UI thread.
fn clip_children(hwnd: isize) {
    use windows::Win32::UI::WindowsAndMessaging::{GWL_STYLE, GetWindowLongPtrW, SetWindowLongPtrW, WS_CLIPCHILDREN};
    let hwnd = HWND(hwnd as _);
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        if style & WS_CLIPCHILDREN.0 as isize == 0 {
            SetWindowLongPtrW(hwnd, GWL_STYLE, style | WS_CLIPCHILDREN.0 as isize);
        }
    }
}

/// Moves the keyboard to a window of this app (back from a web view). Sends focus messages:
/// call outside GPUI updates.
pub fn set_focus_hwnd(hwnd: isize) {
    unsafe {
        let _ = SetFocus(Some(HWND(hwnd as _)));
    }
}
