//! Unified diff model: parsing, flattening to virtual-list rows, review comments and in-place
//! line edits. Pure; rendered by `views/review.rs`.

use std::collections::BTreeMap;

use crate::core::{LineEdit, ReviewComment};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileStatus {
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
}

impl FileStatus {
    pub fn letter(self) -> &'static str {
        match self {
            FileStatus::Added => "A",
            FileStatus::Deleted => "D",
            FileStatus::Modified => "M",
            FileStatus::Renamed => "R",
            FileStatus::Copied => "C",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
    /// `\ No newline at end of file`
    NoNewline,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    pub text: String,
    /// The user edited this line in place (rendered with a marker).
    pub user_edited: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    /// `@@ -a,b +c,d @@` without the trailing section heading.
    pub header: String,
    /// Text after the second `@@` (function context), trimmed.
    pub section: String,
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub status: FileStatus,
    pub binary: bool,
    /// Lines between `diff --git` and the first hunk, kept for round-tripping.
    pub header_lines: Vec<String>,
    pub hunks: Vec<Hunk>,
    pub additions: u32,
    pub deletions: u32,
}

impl FileDiff {
    /// The path the file has after the change (or before, for deletions).
    pub fn path(&self) -> &str {
        self.new_path.as_deref().or(self.old_path.as_deref()).unwrap_or("")
    }

    fn recount(&mut self) {
        self.additions = 0;
        self.deletions = 0;
        for h in &self.hunks {
            for l in &h.lines {
                match l.kind {
                    LineKind::Added => self.additions += 1,
                    LineKind::Removed => self.deletions += 1,
                    _ => {}
                }
            }
        }
    }
}

fn strip_prefix_path(p: &str) -> Option<String> {
    let p = p.trim_end();
    if p == "/dev/null" {
        return None;
    }
    let p = p.strip_prefix("a/").or_else(|| p.strip_prefix("b/")).unwrap_or(p);
    Some(p.to_string())
}

/// Parses `@@ -a,b +c,d @@ section`.
fn parse_hunk_header(line: &str) -> Option<(u32, u32, u32, u32, String, String)> {
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let ranges = &rest[..end];
    let section = rest[end + 3..].trim().to_string();
    let mut parts = ranges.split(' ');
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let range = |s: &str| -> Option<(u32, u32)> {
        match s.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((s.parse().ok()?, 1)),
        }
    };
    let (os, oc) = range(old)?;
    let (ns, nc) = range(new)?;
    Some((os, oc, ns, nc, format!("@@ {ranges} @@"), section))
}

