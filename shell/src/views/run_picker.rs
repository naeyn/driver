//! Backend and model pickers for tool sessions (audit, import, reference extraction), defaulting
//! from the project settings.

use gpui_kit::component::{
    ActiveTheme as _, IndexPath, Sizable as _, h_flex,
    select::{Select, SelectState},
};
use gpui_kit::*;

use super::start_session::MODELS;
use crate::core::*;
use crate::store::Store;

pub struct RunPicker {
    backend: Entity<SelectState<Vec<SharedString>>>,
    model: Entity<SelectState<Vec<SharedString>>>,
}

impl RunPicker {
    pub fn new(store: &Entity<Store>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = store.read(cx).project.as_ref().map(|p| p.settings.clone());
        let backend_ix = settings.as_ref().and_then(|s| Backend::ALL.iter().position(|b| *b == s.default_backend)).unwrap_or(0);
        let model_ix = settings.as_ref().and_then(|s| MODELS.iter().position(|m| *m == s.default_model)).unwrap_or(0);
        let backends: Vec<SharedString> = Backend::ALL.iter().map(|b| b.label().into()).collect();
        let models: Vec<SharedString> = MODELS.iter().map(|m| if *m == "default" { "Default model".into() } else { (*m).into() }).collect();
        let backend = cx.new(|cx| SelectState::new(backends, Some(IndexPath::new(backend_ix)), window, cx));
        let model = cx.new(|cx| SelectState::new(models, Some(IndexPath::new(model_ix)), window, cx));
        Self { backend, model }
    }

    pub fn spec(&self, cx: &App) -> RunSpec {
        let backend = self.backend.read(cx).selected_index(cx).and_then(|i| Backend::ALL.get(i.row).copied()).unwrap_or(Backend::ClaudeCode);
        let model = self.model.read(cx).selected_index(cx).and_then(|i| MODELS.get(i.row)).unwrap_or(&"default").to_string();
        RunSpec { backend, model }
    }
}

impl Render for RunPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .gap_2()
            .text_color(cx.theme().foreground)
            .child(div().w(px(150.)).child(Select::new(&self.backend).small()))
            .child(div().w(px(150.)).child(Select::new(&self.model).small()))
    }
}
