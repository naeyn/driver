//! Session transcript model: folds `TranscriptEvent`s into a tree (subagent activity nests under
//! the tool call that started it) and flattens it into rows for a virtual list.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::core::{ImageFile, TranscriptEvent, Usage};

use super::diff::splice_between;

#[derive(Clone, Debug, PartialEq)]
pub enum NodeKind {
    User { text: String },
    Assistant { text: String },
    Thinking { text: String },
    Tool { call_id: String, name: String, input: String, result: Option<String>, is_error: bool },
    TurnEnd { usage: Usage },
    System { text: String },
}

#[derive(Clone, Debug)]
pub struct Node {
    pub kind: NodeKind,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    /// Images of a user message or of a tool call's result.
    pub images: Vec<ImageFile>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    Main,
    /// The result of a tool call with nested activity, shown after its children.
    ToolResult,
    /// A run of `count` top-level nodes the [`Visibility`] hides, starting at the row's node:
    /// one summary line ("Ran cargo test ×3, edited 4 files"). `open`: the user expanded it,
    /// and its nodes follow as rows.
    Group { count: usize, open: bool },
}

/// How much of the agent's work the transcript shows. Calls still running (a permission or
/// a question waits on them), failed calls and notices always show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    /// Every tool call and thinking block.
    #[default]
    All,
    /// Tool calls that succeeded fold into summary lines.
    HideSuccessful,
    /// Tool calls and thinking fold into summary lines.
    HideTools,
    /// Only your messages, the agent's answer at the end of each turn, and what needs you:
    /// tool calls, thinking and the agent's notes between calls fold into summary lines.
    Focus,
}

impl Visibility {
    pub const ALL: [Visibility; 4] = [Visibility::All, Visibility::HideSuccessful, Visibility::HideTools, Visibility::Focus];

    pub fn label(self) -> &'static str {
        match self {
            Visibility::All => "Show all",
            Visibility::HideSuccessful => "Hide successful tool calls",
            Visibility::HideTools => "Hide all tool calls",
            Visibility::Focus => "Focus",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Row {
    pub node: usize,
    pub depth: usize,
    pub part: Part,
}

/// What a batch of events changed, in terms of list rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowUpdate {
    /// Replace this range of old rows with `count` new rows.
    pub splice: Option<(Range<usize>, usize)>,
    /// Rows (new indices) whose content changed and need remeasuring.
    pub remeasure: Vec<usize>,
}

#[derive(Default)]
pub struct Transcript {
    nodes: Vec<Node>,
    roots: Vec<usize>,
    blocks: HashMap<String, usize>,
    calls: HashMap<String, usize>,
    /// User messages by id (their images follow them).
    users: HashMap<String, usize>,
    /// User overrides of the default open/closed state.
    open: HashMap<usize, bool>,
    rows: Vec<Row>,
    /// (project seq, node) for every event folded with its seq, in seq order: evidence links
    /// open a session at one event.
    seqs: Vec<(i64, usize)>,
    /// Background tasks by id, with their label, for the line when they finish.
    background: HashMap<String, String>,
    visibility: Visibility,
    /// Folded groups the user expanded, by their first node.
    expanded: HashSet<usize>,
}

impl Transcript {
    #[cfg(test)]
    pub fn new(events: impl IntoIterator<Item = TranscriptEvent>) -> Self {
        let mut t = Self::default();
        for e in events {
            t.fold(e);
        }
        t.rows = t.flatten();
        t
    }

    /// Like [`Transcript::new`], remembering which node each project seq landed in.
    pub fn with_seqs(events: impl IntoIterator<Item = (i64, TranscriptEvent)>) -> Self {
        let mut t = Self::default();
        for (seq, e) in events {
            if let Some(n) = t.fold(e) {
                t.note_seq(seq, n);
            }
        }
        t.rows = t.flatten();
        t
    }

    /// Applies live events of one project seq and reports the row changes.
    pub fn apply_seq(&mut self, seq: i64, events: impl IntoIterator<Item = TranscriptEvent>) -> RowUpdate {
        self.apply_seqs(events.into_iter().map(|e| (seq, e)))
    }

    /// Applies (seq, event) pairs (a fetched page) and reports the row changes.
    pub fn apply_seqs(&mut self, events: impl IntoIterator<Item = (i64, TranscriptEvent)>) -> RowUpdate {
        let mut touched = Vec::new();
        for (seq, e) in events {
            if let Some(n) = self.fold(e) {
                self.note_seq(seq, n);
                touched.push(n);
            }
        }
        self.refresh(touched)
    }

