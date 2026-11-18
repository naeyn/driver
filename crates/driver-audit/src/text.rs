//! Small text helpers: content hashes, token estimates, trimming, line endings and a
//! front-matter parser for the YAML subset used by guidelines and SKILL.md files.

/// FNV-1a, 64 bit. Used for content fingerprints (staleness, dedupe), not security.
pub fn fnv64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// `fnv64:<16 hex digits>` of the text.
pub fn content_hash(text: &str) -> String {
    format!("fnv64:{:016x}", fnv64(text.as_bytes()))
}

/// Short hex id from parts (stable across runs and platforms).
pub fn short_id(parts: &[&str]) -> String {
    let mut buf = Vec::new();
    for p in parts {
        buf.extend_from_slice(p.as_bytes());
        buf.push(0x1f);
    }
    format!("{:016x}", fnv64(&buf))
}

/// Estimates the tokens a text costs in a model's context.
pub trait TokenEstimator: Send + Sync {
    fn estimate(&self, text: &str) -> u64;
}

/// Default estimator: one token per four characters, rounded up; characters outside
/// ASCII count double (they tokenise worse). An estimate, labelled as such in the UI.
#[derive(Clone, Copy, Debug, Default)]
pub struct CharEstimator;

impl TokenEstimator for CharEstimator {
    fn estimate(&self, text: &str) -> u64 {
        let units: u64 = text
            .chars()
            .map(|c| if c.is_ascii() { 1 } else { 2 })
            .sum();
        units.div_ceil(4)
    }
}

/// [`CharEstimator`] estimate.
pub fn estimate_tokens(text: &str) -> u64 {
    CharEstimator.estimate(text)
}

/// At most `max` characters; appends `…` when cut.
pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Whitespace collapsed to single spaces, trimmed.
pub fn one_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(256));
    for w in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    out
}

/// [`one_line`] then [`truncate_chars`].
pub fn clip(s: &str, max: usize) -> String {
    truncate_chars(&one_line(s), max)
}

/// The last `max` bytes of `s`, cut at a char boundary.
pub fn tail_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// The line ending a text uses: the first one found, LF when there is none.
pub fn detect_eol(text: &str) -> &'static str {
    match text.find('\n') {
        Some(i) if i > 0 && text.as_bytes()[i - 1] == b'\r' => "\r\n",
        _ => "\n",
    }
}

/// Text with every line ending converted to `eol`.
pub fn with_eol(text: &str, eol: &str) -> String {
    let lf = text.replace("\r\n", "\n");
    if eol == "\n" {
        lf
    } else {
        lf.replace('\n', eol)
    }
}

/// 1-based line number of a byte offset.
pub fn line_of(text: &str, offset: usize) -> u32 {
    let end = offset.min(text.len());
    (text.as_bytes()[..end].iter().filter(|b| **b == b'\n').count() + 1) as u32
}

// ---------------------------------------------------------------------------
// front matter

/// A front-matter value: a scalar or a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FmValue {
    Str(String),
    List(Vec<String>),
}

impl FmValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            FmValue::Str(s) => Some(s),
            FmValue::List(_) => None,
        }
    }

    /// A list, or a scalar as a one-element list (empty scalar: empty list).
    pub fn to_list(&self) -> Vec<String> {
        match self {
            FmValue::List(l) => l.clone(),
            FmValue::Str(s) if s.is_empty() => Vec::new(),
            FmValue::Str(s) => vec![s.clone()],
        }
    }
}

/// Parsed front matter (keys in file order).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrontMatter {
    pub fields: Vec<(String, FmValue)>,
}

impl FrontMatter {
    pub fn get(&self, key: &str) -> Option<&FmValue> {
        self.fields.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(FmValue::as_str)
    }

    pub fn list(&self, key: &str) -> Vec<String> {
        self.get(key).map(FmValue::to_list).unwrap_or_default()
    }
}

