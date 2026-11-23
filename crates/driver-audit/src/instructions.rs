//! The project's instructions as one set: guidelines, skills, checks and the manual
//! guide, with the raw text of every file (for dead-reference scans, "already
//! documented" tests and audit briefs) and which paths each one covers (for
//! correction hints).

use std::collections::BTreeMap;
use std::path::Path;

use driver_proto::audit::{InstructionKind, InstructionRef, ProposalTarget};
use globset::{Glob, GlobSet, GlobSetBuilder};

use crate::checks::{self, CHECKS_DIR};
use crate::deadref::{self, Mention, TextMode};
use crate::fsutil::{self, RepoIndex};
use crate::guidelines::{self, GUIDELINES_DIR};
use crate::skills::{self, SKILLS_DIR, SKILL_FILE};
use crate::text;

/// The manual guide (spec: "manual.md").
pub const MANUAL_FILE: &str = ".driver/manual.md";
/// `checks.toml`, repository-relative.
pub const CHECKS_CONFIG_PATH: &str = ".driver/checks/checks.toml";
/// Files larger than this are not read into the set.
pub const MAX_DOC_FILE_BYTES: u64 = 256 * 1024;
/// Files read per skill.
pub const MAX_DOC_FILES: usize = 50;

const PROSE_EXTS: &[&str] = &["md", "markdown", "txt"];

/// One file of an instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocFile {
    /// Repository-relative, `/` separators.
    pub path: String,
    /// Folder relative references in the file resolve against (repository-relative).
    pub base_dir: String,
    /// Content, LF line endings.
    pub text: String,
    pub mode: TextMode,
}

/// A guideline, skill, check or the manual guide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionDoc {
    pub kind: InstructionKind,
    /// Guideline: file stem; skill: folder name; check: file name; manual: `manual`.
    pub name: String,
    /// The main file first (guideline, SKILL.md, check script, manual.md).
    pub files: Vec<DocFile>,
    /// Globs from `applies_to` (guideline and skill front matter, checks.toml).
    pub applies_to: Vec<String>,
    /// Skill description, check description.
    pub description: Option<String>,
    /// Check rule (checks.toml).
    pub rule: Option<String>,
    pub problems: Vec<String>,
}

impl InstructionDoc {
    pub fn reference(&self) -> InstructionRef {
        InstructionRef {
            kind: self.kind,
            name: self.name.clone(),
        }
    }

    /// Text of the main file.
    pub fn main_text(&self) -> &str {
        self.files.first().map(|f| f.text.as_str()).unwrap_or("")
    }

    /// Repository-relative path of the main file.
    pub fn main_path(&self) -> String {
        self.files
            .first()
            .map(|f| f.path.clone())
            .unwrap_or_else(|| instruction_path(self.kind, &self.name).unwrap_or_default())
    }
}

/// Repository-relative path of an instruction's main file.
pub fn instruction_path(kind: InstructionKind, name: &str) -> Option<String> {
    match kind {
        InstructionKind::Guideline => Some(format!("{GUIDELINES_DIR}/{name}.md")),
        InstructionKind::Skill => Some(format!("{SKILLS_DIR}/{name}/{SKILL_FILE}")),
        InstructionKind::Check => Some(format!("{CHECKS_DIR}/{name}")),
        InstructionKind::ManualGuide => Some(MANUAL_FILE.to_string()),
        InstructionKind::WorkingAgreement => None,
    }
}

/// The instruction a proposal target names.
pub fn target_ref(t: &ProposalTarget) -> InstructionRef {
    let (kind, name) = match t {
        ProposalTarget::Skill { name } => (InstructionKind::Skill, name.clone()),
        ProposalTarget::Guideline { name } => (InstructionKind::Guideline, name.clone()),
        ProposalTarget::Check { name } => (InstructionKind::Check, name.clone()),
        ProposalTarget::ManualGuide => (InstructionKind::ManualGuide, "manual".to_string()),
        ProposalTarget::WorkingAgreement => {
            (InstructionKind::WorkingAgreement, "agreement".to_string())
        }
    };
    InstructionRef { kind, name }
}

/// All instructions of a project.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstructionSet {
    /// Guidelines (in render order), skills, checks, manual.
    pub docs: Vec<InstructionDoc>,
    /// Text of `.driver/checks/checks.toml`, when present.
    pub checks_toml: Option<String>,
}