    fn note_seq(&mut self, seq: i64, node: usize) {
        // Streaming deltas of one block share a node; the first seq that touched it is kept.
        if self.seqs.last().is_none_or(|&(s, n)| s < seq || n != node) && !self.seqs.iter().rev().take(8).any(|&(_, n)| n == node) {
            self.seqs.push((seq, node));
        }
    }

    /// The node an event at `seq` belongs to: the last node noted at or before it. `None` when
    /// the seq is before this session's first event.
    pub fn node_at_seq(&self, seq: i64) -> Option<usize> {
        let i = self.seqs.partition_point(|&(s, _)| s <= seq);
        (i > 0).then(|| self.seqs[i - 1].1)
    }

    /// The project seq an event of `node` was folded at first (user messages: the seq to edit
    /// from).
    pub fn seq_of(&self, node: usize) -> Option<i64> {
        self.seqs.iter().find(|&&(_, n)| n == node).map(|&(s, _)| s)
    }

    /// Opens every ancestor of `node` (and the folded group it is in) so it has a row;
    /// returns the row changes and its row.
    pub fn reveal(&mut self, node: usize) -> (RowUpdate, Option<usize>) {
        let mut touched = Vec::new();
        let mut root = node;
        let mut p = self.nodes.get(node).and_then(|n| n.parent);
        while let Some(ix) = p {
            if !self.is_open(ix) {
                self.open.insert(ix, true);
                touched.push(ix);
            }
            root = ix;
            p = self.nodes[ix].parent;
        }
        if let Some(first) = self.nodes.get(root).and_then(|_| self.group_start(root)) {
            self.expanded.insert(first);
            touched.push(first);
        }
        let up = self.refresh(touched);
        let row = self.rows.iter().position(|r| r.node == node && r.part == Part::Main);
        (up, row)
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn node(&self, ix: usize) -> &Node {
        &self.nodes[ix]
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Applies live events and reports the row changes.
    #[cfg(test)]
    pub fn apply(&mut self, events: impl IntoIterator<Item = TranscriptEvent>) -> RowUpdate {
        let mut touched = Vec::new();
        for e in events {
            if let Some(n) = self.fold(e) {
                touched.push(n);
            }
        }
        self.refresh(touched)
    }

    /// Whether a node shows its details (thinking text, tool input/result, nested activity).
    pub fn is_open(&self, node: usize) -> bool {
        if let Some(open) = self.open.get(&node) {
            return *open;
        }
        match &self.nodes[node].kind {
            // Calls with nested subagent activity start open so the activity is visible.
            NodeKind::Tool { .. } => !self.nodes[node].children.is_empty(),
            NodeKind::Thinking { .. } => false,
            _ => true,
        }
    }

    pub fn toggle(&mut self, node: usize) -> RowUpdate {
        let open = !self.is_open(node);
        self.open.insert(node, open);
        self.refresh(vec![node])
    }

    pub fn visibility(&self) -> Visibility {
        self.visibility
    }

    /// Shows the transcript at another [`Visibility`]; expanded groups fold again.
    pub fn set_visibility(&mut self, v: Visibility) -> RowUpdate {
        self.visibility = v;
        self.expanded.clear();
        self.refresh(Vec::new())
    }

    /// Expands or folds the group starting at `first` (a [`Part::Group`] row's node).
    pub fn toggle_group(&mut self, first: usize) -> RowUpdate {
        if !self.expanded.remove(&first) {
            self.expanded.insert(first);
        }
        self.refresh(vec![first])
    }

    /// The top-level nodes of the group starting at `first`.
    pub fn group_members(&self, first: usize, count: usize) -> Vec<usize> {
        match self.roots.binary_search(&first) {
            Ok(i) => self.roots[i..(i + count).min(self.roots.len())].to_vec(),
            Err(_) => Vec::new(),
        }
    }

    /// One line for a folded group: "Ran cargo test ×3, edited 4 files, thought".
    pub fn group_summary(&self, first: usize, count: usize) -> String {
        let mut commands: Vec<(String, usize)> = Vec::new();
        let mut edited: Vec<String> = Vec::new();
        let mut read: Vec<String> = Vec::new();
        let (mut searches, mut agents, mut notes, mut thought) = (0, 0, 0, false);
        let mut other: Vec<(String, usize)> = Vec::new();
        let bump = |list: &mut Vec<(String, usize)>, key: String| match list.iter_mut().find(|(k, _)| *k == key) {
            Some((_, n)) => *n += 1,
            None => list.push((key, 1)),
        };
        for ix in self.group_members(first, count) {
            match &self.nodes[ix].kind {
                NodeKind::Tool { name, input, .. } => {
                    let what = tool_summary_line(name, input);
                    match name.as_str() {
                        "Bash" | "PowerShell" => bump(&mut commands, clip_to(&what, 48)),
                        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
                            if !edited.contains(&what) {
                                edited.push(what);
                            }
                        }
                        "Read" => {
                            if !read.contains(&what) {
                                read.push(what);
                            }
                        }
                        "Grep" | "Glob" => searches += 1,
                        "Task" | "Agent" => agents += 1,
                        _ => bump(&mut other, short_tool_name(name)),
                    }
                }
                NodeKind::Thinking { .. } => thought = true,
                NodeKind::Assistant { .. } => notes += 1,
                _ => {}
            }
        }
        let times = |n: usize| if n > 1 { format!(" ×{n}") } else { String::new() };
        let plural = |n: usize, one: &str, many: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {many}") };
        let mut parts: Vec<String> = Vec::new();
        if commands.len() <= 2 {
            parts.extend(commands.iter().map(|(c, n)| format!("ran {c}{}", times(*n))));
        } else {
            parts.push(format!("ran {} commands", commands.iter().map(|(_, n)| n).sum::<usize>()));
        }
        if !edited.is_empty() {
            parts.push(format!("edited {}", plural(edited.len(), "file", "files")));
        }
        if !read.is_empty() {
            parts.push(format!("read {}", plural(read.len(), "file", "files")));
        }
        if searches > 0 {
            parts.push(if searches == 1 { "searched once".into() } else { format!("searched {searches} times") });
        }
        if agents > 0 {
            parts.push(format!("ran {}", plural(agents, "subagent", "subagents")));
        }
        parts.extend(other.iter().map(|(name, n)| format!("{name}{}", times(*n))));
        if notes > 0 {
            parts.push(plural(notes, "note", "notes"));
        }
        if thought {
            parts.push("thought".into());
        }
        let line = parts.join(", ");
        let mut chars = line.chars();
        match chars.next() {
            Some(c) => c.to_uppercase().chain(chars).collect(),
            None => line,
        }
    }

    /// Whether the [`Visibility`] folds top-level node `ix` into a group.
    fn folds(&self, ix: usize) -> bool {
        let kind = &self.nodes[ix].kind;
        match (self.visibility, kind) {
            (Visibility::All, _) => false,
            (_, NodeKind::Tool { result: None, .. } | NodeKind::Tool { is_error: true, .. }) => false,
            (_, NodeKind::Tool { .. }) => true,
            (Visibility::HideTools | Visibility::Focus, NodeKind::Thinking { .. }) => true,
            (Visibility::Focus, NodeKind::Assistant { .. }) => !self.is_last_word(ix),
            _ => false,
        }
    }

    /// An agent message with no tool call or other message after it in its turn: the answer.
    fn is_last_word(&self, ix: usize) -> bool {
        let Ok(at) = self.roots.binary_search(&ix) else { return true };
        for &r in &self.roots[at + 1..] {
            match &self.nodes[r].kind {
                NodeKind::Tool { .. } | NodeKind::Assistant { .. } => return false,
                NodeKind::User { .. } | NodeKind::TurnEnd { .. } => return true,
                _ => {}
            }
        }
        true
    }

    /// The first node of the folded group top-level node `root` is in.
    fn group_start(&self, root: usize) -> Option<usize> {
        if !self.folds(root) {
            return None;
        }
        let at = self.roots.binary_search(&root).ok()?;
        let mut first = at;
        while first > 0 && self.folds(self.roots[first - 1]) {
            first -= 1;
        }
        Some(self.roots[first])
    }

    /// Opens or closes every tool call and thinking block.
    pub fn set_all_open(&mut self, open: bool) -> RowUpdate {
        let ids: Vec<usize> = (0..self.nodes.len()).filter(|&i| matches!(self.nodes[i].kind, NodeKind::Tool { .. } | NodeKind::Thinking { .. })).collect();
        for i in &ids {
            self.open.insert(*i, open);
        }
        self.refresh(ids)
    }

    pub fn is_running(&self, node: usize) -> bool {
        matches!(&self.nodes[node].kind, NodeKind::Tool { result: None, .. })
    }

    /// Index of the last tool call still waiting for its result.
    pub fn pending_call(&self) -> Option<usize> {
        (0..self.nodes.len()).rev().find(|&i| self.is_running(i))
    }

    /// Sum of all turn usages.
    pub fn total_usage(&self) -> Usage {
        let mut total = Usage::default();
        for n in &self.nodes {
            if let NodeKind::TurnEnd { usage } = &n.kind {
                total.add(usage);
            }
        }
        total
    }

    fn refresh(&mut self, touched: Vec<usize>) -> RowUpdate {
        let new_rows = self.flatten();
        let (range, count) = splice_between(&self.rows, &new_rows);
        let splice = (range.start != range.end || count != 0).then_some((range, count));
        self.rows = new_rows;
        let mut remeasure: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| touched.contains(&r.node))
            .map(|(i, _)| i)
            .collect();
        remeasure.dedup();
        RowUpdate { splice, remeasure }
    }

