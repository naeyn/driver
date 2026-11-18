//! Diff helpers: parse `git diff` output into the wire [`Diff`] model, and build
//! previews of file-tool calls (Edit/Write/MultiEdit) with `similar`.

use driver_proto::{Diff, DiffLine, DiffStats, FileDiff, FileStatus, Hunk, LineKind};
use serde_json::Value;

/// Parse unified diff text as printed by
/// `git diff --no-color --no-ext-diff -M --src-prefix=a/ --dst-prefix=b/`.
pub fn parse_unified(text: &str) -> Diff {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut cur: Option<FileDiff> = None;
    let mut old_ln = 0u32;
    let mut new_ln = 0u32;
    let mut in_hunk = false;

    fn finish(cur: &mut Option<FileDiff>, files: &mut Vec<FileDiff>) {
        if let Some(mut f) = cur.take() {
            if f.status == FileStatus::Modified
                && f.hunks.is_empty()
                && !f.binary
                && f.old_path == f.new_path
            {
                // Mode change only.
                f.status = FileStatus::TypeChanged;
            }
            files.push(f);
        }
    }

    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = line.strip_prefix("diff --git ") {
            finish(&mut cur, &mut files);
            let (a, b) = split_git_header(rest);
            cur = Some(FileDiff {
                old_path: a,
                new_path: b,
                status: FileStatus::Modified,
                binary: false,
                additions: 0,
                deletions: 0,
                hunks: Vec::new(),
            });
            in_hunk = false;
            continue;
        }
        let Some(f) = cur.as_mut() else { continue };
        if in_hunk {
            if let Some(h) = f.hunks.last_mut() {
                let consumed = match line.as_bytes().first() {
                    Some(b' ') => {
                        h.lines.push(DiffLine {
                            kind: LineKind::Context,
                            old_line: Some(old_ln),
                            new_line: Some(new_ln),
                            text: line[1..].to_string(),
                            no_newline: false,
                        });
                        old_ln += 1;
                        new_ln += 1;
                        true
                    }
                    Some(b'+') => {
                        h.lines.push(DiffLine {
                            kind: LineKind::Added,
                            old_line: None,
                            new_line: Some(new_ln),
                            text: line[1..].to_string(),
                            no_newline: false,
                        });
                        new_ln += 1;
                        f.additions += 1;
                        true
                    }
                    Some(b'-') => {
                        h.lines.push(DiffLine {
                            kind: LineKind::Removed,
                            old_line: Some(old_ln),
                            new_line: None,
                            text: line[1..].to_string(),
                            no_newline: false,
                        });
                        old_ln += 1;
                        f.deletions += 1;
                        true
                    }
                    Some(b'\\') => {
                        if let Some(l) = h.lines.last_mut() {
                            l.no_newline = true;
                        }
                        true
                    }
                    None => {
                        // An empty line inside a hunk is a context line whose leading
                        // space was stripped by some tool; git itself never emits it
                        // except at the very end of the output.
                        false
                    }
                    _ => false,
                };
                if consumed {
                    continue;
                }
                in_hunk = false;
            }
        }
        if let Some(rest) = line.strip_prefix("@@ ") {
            if let Some(h) = parse_hunk_header(rest) {
                old_ln = h.old_start;
                new_ln = h.new_start;
                f.hunks.push(h);
                in_hunk = true;
            }
            continue;
        }
        if line.starts_with("new file mode") {
            f.status = FileStatus::Added;
            f.old_path = None;
        } else if line.starts_with("deleted file mode") {
            f.status = FileStatus::Deleted;
            f.new_path = None;
        } else if let Some(p) = line.strip_prefix("rename from ") {
            f.status = FileStatus::Renamed;
            f.old_path = Some(unquote_path(p));
        } else if let Some(p) = line.strip_prefix("rename to ") {
            f.status = FileStatus::Renamed;
            f.new_path = Some(unquote_path(p));
        } else if let Some(p) = line.strip_prefix("copy from ") {
            f.status = FileStatus::Copied;
            f.old_path = Some(unquote_path(p));
        } else if let Some(p) = line.strip_prefix("copy to ") {
            f.status = FileStatus::Copied;
            f.new_path = Some(unquote_path(p));
        } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
            f.binary = true;
        } else if let Some(p) = line.strip_prefix("--- ") {
            if p != "/dev/null" {
                let p = unquote_path(p);
                f.old_path = Some(p.strip_prefix("a/").map(str::to_string).unwrap_or(p));
            }
        } else if let Some(p) = line.strip_prefix("+++ ") {
            if p != "/dev/null" {
                let p = unquote_path(p);
                f.new_path = Some(p.strip_prefix("b/").map(str::to_string).unwrap_or(p));
            }
        }
    }
    finish(&mut cur, &mut files);
    let stats = stats_of(&files);
    Diff { files, stats }
}