/// Parses `git diff` output. Tolerant: unknown header lines are kept verbatim.
pub fn parse_unified(text: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut old_no = 0u32;
    let mut new_no = 0u32;
    // Lines still expected in the current hunk, per side.
    let mut old_left = 0u32;
    let mut new_left = 0u32;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let (a, b) = match rest.split_once(" b/") {
                Some((a, b)) => (strip_prefix_path(a), Some(b.to_string())),
                None => (None, None),
            };
            files.push(FileDiff {
                old_path: a,
                new_path: b,
                status: FileStatus::Modified,
                binary: false,
                header_lines: vec![line.to_string()],
                hunks: Vec::new(),
                additions: 0,
                deletions: 0,
            });
            continue;
        }
        // A plain `diff -u` (no `diff --git` lines) starts each file with `---` once the previous
        // hunk is complete.
        let hunk_done = old_left == 0 && new_left == 0;
        if line.starts_with("--- ") && hunk_done && files.last().is_none_or(|f| !f.hunks.is_empty()) {
            files.push(FileDiff {
                old_path: None,
                new_path: None,
                status: FileStatus::Modified,
                binary: false,
                header_lines: Vec::new(),
                hunks: Vec::new(),
                additions: 0,
                deletions: 0,
            });
        }
        let Some(file) = files.last_mut() else {
            continue;
        };
        if let Some((os, oc, ns, nc, header, section)) = parse_hunk_header(line) {
            old_no = os;
            new_no = ns;
            old_left = oc;
            new_left = nc;
            file.hunks.push(Hunk { header, section, old_start: os, old_count: oc, new_start: ns, new_count: nc, lines: Vec::new() });
            continue;
        }
        if file.hunks.is_empty() {
            if line.starts_with("new file mode") {
                file.status = FileStatus::Added;
            } else if line.starts_with("deleted file mode") {
                file.status = FileStatus::Deleted;
            } else if let Some(from) = line.strip_prefix("rename from ") {
                file.status = FileStatus::Renamed;
                file.old_path = Some(from.to_string());
            } else if let Some(to) = line.strip_prefix("rename to ") {
                file.new_path = Some(to.to_string());
            } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
                file.binary = true;
            } else if let Some(p) = line.strip_prefix("--- ") {
                file.old_path = strip_prefix_path(p);
                if file.old_path.is_none() {
                    file.status = FileStatus::Added;
                }
            } else if let Some(p) = line.strip_prefix("+++ ") {
                file.new_path = strip_prefix_path(p);
                if file.new_path.is_none() {
                    file.status = FileStatus::Deleted;
                }
            }
            file.header_lines.push(line.to_string());
            continue;
        }
        let hunk = file.hunks.last_mut().expect("checked above");
        let (kind, text) = match line.as_bytes().first() {
            Some(b'+') => (LineKind::Added, &line[1..]),
            Some(b'-') => (LineKind::Removed, &line[1..]),
            Some(b'\\') => (LineKind::NoNewline, line),
            Some(b' ') => (LineKind::Context, &line[1..]),
            // An empty context line whose leading space was stripped by an editor.
            None if old_left > 0 && new_left > 0 => (LineKind::Context, ""),
            _ => continue,
        };
        let (o, n) = match kind {
            LineKind::Added => {
                new_no += 1;
                new_left = new_left.saturating_sub(1);
                (None, Some(new_no - 1))
            }
            LineKind::Removed => {
                old_no += 1;
                old_left = old_left.saturating_sub(1);
                (Some(old_no - 1), None)
            }
            LineKind::Context => {
                old_no += 1;
                new_no += 1;
                old_left = old_left.saturating_sub(1);
                new_left = new_left.saturating_sub(1);
                (Some(old_no - 1), Some(new_no - 1))
            }
            LineKind::NoNewline => (None, None),
        };
        hunk.lines.push(DiffLine { kind, old_no: o, new_no: n, text: text.to_string(), user_edited: false });
    }
    for f in &mut files {
        f.recount();
    }
    files
}

/// Maps the core's structured diff (`review.diff`, permission previews) into the row model.
/// `no_newline` on a line becomes a `\ No newline at end of file` marker line after it.
pub fn from_proto(diff: &driver_proto::diff::Diff) -> Vec<FileDiff> {
    use driver_proto::diff as p;
    diff.files
        .iter()
        .map(|f| {
            let status = match f.status {
                p::FileStatus::Added => FileStatus::Added,
                p::FileStatus::Deleted => FileStatus::Deleted,
                p::FileStatus::Modified | p::FileStatus::TypeChanged => FileStatus::Modified,
                p::FileStatus::Renamed => FileStatus::Renamed,
                p::FileStatus::Copied => FileStatus::Copied,
            };
            let old = f.old_path.clone();
            let new = f.new_path.clone();
            let a = old.as_deref().or(new.as_deref()).unwrap_or("");
            let b = new.as_deref().or(old.as_deref()).unwrap_or("");
            let mut header_lines = vec![format!("diff --git a/{a} b/{b}")];
            match f.status {
                p::FileStatus::Added => header_lines.push("new file mode 100644".into()),
                p::FileStatus::Deleted => header_lines.push("deleted file mode 100644".into()),
                p::FileStatus::Renamed => {
                    header_lines.push(format!("rename from {a}"));
                    header_lines.push(format!("rename to {b}"));
                }
                _ => {}
            }
            if !f.hunks.is_empty() {
                header_lines.push(match &old {
                    Some(o) if f.status != p::FileStatus::Added => format!("--- a/{o}"),
                    _ => "--- /dev/null".into(),
                });
                header_lines.push(match &new {
                    Some(n) if f.status != p::FileStatus::Deleted => format!("+++ b/{n}"),
                    _ => "+++ /dev/null".into(),
                });
            }
            let hunks = f
                .hunks
                .iter()
                .map(|h| {
                    let mut lines = Vec::with_capacity(h.lines.len());
                    for l in &h.lines {
                        let kind = match l.kind {
                            p::LineKind::Context => LineKind::Context,
                            p::LineKind::Added => LineKind::Added,
                            p::LineKind::Removed => LineKind::Removed,
                        };
                        lines.push(DiffLine { kind, old_no: l.old_line, new_no: l.new_line, text: l.text.clone(), user_edited: false });
                        if l.no_newline {
                            lines.push(DiffLine {
                                kind: LineKind::NoNewline,
                                old_no: None,
                                new_no: None,
                                text: "\\ No newline at end of file".into(),
                                user_edited: false,
                            });
                        }
                    }
                    Hunk {
                        header: format!("@@ -{},{} +{},{} @@", h.old_start, h.old_lines, h.new_start, h.new_lines),
                        section: h.header.trim().to_string(),
                        old_start: h.old_start,
                        old_count: h.old_lines,
                        new_start: h.new_start,
                        new_count: h.new_lines,
                        lines,
                    }
                })
                .collect();
            FileDiff {
                old_path: old,
                new_path: new,
                status,
                binary: f.binary,
                header_lines,
                hunks,
                additions: f.additions,
                deletions: f.deletions,
            }
        })
        .collect()
}