    /// Folds one event into the tree; returns the node it created or changed.
    fn fold(&mut self, event: TranscriptEvent) -> Option<usize> {
        match event {
            TranscriptEvent::UserMessage { id, text } => {
                let ix = self.push(NodeKind::User { text }, None);
                self.users.insert(id, ix);
                Some(ix)
            }
            TranscriptEvent::Images { target, images } => {
                let ix = *self.users.get(&target).or_else(|| self.calls.get(&target))?;
                self.nodes[ix].images = images;
                Some(ix)
            }
            TranscriptEvent::AssistantText { id, parent, delta } => Some(self.append_block(id, parent, delta, false)),
            TranscriptEvent::Thinking { id, parent, delta } => Some(self.append_block(id, parent, delta, true)),
            TranscriptEvent::ToolCallStarted { call_id, parent, name, input } => {
                if let Some(&existing) = self.calls.get(&call_id) {
                    return Some(existing);
                }
                let parent = parent.and_then(|p| self.calls.get(&p).copied());
                let ix = self.push(NodeKind::Tool { call_id: call_id.clone(), name, input, result: None, is_error: false }, parent);
                self.calls.insert(call_id, ix);
                Some(ix)
            }
            TranscriptEvent::ToolCallFinished { call_id, result, is_error } => {
                let ix = *self.calls.get(&call_id)?;
                if let NodeKind::Tool { result: r, is_error: e, .. } = &mut self.nodes[ix].kind {
                    *r = Some(result);
                    *e = is_error;
                }
                Some(ix)
            }
            TranscriptEvent::TurnEnded { usage } => Some(self.push(NodeKind::TurnEnd { usage }, None)),
            TranscriptEvent::System { text } => Some(self.push(NodeKind::System { text }, None)),
            TranscriptEvent::Skills { .. } => None,
            // A Bash command or a subagent already has its tool call row; only a command moved
            // to the background gets a line, as it outlives the call.
            TranscriptEvent::TaskStarted { task_id, label, background: true, .. } => {
                self.background.insert(task_id, label.clone());
                Some(self.push(NodeKind::System { text: format!("Running in the background: {label}") }, None))
            }
            TranscriptEvent::TaskStarted { .. } => None,
            TranscriptEvent::TaskFinished { task_id, status } => {
                let label = self.background.remove(&task_id)?;
                let done = if status == "completed" { "finished".to_string() } else { status };
                Some(self.push(NodeKind::System { text: format!("Background task {done}: {label}") }, None))
            }
        }
    }