/// Totals over files.
pub fn stats_of(files: &[FileDiff]) -> DiffStats {
    DiffStats {
        files: files.len() as u32,
        additions: files.iter().map(|f| f.additions).sum(),
        deletions: files.iter().map(|f| f.deletions).sum(),
    }
}

fn parse_range(s: &str) -> Option<(u32, u32)> {
    let s = &s[1..];
    match s.split_once(',') {
        Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
        None => Some((s.parse().ok()?, 1)),
    }
}

fn parse_hunk_header(rest: &str) -> Option<Hunk> {
    // "-a,b +c,d @@ header"
    let (ranges, header) = rest.split_once(" @@").unwrap_or((rest, ""));
    let mut it = ranges.split_whitespace();
    let (old_start, old_lines) = parse_range(it.next()?)?;
    let (new_start, new_lines) = parse_range(it.next()?)?;
    Some(Hunk {
        old_start,
        old_lines,
        new_start,
        new_lines,
        header: header.trim().to_string(),
        lines: Vec::new(),
    })
}

/// Split `a/X b/Y` of a `diff --git` header. Exact for unquoted equal paths; a
/// best-effort split otherwise (the `---`/`+++`/rename lines override it).
fn split_git_header(rest: &str) -> (Option<String>, Option<String>) {
    if rest.starts_with('"') {
        // Quoted paths: "a/x y" "b/x y"
        let mut parts = Vec::new();
        let mut cur = String::new();
        let mut in_q = false;
        let mut esc = false;
        for c in rest.chars() {
            if esc {
                cur.push('\\');
                cur.push(c);
                esc = false;
                continue;
            }
            match c {
                '\\' if in_q => esc = true,
                '"' => {
                    cur.push('"');
                    in_q = !in_q;
                }
                ' ' if !in_q => {
                    parts.push(std::mem::take(&mut cur));
                }
                _ => cur.push(c),
            }
        }
        parts.push(cur);
        let a = parts
            .first()
            .map(|p| unquote_path(p))
            .map(|p| p.strip_prefix("a/").unwrap_or(&p).to_string());
        let b = parts
            .get(1)
            .map(|p| unquote_path(p))
            .map(|p| p.strip_prefix("b/").unwrap_or(&p).to_string());
        return (a, b);
    }
    let n = rest.len();
    if n >= 5 && (n - 5).is_multiple_of(2) {
        let half = (n - 5) / 2;
        if rest.is_char_boundary(2 + half) && rest.is_char_boundary(2 + half + 3) {
            let a = &rest[2..2 + half];
            let b = &rest[2 + half + 3..];
            if rest.starts_with("a/") && &rest[2 + half..2 + half + 3] == " b/" && a == b {
                return (Some(a.to_string()), Some(b.to_string()));
            }
        }
    }
    match rest.split_once(" b/") {
        Some((a, b)) => (
            Some(a.strip_prefix("a/").unwrap_or(a).to_string()),
            Some(b.to_string()),
        ),
        None => (None, None),
    }
}

