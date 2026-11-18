//! Cheap, explainable text similarity for "the user explained this again".
//!
//! Prompts are split into sentences; only *rule-like* sentences count (they contain
//! a marker such as "always", "never", "don't", "instead", "make sure", "bitte",
//! "immer", …), which keeps task descriptions ("fix the failing login test") from
//! being reported as re-explained instructions. Each sentence becomes a set of content
//! words (lower-cased, stop words removed, a plural `s` stripped). Two sentences are
//! similar when the Jaccard index of their word sets reaches a threshold; similar
//! sentences are grouped with union-find. A group explains itself through the words
//! most of its members share.

use std::collections::{BTreeMap, BTreeSet};

/// Default Jaccard threshold.
pub const DEFAULT_THRESHOLD: f64 = 0.5;
/// Sentences with fewer content words are ignored.
pub const MIN_WORDS: usize = 3;
/// Sentences with more content words are ignored (pasted text, logs).
pub const MAX_WORDS: usize = 40;

const STOP: &[&str] = &[
    // English
    "the", "and", "for", "you", "your", "are", "was", "were", "this", "that", "these",
    "those", "with", "from", "into", "onto", "about", "but", "not", "can", "could", "would",
    "will", "shall", "has", "have", "had", "been", "being", "its", "it's", "our", "out",
    "all", "any", "some", "there", "here", "then", "than", "when", "what", "which", "who",
    "how", "why", "where", "just", "also", "very", "too", "please", "thanks", "thank", "let",
    "lets", "let's", "get", "got", "now", "one", "two", "via", "per", "like", "them", "they",
    "their", "him", "her", "she", "his", "hers", "i'm", "i've", "i'd", "we're", "you're",
    "don't", "doesn't", "didn't", "isn't", "aren't", "can't", "won't", "should", "must",
    "always", "never", "instead", "make", "sure", "remember", "again", "use", "using",
    "used", "need", "needs", "want", "does", "did", "doing", "done", "only", "each", "every",
    "other", "more", "most", "such", "own", "same", "yes", "okay", "ok", "hey", "hi",
    // German
    "der", "die", "das", "den", "dem", "des", "und", "oder", "aber", "ist", "sind", "war",
    "nicht", "mit", "für", "auf", "ein", "eine", "einen", "einem", "einer", "zu", "im", "in",
    "ich", "du", "es", "sie", "wir", "ihr", "bitte", "auch", "noch", "schon", "nur", "wie",
    "was", "wo", "wenn", "dann", "dass", "immer", "nie", "niemals", "kein", "keine",
    "statt", "anstatt", "sondern", "mal", "doch", "bei", "von", "vom", "zum", "zur", "als",
    "hat", "habe", "haben", "wird", "werden", "kann", "muss", "soll", "sollst", "denk",
];

const RULE_MARKERS: &[&str] = &[
    "always", "never", "don't", "dont", "do not", "does not", "must", "should", "shouldn't",
    "instead", "prefer", "make sure", "remember", "avoid", "stop ", "no more", "only use",
    "please use", "keep ", "not ", "rather than", "as i said", "again", "i told you",
    "immer", "nie ", "niemals", "nicht", "bitte", "statt", "sondern", "kein", "denk dran",
    "achte", "vergiss",
];

/// Is this sentence phrased like a rule or a correction?
pub fn is_rule_like(sentence: &str) -> bool {
    let l = format!(" {} ", sentence.to_lowercase());
    RULE_MARKERS.iter().any(|m| l.contains(m))
}

/// Split prompt text into sentences: fenced code blocks and wrapper lines removed,
/// split at `.`, `!`, `?`, `;` followed by space, and at line breaks.
pub fn sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || t.is_empty() || t.starts_with('<') || t.starts_with('>') {
            continue;
        }
        let mut cur = String::new();
        let chars: Vec<char> = t.chars().collect();
        for (i, c) in chars.iter().enumerate() {
            cur.push(*c);
            let end = matches!(c, '.' | '!' | '?' | ';')
                && chars.get(i + 1).is_none_or(|n| n.is_whitespace());
            if end {
                push_sentence(&mut out, &cur);
                cur.clear();
            }
        }
        push_sentence(&mut out, &cur);
    }
    out
}

