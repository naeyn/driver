//! A deliberately cheap, line-local syntax highlighter for the diff view: keywords, strings,
//! comments and numbers. No grammar, no multi-line state; good enough to read a diff.

use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tok {
    Keyword,
    String,
    Comment,
    Number,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Rust,
    CLike,
    Python,
    Shell,
    Toml,
    Json,
    Plain,
}

pub fn lang_for_path(path: &str) -> Lang {
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "rs" => Lang::Rust,
        "js" | "jsx" | "ts" | "tsx" | "go" | "c" | "h" | "cc" | "cpp" | "hpp" | "java" | "kt" | "swift" | "cs" | "qml" => Lang::CLike,
        "py" => Lang::Python,
        "sh" | "bash" | "ps1" | "yml" | "yaml" => Lang::Shell,
        "toml" => Lang::Toml,
        "json" | "jsonl" => Lang::Json,
        _ => Lang::Plain,
    }
}

const RUST_KW: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while", "Some", "None", "Ok", "Err",
];
const CLIKE_KW: &[&str] = &[
    "break", "case", "class", "const", "continue", "default", "else", "enum", "export", "extends", "false", "for", "func", "function", "if", "import", "interface", "let", "new", "null", "package", "private", "public", "return", "static", "struct", "switch", "this", "true", "type", "var", "void", "while",
];
const PY_KW: &[&str] = &[
    "and", "as", "async", "await", "class", "def", "elif", "else", "except", "False", "for", "from", "if", "import", "in", "is", "lambda", "None", "not", "or", "pass", "raise", "return", "self", "True", "try", "while", "with", "yield",
];
const SH_KW: &[&str] = &["if", "then", "else", "fi", "for", "do", "done", "case", "esac", "function", "return", "export", "true", "false"];
const JSON_KW: &[&str] = &["true", "false", "null"];

/// Highlighted spans of `line` (byte ranges); unlisted bytes are plain text.
pub fn tokenize(line: &str, lang: Lang) -> Vec<(Range<usize>, Tok)> {
    if lang == Lang::Plain {
        return Vec::new();
    }
    let (keywords, line_comment): (&[&str], &[&str]) = match lang {
        Lang::Rust => (RUST_KW, &["//"]),
        Lang::CLike => (CLIKE_KW, &["//"]),
        Lang::Python => (PY_KW, &["#"]),
        Lang::Shell => (SH_KW, &["#"]),
        Lang::Toml => (JSON_KW, &["#"]),
        Lang::Json => (JSON_KW, &[]),
        Lang::Plain => (&[], &[]),
    };
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if line_comment.iter().any(|p| line[i..].starts_with(p)) {
            out.push((i..bytes.len(), Tok::Comment));
            break;
        }
        if c == b'"' || (c == b'\'' && matches!(lang, Lang::Python | Lang::Shell | Lang::Toml | Lang::CLike)) {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != c {
                if bytes[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i = (i + 1).min(bytes.len());
            out.push((start..i, Tok::String));
            continue;
        }
        if c.is_ascii_digit() && (i == 0 || !is_ident(bytes[i - 1])) {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.') {
                i += 1;
            }
            out.push((start..i, Tok::Number));
            continue;
        }
        if is_ident_start(c) {
            let start = i;
            while i < bytes.len() && is_ident(bytes[i]) {
                i += 1;
            }
            if keywords.contains(&&line[start..i]) {
                out.push((start..i, Tok::Keyword));
            }
            continue;
        }
        // Advance one UTF-8 character.
        i += line[i..].chars().next().map_or(1, char::len_utf8);
    }
    out
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(line: &str, lang: Lang) -> Vec<(&str, Tok)> {
        tokenize(line, lang).into_iter().map(|(r, t)| (&line[r], t)).collect()
    }

    #[test]
    fn rust_line() {
        let s = spans("    let x = \"a \\\" b\"; // done 42", Lang::Rust);
        assert_eq!(s, vec![("let", Tok::Keyword), ("\"a \\\" b\"", Tok::String), ("// done 42", Tok::Comment)]);
    }

    #[test]
    fn numbers_not_inside_identifiers() {
        let s = spans("fn step_42() -> u8 { 42 }", Lang::Rust);
        assert_eq!(s, vec![("fn", Tok::Keyword), ("42", Tok::Number)]);
    }

    #[test]
    fn json() {
        let s = spans("{\"seq\":3,\"ok\":true}", Lang::Json);
        assert_eq!(s, vec![("\"seq\"", Tok::String), ("3", Tok::Number), ("\"ok\"", Tok::String), ("true", Tok::Keyword)]);
    }

    #[test]
    fn unterminated_string_and_unicode() {
        let s = spans("é \"abc", Lang::Rust);
        assert_eq!(s, vec![("\"abc", Tok::String)]);
    }

    #[test]
    fn lang_detection() {
        assert_eq!(lang_for_path("src/a.rs"), Lang::Rust);
        assert_eq!(lang_for_path("x/stream.jsonl"), Lang::Json);
        assert_eq!(lang_for_path("README"), Lang::Plain);
    }
}
