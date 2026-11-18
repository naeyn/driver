//! Shell-command normalisation for repetition detection.
//!
//! A command line (`cd x && cargo test -p foo 2>&1 | tail -20`) becomes a list of
//! normalised simple commands (`cargo test -p`): program basename, lower-cased, up to
//! two subcommand words, then its flags (sorted, values dropped). Paths, values,
//! quoted strings, redirections, environment assignments and trivial navigation or
//! inspection commands (`cd`, `ls`, `cat`, `grep`, …) are dropped. For interpreters
//! (`python`, `node`, `pwsh -File`, `bash`) the script's file name is kept, because
//! it is what identifies the procedure.

/// Commands that carry no procedure on their own.
const TRIVIAL: &[&str] = &[
    "cd", "pushd", "popd", "ls", "dir", "pwd", "echo", "cat", "head", "tail", "less", "more",
    "clear", "cls", "true", "false", "sleep", "which", "where", "type", "wc", "sort", "uniq",
    "grep", "egrep", "rg", "find", "findstr", "tree", "stat", "file", "du", "df", "printf",
    "set-location", "get-location", "get-childitem", "get-content", "write-host",
    "write-output", "select-string", "select-object", "start-sleep", "test-path",
    "measure-object", "format-table", "format-list", "out-string", "out-null", "out-host",
    "sl", "gci", "gc", "cat.exe", "exit", "export", "set", "source", ".", "tee",
    "xargs", "awk", "sed", "cut", "tr", "basename", "dirname", "realpath", "readlink", "date",
    "get-date", "whoami", "hostname", "env", "printenv", "history", "jq", "column",
    // shell builtins and conditions
    "break", "continue", "return", "shift", "local", "declare", "typeset", "readonly",
    "read", "unset", "wait", "trap", "let", "eval", ":", "[", "[[", "test", "seq",
];

/// Wrappers skipped to reach the real program.
const WRAPPERS: &[&str] = &["sudo", "time", "nohup", "command", "builtin", "exec", "call", "&"];

/// Shell keywords that introduce a command (`do cargo test`, `if cargo check`).
const LEAD_KEYWORDS: &[&str] = &["do", "then", "else", "elif", "if", "while", "until", "!", "{", "("];

/// Shell keywords that make the simple command structural (`for f in …`, `done`).
const STRUCTURAL: &[&str] = &[
    "done", "fi", "esac", "for", "case", "in", "select", "function", "}", ")", "foreach",
    "foreach-object", "%", "?", "where-object",
];

/// Interpreters whose first positional argument (a script) is kept.
const INTERPRETERS: &[&str] = &[
    "python", "python3", "py", "node", "bash", "sh", "zsh", "pwsh", "powershell", "ruby",
    "perl", "deno", "bun", "tsx", "ts-node", "cmd",
];

/// Split a command line into simple commands at `&&`, `||`, `;`, `|`, `&` and newlines,
/// outside quotes. Lines after a heredoc start (`<<`) and `#` comment lines are dropped.
pub fn split_simple(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    let mut heredoc = false;
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            cur.push(c);
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                cur.push(c);
            }
            '<' if chars.peek() == Some(&'<') => {
                heredoc = true;
                cur.push(c);
            }
            '\n' => {
                push_simple(&mut out, &mut cur);
                if heredoc {
                    return out;
                }
            }
            ';' => push_simple(&mut out, &mut cur),
            '&' | '|' => {
                // `2>&1`, `&>`: redirections, not separators
                let prev = cur.chars().last();
                if c == '&' && (prev == Some('>') || chars.peek() == Some(&'>')) {
                    cur.push(c);
                    continue;
                }
                if chars.peek() == Some(&c) {
                    chars.next();
                }
                push_simple(&mut out, &mut cur);
            }
            _ => cur.push(c),
        }
    }
    push_simple(&mut out, &mut cur);
    out
}

fn push_simple(out: &mut Vec<String>, cur: &mut String) {
    let t = cur.trim();
    if !t.is_empty() && !t.starts_with('#') {
        out.push(t.to_string());
    }
    cur.clear();
}

/// Shell-like word splitting with quotes; quoted words keep a marker so they are
/// recognisable as values.
pub fn words(simple: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut had_quote = false;
    for c in simple.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                had_quote = true;
            }
            None if c.is_whitespace() => {
                if !cur.is_empty() || had_quote {
                    out.push(if had_quote { format!("\u{1}{cur}") } else { cur.clone() });
                }
                cur.clear();
                had_quote = false;
            }
            None => cur.push(c),
        }
    }
    if !cur.is_empty() || had_quote {
        out.push(if had_quote { format!("\u{1}{cur}") } else { cur });
    }
    out
}

fn basename(p: &str) -> &str {
    p.rsplit(['/', '\\']).next().unwrap_or(p)
}

fn program_name(w: &str) -> String {
    let b = basename(w.trim_start_matches('\u{1}')).to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com"] {
        if let Some(s) = b.strip_suffix(ext) {
            if !s.is_empty() {
                return s.to_string();
            }
        }
    }
    b
}