/// Serializes back to unified diff text.
pub fn to_unified(files: &[FileDiff]) -> String {
    let mut out = String::new();
    for f in files {
        for h in &f.header_lines {
            out.push_str(h);
            out.push('\n');
        }
        for h in &f.hunks {
            out.push_str(&h.header);
            if !h.section.is_empty() {
                out.push(' ');
                out.push_str(&h.section);
            }
            out.push('\n');
            for l in &h.lines {
                match l.kind {
                    LineKind::Added => out.push('+'),
                    LineKind::Removed => out.push('-'),
                    LineKind::Context => out.push(' '),
                    LineKind::NoNewline => {}
                }
                out.push_str(&l.text);
                out.push('\n');
            }
        }
    }
    out
}

/// Replaces the new-side text of line `line` in `hunk` of `file`. An added line is rewritten; a
/// context line becomes a removal of the old text plus an addition of the new. Hunk counts do not
/// change. Returns the edit to send to the core, or `None` if the line has no new side or the
/// text is unchanged.
pub fn edit_line(files: &mut [FileDiff], file: usize, hunk: usize, line: usize, new_text: &str) -> Option<LineEdit> {
    let f = files.get_mut(file)?;
    let path = f.path().to_string();
    let h = f.hunks.get_mut(hunk)?;
    let l = h.lines.get(line)?.clone();
    let new_no = l.new_no?;
    if l.text == new_text {
        return None;
    }
    match l.kind {
        LineKind::Added => {
            let target = &mut h.lines[line];
            target.text = new_text.to_string();
            target.user_edited = true;
        }
        LineKind::Context => {
            let removed = DiffLine { kind: LineKind::Removed, old_no: l.old_no, new_no: None, text: l.text.clone(), user_edited: false };
            let added = DiffLine { kind: LineKind::Added, old_no: None, new_no: Some(new_no), text: new_text.to_string(), user_edited: true };
            h.lines.splice(line..line + 1, [removed, added]);
        }
        _ => return None,
    }
    f.recount();
    Some(LineEdit { file: path, new_line: new_no, old_text: l.text, new_text: new_text.to_string() })
}

/// Applies a `LineEdit` to diff text (what the core does when it records the user's commit).
pub fn apply_line_edit(diff: &str, edit: &LineEdit) -> Option<String> {
    let mut files = parse_unified(diff);
    let fi = files.iter().position(|f| f.path() == edit.file)?;
    let (hi, li) = files[fi].hunks.iter().enumerate().find_map(|(hi, h)| {
        h.lines.iter().position(|l| l.new_no == Some(edit.new_line) && l.kind != LineKind::Removed).map(|li| (hi, li))
    })?;
    edit_line(&mut files, fi, hi, li, &edit.new_text)?;
    Some(to_unified(&files))
}