fn push_sentence(out: &mut Vec<String>, s: &str) {
    let s = s.trim().trim_start_matches(['-', '*', '•', ' ']).trim();
    if s.chars().filter(|c| c.is_alphabetic()).count() >= 8 {
        out.push(s.to_string());
    }
}

fn stem(w: &str) -> String {
    let n = w.chars().count();
    if n > 4 && w.ends_with('s') && !w.ends_with("ss") {
        w[..w.len() - 1].to_string()
    } else {
        w.to_string()
    }
}

/// Content words of a sentence.
pub fn content_words(sentence: &str) -> BTreeSet<String> {
    let lower = sentence.to_lowercase();
    let mut out = BTreeSet::new();
    for raw in lower.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '\'' || c == '-')) {
        let w = raw.trim_matches(|c: char| c == '\'' || c == '-' || c == '_');
        if w.chars().count() < 3 || w.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if w.starts_with("http") || STOP.contains(&w) {
            continue;
        }
        out.insert(stem(w));
    }
    out
}

/// Jaccard index of two word sets.
pub fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count();
    let union = a.len() + b.len() - inter;
    inter as f64 / union as f64
}

struct Dsu(Vec<usize>);

impl Dsu {
    fn find(&mut self, x: usize) -> usize {
        let mut r = x;
        while self.0[r] != r {
            r = self.0[r];
        }
        let mut y = x;
        while self.0[y] != r {
            let n = self.0[y];
            self.0[y] = r;
            y = n;
        }
        r
    }
    fn union(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            self.0[ra.max(rb)] = ra.min(rb);
        }
    }
}

/// Group word sets whose Jaccard index reaches `threshold`. Returns groups of at
/// least two members (indices, ascending), ordered by their first member.
///
/// Candidate pairs come from an inverted index over words; words shared by more
/// than `max(50, n/5)` sets are not used to generate candidates (they still count
/// in the index), which keeps this near-linear on large inputs.
pub fn cluster(sets: &[BTreeSet<String>], threshold: f64) -> Vec<Vec<usize>> {
    let n = sets.len();
    let mut postings: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, s) in sets.iter().enumerate() {
        for w in s {
            postings.entry(w.as_str()).or_default().push(i);
        }
    }
    let cap = (n / 5).max(50);
    let mut dsu = Dsu((0..n).collect());
    let mut tried: BTreeSet<(usize, usize)> = BTreeSet::new();
    for list in postings.values() {
        if list.len() < 2 || list.len() > cap {
            continue;
        }
        for (k, &a) in list.iter().enumerate() {
            for &b in &list[k + 1..] {
                if !tried.insert((a, b)) {
                    continue;
                }
                if jaccard(&sets[a], &sets[b]) >= threshold {
                    dsu.union(a, b);
                }
            }
        }
        if tried.len() > 2_000_000 {
            break;
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..n {
        let r = dsu.find(i);
        groups.entry(r).or_default().push(i);
    }
    let mut out: Vec<Vec<usize>> = groups.into_values().filter(|g| g.len() >= 2).collect();
    out.sort_by_key(|g| g[0]);
    out
}

/// Words that at least half of the members share (the explanation of a group).
pub fn shared_words(sets: &[BTreeSet<String>], members: &[usize]) -> Vec<String> {
    let mut count: BTreeMap<&str, usize> = BTreeMap::new();
    for &m in members {
        for w in &sets[m] {
            *count.entry(w.as_str()).or_default() += 1;
        }
    }
    let need = members.len().div_ceil(2).max(2);
    let mut words: Vec<(&str, usize)> = count.into_iter().filter(|(_, c)| *c >= need).collect();
    words.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    words.into_iter().take(12).map(|(w, _)| w.to_string()).collect()
}

/// The member most similar to the others (ties: the earliest).
pub fn representative(sets: &[BTreeSet<String>], members: &[usize]) -> usize {
    let ms: Vec<usize> = members.iter().copied().take(50).collect();
    let mut best = (ms[0], -1.0f64);
    for &a in &ms {
        let score: f64 = ms.iter().filter(|b| **b != a).map(|&b| jaccard(&sets[a], &sets[b])).sum();
        if score > best.1 + 1e-9 {
            best = (a, score);
        }
    }
    best.0
}

/// A rule-like sentence of a prompt, keyed by the caller's group (session) and
/// location (evidence).
#[derive(Clone, Debug)]
pub struct KeyedSentence<G, L> {
    pub group: G,
    pub location: L,
    pub text: String,
    pub words: BTreeSet<String>,
}

/// Rule-like sentences of a prompt with their content words (sentences outside
/// [`MIN_WORDS`]..=[`MAX_WORDS`] are dropped).
pub fn rule_sentences(prompt: &str) -> Vec<(String, BTreeSet<String>)> {
    sentences(prompt)
        .into_iter()
        .filter(|s| is_rule_like(s))
        .filter_map(|s| {
            let w = content_words(&s);
            (w.len() >= MIN_WORDS && w.len() <= MAX_WORDS).then_some((s, w))
        })
        .collect()
}

/// A group of similar sentences spanning several groups (sessions).
#[derive(Clone, Debug)]
pub struct Repeated<'a, G, L> {
    pub members: Vec<&'a KeyedSentence<G, L>>,
    pub representative: &'a KeyedSentence<G, L>,
    pub shared: Vec<String>,
    pub groups: BTreeSet<&'a G>,
}