/// Split `---` front matter from the body. Returns `(None, text)` when the text does
/// not start with a `---` line; an error when the block is unterminated or malformed.
/// The body is the exact remainder of the input (line endings untouched).
pub fn split_front_matter(text: &str) -> Result<(Option<FrontMatter>, &str), String> {
    let t = text.strip_prefix('\u{feff}').unwrap_or(text);
    let first_end = t.find('\n').map(|i| i + 1).unwrap_or(t.len());
    if t[..first_end].trim_end() != "---" {
        return Ok((None, t));
    }
    let mut pos = first_end;
    let mut header_lines = Vec::new();
    loop {
        if pos >= t.len() {
            return Err("unterminated front matter (no closing ---)".into());
        }
        let end = t[pos..].find('\n').map(|i| pos + i + 1).unwrap_or(t.len());
        let line = t[pos..end].trim_end_matches(['\n', '\r']);
        if line.trim_end() == "---" || line.trim_end() == "..." {
            let fm = parse_fields(&header_lines)?;
            return Ok((Some(fm), &t[end..]));
        }
        header_lines.push(line);
        pos = end;
    }
}

fn unquote(v: &str) -> String {
    let v = v.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        let inner = &v[1..v.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(o) => out.push(o),
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return out;
    }
    if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        return v[1..v.len() - 1].replace("''", "'");
    }
    // trailing comment on a plain scalar
    match v.find(" #") {
        Some(i) => v[..i].trim_end().to_string(),
        None => v.to_string(),
    }
}

fn split_flow_list(v: &str) -> Vec<String> {
    let inner = v.trim().trim_start_matches('[').trim_end_matches(']');
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in inner.chars() {
        match quote {
            Some(q) if c == q => {
                quote = None;
                cur.push(c);
            }
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                cur.push(c);
            }
            None if c == ',' => {
                let s = unquote(&cur);
                if !s.is_empty() {
                    out.push(s);
                }
                cur.clear();
            }
            None => cur.push(c),
        }
    }
    let s = unquote(&cur);
    if !s.is_empty() {
        out.push(s);
    }
    out
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