    fn append_block(&mut self, id: String, parent: Option<String>, delta: String, thinking: bool) -> usize {
        if let Some(&ix) = self.blocks.get(&id) {
            match &mut self.nodes[ix].kind {
                NodeKind::Assistant { text } | NodeKind::Thinking { text } => text.push_str(&delta),
                _ => {}
            }
            return ix;
        }
        let parent = parent.and_then(|p| self.calls.get(&p).copied());
        let kind = if thinking { NodeKind::Thinking { text: delta } } else { NodeKind::Assistant { text: delta } };
        let ix = self.push(kind, parent);
        self.blocks.insert(id, ix);
        ix
    }

    fn push(&mut self, kind: NodeKind, parent: Option<usize>) -> usize {
        let ix = self.nodes.len();
        self.nodes.push(Node { kind, parent, children: Vec::new(), images: Vec::new() });
        match parent {
            Some(p) => self.nodes[p].children.push(ix),
            None => self.roots.push(ix),
        }
        ix
    }

    fn flatten(&self) -> Vec<Row> {
        let mut rows = Vec::with_capacity(self.nodes.len());
        let mut group: Vec<usize> = Vec::new();
        for &r in &self.roots {
            if self.folds(r) {
                group.push(r);
                continue;
            }
            self.flush_group(&mut group, &mut rows);
            self.flatten_into(r, 0, &mut rows);
        }
        self.flush_group(&mut group, &mut rows);
        rows
    }

