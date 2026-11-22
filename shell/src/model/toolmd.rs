//! Tool calls as markdown: a shell command as a `bash` block, an edit as a `diff`, a file read or
//! write as a block in the file's language, an agent prompt as prose. The transcript and the
//! Trails detail render the result with the markdown view, which highlights fenced code.

use serde_json::Value;

/// Longest block shown inline; the rest is elided.
const MAX_LINES: usize = 40;
const MAX_CHARS: usize = 6_000;

/// The input of call `name` as markdown. `rel` shortens paths (workspace-relative).
pub fn input_markdown(name: &str, input: &str, rel: &dyn Fn(&str) -> String) -> String {
    let Ok(v) = serde_json::from_str::<Value>(input) else { return fence("text", input) };
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
    let path = || [s("file_path"), s("notebook_path"), s("path")].into_iter().find(|p| !p.is_empty()).map(rel).unwrap_or_default();
    let mut out = String::new();
    match name {
        "Bash" | "PowerShell" => {
            if !s("description").is_empty() {
                out.push_str(&format!("{}\n\n", s("description")));
            }
            out.push_str(&fence(if name == "Bash" { "bash" } else { "powershell" }, s("command")));
            if v.get("run_in_background").and_then(|b| b.as_bool()) == Some(true) {
                out.push_str("\n\n*in the background*");
            }
        }
        "Read" | "NotebookRead" => {
            out.push_str(&code_span(&path()));
            match (v.get("offset").and_then(|x| x.as_i64()), v.get("limit").and_then(|x| x.as_i64())) {
                (Some(o), Some(l)) => out.push_str(&format!(" · lines {}–{}", o.max(1), o.max(1) + l - 1)),
                (Some(o), None) => out.push_str(&format!(" · from line {o}")),
                (None, Some(l)) => out.push_str(&format!(" · first {l} lines")),
                _ => {}
            }
        }
        "Edit" => {
            out.push_str(&code_span(&path()));
            if v.get("replace_all").and_then(|b| b.as_bool()) == Some(true) {
                out.push_str(" · every occurrence");
            }
            out.push_str("\n\n");
            out.push_str(&fence("diff", &diff_lines(s("old_string"), s("new_string"))));
        }
        "MultiEdit" => {
            out.push_str(&code_span(&path()));
            let edits = v.get("edits").and_then(|e| e.as_array()).cloned().unwrap_or_default();
            out.push_str(&format!(" · {} edits\n\n", edits.len()));
            let body: Vec<String> = edits
                .iter()
                .map(|e| diff_lines(e.get("old_string").and_then(|x| x.as_str()).unwrap_or(""), e.get("new_string").and_then(|x| x.as_str()).unwrap_or("")))
                .collect();
            out.push_str(&fence("diff", &body.join("\n@@\n")));
        }
        "Write" => {
            let p = path();
            out.push_str(&format!("{} · {} lines\n\n", code_span(&p), s("content").lines().count()));
            out.push_str(&fence(&lang_of(&p), s("content")));
        }
        "NotebookEdit" => {
            out.push_str(&code_span(&path()));
            out.push_str("\n\n");
            out.push_str(&fence(if s("cell_type") == "markdown" { "markdown" } else { "python" }, s("new_source")));
        }
        "Grep" => {
            out.push_str(&code_span(s("pattern")));
            let mut more = Vec::new();
            if !s("path").is_empty() {
                more.push(format!("in {}", code_span(&rel(s("path")))));
            }
            for k in ["glob", "type"] {
                if !s(k).is_empty() {
                    more.push(format!("{k} {}", code_span(s(k))));
                }
            }
            if !s("output_mode").is_empty() {
                more.push(s("output_mode").to_string());
            }
            if !more.is_empty() {
                out.push_str(&format!(" · {}", more.join(" · ")));
            }
        }
        "Glob" => {
            out.push_str(&code_span(s("pattern")));
            if !s("path").is_empty() {
                out.push_str(&format!(" · in {}", code_span(&rel(s("path")))));
            }
        }
        "WebFetch" => {
            out.push_str(&format!("<{}>", s("url")));
            if !s("prompt").is_empty() {
                out.push_str(&format!("\n\n> {}", s("prompt").replace('\n', "\n> ")));
            }
        }
        "WebSearch" => out.push_str(&format!("**{}**", s("query"))),
        "Task" | "Agent" => {
            let kind = s("subagent_type");
            out.push_str(&format!("**{}**{}\n\n", s("description"), if kind.is_empty() { String::new() } else { format!(" · {}", code_span(kind)) }));
            out.push_str(&clip(s("prompt")));
        }
        "Skill" => {
            out.push_str(&format!("**/{}**", s("skill")));
            if !s("args").is_empty() {
                out.push_str(&format!(" {}", code_span(s("args"))));
            }
        }
        "TodoWrite" => {
            for t in v.get("todos").and_then(|t| t.as_array()).into_iter().flatten() {
                let text = t.get("content").and_then(|x| x.as_str()).unwrap_or("");
                let mark = match t.get("status").and_then(|x| x.as_str()) {
                    Some("completed") => "[x]",
                    _ => "[ ]",
                };
                let doing = if t.get("status").and_then(|x| x.as_str()) == Some("in_progress") { " *(now)*" } else { "" };
                out.push_str(&format!("- {mark} {text}{doing}\n"));
            }
        }
        _ => out.push_str(&fence("json", &serde_json::to_string_pretty(&v).unwrap_or_else(|_| input.to_string()))),
    }
    out
}