fn parse_fields(lines: &[&str]) -> Result<FrontMatter, String> {
    let mut fm = FrontMatter::default();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        if indent_of(line) > 0 {
            return Err(format!("unexpected indented line {:?}", line.trim()));
        }
        let (k, v) = line
            .split_once(':')
            .ok_or_else(|| format!("bad front-matter line {line:?}"))?;
        let key = k.trim().to_string();
        if key.is_empty() || key.contains(' ') {
            return Err(format!("bad front-matter key {k:?}"));
        }
        let v = v.trim();
        i += 1;
        // continuation lines: indented (or list items)
        let mut cont = Vec::new();
        while i < lines.len() {
            let l = lines[i];
            if l.trim().is_empty() {
                cont.push(l);
                i += 1;
                continue;
            }
            if indent_of(l) > 0 || (l.trim_start().starts_with("- ") && v.is_empty()) {
                cont.push(l);
                i += 1;
            } else {
                break;
            }
        }
        while cont.last().is_some_and(|l| l.trim().is_empty()) {
            cont.pop();
        }
        let value = if v.starts_with('[') {
            FmValue::List(split_flow_list(v))
        } else if matches!(v, "|" | "|-" | "|+" | ">" | ">-" | ">+") {
            let min_indent = cont
                .iter()
                .filter(|l| !l.trim().is_empty())
                .map(|l| indent_of(l))
                .min()
                .unwrap_or(0);
            let body: Vec<&str> = cont
                .iter()
                .map(|l| if l.len() >= min_indent { &l[min_indent..] } else { "" })
                .collect();
            if v.starts_with('|') {
                FmValue::Str(body.join("\n").trim_end().to_string())
            } else {
                FmValue::Str(one_line(&body.join(" ")))
            }
        } else if v.is_empty() && cont.iter().any(|l| l.trim_start().starts_with("- ")) {
            FmValue::List(
                cont.iter()
                    .filter_map(|l| l.trim_start().strip_prefix("- "))
                    .map(unquote)
                    .filter(|s| !s.is_empty())
                    .collect(),
            )
        } else if cont.is_empty() {
            FmValue::Str(unquote(v))
        } else {
            // plain multi-line scalar: folded
            let mut s = unquote(v);
            for l in cont {
                if !l.trim().is_empty() {
                    if !s.is_empty() {
                        s.push(' ');
                    }
                    s.push_str(l.trim());
                }
            }
            FmValue::Str(s)
        };
        fm.fields.push((key, value));
    }
    Ok(fm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens("ää"), 1);
    }

    #[test]
    fn hashing_is_stable() {
        assert_eq!(content_hash(""), "fnv64:cbf29ce484222325");
        assert_ne!(content_hash("a"), content_hash("b"));
        assert_eq!(short_id(&["a", "b"]), short_id(&["a", "b"]));
        assert_ne!(short_id(&["ab", ""]), short_id(&["a", "b"]));
    }

    #[test]
    fn truncation() {
        assert_eq!(truncate_chars("hello", 10), "hello");
        assert_eq!(truncate_chars("hello world", 6), "hello…");
        assert_eq!(clip("  a \n b  ", 10), "a b");
        assert_eq!(tail_bytes("abcdef", 3), "def");
        assert_eq!(tail_bytes("aé", 1), "");
    }

    #[test]
    fn eol() {
        assert_eq!(detect_eol("a\r\nb\n"), "\r\n");
        assert_eq!(detect_eol("a\nb\r\n"), "\n");
        assert_eq!(detect_eol("abc"), "\n");
        assert_eq!(with_eol("a\nb\r\nc", "\r\n"), "a\r\nb\r\nc");
        assert_eq!(with_eol("a\r\nb", "\n"), "a\nb");
        assert_eq!(line_of("a\nb\nc", 4), 3);
    }

    #[test]
    fn front_matter_scalars_and_lists() {
        let t = "---\nname: my-skill\ndescription: \"Does: things\"\napplies_to: [src/**, 'tests/*.rs']\norder: 5 # first\n---\nBody\n";
        let (fm, body) = split_front_matter(t).unwrap();
        let fm = fm.unwrap();
        assert_eq!(fm.str("name"), Some("my-skill"));
        assert_eq!(fm.str("description"), Some("Does: things"));
        assert_eq!(fm.list("applies_to"), vec!["src/**", "tests/*.rs"]);
        assert_eq!(fm.str("order"), Some("5"));
        assert_eq!(body, "Body\n");
    }

    #[test]
    fn front_matter_block_lists_and_scalars() {
        let t = "---\r\napplies_to:\r\n  - src/**\r\n  - \"docs/*.md\"\r\ndescription: >\r\n  Folded\r\n  text\r\nnotes: |\r\n  line one\r\n  line two\r\n---\r\nrest";
        let (fm, body) = split_front_matter(t).unwrap();
        let fm = fm.unwrap();
        assert_eq!(fm.list("applies_to"), vec!["src/**", "docs/*.md"]);
        assert_eq!(fm.str("description"), Some("Folded text"));
        assert_eq!(fm.str("notes"), Some("line one\nline two"));
        assert_eq!(body, "rest");
    }

    #[test]
    fn front_matter_absent_or_broken() {
        let (fm, body) = split_front_matter("# Title\n").unwrap();
        assert!(fm.is_none());
        assert_eq!(body, "# Title\n");
        assert!(split_front_matter("---\nname: x\n").is_err());
        assert!(split_front_matter("---\nno colon here\n---\n").is_err());
        let (fm, _) = split_front_matter("\u{feff}---\nname: x\n---\n").unwrap();
        assert_eq!(fm.unwrap().str("name"), Some("x"));
    }

    #[test]
    fn plain_multiline_scalar_folds() {
        let t = "---\ndescription: first part\n  second part\n---\n";
        let (fm, _) = split_front_matter(t).unwrap();
        assert_eq!(fm.unwrap().str("description"), Some("first part second part"));
    }
}
