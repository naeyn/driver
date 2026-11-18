//! A simple redaction pass for obvious secrets. Applied to every string that leaves
//! the CLI-history importer (prompts, commands, error lines, excerpts, titles) and to
//! event-log excerpts served to audit sessions.
//!
//! What it catches (all replaced by `[REDACTED]`):
//! * PEM private-key blocks;
//! * `Authorization:` headers and `Bearer` / `Basic` credentials;
//! * credentials in URLs (`scheme://user:pass@host`);
//! * values of secret-named keys: `API_KEY=…`, `"password": "…"`, `token: …`
//!   (env files, JSON, YAML, CLI flags like `--token=…`);
//! * well-known token formats (`sk-…`, `ghp_…`, `github_pat_…`, `glpat-…`, `xox?-…`,
//!   `AKIA…`, `AIza…`, `npm_…`, `hf_…`, JWTs);
//! * long random-looking strings (≥ 32 characters mixing upper case, lower case and
//!   digits with a high class-switch rate).
//!
//! It is deliberately conservative about prose and code identifiers, so it can miss
//! secrets that look like ordinary words. It is a safety net, not a guarantee.

use std::borrow::Cow;

pub const MARK: &str = "[REDACTED]";

const SECRET_WORDS: &[&str] = &[
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "PASSPHRASE",
    "PWD",
    "APIKEY",
    "API_KEY",
    "API-KEY",
    "ACCESS_KEY",
    "ACCESSKEY",
    "PRIVATE_KEY",
    "PRIVATEKEY",
    "CREDENTIAL",
    "COOKIE",
    "AUTHORIZATION",
    "AUTH",
    "DSN",
    "CONNECTION_STRING",
    "CONNECTIONSTRING",
    "SIGNING_KEY",
    "SESSION_KEY",
];

fn is_secret_name(name: &str) -> bool {
    let n = name.trim_start_matches('-').to_ascii_uppercase();
    if n.is_empty() {
        return false;
    }
    if SECRET_WORDS.iter().any(|w| n.contains(w)) {
        // `AUTHOR`, `AUTHORS` are not secrets
        if n.contains("AUTHOR") && !n.contains("AUTHORIZATION") {
            return SECRET_WORDS
                .iter()
                .filter(|w| **w != "AUTH")
                .any(|w| n.contains(w));
        }
        return true;
    }
    n.ends_with("_KEY") || n.ends_with("-KEY")
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.'
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'/' | b'=' | b'.' | b'~')
}

fn is_placeholder(v: &str) -> bool {
    let l = v.to_ascii_lowercase();
    v.starts_with('$')
        || v.starts_with('<')
        || v.starts_with('{')
        || v.starts_with('%')
        || v.starts_with('(')
        || v.starts_with('[')
        || v.starts_with('&')
        || v.starts_with('*')
        || matches!(
            l.as_str(),
            "null" | "none" | "true" | "false" | "undefined" | "nil" | "string" | "str" | "xxx"
        )
}

fn looks_secret(v: &str) -> bool {
    v.len() >= 8
        && !v.contains(char::is_whitespace)
        && v.chars().any(|c| c.is_ascii_digit())
        && v.chars().any(|c| c.is_ascii_alphabetic())
}

/// Redact obvious secrets. Borrowed when nothing was found.
pub fn redact(text: &str) -> Cow<'_, str> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    pem_blocks(text, &mut ranges);
    key_values(text, &mut ranges);
    schemes(text, &mut ranges);
    url_credentials(text, &mut ranges);
    tokens(text, &mut ranges);
    if ranges.is_empty() {
        return Cow::Borrowed(text);
    }
    ranges.sort();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (s, e) in ranges {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for (s, e) in merged {
        let (s, e) = (floor_boundary(text, s), ceil_boundary(text, e));
        if s < pos {
            continue;
        }
        out.push_str(&text[pos..s]);
        out.push_str(MARK);
        pos = e;
    }
    out.push_str(&text[pos..]);
    Cow::Owned(out)
}

/// [`redact`] into an owned string.
pub fn redacted(text: &str) -> String {
    redact(text).into_owned()
}

fn floor_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn pem_blocks(text: &str, out: &mut Vec<(usize, usize)>) {
    let mut from = 0;
    while let Some(i) = text[from..].find("-----BEGIN ") {
        let start = from + i;
        let line_end = text[start..].find('\n').map(|j| start + j).unwrap_or(text.len());
        if !text[start..line_end].contains("PRIVATE KEY") {
            from = line_end;
            continue;
        }
        let end = match text[line_end..].find("-----END ") {
            Some(j) => {
                let e = line_end + j;
                text[e..]
                    .find('\n')
                    .map(|k| e + k)
                    .unwrap_or(text.len())
            }
            None => text.len(),
        };
        out.push((start, end));
        from = end;
        if from >= text.len() {
            break;
        }
    }
}