fn read_text(path: &Path) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if fsutil::is_link(&meta) || !meta.is_file() {
        return Err("not a regular file".into());
    }
    if meta.len() > MAX_DOC_FILE_BYTES {
        return Err(format!("larger than {MAX_DOC_FILE_BYTES} bytes (not read)"));
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&bytes).replace("\r\n", "\n"))
}

fn ext_lower(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

impl InstructionSet {
    /// Read the instructions under `project_root`. Unreadable files become problems.
    pub fn load(project_root: &Path) -> InstructionSet {
        let mut set = InstructionSet::default();
        // guidelines
        if let Ok(gs) = guidelines::load_guidelines(project_root) {
            for g in gs {
                let path = format!("{GUIDELINES_DIR}/{}", g.file);
                let mut problems = g.problems.clone();
                let mut files = Vec::new();
                match read_text(&project_root.join(GUIDELINES_DIR).join(&g.file)) {
                    Ok(t) => files.push(DocFile {
                        path,
                        base_dir: GUIDELINES_DIR.to_string(),
                        text: t,
                        mode: TextMode::Prose,
                    }),
                    Err(e) => problems.push(format!("{}: {e}", g.file)),
                }
                set.docs.push(InstructionDoc {
                    kind: InstructionKind::Guideline,
                    name: g.name,
                    files,
                    applies_to: g.applies_to,
                    description: None,
                    rule: None,
                    problems,
                });
            }
        }
        // skills
        for s in skills::list_skills(&project_root.join(SKILLS_DIR)) {
            let base = format!("{SKILLS_DIR}/{}", s.name);
            let mut problems = s.problems.clone();
            let mut files = Vec::new();
            let mut rels: Vec<&str> = s.files.iter().map(|f| f.rel.as_str()).collect();
            // SKILL.md first
            rels.sort_by_key(|r| (*r != SKILL_FILE, r.to_string()));
            for rel in rels {
                if files.len() >= MAX_DOC_FILES {
                    problems.push(format!("more than {MAX_DOC_FILES} files; the rest is not scanned"));
                    break;
                }
                let ext = ext_lower(rel);
                let mode = if PROSE_EXTS.contains(&ext.as_str()) {
                    TextMode::Prose
                } else if checks::CHECK_EXTENSIONS.contains(&ext.as_str())
                    || ["ts", "rb", "pl"].contains(&ext.as_str())
                {
                    TextMode::Script
                } else {
                    continue;
                };
                let Ok(parts) = fsutil::validate_rel_path(rel) else { continue };
                match read_text(&fsutil::join_parts(&s.dir, &parts)) {
                    Ok(t) => files.push(DocFile {
                        path: format!("{base}/{rel}"),
                        base_dir: match rel.rsplit_once('/') {
                            Some((d, _)) => format!("{base}/{d}"),
                            None => base.clone(),
                        },
                        text: t,
                        mode,
                    }),
                    Err(e) => problems.push(format!("{rel}: {e}")),
                }
            }
            let (applies_to, description) = match &s.doc {
                Some(d) => (d.front_matter.list("applies_to"), Some(d.description.clone())),
                None => (Vec::new(), None),
            };
            set.docs.push(InstructionDoc {
                kind: InstructionKind::Skill,
                name: s.name,
                files,
                applies_to,
                description,
                rule: None,
                problems,
            });
        }
        // checks
        let disc = checks::discover_checks(project_root, 120);
        set.checks_toml = disc.config_text.map(|t| t.replace("\r\n", "\n"));
        for c in disc.checks {
            let mut problems = c.info.problems.clone();
            let mut files = Vec::new();
            match read_text(&c.path) {
                Ok(t) => files.push(DocFile {
                    path: format!("{CHECKS_DIR}/{}", c.info.file),
                    base_dir: CHECKS_DIR.to_string(),
                    text: t,
                    mode: TextMode::Script,
                }),
                Err(e) => problems.push(format!("{}: {e}", c.info.file)),
            }
            set.docs.push(InstructionDoc {
                kind: InstructionKind::Check,
                name: c.info.file.clone(),
                files,
                applies_to: c.info.applies_to.clone(),
                description: c.info.description.clone(),
                rule: c.info.rule.clone(),
                problems,
            });
        }
        // manual guide
        let manual = project_root.join(MANUAL_FILE);
        if manual.exists() {
            let mut problems = Vec::new();
            let mut files = Vec::new();
            match read_text(&manual) {
                Ok(t) => files.push(DocFile {
                    path: MANUAL_FILE.to_string(),
                    base_dir: ".driver".to_string(),
                    text: t,
                    mode: TextMode::Prose,
                }),
                Err(e) => problems.push(format!("manual.md: {e}")),
            }
            set.docs.push(InstructionDoc {
                kind: InstructionKind::ManualGuide,
                name: "manual".into(),
                files,
                applies_to: Vec::new(),
                description: None,
                rule: None,
                problems,
            });
        }
        set
    }

    pub fn get(&self, r: &InstructionRef) -> Option<&InstructionDoc> {
        self.docs.iter().find(|d| d.kind == r.kind && d.name == r.name)
    }

    pub fn refs(&self) -> Vec<InstructionRef> {
        self.docs.iter().map(InstructionDoc::reference).collect()
    }

    pub fn of_kind(&self, kind: InstructionKind) -> impl Iterator<Item = &InstructionDoc> {
        self.docs.iter().filter(move |d| d.kind == kind)
    }

    /// The first prose instruction (guideline, skill, manual) that contains `needle`
    /// (case-insensitive, whitespace collapsed). Checks do not count: a script that
    /// runs a command does not tell the agent to.
    pub fn documented_in(&self, needle: &str) -> Option<InstructionRef> {
        let n = text::one_line(needle).to_lowercase();
        if n.is_empty() {
            return None;
        }
        self.docs
            .iter()
            .filter(|d| d.kind != InstructionKind::Check)
            .find(|d| {
                d.files
                    .iter()
                    .filter(|f| f.mode == TextMode::Prose)
                    .any(|f| text::one_line(&f.text).to_lowercase().contains(&n))
            })
            .map(InstructionDoc::reference)
    }

    /// Content hash of an instruction's main file (`None` when absent).
    pub fn main_hash(&self, r: &InstructionRef) -> Option<String> {
        self.get(r)
            .and_then(|d| d.files.first())
            .map(|f| text::content_hash(&f.text))
    }
}

// ---------------------------------------------------------------------------
// coverage

#[derive(Clone, Debug)]
enum CoverRule {
    /// The globs, and why they cover a path (the `applies_to` they came from).
    Globs(GlobSet, String),
    /// Mentioned paths, each with where it is mentioned first.
    Paths {
        files: BTreeMap<String, String>,
        /// Directory prefixes, without trailing `/`.
        dirs: BTreeMap<String, String>,
    },
}

/// An instruction covering a path, and why: its `applies_to` globs, or the line that
/// mentions the path (e.g. "`.driver/manual.md` line 55 mentions `research/`").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cover {
    pub instruction: InstructionRef,
    pub why: String,
}

