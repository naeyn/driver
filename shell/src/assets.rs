//! Asset source: GPUI Kit's default component icons plus the few extra Lucide icons the shell
//! uses. Only the listed SVGs are embedded.

use std::borrow::Cow;

use gpui_kit::*;

/// Extra icons; refer to them as `X::Name` (the full Lucide catalog enum).
pub use gpui_kit::assets::IconName as X;

gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        GitBranch,
        Activity,
        CircleArrowDown,
        GitMerge,
        GitPullRequest,
        GitCompare,
        Pencil,
        MessageSquare,
        MessageSquareText,
        ShieldAlert,
        ShieldQuestionMark,
        ShieldCheck,
        Brain,
        Wrench,
        CircleStop,
        Hand,
        Send,
        Terminal,
        Keyboard,
        Command,
        Clock,
        Coins,
        FileDiff,
        FileCode,
        ArrowLeftRight,
        LogIn,
        LogOut,
        Power,
        Trash,
        Archive,
        ListChecks,
        Sparkles,
        CirclePlay,
        OctagonX,
        ScrollText,
        FolderGit2,
        Save,
        CornerDownLeft,
        Workflow,
        ChevronsDownUp,
        ListTree,
        Info,
        RotateCcw,
        Square,
        TextWrap,
        Handshake,
        Plug,
        Unplug,
        TriangleAlert,
        Puzzle,
        Lightbulb,
        FilePen,
        Library,
        Download,
        Upload,
        Gauge,
        CirclePause,
        Blocks,
        SquareArrowOutUpRight,
        Import,
        CircleArrowUp,
        ListTodo,
        SquarePen,
        ClipboardCheck,
        KeyRound,
        FolderTree,
        AppWindow,
        PanelRightClose,
        RotateCcwClock,
        PanelBottom,
        PanelRight,
        ExternalLink,
        Cpu,
        FileText,
        BookOpen,
        Ban,
        CircleCheck,
        SquareCheck,
        SquareKanban,
        SquarePlus,
        MessageCircleQuestionMark,
        Eye,
        EyeOff,
        Layers,
        Briefcase,
    ]
);

pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui_kit::*` brings GPUI's own `test` attribute into scope; use the standard one.
    use std::prelude::v1::test;

    /// Every `X::Name` icon the shell's source refers to is embedded (a missing one renders as
    /// nothing, silently).
    #[test]
    fn every_used_icon_is_embedded() {
        fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).expect("read src").flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(std::fs::read_to_string(&p).expect("read file"));
                }
            }
        }
        let mut sources = Vec::new();
        walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut sources);
        let mut used = std::collections::BTreeSet::new();
        for src in &sources {
            for (i, _) in src.match_indices("X::") {
                if i > 0 && src.as_bytes()[i - 1].is_ascii_alphanumeric() {
                    continue;
                }
                let name: String = src[i + 3..].chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
                used.insert(name);
            }
        }
        let mut missing = Vec::new();
        let mut checked = 0;
        for icon in X::ALL {
            let name = format!("{icon:?}");
            if used.contains(&name) {
                checked += 1;
                if AppAssets.load(&icon.path()).ok().flatten().is_none() {
                    missing.push(name);
                }
            }
        }
        assert!(checked > 20, "found only {checked} icon uses");
        assert!(missing.is_empty(), "add these to icon_assets! in assets.rs: {missing:?}");
    }
}