    fn flush_group(&self, group: &mut Vec<usize>, rows: &mut Vec<Row>) {
        let Some(&first) = group.first() else { return };
        let open = self.expanded.contains(&first);
        rows.push(Row { node: first, depth: 0, part: Part::Group { count: group.len(), open } });
        if open {
            for &ix in group.iter() {
                self.flatten_into(ix, 0, rows);
            }
        }
        group.clear();
    }

    fn flatten_into(&self, ix: usize, depth: usize, rows: &mut Vec<Row>) {
        rows.push(Row { node: ix, depth, part: Part::Main });
        let node = &self.nodes[ix];
        if let NodeKind::Tool { result, .. } = &node.kind {
            if !node.children.is_empty() && self.is_open(ix) {
                for &c in &node.children {
                    self.flatten_into(c, depth + 1, rows);
                }
                if result.is_some() {
                    rows.push(Row { node: ix, depth, part: Part::ToolResult });
                }
            }
        }
    }
}

/// Compact one-line summary of a tool input, e.g. the command or file path.
pub fn tool_summary(name: &str, input: &str) -> String {
    clip_summary(&tool_summary_line(name, input))
}

/// At most `max` characters of `s`, with an ellipsis when cut.
fn clip_to(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        format!("{}…", s.chars().take(max - 1).collect::<String>())
    } else {
        s.to_string()
    }
}

/// `mcp__driver__board_get` → `board_get`: the part of a tool name a summary needs.
fn short_tool_name(name: &str) -> String {
    name.rsplit("__").next().unwrap_or(name).to_string()
}

/// At most 120 characters of a summary line.
pub fn clip_summary(line: &str) -> String {
    if line.chars().count() > 120 {
        format!("{}…", line.chars().take(119).collect::<String>())
    } else {
        line.to_string()
    }
}

/// The unclipped first line of [`tool_summary`], for callers that shorten it themselves first
/// (a workspace prefix has to go before clipping, or the clip cuts it in half).
pub fn tool_summary_line(name: &str, input: &str) -> String {
    let value: Option<serde_json::Value> = serde_json::from_str(input).ok();
    let field = |k: &str| value.as_ref().and_then(|v| v.get(k)).and_then(|v| v.as_str()).map(str::to_string);
    let s = match name {
        "Bash" => field("command"),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => field("file_path"),
        "Grep" | "Glob" => field("pattern").map(|p| match field("path") {
            Some(path) => format!("{p}  in {path}"),
            None => p,
        }),
        "Task" | "Agent" => field("description"),
        "WebFetch" => field("url"),
        "WebSearch" => field("query"),
        _ => None,
    };
    let s = s.or_else(|| value.as_ref().and_then(|v| v.as_object()).and_then(|o| o.values().find_map(|v| v.as_str().map(str::to_string)))).unwrap_or_else(|| input.to_string());
    s.lines().next().unwrap_or("").to_string()
}

/// `48.2k in · 3.9k out · $0.31 · 1m 14s`
pub fn usage_line(u: &Usage) -> String {
    fn k(n: u64) -> String {
        if n >= 1_000_000 {
            format!("{:.1}M", n as f64 / 1_000_000.0)
        } else if n >= 1_000 {
            format!("{:.1}k", n as f64 / 1_000.0)
        } else {
            n.to_string()
        }
    }
    let secs = u.duration_ms / 1000;
    let dur = if secs >= 60 { format!("{}m {}s", secs / 60, secs % 60) } else { format!("{secs}s") };
    let mut s = format!("{} in · {} out", k(u.input_tokens), k(u.output_tokens));
    if u.cache_read_tokens > 0 {
        s.push_str(&format!(" · {} cached", k(u.cache_read_tokens)));
    }
    s.push_str(&format!(" · ${:.2} · {dur}", u.cost_usd));
    s
}

#[cfg(test)]
mod seq_tests {
    use super::*;

    fn call(id: &str, parent: Option<&str>) -> TranscriptEvent {
        TranscriptEvent::ToolCallStarted { call_id: id.into(), parent: parent.map(Into::into), name: "Bash".into(), input: "{}".into() }
    }

