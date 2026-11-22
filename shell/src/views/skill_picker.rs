//! The `/` skill picker of the session message field. While the field holds only `/word`, it
//! lists the skills the session's agent can use: the names its backend reported at start
//! (plugin and user skills included) plus the project's skills, with their descriptions, and
//! Driver's own commands ([`BUILTINS`]: `/btw`).
//! Up/Down choose, Enter or Tab insert `/name `, Esc closes it until the text changes.

use gpui_kit::component::{v_flex, ActiveTheme as _};
use gpui_kit::prelude::*;
use gpui_kit::*;

#[derive(Clone, Debug, PartialEq)]
pub struct SkillChoice {
    pub name: String,
    pub description: String,
}

/// Rows shown at once.
const MAX_ROWS: usize = 8;

/// Commands of Driver itself, offered beside the skills (the session view handles them;
/// they never reach the agent as typed).
pub const BUILTINS: &[(&str, &str)] = &[("btw", "Ask a quick question without interrupting the agent")];

#[derive(Default)]
pub struct SkillPicker {
    /// From the session's backend init: every skill the agent sees.
    session: Vec<String>,
    /// The project's skills (`skill.list`): descriptions, and choices before the first init.
    known: Vec<SkillChoice>,
    /// `Store::instructions_rev` the known list was fetched at.
    pub known_rev: Option<u64>,
    pub selected: usize,
    /// The text Esc closed the picker for; it reopens once the text changes.
    dismissed: Option<String>,
}

impl SkillPicker {
    /// A later init of the same process reports no skills; keep the last real list.
    pub fn set_session(&mut self, names: &[String]) {
        if !names.is_empty() {
            self.session = names.to_vec();
        }
    }

    pub fn set_known(&mut self, known: Vec<SkillChoice>, rev: u64) {
        self.known = known;
        self.known_rev = Some(rev);
    }

    /// The word after `/` while the field holds nothing else.
    pub fn query(text: &str) -> Option<&str> {
        let rest = text.strip_prefix('/')?;
        (!rest.contains(char::is_whitespace)).then_some(rest)
    }

    pub fn dismiss(&mut self, text: &str) {
        self.dismissed = Some(text.to_string());
    }

    /// Choices for the field's text, best first; empty when the picker is closed.
    pub fn matches(&self, text: &str) -> Vec<SkillChoice> {
        let Some(q) = Self::query(text) else { return Vec::new() };
        if self.dismissed.as_deref() == Some(text) {
            return Vec::new();
        }
        let q = q.to_lowercase();
        let described = |name: &str| self.known.iter().find(|k| k.name == name).map(|k| k.description.clone()).unwrap_or_default();
        let mut all: Vec<SkillChoice> = self.session.iter().map(|n| SkillChoice { name: n.clone(), description: described(n) }).collect();
        all.extend(self.known.iter().filter(|k| !self.session.contains(&k.name)).cloned());
        for (name, description) in BUILTINS {
            if !all.iter().any(|c| c.name == *name) {
                all.push(SkillChoice { name: name.to_string(), description: description.to_string() });
            }
        }
        let mut ranked: Vec<(u8, SkillChoice)> = all
            .into_iter()
            .filter_map(|c| {
                let n = c.name.to_lowercase();
                let rank = if n.starts_with(&q) {
                    0
                } else if n.split([':', '-', '_']).any(|p| p.starts_with(&q)) {
                    1
                } else if n.contains(&q) {
                    2
                } else if !q.is_empty() && c.description.to_lowercase().contains(&q) {
                    3
                } else {
                    return None;
                };
                Some((rank, c))
            })
            .collect();
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
        ranked.into_iter().map(|(_, c)| c).take(MAX_ROWS).collect()
    }

    pub fn step(&mut self, delta: isize, len: usize) {
        if len > 0 {
            self.selected = (self.selected as isize + delta).rem_euclid(len as isize) as usize;
        }
    }

    /// The selected choice (clamped to what is shown).
    pub fn current(&self, matches: &[SkillChoice]) -> Option<SkillChoice> {
        matches.get(self.selected.min(matches.len().saturating_sub(1))).cloned()
    }
}

/// The list above the message field. `on_pick` gets the clicked row's name.
pub fn render_list(
    matches: &[SkillChoice],
    selected: usize,
    on_pick: impl Fn(&str, &mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let on_pick = std::rc::Rc::new(on_pick);
    let selected = selected.min(matches.len().saturating_sub(1));
    v_flex()
        .py_1()
        .border_b_1()
        .border_color(theme.border)
        .text_sm()
        .children(matches.iter().enumerate().map(|(ix, c)| {
            let name = c.name.clone();
            let on_pick = on_pick.clone();
            div()
                .id(("skill-choice", ix))
                .flex()
                .gap_3()
                .items_baseline()
                .mx_1()
                .px_2()
                .py_1()
                .rounded(theme.radius)
                .cursor_pointer()
                .when(ix == selected, |d| d.bg(theme.list_active))
                .hover(|d| d.bg(theme.list_hover))
                .on_click(move |_, window, cx| on_pick(&name, window, cx))
                .child(div().flex_none().font_family(theme.mono_font_family.clone()).text_color(theme.foreground).child(format!("/{}", c.name)))
                .child(div().flex_1().min_w_0().truncate().text_xs().text_color(theme.muted_foreground).child(c.description.clone()))
        }))
        .child(
            div()
                .px_3()
                .pt_1()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("↑↓ choose · Enter or Tab insert · Esc close"),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui_kit::*` brings GPUI's own `test` attribute into scope; use the standard one.
    use std::prelude::v1::test;

    fn picker() -> SkillPicker {
        let mut p = SkillPicker::default();
        p.set_session(&["release-notes".into(), "code-review".into(), "plugin:deploy".into()]);
        p.set_known(
            vec![
                SkillChoice { name: "release-notes".into(), description: "Write the release notes".into() },
                SkillChoice { name: "db-migrate".into(), description: "Add a schema migration".into() },
            ],
            1,
        );
        p
    }

    #[test]
    fn opens_only_on_a_leading_word() {
        let p = picker();
        assert_eq!(p.matches("/").len(), 5);
        assert_eq!(p.matches("/bt")[0].name, "btw");
        assert!(p.matches("hello /re").is_empty());
        assert!(p.matches("/release-notes now").is_empty());
    }

    #[test]
    fn ranks_prefix_then_part_then_description() {
        let p = picker();
        let names: Vec<_> = p.matches("/de").into_iter().map(|c| c.name).collect();
        assert_eq!(names, vec!["plugin:deploy", "code-review"]);
        let names: Vec<_> = p.matches("/migration").into_iter().map(|c| c.name).collect();
        assert_eq!(names, vec!["db-migrate"]);
        assert_eq!(p.matches("/rel")[0].description, "Write the release notes");
    }

    #[test]
    fn esc_closes_until_the_text_changes() {
        let mut p = picker();
        p.dismiss("/re");
        assert!(p.matches("/re").is_empty());
        assert!(!p.matches("/rel").is_empty());
    }
}