/// Undo git's C-style path quoting (`"a\tb"`, octal escapes for non-ASCII bytes).
pub fn unquote_path(p: &str) -> String {
    let p = p.trim_end_matches('\t');
    if !(p.len() >= 2 && p.starts_with('"') && p.ends_with('"')) {
        return p.to_string();
    }
    let inner = &p[1..p.len() - 1];
    let mut bytes = Vec::with_capacity(inner.len());
    let b = inner.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            let c = b[i + 1];
            match c {
                b'n' => bytes.push(b'\n'),
                b't' => bytes.push(b'\t'),
                b'r' => bytes.push(b'\r'),
                b'"' => bytes.push(b'"'),
                b'\\' => bytes.push(b'\\'),
                b'a' => bytes.push(7),
                b'b' => bytes.push(8),
                b'f' => bytes.push(12),
                b'v' => bytes.push(11),
                b'0'..=b'7' if i + 4 <= b.len() => {
                    let oct = &inner[i + 1..i + 4];
                    if let Ok(v) = u8::from_str_radix(oct, 8) {
                        bytes.push(v);
                        i += 4;
                        continue;
                    }
                    bytes.push(c);
                }
                _ => bytes.push(c),
            }
            i += 2;
        } else {
            bytes.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

// ---------------------------------------------------------------------------
// previews

/// Diff of one file's content change, in the same model as git diffs.
pub fn text_diff(path: &str, old: Option<&str>, new: Option<&str>) -> FileDiff {
    let status = match (old, new) {
        (None, Some(_)) => FileStatus::Added,
        (Some(_), None) => FileStatus::Deleted,
        _ => FileStatus::Modified,
    };
    let o = old.unwrap_or("");
    let n = new.unwrap_or("");
    let td = similar::TextDiff::from_lines(o, n);
    let mut hunks = Vec::new();
    let mut additions = 0;
    let mut deletions = 0;
    for group in td.grouped_ops(3) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        let old_range = first.old_range().start..last.old_range().end;
        let new_range = first.new_range().start..last.new_range().end;
        let mut hunk = Hunk {
            old_start: if old_range.is_empty() {
                old_range.start as u32
            } else {
                old_range.start as u32 + 1
            },
            old_lines: old_range.len() as u32,
            new_start: if new_range.is_empty() {
                new_range.start as u32
            } else {
                new_range.start as u32 + 1
            },
            new_lines: new_range.len() as u32,
            header: String::new(),
            lines: Vec::new(),
        };
        for op in &group {
            for change in td.iter_changes(op) {
                let text = change.value().trim_end_matches(['\n', '\r']).to_string();
                let no_newline = change.missing_newline();
                let (kind, ol, nl) = match change.tag() {
                    similar::ChangeTag::Equal => (
                        LineKind::Context,
                        change.old_index().map(|i| i as u32 + 1),
                        change.new_index().map(|i| i as u32 + 1),
                    ),
                    similar::ChangeTag::Delete => {
                        deletions += 1;
                        (
                            LineKind::Removed,
                            change.old_index().map(|i| i as u32 + 1),
                            None,
                        )
                    }
                    similar::ChangeTag::Insert => {
                        additions += 1;
                        (
                            LineKind::Added,
                            None,
                            change.new_index().map(|i| i as u32 + 1),
                        )
                    }
                };
                hunk.lines.push(DiffLine {
                    kind,
                    old_line: ol,
                    new_line: nl,
                    text,
                    no_newline,
                });
            }
        }
        hunks.push(hunk);
    }
    FileDiff {
        old_path: old.map(|_| path.to_string()),
        new_path: new.map(|_| path.to_string()),
        status,
        binary: false,
        additions,
        deletions,
        hunks,
    }
}

fn str_field<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str)
}

fn apply_edit(content: &str, old: &str, new: &str, all: bool) -> Option<String> {
    if old.is_empty() {
        return if content.is_empty() {
            Some(new.to_string())
        } else {
            None
        };
    }
    if !content.contains(old) {
        return None;
    }
    Some(if all {
        content.replace(old, new)
    } else {
        content.replacen(old, new, 1)
    })
}

/// Preview of a file tool call as a diff against `current` (the file on disk, `None`
/// when it does not exist). `display_path` is the path shown in the diff. Returns
/// `None` for tools without a preview or when the edit does not apply.
pub fn tool_preview(
    tool: &str,
    input: &Value,
    display_path: &str,
    current: Option<&str>,
) -> Option<Diff> {
    let new_content = match tool {
        "Write" => Some(str_field(input, "content")?.to_string()),
        "Edit" => {
            let old = str_field(input, "old_string")?;
            let new = str_field(input, "new_string")?;
            let all = input
                .get("replace_all")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Some(apply_edit(current.unwrap_or(""), old, new, all)?)
        }
        "MultiEdit" => {
            let mut content = current.unwrap_or("").to_string();
            for e in input.get("edits")?.as_array()? {
                let old = str_field(e, "old_string")?;
                let new = str_field(e, "new_string")?;
                let all = e
                    .get("replace_all")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                content = apply_edit(&content, old, new, all)?;
            }
            Some(content)
        }
        _ => None,
    }?;
    let fd = text_diff(display_path, current, Some(&new_content));
    let stats = stats_of(std::slice::from_ref(&fd));
    Some(Diff {
        files: vec![fd],
        stats,
    })
}

