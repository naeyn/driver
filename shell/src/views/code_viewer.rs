//! Read-only viewer for the files of a plugin folder (activation requests, the Plugins view):
//! a file list and the selected file's text. Files are read through the core (`plugin_file`),
//! checked against the hash in the listing, never executed or edited here.

use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::common::*;
use crate::assets::X;
use crate::core::{CoreError, PluginFiles, PLUGIN_CHANGED};
use crate::store::Store;
use driver_proto::gateway::PluginFile;

pub struct CodeViewer {
    store: Entity<Store>,
    from: PluginFiles,
    files: Vec<PluginFile>,
    selected: usize,
    text: Option<Result<String, String>>,
    key: SharedString,
    load: Option<Task<()>>,
}

impl CodeViewer {
    pub fn new(store: Entity<Store>, key: impl Into<SharedString>, from: PluginFiles, files: Vec<PluginFile>, cx: &mut Context<Self>) -> Self {
        // Manifest first, then code, then the rest; the order the user wants to read them in.
        let mut files = files;
        files.sort_by_key(|f| (f.path != "plugin.toml", !is_code(&f.path), f.path.clone()));
        let mut this = Self { store, from, files, selected: 0, text: None, key: key.into(), load: None };
        this.select(0, cx);
        this
    }

    pub fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(f) = self.files.get(ix) else { return };
        self.selected = ix;
        self.text = None;
        let fut = self.store.read(cx).core().plugin_file(self.from.clone(), f.clone());
        self.load = Some(cx.spawn(async move |this, cx| {
            let r = fut.await;
            this.update(cx, |this, cx| {
                let changed = r.as_ref().err().and_then(|e| e.downcast_ref::<CoreError>()).is_some_and(|e| e.code == PLUGIN_CHANGED);
                if changed {
                    // The request (inbox) is refetched by the client; the Plugins view needs the
                    // listing again.
                    this.store.update(cx, |s, cx| s.refresh_plugins(cx));
                }
                this.text = Some(r.map_err(|e| read_error(&e)));
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

}

/// What the viewer says when a file cannot be shown.
fn read_error(e: &anyhow::Error) -> String {
    match e.downcast_ref::<CoreError>().map(|c| c.code) {
        Some(PLUGIN_CHANGED) => "This file changed after the list was made, so it is not shown. The list is being reloaded: review the new version before you approve.".into(),
        Some(1004) => "The core no longer lists this file: the plugin was removed or the file renamed.".into(),
        _ => format!("Could not read the file: {e}"),
    }
}

fn is_code(path: &str) -> bool {
    let ext = path.rsplit('.').next().unwrap_or("");
    matches!(ext, "js" | "mjs" | "cjs" | "ts" | "py" | "ps1" | "cmd" | "bat" | "sh" | "rs" | "go" | "rb" | "lua")
}

fn size_label(bytes: u64) -> String {
    if bytes < 1024 { format!("{bytes} B") } else { format!("{:.1} KiB", bytes as f64 / 1024.) }
}

impl Render for CodeViewer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let mut list = v_flex().w(px(220.)).flex_none().gap_0p5().py_1();
        for (i, f) in self.files.iter().enumerate() {
            let selected = i == self.selected;
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!("{}-file-{i}", self.key)))
                    .px_2()
                    .py_0p5()
                    .gap_1p5()
                    .rounded(theme.radius)
                    .cursor_pointer()
                    .text_xs()
                    .when(selected, |d| d.bg(theme.list_active))
                    .hover(|s| s.bg(theme.list_hover))
                    .child(Icon::new(if is_code(&f.path) { X::FileCode } else { X::ScrollText }).xsmall().text_color(theme.muted_foreground))
                    .child(div().flex_1().min_w_0().truncate().font_family(theme.mono_font_family.clone()).child(f.path.clone()))
                    .child(div().flex_none().text_color(theme.muted_foreground).child(size_label(f.size)))
                    .on_click(cx.listener(move |this, _, _, cx| this.select(i, cx))),
            );
        }
        let body = match &self.text {
            None => div().p_3().text_sm().text_color(theme.muted_foreground).child("Reading...").into_any_element(),
            Some(Err(e)) => div().p_3().text_sm().whitespace_normal().text_color(theme.danger).child(e.clone()).into_any_element(),
            Some(Ok(t)) => code_block(numbered(t), cx).into_any_element(),
        };
        // Wraps: in a narrow pane (a panel docked next to it) the code goes below the file list
        // instead of being squeezed to a word per line.
        h_flex()
            .flex_wrap()
            .items_start()
            .gap_2()
            .p_1()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .child(list)
            .child(
                v_flex()
                    .id(SharedString::from(format!("{}-text", self.key)))
                    .flex_1()
                    .min_w(px(280.))
                    .max_h(px(420.))
                    .overflow_y_scroll()
                    .child(div().px_1().py_0p5().text_xs().text_color(theme.muted_foreground).child("Read-only. This is the code the plugin's server runs as you."))
                    .child(body),
            )
    }
}

/// Prefixes line numbers (the viewer is for reading code that will run).
fn numbered(text: &str) -> String {
    let n = text.lines().count().max(1);
    let w = n.to_string().len();
    text.lines().enumerate().map(|(i, l)| format!("{:>w$}  {l}", i + 1)).collect::<Vec<_>>().join("\n")
}
