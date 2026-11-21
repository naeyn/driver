//! Session transcript model: folds `TranscriptEvent`s into a tree (subagent activity nests under
//! the tool call that started it) and flattens it into rows for a virtual list.

use std::collections::HashMap;
use std::ops::Range;

use crate::core::{TranscriptEvent, Usage};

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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    Main,
    /// The result of a tool call with nested activity, shown after its children.
    ToolResult,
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
    /// User overrides of the default open/closed state.
    open: HashMap<usize, bool>,
    rows: Vec<Row>,
    /// (project seq, node) for every event folded with its seq, in seq order: evidence links
    /// open a session at one event.
    seqs: Vec<(i64, usize)>,
    /// Background tasks by id, with their label, for the line when they finish.
    background: HashMap<String, String>,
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

    /// Opens every ancestor of `node` so it has a row; returns the row changes and its row.
    pub fn reveal(&mut self, node: usize) -> (RowUpdate, Option<usize>) {
        let mut touched = Vec::new();
        let mut p = self.nodes.get(node).and_then(|n| n.parent);
        while let Some(ix) = p {
            if !self.is_open(ix) {
                self.open.insert(ix, true);
                touched.push(ix);
            }
            p = self.nodes[ix].parent;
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
            TranscriptEvent::UserMessage { text, .. } => Some(self.push(NodeKind::User { text }, None)),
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
        self.nodes.push(Node { kind, parent, children: Vec::new() });
        match parent {
            Some(p) => self.nodes[p].children.push(ix),
            None => self.roots.push(ix),
        }
        ix
    }

    fn flatten(&self) -> Vec<Row> {
        let mut rows = Vec::with_capacity(self.nodes.len());
        for &r in &self.roots {
            self.flatten_into(r, 0, &mut rows);
        }
        rows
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
    fn usage_sums() {
        let t = Transcript::new(fixtures::transcript("s-1"));
        let u = t.total_usage();
        assert!((u.cost_usd - 0.58).abs() < 1e-9);
        assert_eq!(usage_line(&Usage { input_tokens: 48_211, output_tokens: 3_904, cache_read_tokens: 0, cost_usd: 0.31, duration_ms: 74_000 }), "48.2k in · 3.9k out · $0.31 · 1m 14s");
    }

    #[test]
    fn summaries() {
        assert_eq!(tool_summary("Bash", "{\"command\": \"cargo test\\nmore\"}"), "cargo test");
        assert_eq!(tool_summary("Grep", "{\"pattern\": \"x\", \"path\": \"crates\"}"), "x  in crates");
        assert_eq!(tool_summary("Custom", "{\"a\": \"b\"}"), "b");
        assert_eq!(tool_summary("Custom", "not json"), "not json");
    }
}