/// Groups of similar sentences that occur in at least `min_groups` distinct groups.
/// Largest spread first.
pub fn repeated<'a, G: Ord, L>(
    items: &'a [KeyedSentence<G, L>],
    threshold: f64,
    min_groups: usize,
) -> Vec<Repeated<'a, G, L>> {
    let sets: Vec<BTreeSet<String>> = items.iter().map(|i| i.words.clone()).collect();
    let mut out = Vec::new();
    for g in cluster(&sets, threshold) {
        let groups: BTreeSet<&G> = g.iter().map(|&i| &items[i].group).collect();
        if groups.len() < min_groups.max(1) {
            continue;
        }
        let rep = representative(&sets, &g);
        out.push(Repeated {
            members: g.iter().map(|&i| &items[i]).collect(),
            representative: &items[rep],
            shared: shared_words(&sets, &g),
            groups,
        });
    }
    out.sort_by(|a, b| {
        b.groups
            .len()
            .cmp(&a.groups.len())
            .then(b.members.len().cmp(&a.members.len()))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentence_split_and_words() {
        let s = sentences("Please use pnpm, not npm. Run the tests!\n```\nnpm i\n```\n- Always add a changelog entry");
        assert_eq!(
            s,
            ["Please use pnpm, not npm.", "Run the tests!", "Always add a changelog entry"]
        );
        let w = content_words("Always add a changelog entry for user-facing changes");
        assert!(w.contains("changelog") && w.contains("user-facing") && w.contains("change"));
        assert!(!w.contains("always") && !w.contains("for"));
    }

    #[test]
    fn rule_like_filter() {
        assert!(is_rule_like("Don't commit the generated files"));
        assert!(is_rule_like("Bitte immer pnpm verwenden"));
        assert!(!is_rule_like("Fix the failing login test"));
    }

    #[test]
    fn clusters_paraphrases_across_sessions() {
        let prompts = [
            ("s1", "Please always use pnpm instead of npm in this repo."),
            ("s2", "Remember: use pnpm in this repo, never npm!"),
            ("s3", "Again, this repo uses pnpm instead of npm."),
            ("s3", "Never touch the generated bindings folder."),
            ("s4", "Fix the bug in the parser."),
        ];
        let mut items = Vec::new();
        for (i, (sess, p)) in prompts.iter().enumerate() {
            for (text, words) in rule_sentences(p) {
                items.push(KeyedSentence { group: *sess, location: i, text, words });
            }
        }
        let reps = repeated(&items, DEFAULT_THRESHOLD, 3);
        assert_eq!(reps.len(), 1, "{reps:?}");
        assert_eq!(reps[0].groups.len(), 3);
        assert!(reps[0].shared.contains(&"pnpm".to_string()));
        assert!(reps[0].shared.contains(&"npm".to_string()));
    }

    #[test]
    fn different_rules_do_not_cluster() {
        let a = content_words("never commit directly to the main branch");
        let b = content_words("never commit generated protobuf files");
        assert!(jaccard(&a, &b) < DEFAULT_THRESHOLD);
    }
}