/// Which instructions cover a path: `applies_to` globs when an instruction has them,
/// else the repository paths its text mentions (a mentioned file covers itself, a
/// mentioned directory everything below it). An instruction with neither covers
/// nothing (a general guideline does not make every correction about it).
#[derive(Clone, Debug, Default)]
pub struct Coverage {
    entries: Vec<(InstructionRef, CoverRule)>,
}

impl Coverage {
    /// `repo` decides whether a mentioned path is a file or a directory; without it,
    /// a last component with an extension is a file, anything else a directory.
    pub fn build(set: &InstructionSet, repo: Option<&RepoIndex>) -> Coverage {
        let mut entries = Vec::new();
        for d in &set.docs {
            let r = d.reference();
            if !d.applies_to.is_empty() {
                let mut b = GlobSetBuilder::new();
                let mut n = 0;
                for g in &d.applies_to {
                    if let Ok(g) = Glob::new(g) {
                        b.add(g);
                        n += 1;
                    }
                }
                if n > 0 {
                    if let Ok(gs) = b.build() {
                        let src = d.files.first().map(|f| f.path.as_str()).unwrap_or(&d.name);
                        let why = format!("`{src}` applies to `{}`", d.applies_to.join("`, `"));
                        entries.push((r, CoverRule::Globs(gs, why)));
                        continue;
                    }
                }
            }
            let mut files = BTreeMap::new();
            let mut dirs = BTreeMap::new();
            for f in &d.files {
                for m in deadref::extract_mentions(&f.text, f.mode) {
                    let Mention::Path { text, line, .. } = m else { continue };
                    let why = format!("`{}` line {line} mentions `{text}`", f.path);
                    let Some(cp) = deadref::clean_path(&text) else { continue };
                    let mut cands = Vec::new();
                    if cp.explicit {
                        if let Some(c) = fsutil::normalize_rel(&format!("{}/{}", f.base_dir, cp.path)) {
                            cands.push(c);
                        }
                    } else {
                        if let Some(c) = fsutil::normalize_rel(&cp.path) {
                            cands.push(c);
                        }
                        if let Some(c) = fsutil::normalize_rel(&format!("{}/{}", f.base_dir, cp.path)) {
                            cands.push(c);
                        }
                    }
                    for c in cands {
                        if c.is_empty() || c.starts_with(".driver/") {
                            continue;
                        }
                        match repo {
                            Some(idx) => {
                                if idx.has_file(&c) {
                                    files.entry(c).or_insert_with(|| why.clone());
                                    break;
                                }
                                if idx.has_dir(&c) {
                                    dirs.entry(c).or_insert_with(|| why.clone());
                                    break;
                                }
                            }
                            None => {
                                let last = c.rsplit('/').next().unwrap_or(&c);
                                if cp.dir || !last.contains('.') {
                                    dirs.entry(c).or_insert_with(|| why.clone());
                                } else {
                                    files.entry(c).or_insert_with(|| why.clone());
                                }
                                break;
                            }
                        }
                    }
                }
            }
            if !files.is_empty() || !dirs.is_empty() {
                entries.push((r, CoverRule::Paths { files, dirs }));
            }
        }
        Coverage { entries }
    }