fn is_word(w: &str) -> bool {
    let b = w.as_bytes();
    let hexish = b.len() >= 6
        && b.iter().any(u8::is_ascii_digit)
        && b.iter().all(|c| c.is_ascii_hexdigit());
    !b.is_empty()
        && b.len() <= 40
        && !hexish
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_' | b':'))
}

fn is_redirect(w: &str) -> bool {
    let w = w.trim_start_matches(|c: char| c.is_ascii_digit());
    w.starts_with('>') || w.starts_with('<') || w.starts_with("&>")
}

fn is_env_assignment(w: &str) -> bool {
    // `S="a b"` is one word that carries the quote marker
    let w = w.trim_start_matches('\u{1}');
    match w.split_once('=') {
        Some((k, _)) => {
            !k.is_empty()
                && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !k.as_bytes()[0].is_ascii_digit()
        }
        None => false,
    }
}

fn is_flag(w: &str) -> bool {
    w.len() > 1 && w.starts_with('-') && !w.starts_with("\u{1}")
}

fn flag_name(w: &str) -> String {
    let n = w.split('=').next().unwrap_or(w);
    n.split(':').next().unwrap_or(n).to_string()
}

/// Normalise one simple command. `None` for trivial commands and empty input.
pub fn normalize_simple(simple: &str) -> Option<String> {
    let ws = words(simple);
    let mut i = 0;
    // environment assignments and wrappers
    while i < ws.len()
        && (is_env_assignment(&ws[i])
            || WRAPPERS.contains(&ws[i].as_str())
            || LEAD_KEYWORDS.contains(&ws[i].as_str()))
    {
        i += 1;
    }
    if i >= ws.len() || STRUCTURAL.contains(&ws[i].to_ascii_lowercase().as_str()) {
        return None;
    }
    // `R=$(ls -d x)`: the words after an assignment holding a command substitution
    // belong to the substitution, not to a program
    if ws[..i].iter().any(|w| is_env_assignment(w) && (w.contains("$(") || w.contains('`'))) {
        return None;
    }
    if ws[i].trim_start_matches('\u{1}').starts_with('-') {
        return None;
    }
    let prog = program_name(&ws[i]);
    if prog.is_empty() || TRIVIAL.contains(&prog.as_str()) {
        return None;
    }
    if prog.starts_with('$') || prog.starts_with('(') || prog.starts_with('{') {
        return None;
    }
    i += 1;
    let mut parts = vec![prog.clone()];
    let mut flags: Vec<String> = Vec::new();
    let interpreter = INTERPRETERS.contains(&prog.as_str());
    let mut subwords = 0;
    let mut seen_flag = false;
    let mut script_kept = false;
    let mut skip_next = false;
    while i < ws.len() {
        let w = &ws[i];
        i += 1;
        if skip_next {
            skip_next = false;
            continue;
        }
        if w.starts_with('#') {
            break; // trailing comment
        }
        if is_redirect(w) {
            // `> file` with a separate target
            let t = w.trim_start_matches(|c: char| c.is_ascii_digit());
            if t == ">" || t == ">>" || t == "<" || t == "&>" {
                skip_next = true;
            }
            continue;
        }
        if prog == "git" && (w == "-C" || w == "-c") {
            skip_next = true;
            continue;
        }
        if is_flag(w) {
            seen_flag = true;
            let f = flag_name(w);
            if (f.eq_ignore_ascii_case("-file") || f.eq_ignore_ascii_case("-f"))
                && (prog == "pwsh" || prog == "powershell")
            {
                if let Some(next) = ws.get(i) {
                    parts.push(basename(next.trim_start_matches('\u{1}')).to_string());
                    script_kept = true;
                    i += 1;
                }
                continue;
            }
            if f == "-m" && prog.starts_with("py") && !script_kept {
                // `python -m module`: the module identifies the procedure
                if let Some(next) = ws.get(i) {
                    parts.push(next.trim_start_matches('\u{1}').to_string());
                    script_kept = true;
                    i += 1;
                }
                continue;
            }
            if (prog == "pwsh" || prog == "powershell")
                && (f.eq_ignore_ascii_case("-command") || f.eq_ignore_ascii_case("-c"))
            {
                // the payload is another command line: normalise its first command
                let rest: Vec<String> = ws[i..]
                    .iter()
                    .map(|s| s.trim_start_matches('\u{1}').to_string())
                    .collect();
                return normalize_command(&rest.join(" ")).into_iter().next();
            }
            if !flags.contains(&f) && flags.len() < 6 {
                flags.push(f);
            }
            continue;
        }
        if interpreter && !script_kept && !w.starts_with('\u{1}') {
            let b = basename(w);
            if b.contains('.') || w.contains('/') || w.contains('\\') {
                parts.push(b.to_string());
                script_kept = true;
                continue;
            }
        }
        if !seen_flag && subwords < 2 && is_word(w) {
            parts.push(w.clone());
            subwords += 1;
            continue;
        }
        // positional value: dropped
        if !seen_flag && subwords == 0 {
            // first positional is not a word (a path, a value): stop collecting words
            subwords = 2;
        }
    }
    flags.sort();
    parts.extend(flags);
    Some(parts.join(" "))
}