/// The result of call `name` as markdown.
pub fn result_markdown(name: &str, input: &str, result: &str) -> String {
    if result.trim().is_empty() {
        return "*(no output)*".into();
    }
    let v: Value = serde_json::from_str(input).unwrap_or(Value::Null);
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
    match name {
        // Prose from a model: render it as such.
        "Task" | "Agent" | "WebFetch" | "WebSearch" => clip(result),
        "Read" => {
            let path = [s("file_path"), s("notebook_path")].into_iter().find(|p| !p.is_empty()).unwrap_or("");
            fence(&lang_of(path), &strip_line_numbers(result))
        }
        _ => fence("text", result),
    }
}

/// Fenced code block, clipped, with a fence longer than any backtick run inside.
pub fn fence(lang: &str, code: &str) -> String {
    let code = clip(code.trim_end_matches('\n'));
    let mut ticks = 3;
    let mut run = 0;
    for ch in code.chars() {
        run = if ch == '`' { run + 1 } else { 0 };
        ticks = ticks.max(run + 1);
    }
    let f = "`".repeat(ticks);
    format!("{f}{lang}\n{code}\n{f}")
}

/// Inline code that survives backticks in the text.
fn code_span(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    if text.contains('`') { format!("`` {text} ``") } else { format!("`{text}`") }
}

fn clip(text: &str) -> String {
    let total = text.lines().count();
    let mut out: String = text.lines().take(MAX_LINES).collect::<Vec<_>>().join("\n");
    if out.len() > MAX_CHARS {
        let mut cut = MAX_CHARS;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str("\n…");
    } else if total > MAX_LINES {
        out.push_str(&format!("\n… {} more lines", total - MAX_LINES));
    }
    out
}

/// `- old` lines then `+ new` lines (Edit carries no line numbers or context).
fn diff_lines(old: &str, new: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    // Lines both sides share at the start and end are context.
    let (o, n): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let head = o.iter().zip(&n).take_while(|(a, b)| a == b).count();
    let tail = o[head..].iter().rev().zip(n[head..].iter().rev()).take_while(|(a, b)| a == b).count();
    out.extend(o[..head].iter().map(|l| format!(" {l}")));
    out.extend(o[head..o.len() - tail].iter().map(|l| format!("-{l}")));
    out.extend(n[head..n.len() - tail].iter().map(|l| format!("+{l}")));
    out.extend(o[o.len() - tail..].iter().map(|l| format!(" {l}")));
    out.join("\n")
}

/// The fence language for a path: its extension, which the highlighter knows as a token.
pub fn lang_of(path: &str) -> String {
    let name = path.replace('\\', "/");
    let name = name.rsplit('/').next().unwrap_or("");
    match name {
        "Dockerfile" => return "dockerfile".into(),
        "Makefile" => return "make".into(),
        _ => {}
    }
    match name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()) {
        Some(e) if e == "jsonl" => "json".into(),
        Some(e) if e.chars().all(|c| c.is_ascii_alphanumeric()) && !e.is_empty() => e,
        _ => "text".into(),
    }
}

/// `Read` numbers its lines (`   12\t` or `12→`); the numbers would break the highlighting.
fn strip_line_numbers(text: &str) -> String {
    let strip = |l: &str| -> Option<String> {
        let t = l.trim_start();
        let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        let rest = &t[digits..];
        rest.strip_prefix('\t').or_else(|| rest.strip_prefix('→')).map(str::to_string)
    };
    let lines: Vec<&str> = text.lines().collect();
    let numbered: Vec<Option<String>> = lines.iter().map(|l| strip(l)).collect();
    // Only when nearly every line is numbered (a trailing note may not be).
    if numbered.iter().filter(|n| n.is_some()).count() * 10 < lines.len() * 9 {
        return text.to_string();
    }
    lines.iter().zip(numbered).map(|(l, n)| n.unwrap_or_else(|| l.to_string())).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(p: &str) -> String {
        p.to_string()
    }

    #[test]
    fn bash_is_a_bash_block() {
        let md = input_markdown("Bash", r#"{"command":"cargo test -q","description":"Run tests"}"#, &same);
        assert_eq!(md, "Run tests\n\n```bash\ncargo test -q\n```");
    }

    #[test]
    fn edit_is_a_diff() {
        let md = input_markdown("Edit", r#"{"file_path":"src/a.rs","old_string":"fn a() {\n    1\n}","new_string":"fn a() {\n    2\n}"}"#, &same);
        assert_eq!(md, "`src/a.rs`\n\n```diff\n fn a() {\n-    1\n+    2\n }\n```");
    }

    #[test]
    fn read_result_loses_line_numbers_and_gets_the_language() {
        let md = result_markdown("Read", r#"{"file_path":"C:\\x\\main.rs"}"#, "     1\tfn main() {\n     2\t}\n");
        assert_eq!(md, "```rs\nfn main() {\n}\n```");
    }

    #[test]
    fn fences_outgrow_backticks_inside() {
        assert_eq!(fence("md", "a ``` b"), "````md\na ``` b\n````");
    }

    #[test]
    fn unknown_tools_are_pretty_json() {
        assert_eq!(input_markdown("Foo", r#"{"a":1}"#, &same), "```json\n{\n  \"a\": 1\n}\n```");
        assert_eq!(input_markdown("Foo", "not json", &same), "```text\nnot json\n```");
    }
}