// ---------------------------------------------------------------------------------------------
// Rows for the virtual list

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    File { file: usize },
    Hunk { file: usize, hunk: usize },
    Line { file: usize, hunk: usize, line: usize },
    /// A drafted comment under its hunk.
    Comment { file: usize, hunk: usize, index: usize },
    /// The comment composer under its hunk.
    Composer { file: usize, hunk: usize },
    /// Shown instead of hunks for binary files.
    Binary { file: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftComment {
    pub text: String,
}

/// Review state for one changeset: the parsed diff plus the user's in-progress review.
#[derive(Default)]
pub struct ReviewModel {
    pub files: Vec<FileDiff>,
    collapsed: Vec<bool>,
    /// Comments per (file, hunk), in order of writing.
    comments: BTreeMap<(usize, usize), Vec<DraftComment>>,
    composer: Option<(usize, usize)>,
    rows: Vec<Row>,
    file_rows: Vec<usize>,
}

impl ReviewModel {
    #[cfg(test)]
    pub fn new(diff: &str) -> Self {
        Self::from_files(parse_unified(diff))
    }

    pub fn from_files(files: Vec<FileDiff>) -> Self {
        let mut m = Self { collapsed: vec![false; files.len()], files, ..Default::default() };
        m.rebuild();
        m
    }

    /// Swaps in a newer diff of the same changeset (the agent committed, the branch was rebased,
    /// an edit was saved) and keeps the user's review: collapsed files by path, drafted comments by
    /// path and hunk header, falling back to the hunk nearest the old position. Returns the
    /// number of comments dropped because their file is no longer in the diff.
    pub fn replace_files(&mut self, files: Vec<FileDiff>) -> usize {
        let collapsed: Vec<String> =
            self.files.iter().zip(&self.collapsed).filter(|(_, c)| **c).map(|(f, _)| f.path().to_string()).collect();
        let old_comments = std::mem::take(&mut self.comments);
        let mut dropped = 0;
        let mut comments: BTreeMap<(usize, usize), Vec<DraftComment>> = BTreeMap::new();
        for ((fi, hi), list) in old_comments {
            let Some(f) = self.files.get(fi) else { continue };
            let Some(h) = f.hunks.get(hi) else { continue };
            let target = files.iter().position(|nf| nf.path() == f.path()).and_then(|nfi| {
                let nf = &files[nfi];
                let nhi = nf.hunks.iter().position(|nh| nh.header == h.header).or_else(|| {
                    nf.hunks.iter().enumerate().min_by_key(|(_, nh)| nh.new_start.abs_diff(h.new_start)).map(|(i, _)| i)
                })?;
                Some((nfi, nhi))
            });
            match target {
                Some(key) => comments.entry(key).or_default().extend(list),
                None => dropped += list.len(),
            }
        }
        self.collapsed = files.iter().map(|f| collapsed.iter().any(|p| p == f.path())).collect();
        self.files = files;
        self.comments = comments;
        self.composer = None;
        self.rebuild();
        dropped
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn row(&self, ix: usize) -> Option<Row> {
        self.rows.get(ix).copied()
    }

    /// Row index of a file's header.
    pub fn file_row(&self, file: usize) -> Option<usize> {
        self.file_rows.get(file).copied()
    }

    /// The file a row belongs to.
    pub fn file_of_row(&self, ix: usize) -> Option<usize> {
        match self.rows.get(ix)? {
            Row::File { file } | Row::Binary { file } => Some(*file),
            Row::Hunk { file, .. } | Row::Line { file, .. } | Row::Comment { file, .. } | Row::Composer { file, .. } => Some(*file),
        }
    }

    pub fn is_collapsed(&self, file: usize) -> bool {
        self.collapsed.get(file).copied().unwrap_or(false)
    }

    pub fn toggle_file(&mut self, file: usize) {
        if let Some(c) = self.collapsed.get_mut(file) {
            *c = !*c;
            self.rebuild();
        }
    }

    pub fn line_count(&self) -> usize {
        self.files.iter().flat_map(|f| &f.hunks).map(|h| h.lines.len()).sum()
    }

    pub fn composer(&self) -> Option<(usize, usize)> {
        self.composer
    }

    pub fn open_composer(&mut self, file: usize, hunk: usize) {
        self.composer = Some((file, hunk));
        self.rebuild();
    }

    pub fn close_composer(&mut self) {
        self.composer = None;
        self.rebuild();
    }

    pub fn add_comment(&mut self, file: usize, hunk: usize, text: &str) -> bool {
        let text = text.trim();
        if text.is_empty() {
            return false;
        }
        self.comments.entry((file, hunk)).or_default().push(DraftComment { text: text.to_string() });
        self.composer = None;
        self.rebuild();
        true
    }

    pub fn remove_comment(&mut self, file: usize, hunk: usize, index: usize) {
        if let Some(list) = self.comments.get_mut(&(file, hunk)) {
            if index < list.len() {
                list.remove(index);
            }
            if list.is_empty() {
                self.comments.remove(&(file, hunk));
            }
        }
        self.rebuild();
    }

    pub fn comment(&self, file: usize, hunk: usize, index: usize) -> Option<&DraftComment> {
        self.comments.get(&(file, hunk))?.get(index)
    }

    pub fn comment_count(&self) -> usize {
        self.comments.values().map(Vec::len).sum()
    }

    pub fn clear_comments(&mut self) {
        self.comments.clear();
        self.composer = None;
        self.rebuild();
    }

    /// The drafted comments in the shape the core takes for "request changes".
    pub fn review_comments(&self) -> Vec<ReviewComment> {
        self.comments
            .iter()
            .flat_map(|((fi, hi), list)| {
                let f = &self.files[*fi];
                let h = &f.hunks[*hi];
                let hunk = *hi as u32;
                list.iter().map(move |c| ReviewComment {
                    file: f.path().to_string(),
                    hunk_header: h.header.clone(),
                    hunk,
                    new_line: h.new_start,
                    text: c.text.clone(),
                })
            })
            .collect()
    }

    /// Applies an in-place edit locally; returns the edit to save.
    pub fn edit_line(&mut self, file: usize, hunk: usize, line: usize, new_text: &str) -> Option<LineEdit> {
        let edit = edit_line(&mut self.files, file, hunk, line, new_text)?;
        self.rebuild();
        Some(edit)
    }

    /// The file at `path` (its new or old path).
    pub fn file_of_path(&self, path: &str) -> Option<usize> {
        self.files.iter().position(|f| f.new_path.as_deref() == Some(path) || f.old_path.as_deref() == Some(path))
    }

    /// Row of `line` of the file at `path` (a new-side line number; the old side for a deleted
    /// file): that line's row, else the first shown line after it, else the file's header (also
    /// for a collapsed file). `None` for a path not in the diff.
    pub fn row_of_line(&self, path: &str, line: u32) -> Option<usize> {
        let file = self.file_of_path(path)?;
        let header = self.file_row(file)?;
        let deleted = self.files[file].new_path.is_none();
        let mut after = None;
        for (ix, r) in self.rows.iter().enumerate().skip(header + 1) {
            match *r {
                Row::File { .. } => break,
                Row::Line { file: f, hunk, line: li } if f == file => {
                    let l = &self.files[file].hunks[hunk].lines[li];
                    let Some(n) = (if deleted { l.old_no } else { l.new_no }) else { continue };
                    if n == line {
                        return Some(ix);
                    }
                    if n > line && after.is_none() {
                        after = Some(ix);
                    }
                }
                _ => {}
            }
        }
        Some(after.unwrap_or(header))
    }

    pub fn totals(&self) -> (u32, u32) {
        self.files.iter().fold((0, 0), |(a, d), f| (a + f.additions, d + f.deletions))
    }

    fn rebuild(&mut self) {
        self.rows.clear();
        self.file_rows.clear();
        for (fi, f) in self.files.iter().enumerate() {
            self.file_rows.push(self.rows.len());
            self.rows.push(Row::File { file: fi });
            if self.collapsed[fi] {
                continue;
            }
            if f.binary {
                self.rows.push(Row::Binary { file: fi });
                continue;
            }
            for (hi, h) in f.hunks.iter().enumerate() {
                self.rows.push(Row::Hunk { file: fi, hunk: hi });
                for li in 0..h.lines.len() {
                    self.rows.push(Row::Line { file: fi, hunk: hi, line: li });
                }
                if let Some(list) = self.comments.get(&(fi, hi)) {
                    for ci in 0..list.len() {
                        self.rows.push(Row::Comment { file: fi, hunk: hi, index: ci });
                    }
                }
                if self.composer == Some((fi, hi)) {
                    self.rows.push(Row::Composer { file: fi, hunk: hi });
                }
            }
        }
    }
}

/// Longest common prefix and suffix of two row lists, as the splice that turns `old` into `new`:
/// `(range in old, count of new rows)`.
pub fn splice_between<T: PartialEq>(old: &[T], new: &[T]) -> (std::ops::Range<usize>, usize) {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let max_suffix = old.len().min(new.len()) - prefix;
    let suffix = old.iter().rev().zip(new.iter().rev()).take(max_suffix).take_while(|(a, b)| a == b).count();
    (prefix..old.len() - suffix, new.len() - prefix - suffix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fixtures;

    #[test]
    fn parses_small_diff() {
        let files = parse_unified(fixtures::SMALL_DIFF);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].path(), "crates/driver-git/src/merge.rs");
        assert_eq!(files[0].status, FileStatus::Modified);
        assert_eq!(files[0].hunks.len(), 2);
        assert_eq!(files[1].status, FileStatus::Added);
        assert_eq!(files[1].path(), "crates/driver-git/src/trailer.rs");
        assert_eq!(files[1].additions, 22);
        assert_eq!(files[1].deletions, 0);
        let h = &files[0].hunks[1];
        assert_eq!((h.old_start, h.old_count, h.new_start, h.new_count), (41, 16, 42, 24));
        assert_eq!(h.section, "impl Merger<'_> {");
        // Line numbers advance per side.
        let first = &h.lines[0];
        assert_eq!((first.old_no, first.new_no), (Some(41), Some(42)));
        let removed = h.lines.iter().find(|l| l.kind == LineKind::Removed).unwrap();
        assert_eq!(removed.new_no, None);
        assert!(removed.old_no.is_some());
    }

    #[test]
    fn hunk_counts_match_lines() {
        for diff in [fixtures::SMALL_DIFF.to_string(), fixtures::LEFTOVER_DIFF.to_string(), fixtures::big_diff()] {
            for f in parse_unified(&diff) {
                for h in &f.hunks {
                    let old = h.lines.iter().filter(|l| matches!(l.kind, LineKind::Context | LineKind::Removed)).count() as u32;
                    let new = h.lines.iter().filter(|l| matches!(l.kind, LineKind::Context | LineKind::Added)).count() as u32;
                    assert_eq!((old, new), (h.old_count, h.new_count), "{} {}", f.path(), h.header);
                }
            }
        }
    }

    #[test]
    fn deleted_file() {
        let files = parse_unified(&fixtures::big_diff());
        let last = files.last().unwrap();
        assert_eq!(last.status, FileStatus::Deleted);
        assert_eq!(last.path(), "crates/driver-core/tests/fixtures/legacy.jsonl");
        assert_eq!(last.deletions, 240);
    }

    #[test]
    fn big_diff_is_over_5000_lines() {
        let m = ReviewModel::new(&fixtures::big_diff());
        assert!(m.line_count() > 5000, "{}", m.line_count());
        assert!(m.rows().len() > 5000);
    }

    #[test]
    fn round_trips() {
        // Blank context lines come back with their leading space.
        let text = fixtures::SMALL_DIFF;
        let expected: String = text.lines().map(|l| if l.is_empty() { " \n".to_string() } else { format!("{l}\n") }).collect();
        assert_eq!(to_unified(&parse_unified(text)), expected);
    }

    #[test]
    fn lines_are_found_by_path_and_number() {
        let mut m = ReviewModel::new(fixtures::SMALL_DIFF);
        let path = "crates/driver-git/src/merge.rs";
        let row = m.row_of_line(path, 42).unwrap();
        let Some(Row::Line { file: 0, hunk, line }) = m.row(row) else { panic!("{:?}", m.row(row)) };
        assert_eq!(m.files[0].hunks[hunk].lines[line].new_no, Some(42));
        // A line between hunks lands on the next shown line; one past the end on the header.
        let between = m.row_of_line(path, 30).unwrap();
        assert!(between > m.file_row(0).unwrap() && between <= row, "{between} {row}");
        assert_eq!(m.row_of_line(path, 100_000), m.file_row(0));
        assert_eq!(m.row_of_line("nope.rs", 1), None);
        m.toggle_file(0);
        assert_eq!(m.row_of_line(path, 42), m.file_row(0));
    }

    #[test]
    fn rows_and_collapse() {
        let mut m = ReviewModel::new(fixtures::SMALL_DIFF);
        let n = m.rows().len();
        assert_eq!(m.row(0), Some(Row::File { file: 0 }));
        assert_eq!(m.row(1), Some(Row::Hunk { file: 0, hunk: 0 }));
        let file1 = m.file_row(1).unwrap();
        assert_eq!(m.row(file1), Some(Row::File { file: 1 }));
        m.toggle_file(0);
        assert_eq!(m.file_row(1), Some(1));
        assert!(m.rows().len() < n);
        m.toggle_file(0);
        assert_eq!(m.rows().len(), n);
    }

    #[test]
    fn comments_become_review_comments() {
        let mut m = ReviewModel::new(fixtures::SMALL_DIFF);
        m.open_composer(0, 1);
        assert!(m.rows().contains(&Row::Composer { file: 0, hunk: 1 }));
        assert!(!m.add_comment(0, 1, "   "));
        assert!(m.add_comment(0, 1, "Use the user's configured email, not the global one."));
        assert_eq!(m.composer(), None);
        assert!(m.rows().contains(&Row::Comment { file: 0, hunk: 1, index: 0 }));
        let rc = m.review_comments();
        assert_eq!(rc.len(), 1);
        assert_eq!(rc[0].file, "crates/driver-git/src/merge.rs");
        assert_eq!(rc[0].hunk_header, "@@ -41,16 +42,24 @@");
        assert_eq!(rc[0].new_line, 42);
        m.remove_comment(0, 1, 0);
        assert_eq!(m.comment_count(), 0);
    }

    #[test]
    fn edit_added_line() {
        let mut m = ReviewModel::new(fixtures::SMALL_DIFF);
        let h = &m.files[0].hunks[0];
        let li = h.lines.iter().position(|l| l.kind == LineKind::Added).unwrap();
        let new_no = h.lines[li].new_no.unwrap();
        let (a, d) = m.totals();
        let edit = m.edit_line(0, 0, li, "use crate::git::{Git, Oid, Signature};").unwrap();
        assert_eq!(edit.new_line, new_no);
        assert_eq!(edit.old_text, "use crate::git::{Git, Signature};");
        assert_eq!(m.totals(), (a, d));
        assert!(m.files[0].hunks[0].lines[li].user_edited);
        // Unchanged text is not an edit.
        assert!(m.edit_line(0, 0, li, "use crate::git::{Git, Oid, Signature};").is_none());
    }

    #[test]
    fn edit_context_line_becomes_change() {
        let mut m = ReviewModel::new(fixtures::SMALL_DIFF);
        let rows_before = m.rows().len();
        let (a, d) = m.totals();
        let edit = m.edit_line(0, 0, 0, "//! Merging approved changesets into the base branch.").unwrap();
        assert_eq!(edit.new_line, 1);
        assert_eq!(m.totals(), (a + 1, d + 1));
        assert_eq!(m.rows().len(), rows_before + 1);
        let h = &m.files[0].hunks[0];
        assert_eq!(h.lines[0].kind, LineKind::Removed);
        assert_eq!(h.lines[1].kind, LineKind::Added);
        assert_eq!(h.lines[1].new_no, Some(1));
        // Removed lines have no new side and cannot be edited.
        assert!(m.edit_line(0, 0, 0, "x").is_none());
    }

    #[test]
    fn apply_edit_to_text() {
        let edit = LineEdit { file: "crates/driver-git/src/lib.rs".into(), new_line: 6, old_text: "pub mod trailer;".into(), new_text: "pub mod trailers;".into() };
        let out = apply_line_edit(fixtures::SMALL_DIFF, &edit).unwrap();
        assert!(out.contains("+pub mod trailers;\n"));
        assert!(!out.contains("+pub mod trailer;\n"));
        // Still parses with consistent counts.
        let files = parse_unified(&out);
        assert_eq!(files.len(), 3);
    }

    #[test]
    fn splice_computation() {
        assert_eq!(splice_between(&[1, 2, 3], &[1, 2, 3]), (3..3, 0));
        assert_eq!(splice_between(&[1, 2, 3], &[1, 2, 3, 4]), (3..3, 1));
        assert_eq!(splice_between(&[1, 2, 3], &[1, 9, 3]), (1..2, 1));
        assert_eq!(splice_between(&[1, 2, 3], &[1, 3]), (1..2, 0));
        assert_eq!(splice_between(&[1, 1], &[1, 1, 1]), (2..2, 1));
        assert_eq!(splice_between::<i32>(&[], &[1]), (0..0, 1));
    }
}