/// Render a diff as unified text (for messages to the agent), cut after `max_chars`.
pub fn render_unified(d: &Diff, max_chars: usize) -> String {
    let mut out = String::new();
    for f in &d.files {
        let old = f
            .old_path
            .as_deref()
            .map(|p| format!("a/{p}"))
            .unwrap_or_else(|| "/dev/null".into());
        let new = f
            .new_path
            .as_deref()
            .map(|p| format!("b/{p}"))
            .unwrap_or_else(|| "/dev/null".into());
        let a = f
            .old_path
            .as_deref()
            .or(f.new_path.as_deref())
            .unwrap_or("");
        let b = f
            .new_path
            .as_deref()
            .or(f.old_path.as_deref())
            .unwrap_or("");
        out.push_str(&format!("diff --git a/{a} b/{b}\n--- {old}\n+++ {new}\n"));
        if f.binary {
            out.push_str("(binary file)\n");
        }
        for h in &f.hunks {
            out.push_str(&format!(
                "@@ -{},{} +{},{} @@",
                h.old_start, h.old_lines, h.new_start, h.new_lines
            ));
            if !h.header.is_empty() {
                out.push(' ');
                out.push_str(&h.header);
            }
            out.push('\n');
            for l in &h.lines {
                out.push(match l.kind {
                    LineKind::Context => ' ',
                    LineKind::Added => '+',
                    LineKind::Removed => '-',
                });
                out.push_str(&l.text);
                out.push('\n');
                if l.no_newline {
                    out.push_str("\\ No newline at end of file\n");
                }
            }
        }
        if out.len() > max_chars {
            break;
        }
    }
    if out.len() > max_chars {
        let mut cut = max_chars;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str("\n... (diff truncated)\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_unified() {
        let d = parse_unified(SAMPLE);
        let text = render_unified(&d, 100_000);
        let again = parse_unified(&text);
        assert_eq!(again.files[0].hunks, d.files[0].hunks);
        assert!(render_unified(&d, 20).ends_with("(diff truncated)\n"));
    }

    const SAMPLE: &str = "diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@ fn main
 one
-two
+TWO
+three
 four
\\ No newline at end of file
diff --git a/new file.txt b/new file.txt
new file mode 100644
index 0000000..3333333
--- /dev/null
+++ b/new file.txt
@@ -0,0 +1 @@
+hello
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
index 4444444..0000000
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/old.rs b/renamed.rs
similarity index 100%
rename from old.rs
rename to renamed.rs
diff --git a/img.png b/img.png
index 5555555..6666666 100644
Binary files a/img.png and b/img.png differ
diff --git a/script.sh b/script.sh
old mode 100644
new mode 100755
";

    #[test]
    fn parses_git_diff() {
        let d = parse_unified(SAMPLE);
        assert_eq!(d.files.len(), 6);
        let f = &d.files[0];
        assert_eq!(f.path(), "src/lib.rs");
        assert_eq!(f.status, FileStatus::Modified);
        assert_eq!((f.additions, f.deletions), (2, 1));
        let h = &f.hunks[0];
        assert_eq!(
            (h.old_start, h.old_lines, h.new_start, h.new_lines),
            (1, 3, 1, 4)
        );
        assert_eq!(h.header, "fn main");
        assert_eq!(h.lines.len(), 5);
        assert_eq!(h.lines[2].new_line, Some(2));
        assert!(h.lines[4].no_newline);
        assert_eq!(h.lines[4].old_line, Some(3));
        assert_eq!(d.files[1].status, FileStatus::Added);
        assert_eq!(d.files[1].path(), "new file.txt");
        assert_eq!(d.files[1].old_path, None);
        assert_eq!(d.files[2].status, FileStatus::Deleted);
        assert_eq!(d.files[2].path(), "gone.txt");
        assert_eq!(d.files[3].status, FileStatus::Renamed);
        assert_eq!(d.files[3].old_path.as_deref(), Some("old.rs"));
        assert_eq!(d.files[3].new_path.as_deref(), Some("renamed.rs"));
        assert!(d.files[4].binary);
        assert_eq!(d.files[5].status, FileStatus::TypeChanged);
        assert_eq!(
            d.stats,
            DiffStats {
                files: 6,
                additions: 3,
                deletions: 2
            }
        );
    }

    #[test]
    fn quoted_paths() {
        assert_eq!(unquote_path("\"a\\tb\""), "a\tb");
        assert_eq!(unquote_path("\"caf\\303\\251\""), "café");
        assert_eq!(unquote_path("plain"), "plain");
    }

    #[test]
    fn previews() {
        let input = serde_json::json!({"file_path": "x", "old_string": "b", "new_string": "B"});
        let d = tool_preview("Edit", &input, "x.txt", Some("a\nb\nc\n")).unwrap();
        assert_eq!(d.stats.additions, 1);
        assert_eq!(d.stats.deletions, 1);
        let h = &d.files[0].hunks[0];
        assert_eq!(
            h.lines
                .iter()
                .filter(|l| l.kind == LineKind::Context)
                .count(),
            2
        );

        let w = serde_json::json!({"file_path": "y", "content": "new\n"});
        let d = tool_preview("Write", &w, "y.txt", None).unwrap();
        assert_eq!(d.files[0].status, FileStatus::Added);
        assert_eq!(d.files[0].hunks[0].lines[0].text, "new");

        let m = serde_json::json!({"file_path": "x", "edits": [
            {"old_string": "a", "new_string": "A"}, {"old_string": "c", "new_string": "C"}]});
        let d = tool_preview("MultiEdit", &m, "x.txt", Some("a\nb\nc\n")).unwrap();
        assert_eq!(d.stats.additions, 2);
        // Edit that does not apply: no preview.
        let bad = serde_json::json!({"old_string": "zzz", "new_string": "q"});
        assert!(tool_preview("Edit", &bad, "x", Some("a")).is_none());
        assert!(tool_preview("Bash", &bad, "x", None).is_none());
    }
}