fn key_values(text: &str, out: &mut Vec<(usize, usize)>) {
    let b = text.as_bytes();
    for i in 0..b.len() {
        let sep = b[i];
        if sep != b'=' && sep != b':' {
            continue;
        }
        // operators and paths, not assignments
        if sep == b'=' {
            let prev = if i > 0 { b[i - 1] } else { 0 };
            let next = b.get(i + 1).copied().unwrap_or(0);
            if matches!(prev, b'=' | b'!' | b'<' | b'>') || matches!(next, b'=' | b'>') {
                continue;
            }
        } else {
            let next = b.get(i + 1).copied().unwrap_or(0);
            let prev = if i > 0 { b[i - 1] } else { 0 };
            if next == b':' || prev == b':' || next == b'/' || next == b'\\' {
                continue;
            }
        }
        // name before the separator: optional spaces and closing quote
        let mut j = i;
        while j > 0 && b[j - 1] == b' ' {
            j -= 1;
        }
        let mut quoted_name = false;
        if j > 0 && (b[j - 1] == b'"' || b[j - 1] == b'\'') {
            j -= 1;
            quoted_name = true;
        }
        let name_end = j;
        while j > 0 && is_name_byte(b[j - 1]) {
            j -= 1;
        }
        if j == name_end {
            continue;
        }
        let name = &text[j..name_end];
        if !is_secret_name(name) {
            continue;
        }
        let is_auth = name.to_ascii_uppercase().contains("AUTHORIZATION");
        // value
        let mut k = i + 1;
        while k < b.len() && (b[k] == b' ' || b[k] == b'\t') {
            k += 1;
        }
        if k >= b.len() || b[k] == b'\n' || b[k] == b'\r' {
            continue;
        }
        let (vs, ve, quoted) = if b[k] == b'"' || b[k] == b'\'' {
            let q = b[k];
            let vs = k + 1;
            let mut ve = vs;
            while ve < b.len() && b[ve] != q && b[ve] != b'\n' {
                if b[ve] == b'\\' {
                    ve += 1;
                }
                ve += 1;
            }
            (vs, ve.min(b.len()), true)
        } else {
            let vs = k;
            let mut ve = vs;
            while ve < b.len() {
                let c = b[ve];
                let stop = if is_auth {
                    c == b'\n' || c == b'\r' || c == b'"' || c == b'\''
                } else {
                    c.is_ascii_whitespace()
                        || matches!(c, b',' | b';' | b')' | b'}' | b']' | b'"' | b'\'' | b'&')
                };
                if stop {
                    break;
                }
                ve += 1;
            }
            (vs, ve, false)
        };
        if vs >= ve {
            continue;
        }
        let v = &text[floor_boundary(text, vs)..ceil_boundary(text, ve)];
        if v == MARK || is_placeholder(v) {
            continue;
        }
        let ok = quoted || quoted_name || sep == b'=' || is_auth || looks_secret(v);
        if ok {
            out.push((vs, ve));
        }
    }
}

fn schemes(text: &str, out: &mut Vec<(usize, usize)>) {
    let lower = text.to_ascii_lowercase();
    for scheme in ["bearer ", "basic ", "token "] {
        let mut from = 0;
        while let Some(i) = lower[from..].find(scheme) {
            let start = from + i + scheme.len();
            let b = text.as_bytes();
            let mut e = start;
            while e < b.len() && is_token_byte(b[e]) {
                e += 1;
            }
            let tok = &text[start..e];
            if tok.len() >= 12 && looks_secret(tok) {
                out.push((start, e));
            }
            from = start;
        }
    }
}

fn url_credentials(text: &str, out: &mut Vec<(usize, usize)>) {
    let mut from = 0;
    while let Some(i) = text[from..].find("://") {
        let start = from + i + 3;
        let b = text.as_bytes();
        let mut e = start;
        let mut at = None;
        while e < b.len() && e - start < 256 {
            let c = b[e];
            if c == b'@' {
                at = Some(e);
                break;
            }
            if matches!(c, b'/' | b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'<' | b'>') {
                break;
            }
            e += 1;
        }
        if let Some(at) = at {
            let info = &text[start..at];
            if info.contains(':') || info.len() >= 16 {
                out.push((start, at));
            }
        }
        from = start;
    }
}

const PREFIXES: &[(&str, usize)] = &[
    ("sk-ant-", 20),
    ("sk-proj-", 20),
    ("sk-", 24),
    ("sk_live_", 16),
    ("sk_test_", 16),
    ("rk_live_", 16),
    ("ghp_", 20),
    ("gho_", 20),
    ("ghu_", 20),
    ("ghs_", 20),
    ("ghr_", 20),
    ("github_pat_", 30),
    ("glpat-", 20),
    ("xoxb-", 15),
    ("xoxp-", 15),
    ("xoxa-", 15),
    ("xoxr-", 15),
    ("xapp-", 15),
    ("AIza", 35),
    ("npm_", 36),
    ("pypi-", 40),
    ("hf_", 30),
    ("SG.", 40),
];

fn class(c: u8) -> u8 {
    if c.is_ascii_uppercase() {
        0
    } else if c.is_ascii_lowercase() {
        1
    } else if c.is_ascii_digit() {
        2
    } else {
        3
    }
}