/// Normalise a full command line into its non-trivial simple commands.
pub fn normalize_command(cmd: &str) -> Vec<String> {
    split_simple(cmd)
        .iter()
        .filter_map(|s| normalize_simple(s))
        .collect()
}

/// Tool names (any backend) whose input is a shell command.
pub const SHELL_TOOLS: &[&str] = &[
    "Bash",
    "PowerShell",
    "bash",
    "shell",
    "exec_command",
    "run_shell_command",
    "terminal",
    "local_shell",
];

/// The command text of a shell tool call's input (`command` string, or an argv array).
pub fn command_of_input(input: &serde_json::Value) -> Option<String> {
    let c = input.get("command").or_else(|| input.get("cmd"))?;
    match c {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(a) => {
            let parts: Vec<&str> = a.iter().filter_map(|v| v.as_str()).collect();
            // ["bash", "-lc", "real command"]
            if parts.len() >= 3 && (parts[1] == "-lc" || parts[1] == "-c") {
                Some(parts[2..].join(" "))
            } else {
                Some(parts.join(" "))
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> Vec<String> {
        normalize_command(s)
    }

    #[test]
    fn basic_normalisation() {
        assert_eq!(n("cargo test -p driver-audit --lib"), ["cargo test --lib -p"]);
        assert_eq!(
            n("cd crates/x && cargo build --release 2>&1 | tail -20"),
            ["cargo build --release"]
        );
        assert_eq!(n("git commit -m \"fix: thing\""), ["git commit -m"]);
        assert_eq!(n("git -C ../repo status --short"), ["git status --short"]);
        assert_eq!(n("npm run build:prod"), ["npm run build:prod"]);
        assert_eq!(n("RUST_LOG=debug cargo run --bin core"), ["cargo run --bin"]);
        assert_eq!(n("C:\\tools\\Node.EXE scripts/gen.mjs --out x"), ["node gen.mjs --out"]);
        assert_eq!(n("python -m pytest tests/unit -x"), ["python pytest -x"]);
        assert_eq!(
            n("pwsh -NoProfile -File .\\scripts\\release.ps1 -Version 1.2"),
            ["pwsh release.ps1 -NoProfile -Version"]
        );
        assert_eq!(n("cargo test # all of them"), ["cargo test"]);
    }

    #[test]
    fn trivial_and_separators() {
        assert!(n("ls -la && cat README.md | grep x").is_empty());
        assert_eq!(
            n("cargo fmt; cargo clippy -- -D warnings"),
            ["cargo fmt", "cargo clippy -- -D"]
        );
        assert_eq!(n("make test\nmake lint"), ["make test", "make lint"]);
        assert_eq!(
            n("cat > f.txt <<'EOF'\nline one\ncargo nonsense\nEOF"),
            Vec::<String>::new()
        );
        assert_eq!(n("# comment\ncargo check"), ["cargo check"]);
        assert_eq!(
            n("for f in a b; do cargo test -p $f; done"),
            ["cargo test -p"]
        );
        assert_eq!(
            n("if cargo check; then cargo build; else make; fi"),
            ["cargo check", "cargo build", "make"]
        );
        assert!(n("for f in *.rs; do echo $f; done").is_empty());
        // seen in real transcripts
        assert!(n("R=$(ls -d ~/.cargo/registry/src/*/bevy_ui-0.16.1); sed -n 1,2p $R/x.rs").is_empty());
        assert_eq!(n("S=\"$TEMP/x y/scratchpad\"; python -I -c \"print(1)\""), ["python -I -c"]);
        assert_eq!(
            n("for i in $(seq 1 30); do [ -f cmd.txt ] || break; sleep 1; done; cargo test"),
            ["cargo test"]
        );
    }

    #[test]
    fn values_are_dropped() {
        assert_eq!(n("docker run -it ubuntu:22.04 bash"), ["docker run -it"]);
        assert_eq!(n("gh pr view 123 --json title"), ["gh pr view --json"]);
        assert_eq!(n("./build.ps1 -Release"), ["build.ps1 -Release"]);
        assert_eq!(n("git checkout a1b2c3d"), ["git checkout"]);
    }

    #[test]
    fn powershell_command_payload() {
        assert_eq!(
            n("powershell -NoProfile -Command \"cargo test --workspace\""),
            ["cargo test --workspace"]
        );
    }

    #[test]
    fn input_shapes() {
        let v = serde_json::json!({"command": "cargo test"});
        assert_eq!(command_of_input(&v).as_deref(), Some("cargo test"));
        let v = serde_json::json!({"command": ["bash", "-lc", "make lint"]});
        assert_eq!(command_of_input(&v).as_deref(), Some("make lint"));
        assert!(command_of_input(&serde_json::json!({"x": 1})).is_none());
    }
}