    /// Instructions covering a repository-relative path (`/` or `\` separators).
    pub fn covering(&self, path: &str) -> Vec<InstructionRef> {
        self.covering_why(path).into_iter().map(|c| c.instruction).collect()
    }

    /// [`Self::covering`], with why each instruction covers the path.
    pub fn covering_why(&self, path: &str) -> Vec<Cover> {
        let p = path.replace('\\', "/");
        let p = p.trim_start_matches("./");
        self.entries
            .iter()
            .filter_map(|(r, rule)| {
                let why = match rule {
                    CoverRule::Globs(g, why) => g.is_match(p).then(|| why.clone()),
                    CoverRule::Paths { files, dirs } => files.get(p).cloned().or_else(|| {
                        dirs.iter()
                            .find(|(d, _)| {
                                p.len() > d.len() && p.starts_with(d.as_str()) && p.as_bytes()[d.len()] == b'/'
                            })
                            .map(|(_, why)| why.clone())
                    }),
                }?;
                Some(Cover { instruction: r.clone(), why })
            })
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    pub(crate) fn sample_project() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        write(r, ".driver/guidelines/rust.md", "---\ntitle: Rust\napplies_to: [\"crates/**/*.rs\"]\n---\nUse `thiserror`. Run `cargo test -p core`.\r\n");
        write(r, ".driver/guidelines/web.md", "# Web\n\nComponents live in `web/src/components/`; the entry is `web/src/main.ts`.\n");
        write(r, ".driver/guidelines/style.md", "# Style\n\nBe brief.\n");
        write(r, ".driver/skills/release/SKILL.md", "---\nname: release\ndescription: Cut a release of the app\n---\nRun `python scripts/bump.py`. Update `CHANGELOG.md`.\n");
        write(r, ".driver/skills/release/scripts/bump.py", "open('Cargo.toml')\n");
        write(r, ".driver/skills/release/logo.png", "PNG");
        write(r, ".driver/checks/no-todo.ps1", "Get-Content $env:DRIVER_CHANGED_FILES\n");
        write(r, ".driver/checks/checks.toml", "[[check]]\nfile = \"no-todo.ps1\"\nrule = \"No TODO comments in committed code\"\napplies_to = [\"**/*.rs\"]\n");
        write(r, ".driver/manual.md", "# Manual\n\nStart with `docs/intro.md`.\n");
        write(r, "web/src/components/Button.tsx", "x");
        write(r, "web/src/main.ts", "x");
        write(r, "crates/core/src/lib.rs", "x");
        write(r, "docs/intro.md", "x");
        t
    }

