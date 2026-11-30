//! Session Trails: a timed fold of one session's events for the attention view. Every call lands
//! on a place (a file it reads or edits, or a station such as search or shell), so the view can
//! show where the agent's attention goes, how fast, and whether it is flowing, exploring,
//! drifting or looping.

use std::collections::HashMap;

use crate::core::{EventMeta, Signal, TranscriptEvent};

/// Places that are not files, on the rim of the field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Station {
    Search,
    Shell,
    Check,
    Tools,
    Agent,
}

impl Station {
    pub const ALL: [Station; 5] = [Station::Search, Station::Shell, Station::Check, Station::Tools, Station::Agent];

    pub fn label(self) -> &'static str {
        match self {
            Station::Search => "Search",
            Station::Shell => "Shell",
            Station::Check => "Checks",
            Station::Tools => "Tools",
            Station::Agent => "Agents",
        }
    }

    /// Angle on the rim in degrees (0 right, 90 top).
    pub fn angle(self) -> f32 {
        match self {
            Station::Search => 180.,
            Station::Shell => 140.,
            Station::Check => 90.,
            Station::Tools => 0.,
            Station::Agent => -90.,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    File(usize),
    /// A kind of call around a station (`TrailLog::groups`): `git status` at Shell, `Grep` at
    /// Search, an MCP server at Tools. Calls land here.
    Group(usize),
    /// A station as a whole (focus only; calls land on its groups).
    Station(Station),
}

/// Who a user message came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    You,
    Card,
    Review,
    HandBack,
    Update,
    Core,
}