fn tokens(text: &str, out: &mut Vec<(usize, usize)>) {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !is_token_byte(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && is_token_byte(b[i]) {
            i += 1;
        }
        let mut end = i;
        while end > start && matches!(b[end - 1], b'.' | b'-' | b'/') {
            end -= 1;
        }
        let tok = &text[start..end];
        if tok.len() < 16 {
            continue;
        }
        // a word boundary must precede a prefix token (not the middle of a path)
        if PREFIXES
            .iter()
            .any(|(p, min)| tok.starts_with(p) && tok.len() >= *min && looks_secret(tok))
        {
            out.push((start, end));
            continue;
        }
        if (tok.starts_with("AKIA") || tok.starts_with("ASIA"))
            && tok.len() == 20
            && tok.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        {
            out.push((start, end));
            continue;
        }
        if tok.starts_with("eyJ") && tok.matches('.').count() == 2 && tok.len() >= 30 {
            out.push((start, end));
            continue;
        }
        if tok.len() >= 32 && !tok.contains('/') && !tok.contains('.') {
            let bytes = tok.as_bytes();
            let upper = bytes.iter().any(u8::is_ascii_uppercase);
            let lower = bytes.iter().any(u8::is_ascii_lowercase);
            let digit = bytes.iter().any(u8::is_ascii_digit);
            if upper && lower && digit {
                let switches = bytes
                    .windows(2)
                    .filter(|w| class(w[0]) != class(w[1]))
                    .count();
                if switches * 2 >= bytes.len() {
                    out.push((start, end));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(s: &str) -> String {
        redacted(s)
    }

    #[test]
    fn env_and_config_values() {
        assert_eq!(r("API_KEY=abc123def"), "API_KEY=[REDACTED]");
        assert_eq!(
            r("export GITHUB_TOKEN=\"ghx_shortish\" && run"),
            "export GITHUB_TOKEN=\"[REDACTED]\" && run"
        );
        assert_eq!(r("DB_PASSWORD = hunter2"), "DB_PASSWORD = [REDACTED]");
        assert_eq!(r("{\"password\": \"pw\"}"), "{\"password\": \"[REDACTED]\"}");
        assert_eq!(r("client_secret: s3cr3tValue99"), "client_secret: [REDACTED]");
        assert_eq!(r("mytool --token=abcdef123456"), "mytool --token=[REDACTED]");
        assert_eq!(r("STRIPE_KEY=rk_x"), "STRIPE_KEY=[REDACTED]");
    }

    #[test]
    fn headers_and_urls() {
        assert_eq!(
            r("curl -H 'Authorization: Bearer abc.def-123456789' https://x"),
            "curl -H 'Authorization: [REDACTED]' https://x"
        );
        assert_eq!(
            r("git clone https://user:p4ssw0rd@github.com/o/r.git"),
            "git clone https://[REDACTED]@github.com/o/r.git"
        );
        assert_eq!(
            r("use bearer eyJhbGciOi1234567890abcdef"),
            "use bearer [REDACTED]"
        );
    }

    #[test]
    fn known_token_formats() {
        let gh = format!("ghp_{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
        assert_eq!(r(&format!("token is {gh} ok")), "token is [REDACTED] ok");
        assert_eq!(r("key AKIAIOSFODNN7EXAMPLE here"), "key [REDACTED] here");
        assert_eq!(
            r("sk-ant-api03-abcdefghijklmnop1234567890"),
            "[REDACTED]"
        );
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
        assert_eq!(r(&format!("jwt {jwt}")), "jwt [REDACTED]");
        assert_eq!(
            r("value Zx8Kq2LmN4pR7sT1vW3yB6dF9gH0jA5c"),
            "value [REDACTED]"
        );
    }

    #[test]
    fn private_keys() {
        let t = "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIEow\nabc\n-----END RSA PRIVATE KEY-----\nafter";
        assert_eq!(r(t), "before\n[REDACTED]\nafter");
        let pubk = "-----BEGIN PUBLIC KEY-----\nabc\n-----END PUBLIC KEY-----";
        assert_eq!(r(pubk), pubk);
    }

    #[test]
    fn ordinary_text_is_left_alone() {
        for s in [
            "cargo test -p driver-audit --lib",
            "see src/components/SomeComponent2/index.tsx and docs/spec.md",
            "commit 3f2a9c1e8b7d6a5f4e3d2c1b0a9f8e7d6c5b4a39",
            "id 550e8400-e29b-41d4-a716-446655440000",
            "let author = \"Ann\"; if a == b { x => y }",
            "The token budget is 4000 per page.",
            "fn my_very_long_function_name_with_2_Parts()",
            "http://localhost:8080/path",
            "Read the auth module first",
            "token: Option<String>",
            "authors: [a, b]",
            "std::fs::write(path, bytes)",
        ] {
            assert_eq!(r(s), s, "changed: {s}");
        }
    }

    #[test]
    fn utf8_safe() {
        let s = "Passwort: äöü PASSWORD=ü1234567 ✓";
        let out = r(s);
        assert!(out.contains("PASSWORD=[REDACTED]"));
        assert!(out.ends_with('✓'));
    }
}