    #[test]
    fn loads_every_kind() {
        let t = sample_project();
        let set = InstructionSet::load(t.path());
        let refs: Vec<String> = set
            .refs()
            .iter()
            .map(|r| format!("{:?}:{}", r.kind, r.name))
            .collect();
        assert_eq!(
            refs,
            [
                "Guideline:rust",
                "Guideline:style",
                "Guideline:web",
                "Skill:release",
                "Check:no-todo.ps1",
                "ManualGuide:manual"
            ]
        );
        let rust = set.get(&InstructionRef { kind: InstructionKind::Guideline, name: "rust".into() }).unwrap();
        assert!(!rust.main_text().contains('\r'));
        assert_eq!(rust.applies_to, ["crates/**/*.rs"]);
        let skill = set.get(&InstructionRef { kind: InstructionKind::Skill, name: "release".into() }).unwrap();
        let paths: Vec<_> = skill.files.iter().map(|f| (f.path.as_str(), f.mode)).collect();
        assert_eq!(
            paths,
            [
                (".driver/skills/release/SKILL.md", TextMode::Prose),
                (".driver/skills/release/scripts/bump.py", TextMode::Script)
            ]
        );
        assert_eq!(skill.files[1].base_dir, ".driver/skills/release/scripts");
        assert_eq!(skill.description.as_deref(), Some("Cut a release of the app"));
        let check = set.get(&InstructionRef { kind: InstructionKind::Check, name: "no-todo.ps1".into() }).unwrap();
        assert_eq!(check.rule.as_deref(), Some("No TODO comments in committed code"));
        assert!(set.checks_toml.is_some());
        assert_eq!(
            set.documented_in("cargo  test -p CORE"),
            Some(InstructionRef { kind: InstructionKind::Guideline, name: "rust".into() })
        );
        assert_eq!(set.documented_in("Get-Content"), None, "checks do not document");
        assert_eq!(instruction_path(InstructionKind::Check, "a.ps1").unwrap(), ".driver/checks/a.ps1");
        assert!(set.main_hash(&check.reference()).is_some());
    }

    #[test]
    fn dead_references_of_a_project() {
        let t = sample_project();
        let r = t.path();
        let repo = RepoIndex::scan(r);
        let facts = deadref::RepoFacts::scan(r, &repo);
        let set = InstructionSet::load(r);
        assert!(deadref::find_dead_references(&set, &repo, &facts).is_empty());
        write(r, ".driver/checks/checks.toml", "[[check]]\nfile = \"no-todo.ps1\"\n\n[[check]]\nfile = \"gone.ps1\"\n");
        write(r, ".driver/guidelines/web.md", "# Web\n\nComponents live in `web/src/widgets/`.\n");
        let set = InstructionSet::load(r);
        let d = deadref::find_dead_references(&set, &repo, &facts);
        let got: Vec<_> = d.iter().map(|x| (x.file.as_str(), x.line, x.reference.as_str())).collect();
        assert_eq!(
            got,
            [
                (".driver/checks/checks.toml", 5, "gone.ps1"),
                (".driver/guidelines/web.md", 3, "web/src/widgets/"),
            ]
        );
        assert_eq!(d[1].owner.name, "web");
    }

    #[test]
    fn coverage_globs_then_mentions() {
        let t = sample_project();
        let set = InstructionSet::load(t.path());
        let repo = RepoIndex::scan(t.path());
        let cov = Coverage::build(&set, Some(&repo));
        let names = |p: &str| -> Vec<String> { cov.covering(p).into_iter().map(|r| r.name).collect() };
        assert_eq!(names("crates/core/src/lib.rs"), ["rust", "no-todo.ps1"]);
        assert_eq!(names("web/src/components/Button.tsx"), ["web"]);
        assert_eq!(names("web/src/main.ts"), ["web"]);
        assert!(names("web/src/other.ts").is_empty());
        assert_eq!(names("docs/intro.md"), ["manual"]);
        assert!(names("README.md").is_empty(), "style covers nothing");
        assert_eq!(names("web\\src\\components\\x\\y.tsx"), ["web"]);
        // without a repository index
        let cov2 = Coverage::build(&set, None);
        assert_eq!(cov2.covering("web/src/components/New.tsx").len(), 1);
        assert!(cov2.covering("web/src/components2/x.ts").is_empty());
    }
}