    #[test]
    fn seqs_map_to_nodes_and_reveal_opens_ancestors() {
        let mut t = Transcript::with_seqs(vec![
            (10, TranscriptEvent::UserMessage { id: "u".into(), text: "hi".into() }),
            (11, TranscriptEvent::AssistantText { id: "a".into(), parent: None, delta: "x".into() }),
            (12, TranscriptEvent::AssistantText { id: "a".into(), parent: None, delta: "y".into() }),
            (13, call("t1", None)),
            (14, call("t2", Some("t1"))),
            (15, TranscriptEvent::ToolCallFinished { call_id: "t2".into(), result: "ok".into(), is_error: false }),
        ]);
        assert_eq!(t.node_at_seq(9), None);
        assert_eq!(t.node_at_seq(10), Some(0));
        assert_eq!(t.seq_of(0), Some(10), "a user message's seq, for Edit from here");
        assert_eq!(t.seq_of(1), Some(11), "a block keeps its first seq");
        assert_eq!(t.node_at_seq(12), Some(1), "deltas stay on their block");
        assert_eq!(t.node_at_seq(14), Some(3));
        assert_eq!(t.node_at_seq(99), Some(3), "a later seq of another kind maps to the last node");
        // The nested call starts visible (calls with children start open); close the parent.
        t.toggle(2);
        assert!(t.rows().iter().all(|r| r.node != 3));
        let (_, row) = t.reveal(3);
        assert!(row.is_some());
        assert!(t.is_open(2));
        let up = t.apply_seq(20, vec![TranscriptEvent::System { text: "done".into() }]);
        assert!(up.splice.is_some());
        assert_eq!(t.node_at_seq(20), Some(4));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fixtures;

    fn ev_text(id: &str, parent: Option<&str>, d: &str) -> TranscriptEvent {
        TranscriptEvent::AssistantText { id: id.into(), parent: parent.map(Into::into), delta: d.into() }
    }

    #[test]
    fn deltas_merge_into_one_block() {
        let t = Transcript::new([ev_text("a", None, "Hel"), ev_text("a", None, "lo")]);
        assert_eq!(t.rows().len(), 1);
        assert_eq!(t.node(0).kind, NodeKind::Assistant { text: "Hello".into() });
    }

    #[test]
    fn only_background_tasks_get_lines() {
        let task = |id: &str, background, subagent| TranscriptEvent::TaskStarted { task_id: id.into(), label: "npm run build".into(), background, subagent };
        let done = |id: &str| TranscriptEvent::TaskFinished { task_id: id.into(), status: "completed".into() };
        let t = Transcript::new([task("fg", false, false), done("fg"), task("agent", false, true), done("agent"), task("bg", true, false), done("bg")]);
        let lines: Vec<_> = (0..t.node_count())
            .filter_map(|ix| match &t.node(ix).kind {
                NodeKind::System { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(lines, vec!["Running in the background: npm run build", "Background task finished: npm run build"]);
    }

    #[test]
    fn subagent_nests_under_call_and_result_follows() {
        let t = Transcript::new(fixtures::transcript("s-1"));
        let task = (0..t.node_count()).find(|&i| matches!(&t.node(i).kind, NodeKind::Tool { name, .. } if name == "Task")).unwrap();
        assert_eq!(t.node(task).children.len(), 4);
        assert!(t.is_open(task));
        let pos = t.rows().iter().position(|r| r.node == task).unwrap();
        // children at depth 1, then the result row at depth 0
        for r in &t.rows()[pos + 1..pos + 5] {
            assert_eq!(r.depth, 1);
        }
        assert_eq!(t.rows()[pos + 5], Row { node: task, depth: 0, part: Part::ToolResult });
    }

    #[test]
    fn plain_tool_calls_and_thinking_start_closed() {
        let t = Transcript::new(fixtures::transcript("s-1"));
        let grep = (0..t.node_count()).find(|&i| matches!(&t.node(i).kind, NodeKind::Tool { name, .. } if name == "Grep")).unwrap();
        assert!(!t.is_open(grep));
        assert!(!t.is_open(1)); // thinking
    }

    #[test]
    fn toggle_reports_splice() {
        let mut t = Transcript::new(fixtures::transcript("s-1"));
        let task = (0..t.node_count()).find(|&i| matches!(&t.node(i).kind, NodeKind::Tool { name, .. } if name == "Task")).unwrap();
        let pos = t.rows().iter().position(|r| r.node == task).unwrap();
        let n = t.rows().len();
        let up = t.toggle(task);
        assert_eq!(t.rows().len(), n - 5);
        assert_eq!(up.splice, Some((pos + 1..pos + 6, 0)));
        assert!(up.remeasure.contains(&pos));
        let up = t.toggle(task);
        assert_eq!(up.splice, Some((pos + 1..pos + 1, 5)));
    }

    #[test]
    fn streaming_delta_remeasures_without_splice() {
        let mut t = Transcript::new([ev_text("a", None, "Hel")]);
        let up = t.apply([ev_text("a", None, "lo")]);
        assert_eq!(up.splice, None);
        assert_eq!(up.remeasure, vec![0]);
        let up = t.apply([TranscriptEvent::ToolCallStarted { call_id: "c".into(), parent: None, name: "Bash".into(), input: "{}".into() }]);
        assert_eq!(up.splice, Some((1..1, 1)));
        assert_eq!(t.pending_call(), Some(1));
        let up = t.apply([TranscriptEvent::ToolCallFinished { call_id: "c".into(), result: "ok".into(), is_error: false }]);
        assert_eq!(up.splice, None);
        assert_eq!(up.remeasure, vec![1]);
        assert_eq!(t.pending_call(), None);
    }

    #[test]
    fn late_child_opens_nesting() {
        let mut t = Transcript::new([TranscriptEvent::ToolCallStarted { call_id: "task".into(), parent: None, name: "Task".into(), input: "{}".into() }]);
        assert!(!t.is_open(0));
        let up = t.apply([ev_text("x", Some("task"), "sub")]);
        assert!(t.is_open(0));
        assert_eq!(up.splice, Some((1..1, 1)));
        assert_eq!(t.rows()[1], Row { node: 1, depth: 1, part: Part::Main });
    }

    #[test]
    fn images_attach_to_their_message_or_call() {
        let img = |p: &str| ImageFile { path: p.into(), media_type: "image/png".into() };
        let mut t = Transcript::new([
            TranscriptEvent::UserMessage { id: "u1".into(), text: "look".into() },
            TranscriptEvent::Images { target: "u1".into(), images: vec![img("a.png")] },
            call("c", "Read", "{}"),
        ]);
        assert_eq!(t.node(0).images, vec![img("a.png")]);
        let up = t.apply([done("c", false), TranscriptEvent::Images { target: "c".into(), images: vec![img("b.png")] }]);
        assert_eq!(t.node(1).images, vec![img("b.png")]);
        assert_eq!(up.remeasure, vec![1]);
        // Unknown targets are ignored.
        let up = t.apply([TranscriptEvent::Images { target: "nope".into(), images: vec![img("c.png")] }]);
        assert_eq!(up, RowUpdate::default());
    }

    #[test]
    fn usage_sums() {
        let t = Transcript::new(fixtures::transcript("s-1"));
        let u = t.total_usage();
        assert!((u.cost_usd - 0.58).abs() < 1e-9);
        assert_eq!(usage_line(&Usage { input_tokens: 48_211, output_tokens: 3_904, cache_read_tokens: 0, cost_usd: 0.31, duration_ms: 74_000 }), "48.2k in · 3.9k out · $0.31 · 1m 14s");
    }

    fn call(id: &str, name: &str, input: &str) -> TranscriptEvent {
        TranscriptEvent::ToolCallStarted { call_id: id.into(), parent: None, name: name.into(), input: input.into() }
    }

    fn done(id: &str, is_error: bool) -> TranscriptEvent {
        TranscriptEvent::ToolCallFinished { call_id: id.into(), result: "out".into(), is_error }
    }

    fn user(text: &str) -> TranscriptEvent {
        TranscriptEvent::UserMessage { id: text.into(), text: text.into() }
    }

    fn turn_end() -> TranscriptEvent {
        TranscriptEvent::TurnEnded { usage: Usage::default() }
    }

    fn parts(t: &Transcript) -> Vec<String> {
        t.rows()
            .iter()
            .map(|r| match (r.part, &t.node(r.node).kind) {
                (Part::Group { count, open }, _) => format!("group{count}{}:{}", if open { "+" } else { "" }, t.group_summary(r.node, count)),
                (_, NodeKind::User { text }) => format!("user:{text}"),
                (_, NodeKind::Assistant { text }) => format!("text:{text}"),
                (_, NodeKind::Thinking { .. }) => "thinking".into(),
                (_, NodeKind::Tool { name, .. }) => format!("tool:{name}"),
                (_, NodeKind::TurnEnd { .. }) => "end".into(),
                (_, NodeKind::System { text }) => format!("system:{text}"),
            })
            .collect()
    }

    fn work() -> Vec<TranscriptEvent> {
        let test = r#"{"command": "cargo test"}"#;
        vec![
            user("fix it"),
            TranscriptEvent::Thinking { id: "th".into(), parent: None, delta: "hmm".into() },
            ev_text("a1", None, "Looking."),
            call("c1", "Bash", test),
            done("c1", false),
            call("c2", "Edit", r#"{"file_path": "a.rs"}"#),
            done("c2", false),
            call("c3", "Edit", r#"{"file_path": "b.rs"}"#),
            done("c3", false),
            call("c4", "Edit", r#"{"file_path": "a.rs"}"#),
            done("c4", false),
            call("c5", "Bash", test),
            done("c5", false),
            call("c6", "Bash", test),
            done("c6", true),
            call("c7", "Bash", test),
            done("c7", false),
            ev_text("a2", None, "Fixed."),
            turn_end(),
        ]
    }

    #[test]
    fn visibility_folds_runs_into_summaries() {
        let mut t = Transcript::new(work());
        assert_eq!(t.rows().len(), 12, "all shows everything");

        t.set_visibility(Visibility::HideSuccessful);
        assert_eq!(
            parts(&t),
            vec![
                "user:fix it",
                "thinking",
                "text:Looking.",
                "group5:Ran cargo test ×2, edited 2 files",
                "tool:Bash",
                "group1:Ran cargo test",
                "text:Fixed.",
                "end",
            ],
            "the failed call stays"
        );

        t.set_visibility(Visibility::HideTools);
        assert_eq!(parts(&t)[1], "group1:Thought");

        t.set_visibility(Visibility::Focus);
        assert_eq!(
            parts(&t),
            vec![
                "user:fix it",
                "group7:Ran cargo test ×2, edited 2 files, 1 note, thought",
                "tool:Bash",
                "group1:Ran cargo test",
                "text:Fixed.",
                "end",
            ],
            "the answer at the end of the turn stays; the note between calls folds"
        );
    }

    #[test]
    fn running_calls_show_and_groups_expand() {
        let mut t = Transcript::new([user("go"), call("c1", "Read", r#"{"file_path": "x"}"#), done("c1", false), call("c2", "Bash", r#"{"command": "ls"}"#)]);
        t.set_visibility(Visibility::HideTools);
        assert_eq!(parts(&t), vec!["user:go", "group1:Read 1 file", "tool:Bash"], "a running call (maybe waiting on you) shows");
        let up = t.apply([done("c2", false)]);
        assert_eq!(parts(&t), vec!["user:go", "group2:Ran ls, read 1 file"]);
        assert!(up.splice.is_some());

        let up = t.toggle_group(1);
        assert_eq!(parts(&t), vec!["user:go", "group2+:Ran ls, read 1 file", "tool:Read", "tool:Bash"]);
        assert_eq!(up.splice, Some((1..2, 3)));
        t.toggle_group(1);
        assert_eq!(t.rows().len(), 2);

        // An evidence link into a folded call expands its group.
        let (_, row) = t.reveal(2);
        assert_eq!(row, Some(3));
        assert!(t.set_visibility(Visibility::All).splice.is_some());
        assert_eq!(t.rows().len(), 3);
    }

    #[test]
    fn many_commands_are_counted() {
        let mut t = Transcript::new((0..4).flat_map(|i| [call(&format!("c{i}"), "Bash", &format!(r#"{{"command": "step {i}"}}"#)), done(&format!("c{i}"), false)]));
        t.set_visibility(Visibility::HideSuccessful);
        assert_eq!(parts(&t), vec!["group4:Ran 4 commands"]);
        let mut t = Transcript::new([call("m", "mcp__driver__board_get", "{}"), done("m", false), call("n", "mcp__driver__board_get", "{}"), done("n", false)]);
        t.set_visibility(Visibility::HideSuccessful);
        assert_eq!(parts(&t), vec!["group2:Board_get ×2"]);
    }

    #[test]
    fn visibility_is_stored_by_name() {
        assert_eq!(serde_json::to_string(&Visibility::HideSuccessful).unwrap(), "\"hide_successful\"");
    }

    #[test]
    fn summaries() {
        assert_eq!(tool_summary("Bash", "{\"command\": \"cargo test\\nmore\"}"), "cargo test");
        assert_eq!(tool_summary("Grep", "{\"pattern\": \"x\", \"path\": \"crates\"}"), "x  in crates");
        assert_eq!(tool_summary("Custom", "{\"a\": \"b\"}"), "b");
        assert_eq!(tool_summary("Custom", "not json"), "not json");
    }
}