impl Origin {
    pub fn label(self) -> &'static str {
        match self {
            Origin::You => "You",
            Origin::Card => "Card brief",
            Origin::Review => "Review comments",
            Origin::HandBack => "Hand back",
            Origin::Update => "Update request",
            Origin::Core => "From the core",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    User { text: String, origin: Origin },
    Thinking { text: String, sub: bool },
    Reply { text: String, sub: bool },
    Call { name: String, label: String, input: String, target: Target, edit: bool, explore: bool, sub: bool, result: Option<(i64, bool)>, output: Option<String> },
    /// The result of call item `call`.
    Result { call: usize, err: bool },
    Waiting,
    Answered,
    Changeset { additions: u32, deletions: u32 },
    Check { passed: bool },
    TurnEnded { completed: bool, output_tokens: u64 },
    /// A subagent or a background command started or finished.
    Task { started: bool, background: bool },
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    /// Milliseconds since the session's first event.
    pub t: i64,
    /// The core event it came from (to open it in the transcript).
    pub seq: i64,
    pub kind: Kind,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FileNode {
    pub name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GroupNode {
    pub station: Station,
    pub name: String,
    /// Its place around the station: the n-th group of that station to show up.
    pub slot: usize,
}

/// Most of a call's output kept for the detail (the transcript has all of it).
const OUTPUT_CHARS: usize = 16_000;

#[derive(Default)]
pub struct TrailLog {
    pub items: Vec<Item>,
    pub files: Vec<FileNode>,
    file_ix: HashMap<String, usize>,
    pub groups: Vec<GroupNode>,
    group_ix: HashMap<(Station, String), usize>,
    calls: HashMap<String, usize>,
    texts: HashMap<String, usize>,
    /// Running subagents and background commands (id -> background); plain Bash tasks are left out.
    tasks: HashMap<String, bool>,
    /// Unix ms of the first event.
    t0: Option<i64>,
    last_t: i64,
    last_seq: i64,
}

impl TrailLog {
    pub fn start_ms(&self) -> Option<i64> {
        self.t0
    }

    pub fn end_t(&self) -> i64 {
        self.items.last().map(|i| i.t).unwrap_or(0)
    }

    /// A page of history (or a catch-up page): events at or below the last applied seq are skipped.
    pub fn apply_page(&mut self, events: &[(i64, TranscriptEvent)], meta: &[(i64, EventMeta)]) -> bool {
        let meta: HashMap<i64, EventMeta> = meta.iter().copied().collect();
        let mut changed = false;
        let mut i = 0;
        while i < events.len() {
            let seq = events[i].0;
            let mut j = i;
            while j < events.len() && events[j].0 == seq {
                j += 1;
            }
            let group: Vec<TranscriptEvent> = events[i..j].iter().map(|(_, e)| e.clone()).collect();
            changed |= self.apply(seq, meta.get(&seq).copied().unwrap_or_default(), &group);
            i = j;
        }
        changed
    }

    /// One core event (its transcript lines and meta). Returns whether anything was added.
    pub fn apply(&mut self, seq: i64, meta: EventMeta, events: &[TranscriptEvent]) -> bool {
        if seq <= self.last_seq {
            return false;
        }
        self.last_seq = seq;
        let t0 = *self.t0.get_or_insert(if meta.at_ms > 0 { meta.at_ms } else { 0 });
        // Keep items in order even if clocks disagree; events without a time take the last one.
        let t = if meta.at_ms > 0 { (meta.at_ms - t0).max(self.last_t) } else { self.last_t };
        self.last_t = t;
        let before = self.items.len();
        for e in events {
            self.event(t, e);
        }
        if let Some(sig) = meta.signal {
            let kind = match sig {
                Signal::Waiting => Kind::Waiting,
                Signal::Answered => Kind::Answered,
                Signal::Changeset { additions, deletions } => Kind::Changeset { additions, deletions },
                Signal::Check { passed } => Kind::Check { passed },
                Signal::TurnEnded { completed, output_tokens } => Kind::TurnEnded { completed, output_tokens },
                Signal::Error => Kind::Error,
            };
            self.push(t, kind);
        }
        self.items.len() != before
    }

    fn push(&mut self, t: i64, kind: Kind) {
        self.items.push(Item { t, seq: self.last_seq, kind });
    }

    fn event(&mut self, t: i64, e: &TranscriptEvent) {
        match e {
            TranscriptEvent::UserMessage { text, .. } => {
                let (origin, text) = split_origin(text);
                self.push(t, Kind::User { text: text.to_string(), origin });
            }
            TranscriptEvent::Thinking { id, parent, delta } => self.text(t, id, delta, |text| Kind::Thinking { text, sub: parent.is_some() }),
            TranscriptEvent::AssistantText { id, parent, delta } => self.text(t, id, delta, |text| Kind::Reply { text, sub: parent.is_some() }),
            TranscriptEvent::ToolCallStarted { call_id, parent, name, input } => {
                let input: serde_json::Value = serde_json::from_str(input).unwrap_or(serde_json::Value::Null);
                let c = classify(name, &input);
                let target = match c.file {
                    Some(f) => {
                        let n = self.files.len();
                        let ix = *self.file_ix.entry(f.clone()).or_insert(n);
                        if ix == n {
                            self.files.push(FileNode { name: f });
                        }
                        Target::File(ix)
                    }
                    None => Target::Group(self.group(c.station, c.group)),
                };
                self.calls.insert(call_id.clone(), self.items.len());
                self.items.push(Item {
                    t,
                    seq: self.last_seq,
                    kind: Kind::Call {
                        name: name.clone(),
                        label: c.label,
                        input: input_text(&input),
                        target,
                        edit: c.edit,
                        explore: c.explore,
                        sub: parent.is_some(),
                        result: None,
                        output: None,
                    },
                });
            }
            TranscriptEvent::ToolCallFinished { call_id, is_error, result: text } => {
                if let Some(&call) = self.calls.get(call_id) {
                    if let Kind::Call { result, output, .. } = &mut self.items[call].kind {
                        *result = Some((t, *is_error));
                        *output = Some(clip_chars(text, OUTPUT_CHARS));
                    }
                    self.push(t, Kind::Result { call, err: *is_error });
                }
            }
            // Covered by the meta signal (outcome, tokens) or not part of the trail.
            TranscriptEvent::TaskStarted { task_id, background, subagent, .. } if *background || *subagent => {
                self.tasks.insert(task_id.clone(), *background);
                self.push(t, Kind::Task { started: true, background: *background });
            }
            TranscriptEvent::TaskFinished { task_id, .. } => {
                if let Some(background) = self.tasks.remove(task_id) {
                    self.push(t, Kind::Task { started: false, background });
                }
            }
            TranscriptEvent::TaskStarted { .. } | TranscriptEvent::TurnEnded { .. } | TranscriptEvent::System { .. } | TranscriptEvent::Skills { .. } | TranscriptEvent::Images { .. } => {}
        }
    }

    fn group(&mut self, station: Station, name: String) -> usize {
        let n = self.groups.len();
        let ix = *self.group_ix.entry((station, name.clone())).or_insert(n);
        if ix == n {
            let slot = self.groups.iter().filter(|g| g.station == station).count();
            self.groups.push(GroupNode { station, name, slot });
        }
        ix
    }

    /// Whether call target `t` lies in `focus` (a station holds its groups).
    pub fn within(&self, t: Target, focus: Target) -> bool {
        match (t, focus) {
            (Target::Group(g), Target::Station(s)) => self.groups.get(g).is_some_and(|g| g.station == s),
            _ => t == focus,
        }
    }

    /// The name of a place, for labels.
    pub fn place_name(&self, t: Target) -> String {
        match t {
            Target::File(f) => self.files.get(f).map(|f| f.name.clone()).unwrap_or_default(),
            Target::Group(g) => self.groups.get(g).map(|g| g.name.clone()).unwrap_or_default(),
            Target::Station(s) => s.label().to_string(),
        }
    }

    /// Text blocks may stream in deltas under one id.
    fn text(&mut self, t: i64, id: &str, delta: &str, make: impl FnOnce(String) -> Kind) {
        if let Some(&ix) = self.texts.get(id) {
            if let Kind::Thinking { text, .. } | Kind::Reply { text, .. } = &mut self.items[ix].kind {
                text.push_str(delta);
                return;
            }
        }
        self.texts.insert(id.to_string(), self.items.len());
        self.push(t, make(delta.to_string()));
    }

    /// Number of items at or before `t`.
    pub fn count_at(&self, t: i64) -> usize {
        self.items.partition_point(|i| i.t <= t)
    }

    /// Calls per minute at evenly spaced points across `0..=end`.
    pub fn velocity(&self, end: i64, samples: usize) -> Vec<u32> {
        let calls: Vec<i64> = self.items.iter().filter(|i| matches!(i.kind, Kind::Call { .. })).map(|i| i.t).collect();
        (0..samples)
            .map(|s| {
                let at = end * s as i64 / (samples.max(2) - 1) as i64;
                (calls.partition_point(|&c| c <= at) - calls.partition_point(|&c| c <= at - 60_000)) as u32
            })
            .collect()
    }

    /// Where the session stands after the first `n` items, at session time `now`.
    pub fn metrics(&self, n: usize, now: i64) -> Metrics {
        let items = &self.items[..n.min(self.items.len())];
        let mut m = Metrics { elapsed: now, ..Default::default() };
        let mut read = vec![false; self.files.len()];
        let mut edited = vec![false; self.files.len()];
        let mut open_waits: Vec<i64> = Vec::new();
        let mut last_turn_end = None;
        let mut last_activity = None;
        let mut last_call = None;
        let mut last_thinking = None;
        // Calls since the last edit, and the last calls and results for loop detection.
        let mut run = 0;
        let mut recent_calls: Vec<(Target, bool, bool)> = Vec::new();
        let mut recent_errs: Vec<bool> = Vec::new();
        for (ix, it) in items.iter().enumerate() {
            match &it.kind {
                Kind::Call { target, edit, explore, .. } => {
                    m.calls += 1;
                    if it.t > now - 60_000 {
                        m.per_minute += 1;
                    }
                    if let Target::File(f) = target {
                        if *edit {
                            edited[*f] = true;
                        } else {
                            read[*f] = true;
                        }
                    }
                    run = if *edit { 0 } else { run + 1 };
                    recent_calls.push((*target, *edit, *explore));
                    last_call = Some(it.t);
                    last_activity = Some(ix);
                }
                Kind::Result { err, .. } => {
                    m.failed += *err as u32;
                    recent_errs.push(*err);
                }
                Kind::Waiting => open_waits.push(it.t),
                Kind::Answered => {
                    open_waits.pop();
                }
                Kind::Changeset { additions, deletions } => m.diff = Some((*additions, *deletions)),
                Kind::TurnEnded { .. } => {
                    last_turn_end = Some(ix);
                    // A turn that ended answers nothing more.
                    open_waits.clear();
                }
                Kind::Thinking { .. } => {
                    last_thinking = Some(it.t);
                    last_activity = Some(ix);
                }
                Kind::User { .. } | Kind::Reply { .. } => last_activity = Some(ix),
                _ => {}
            }
        }
        m.read = read.iter().zip(&edited).filter(|(r, e)| **r && !**e).count() as u32;
        m.edited = edited.iter().filter(|e| **e).count() as u32;
        m.waiting_since = open_waits.first().copied();
        let open = match (last_activity, last_turn_end) {
            (Some(a), Some(e)) => a > e,
            (Some(_), None) => true,
            _ => false,
        };
        let tail = |v: &[(Target, bool, bool)], k: usize| v[v.len().saturating_sub(k)..].to_vec();
        let errs8 = recent_errs[recent_errs.len().saturating_sub(8)..].iter().filter(|e| **e).count();
        let last12 = tail(&recent_calls, 12);
        let mut edits_per_file: HashMap<Target, usize> = HashMap::new();
        for (t, edit, _) in &last12 {
            if *edit {
                *edits_per_file.entry(*t).or_default() += 1;
            }
        }
        let hammering = edits_per_file.values().any(|n| *n >= 3);
        let explore12 = last12.iter().filter(|(_, _, x)| *x).count();
        m.state = if m.waiting_since.is_some() {
            FlowState::Waiting
        } else if !open {
            FlowState::Idle
        } else if errs8 >= 3 || (errs8 >= 2 && hammering) {
            FlowState::Looping
        } else if last_call.is_some_and(|c| now - c >= 8_000) && last_thinking.zip(last_call).is_some_and(|(k, c)| k >= c) {
            FlowState::Thinking
        } else if run >= 14 {
            FlowState::Drifting
        } else if run >= 6 && explore12 >= 5 {
            FlowState::Exploring
        } else {
            FlowState::Flowing
        };
        m
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlowState {
    #[default]
    Idle,
    Flowing,
    Exploring,
    Thinking,
    Drifting,
    Looping,
    Waiting,
}

impl FlowState {
    pub fn label(self) -> &'static str {
        match self {
            FlowState::Idle => "Idle",
            FlowState::Flowing => "Flowing",
            FlowState::Exploring => "Exploring",
            FlowState::Thinking => "Thinking",
            FlowState::Drifting => "Drifting",
            FlowState::Looping => "Looping",
            FlowState::Waiting => "Waiting on you",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            FlowState::Idle => "The turn is over",
            FlowState::Flowing => "Reading and editing at a steady pace",
            FlowState::Exploring => "Mostly reading and searching",
            FlowState::Thinking => "No calls for a while, thinking",
            FlowState::Drifting => "Many calls without an edit",
            FlowState::Looping => "Repeated failures",
            FlowState::Waiting => "A permission or question waits on you",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Metrics {
    pub state: FlowState,
    pub elapsed: i64,
    pub calls: u32,
    pub per_minute: u32,
    /// Files only read.
    pub read: u32,
    pub edited: u32,
    pub failed: u32,
    pub diff: Option<(u32, u32)>,
    pub waiting_since: Option<i64>,
}

struct Class {
    file: Option<String>,
    station: Station,
    /// The kind of call within its station.
    group: String,
    label: String,
    edit: bool,
    explore: bool,
}

const FILE_TOOLS: [&str; 6] = ["Read", "NotebookRead", "Edit", "MultiEdit", "NotebookEdit", "Write"];
const EDIT_TOOLS: [&str; 4] = ["Edit", "MultiEdit", "NotebookEdit", "Write"];
const SEARCH_TOOLS: [&str; 7] = ["Grep", "Glob", "LSP", "ToolSearch", "ListAgents", "WebSearch", "WebFetch"];
const CHECK_WORDS: [&str; 13] = ["test", "tests", "tsc", "build", "check", "lint", "clippy", "vitest", "jest", "pytest", "typecheck", "eslint", "nextest"];

fn classify(name: &str, input: &serde_json::Value) -> Class {
    let s = |k: &str| input.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let mut c = Class { file: None, station: Station::Tools, group: name.to_string(), label: String::new(), edit: false, explore: false };
    if FILE_TOOLS.contains(&name) {
        let path = [s("file_path"), s("notebook_path"), s("path")].into_iter().find(|p| !p.is_empty()).unwrap_or("");
        let base = path.replace('\\', "/");
        let base = base.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
        c.edit = EDIT_TOOLS.contains(&name);
        c.explore = !c.edit;
        if !base.is_empty() {
            c.label = base.clone();
            c.file = Some(base);
        }
        c.station = Station::Tools;
        return c;
    }
    if SEARCH_TOOLS.contains(&name) {
        c.station = Station::Search;
        c.explore = true;
        c.label = [s("pattern"), s("query"), s("url")].into_iter().find(|p| !p.is_empty()).unwrap_or("").chars().take(28).collect();
        if name == "WebFetch" {
            let host = s("url").split("://").nth(1).unwrap_or("").split(['/', '?', '#']).next().unwrap_or("");
            if !host.is_empty() {
                c.group = host.trim_start_matches("www.").to_string();
            }
        }
    } else if name == "Bash" || name == "PowerShell" {
        let cmd = s("command");
        let check = cmd.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_')).any(|w| CHECK_WORDS.contains(&w));
        c.station = if check { Station::Check } else { Station::Shell };
        c.label = shell_label(cmd);
        c.group = command_group(&c.label);
    } else if name == "Task" || name == "Agent" {
        c.station = Station::Agent;
        c.label = s("description").chars().take(40).collect();
        let kind = s("subagent_type");
        c.group = if kind.is_empty() { "agent".into() } else { kind.to_string() };
    } else if name == "Skill" {
        c.label = s("skill").chars().take(30).collect();
        c.group = format!("/{}", c.label);
    } else if let Some(rest) = name.strip_prefix("mcp__") {
        c.label = rest.rsplit("__").next().unwrap_or(rest).chars().take(30).collect();
        // mcp__<server>__<tool>; the server is the place.
        let server = rest.rsplit_once("__").map(|(s, _)| s).unwrap_or(rest);
        c.group = server.trim_start_matches("claude_ai_").to_string();
    }
    c
}

/// The first words of a shell command (no `cd` prefix, env assignments, paths or quoted text).
fn shell_label(cmd: &str) -> String {
    let mut cmd = cmd.trim();
    if let Some(rest) = cmd.strip_prefix("cd ") {
        if let Some(ix) = rest.find("&&").or_else(|| rest.find(';')) {
            cmd = rest[ix..].trim_start_matches(['&', ';']).trim_start();
        }
    }
    let mut out: Vec<&str> = Vec::new();
    for w in cmd.split_whitespace() {
        if out.is_empty() && w.contains('=') {
            continue;
        }
        let ok = w.chars().next().is_some_and(|ch| ch.is_ascii_alphabetic())
            && w.chars().all(|ch| ch.is_ascii_alphanumeric() || "_:.+-".contains(ch));
        if !ok {
            break;
        }
        out.push(w);
        if out.len() == 3 {
            break;
        }
    }
    let label: String = out.join(" ").chars().take(32).collect();
    if label.is_empty() { "shell".into() } else { label }
}

/// Programs whose first word after the name says what they do (`git status`, `cargo test`).
const SUBCOMMANDS: [&str; 22] = [
    "git", "cargo", "npm", "pnpm", "yarn", "bun", "npx", "gh", "docker", "kubectl", "go", "dotnet", "pip", "uv", "poetry", "rustup", "make", "just", "brew", "az", "gcloud", "aws",
];

/// The place of a shell command around its station: the program, and its subcommand for tools
/// that have them.
fn command_group(label: &str) -> String {
    let mut words = label.split_whitespace();
    let Some(prog) = words.next() else { return "shell".into() };
    let prog = prog.trim_end_matches(".exe");
    match words.next() {
        Some(sub) if SUBCOMMANDS.contains(&prog) && !sub.starts_with('-') => format!("{prog} {sub}"),
        _ => prog.to_string(),
    }
}

/// One line saying what a call did, for the zoomed log and the breakdown: the command, the
/// pattern, the lines read, the size of an edit.
pub fn call_line(name: &str, input: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(input).unwrap_or(serde_json::Value::Null);
    let n = |k: &str| v.get(k).and_then(|x| x.as_i64());
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
    let lines = |k: &str| s(k).lines().count();
    let line = match name {
        "Read" | "NotebookRead" => match (n("offset"), n("limit")) {
            (Some(o), Some(l)) => format!("Read lines {}–{}", o.max(1), o.max(1) + l - 1),
            (Some(o), None) => format!("Read from line {o}"),
            (None, Some(l)) => format!("Read first {l} lines"),
            _ => "Read".into(),
        },
        "Edit" => format!("Edit −{} +{} lines", lines("old_string"), lines("new_string")),
        "MultiEdit" => format!("MultiEdit · {} edits", v.get("edits").and_then(|e| e.as_array()).map(|a| a.len()).unwrap_or(0)),
        "Write" => format!("Write {} lines", lines("content")),
        _ => crate::model::transcript::tool_summary_line(name, input),
    };
    line.chars().take(160).collect()
}

/// Tool input as it arrived, kept as text (pretty JSON is made when it is shown).
fn input_text(v: &serde_json::Value) -> String {
    if v.is_null() { String::new() } else { v.to_string() }
}

fn clip_chars(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut cut = max;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n…", &text[..cut])
}

/// The transcript converter marks where a message came from with a first line in parentheses.
fn split_origin(text: &str) -> (Origin, &str) {
    for (prefix, origin) in [
        ("(review comments)\n", Origin::Review),
        ("(handed back)\n", Origin::HandBack),
        ("(update requested)\n", Origin::Update),
        ("(from the core)\n", Origin::Core),
    ] {
        if let Some(rest) = text.strip_prefix(prefix) {
            return (origin, rest);
        }
    }
    if text.starts_with("Work card ") { (Origin::Card, text) } else { (Origin::You, text) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::v1::test;

    fn call(id: &str, name: &str, input: &str) -> TranscriptEvent {
        TranscriptEvent::ToolCallStarted { call_id: id.into(), parent: None, name: name.into(), input: input.into() }
    }

    fn done(id: &str, err: bool) -> TranscriptEvent {
        TranscriptEvent::ToolCallFinished { call_id: id.into(), result: String::new(), is_error: err }
    }

    fn at(ms: i64) -> EventMeta {
        EventMeta { at_ms: 1_000_000 + ms, signal: None }
    }

    #[test]
    fn calls_land_on_files_and_stations() {
        let mut log = TrailLog::default();
        log.apply(1, at(0), &[TranscriptEvent::UserMessage { id: "u".into(), text: "go".into() }]);
        log.apply(2, at(100), &[call("a", "Read", r#"{"file_path":"C:\\repo\\src\\main.rs"}"#)]);
        log.apply(3, at(200), &[call("b", "Edit", r#"{"file_path":"/repo/src/main.rs"}"#)]);
        log.apply(4, at(300), &[call("c", "Bash", r#"{"command":"cd shell && cargo test -q"}"#)]);
        log.apply(5, at(400), &[call("d", "Bash", r#"{"command":"git status"}"#), done("d", true)]);
        assert_eq!(log.files.len(), 1);
        let targets: Vec<_> = log.items.iter().filter_map(|i| match &i.kind {
            Kind::Call { target, label, .. } => Some((*target, label.clone())),
            _ => None,
        }).collect();
        assert_eq!(targets[0], (Target::File(0), "main.rs".into()));
        assert_eq!(targets[2], (Target::Group(0), "cargo test".into()));
        assert_eq!(targets[3], (Target::Group(1), "git status".into()));
        assert_eq!(log.groups[0], GroupNode { station: Station::Check, name: "cargo test".into(), slot: 0 });
        assert_eq!(log.groups[1], GroupNode { station: Station::Shell, name: "git status".into(), slot: 0 });
        assert!(log.within(Target::Group(1), Target::Station(Station::Shell)));
        assert!(!log.within(Target::Group(0), Target::Station(Station::Shell)));
        let m = log.metrics(log.items.len(), 500);
        assert_eq!((m.calls, m.read, m.edited, m.failed), (4, 0, 1, 1));
        assert_eq!(m.state, FlowState::Flowing);
        // Old events are skipped.
        assert!(!log.apply(3, at(900), &[call("x", "Read", "{}")]));
    }

    #[test]
    fn states_follow_the_pace() {
        let mut log = TrailLog::default();
        log.apply(1, at(0), &[TranscriptEvent::UserMessage { id: "u".into(), text: "go".into() }]);
        for i in 0..15 {
            log.apply(2 + i, at(1000 * i), &[call(&format!("c{i}"), "Grep", r#"{"pattern":"x"}"#)]);
        }
        assert_eq!(log.metrics(log.items.len(), 15_000).state, FlowState::Drifting);
        log.apply(40, EventMeta { at_ms: 1_016_000, signal: Some(Signal::Waiting) }, &[]);
        let m = log.metrics(log.items.len(), 20_000);
        assert_eq!((m.state, m.waiting_since), (FlowState::Waiting, Some(16_000)));
        log.apply(41, EventMeta { at_ms: 1_017_000, signal: Some(Signal::TurnEnded { completed: true, output_tokens: 10 }) }, &[]);
        assert_eq!(log.metrics(log.items.len(), 20_000).state, FlowState::Idle);
        assert_eq!(log.velocity(15_000, 2), vec![1, 15]);
    }

    #[test]
    fn calls_group_by_kind_within_a_station() {
        assert_eq!(command_group("git status"), "git status");
        assert_eq!(command_group("git -C x"), "git");
        assert_eq!(command_group("ls -la"), "ls");
        assert_eq!(command_group("cargo.exe build"), "cargo build");
        let g = |name: &str, input: &str| classify(name, &serde_json::from_str(input).unwrap()).group;
        assert_eq!(g("WebFetch", r#"{"url":"https://www.docs.rs/x"}"#), "docs.rs");
        assert_eq!(g("mcp__chrome-devtools__click", "{}"), "chrome-devtools");
        assert_eq!(g("Agent", r#"{"subagent_type":"Explore"}"#), "Explore");
        assert_eq!(g("Grep", r#"{"pattern":"x"}"#), "Grep");
        let mut log = TrailLog::default();
        log.apply(1, at(0), &[call("a", "Bash", r#"{"command":"git log"}"#), call("b", "Bash", r#"{"command":"git diff"}"#), call("c", "Bash", r#"{"command":"git log -5"}"#)]);
        assert_eq!(log.groups.iter().map(|g| (g.name.as_str(), g.slot)).collect::<Vec<_>>(), vec![("git log", 0), ("git diff", 1)]);
        assert_eq!(call_line("Read", r#"{"offset":10,"limit":5}"#), "Read lines 10–14");
    }

    #[test]
    fn origins_are_split_off() {
        assert_eq!(split_origin("(review comments)\nfix it"), (Origin::Review, "fix it"));
        assert_eq!(split_origin("hello").0, Origin::You);
    }
}
