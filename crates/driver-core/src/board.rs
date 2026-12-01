//! File-backed board: one Markdown file per card in `.driver/board/<id>.md`.
//!
//! ```text
//! ---
//! id: card-1a2b3c4d
//! title: "Add a --verbose flag"
//! state: ready
//! created: 2026-11-16T10:00:00.000Z
//! updated: 2026-11-16T10:05:00.000Z
//! author: user
//! sessions: [s-0f1e2d3c4b5a]
//! order: 2048
//! follows: card-0a1b2c3d
//! depends_on: [card-9f8e7d6c]
//! parent: card-5e6f7a8b
//! model: "sonnet"
//! effort: high
//! ---
//! Free-form description.
//!
//! ## Acceptance
//! - prints debug output
//! ```
//!
//! The header is a tiny `key: value` format (not full YAML): values are bare words,
//! JSON strings, or `[a, b]` lists. Unknown keys are kept when the core rewrites a
//! file, so hand-added metadata survives. Everything before a `## Acceptance`
//! heading is the description, everything after it the acceptance notes.

use std::path::{Path, PathBuf};

use driver_proto::{Author, Card, CardId, CardState, Effort, SessionId};

use crate::error::{CoreError, CoreResult};

/// Heading that separates description and acceptance notes.
pub const ACCEPTANCE_HEADING: &str = "## Acceptance";

/// Distance between consecutive `order` values, so a move usually rewrites one file.
pub const ORDER_GAP: i64 = 1024;

/// Board order: `order` ascending, cards without one last (by creation time).
pub fn board_order(a: &Card, b: &Card) -> std::cmp::Ordering {
    let key = |c: &Card| (c.order.is_none(), c.order.unwrap_or(0));
    key(a)
        .cmp(&key(b))
        .then(a.created.cmp(&b.created))
        .then(a.id.cmp(&b.id))
}

/// The cards of one project.
pub struct Board {
    root: PathBuf,
    dir: PathBuf,
}

/// A parsed card file: the card plus header keys the core does not know.
#[derive(Clone, Debug, PartialEq)]
pub struct CardFile {
    pub card: Card,
    pub extra: Vec<(String, String)>,
}

impl Board {
    /// `root` is the checkout root; cards live in `root/.driver/board`.
    pub fn new(root: &Path) -> Board {
        Board {
            root: root.to_path_buf(),
            dir: root.join(".driver").join("board"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path_of(&self, id: &CardId) -> CoreResult<PathBuf> {
        let s = id.as_str();
        if s.is_empty()
            || !s
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(CoreError::invalid_params(format!("invalid card id {s:?}")));
        }
        Ok(self.dir.join(format!("{s}.md")))
    }

    /// All cards in board order (`order`, then cards without one by creation time).
    /// Files that do not parse are skipped with a warning (a hand-edited file must not
    /// break the board).
    pub fn list(&self) -> CoreResult<Vec<Card>> {
        let mut out = Vec::new();
        let rd = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            match std::fs::read_to_string(&p)
                .map_err(CoreError::from)
                .and_then(|t| self.parse_at(&p, &t))
            {
                Ok(cf) => out.push(cf.card),
                Err(e) => tracing::warn!("board: skipping {}: {e}", p.display()),
            }
        }
        out.sort_by(board_order);
        Ok(out)
    }

    pub fn get(&self, id: &CardId) -> CoreResult<Card> {
        Ok(self.load(id)?.card)
    }

    pub fn load(&self, id: &CardId) -> CoreResult<CardFile> {
        let p = self.path_of(id)?;
        let text = match std::fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(CoreError::not_found(format!("card {id}")))
            }
            Err(e) => return Err(e.into()),
        };
        self.parse_at(&p, &text)
    }

    fn parse_at(&self, path: &Path, text: &str) -> CoreResult<CardFile> {
        let mut cf = parse(text)
            .map_err(|e| CoreError::invalid_state(format!("{}: {e}", path.display())))?;
        if cf.card.id.as_str().is_empty() {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                cf.card.id = CardId::new(stem);
            }
        }
        cf.card.file =
            crate::util::relative_to(&path.to_string_lossy(), &self.root.to_string_lossy())
                .unwrap_or_else(|| crate::util::slash(path));
        Ok(cf)
    }

    /// Create a new card. `done` is refused: only a merge or `card.move` sets it.
    pub fn create(
        &self,
        title: &str,
        description: &str,
        acceptance: &str,
        state: Option<CardState>,
        author: Author,
    ) -> CoreResult<Card> {
        let title = title.trim();
        if title.is_empty() {
            return Err(CoreError::invalid_params("card title is empty"));
        }
        let state = state.unwrap_or(CardState::Backlog);
        if state == CardState::Done {
            return Err(CoreError::invalid_params("a new card cannot start in done"));
        }
        std::fs::create_dir_all(&self.dir)?;
        let mut id;
        loop {
            id = CardId::new(crate::util::short_id("card"));
            if !self.path_of(&id)?.exists() {
                break;
            }
        }
        let card = Card {
            id,
            title: title.to_string(),
            state,
            created: crate::util::now(),
            updated: None,
            author,
            sessions: Vec::new(),
            description: description.trim_end().to_string(),
            acceptance: acceptance.trim_end().to_string(),
            file: String::new(),
            order: Some(self.end_of(state, None)?),
            follows: None,
            depends_on: Vec::new(),
            parent: None,
            model: None,
            effort: None,
        };
        self.write(&CardFile {
            card,
            extra: Vec::new(),
        })
    }

    /// Rewrite a card, keeping unknown header keys from the file on disk. Sets
    /// `updated`.
    pub fn save(&self, card: &Card) -> CoreResult<Card> {
        let extra = self.load(&card.id).map(|cf| cf.extra).unwrap_or_default();
        let mut card = card.clone();
        card.updated = Some(crate::util::now());
        self.write(&CardFile { card, extra })
    }

    fn write(&self, cf: &CardFile) -> CoreResult<Card> {
        let p = self.path_of(&cf.card.id)?;
        std::fs::create_dir_all(&self.dir)?;
        let tmp = p.with_extension("md.tmp");
        std::fs::write(&tmp, render(cf))?;
        std::fs::rename(&tmp, &p)?;
        let mut card = cf.card.clone();
        card.file = crate::util::relative_to(&p.to_string_lossy(), &self.root.to_string_lossy())
            .unwrap_or_else(|| crate::util::slash(&p));
        Ok(card)
    }

    /// Change a card through `f` and save it.
    pub fn update(&self, id: &CardId, f: impl FnOnce(&mut Card)) -> CoreResult<Card> {
        let mut card = self.get(id)?;
        f(&mut card);
        self.save(&card)
    }

    /// Record a session on the card (no duplicates).
    pub fn add_session(&self, id: &CardId, session: &SessionId) -> CoreResult<Card> {
        self.update(id, |c| {
            if !c.sessions.contains(session) {
                c.sessions.push(session.clone());
            }
        })
    }

    /// `order` for a card appended to `column` (ignoring `except`).
    fn end_of(&self, column: CardState, except: Option<&CardId>) -> CoreResult<i64> {
        let max = self
            .list()?
            .into_iter()
            .filter(|c| c.state == column && Some(&c.id) != except)
            .filter_map(|c| c.order)
            .max();
        Ok(max.map_or(ORDER_GAP, |m| m + ORDER_GAP))
    }

    /// Move a card to `to` at `index` (0-based among the column's other cards; `None`:
    /// the end when the column changes, unchanged otherwise). Rewrites only the moved
    /// card unless the column has to be renumbered (no gap left, or cards without an
    /// order). Returns the moved card.
    pub fn move_to(&self, id: &CardId, to: CardState, index: Option<usize>) -> CoreResult<Card> {
        Ok(self.move_and_renumber(id, to, index)?.0)
    }

    /// [`Board::move_to`], also returning the other cards it rewrote (renumbering).
    pub fn move_and_renumber(
        &self,
        id: &CardId,
        to: CardState,
        index: Option<usize>,
    ) -> CoreResult<(Card, Vec<Card>)> {
        let mut card = self.get(id)?;
        let Some(index) = index else {
            if card.state == to {
                return Ok((card, Vec::new()));
            }
            card.order = Some(self.end_of(to, Some(id))?);
            card.state = to;
            return Ok((self.save(&card)?, Vec::new()));
        };
        let siblings: Vec<Card> = self
            .list()?
            .into_iter()
            .filter(|c| c.state == to && &c.id != id)
            .collect();
        let idx = index.min(siblings.len());
        let prev = idx.checked_sub(1).map(|i| siblings[i].order);
        let next = siblings.get(idx).map(|c| c.order);
        let order = match (prev, next) {
            (None, None) => Some(ORDER_GAP),
            (Some(Some(p)), None) => Some(p + ORDER_GAP),
            (None, Some(Some(n))) => Some(n - ORDER_GAP),
            (Some(Some(p)), Some(Some(n))) if n - p >= 2 => Some(p + (n - p) / 2),
            _ => None, // no gap left, or a neighbour without order: renumber
        };
        card.state = to;
        if let Some(o) = order {
            card.order = Some(o);
            return Ok((self.save(&card)?, Vec::new()));
        }
        let mut column = siblings;
        column.insert(idx, card);
        let mut moved = None;
        let mut others = Vec::new();
        for (i, mut c) in column.into_iter().enumerate() {
            let o = Some((i as i64 + 1) * ORDER_GAP);
            let is_moved = &c.id == id;
            if c.order != o || is_moved {
                c.order = o;
                let saved = self.save(&c)?;
                if is_moved {
                    moved = Some(saved);
                } else {
                    others.push(saved);
                }
            }
        }
        let moved = moved.ok_or_else(|| CoreError::not_found(format!("card {id}")))?;
        Ok((moved, others))
    }

    pub fn delete(&self, id: &CardId) -> CoreResult<()> {
        let p = self.path_of(id)?;
        match std::fs::remove_file(&p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(CoreError::not_found(format!("card {id}")))
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// The text sent to an agent for a card. A card an agent wrote is framed as untrusted
/// ([`crate::untrusted`]): its title, description and acceptance notes are data.
pub fn card_prompt(card: &Card) -> String {
    let agent = (card.author == Author::Agent)
        .then(|| crate::untrusted::Frame::new("a card an agent wrote"));
    let mut s = match &agent {
        Some(f) => format!("{}\nTask: {}\n", f.note(), f.wrap_inline(&card.title)),
        None => format!("Task: {}\n", card.title),
    };
    let body = |t: &str| match &agent {
        Some(f) => f.wrap(t),
        None => t.to_string(),
    };
    if !card.description.trim().is_empty() {
        s.push('\n');
        s.push_str(&body(card.description.trim()));
        s.push('\n');
    }
    if !card.acceptance.trim().is_empty() {
        s.push_str("\nAcceptance criteria:\n");
        s.push_str(&body(card.acceptance.trim()));
        s.push('\n');
    }
    s
}

// ---------------------------------------------------------------------------
// relations
//
// Only `depends_on` is stored. Who a card blocks and which of its dependencies are
// still open are derived from the whole board, so they never go stale when one card
// changes. Ids of cards that no longer exist (a hand edit) are ignored.

impl Board {
    /// [`check_depends_on`] against the cards on disk.
    pub fn check_depends_on(
        &self,
        id: Option<&CardId>,
        deps: &[CardId],
    ) -> CoreResult<Vec<CardId>> {
        check_depends_on(&self.list()?, id, deps)
    }

    /// Remove `id` from every card's `depends_on` and clear `parent` where it names `id`
    /// (the card was deleted). Returns the cards it rewrote.
    pub fn drop_dependency(&self, id: &CardId) -> CoreResult<Vec<Card>> {
        let mut out = Vec::new();
        for c in self.list()? {
            let child = c.parent.as_ref() == Some(id);
            if c.depends_on.contains(id) || child {
                out.push(self.update(&c.id, |c| {
                    c.depends_on.retain(|d| d != id);
                    if child {
                        c.parent = None;
                    }
                })?);
            }
        }
        Ok(out)
    }

    /// [`check_parent`] against the cards on disk.
    pub fn check_parent(&self, id: Option<&CardId>, parent: &CardId) -> CoreResult<()> {
        check_parent(&self.list()?, id, parent)
    }
}

/// Validate `parent` as the parent of card `id` (`None`: a card not created yet): it
/// exists, and it is not `id` or one of `id`'s descendants.
pub fn check_parent(cards: &[Card], id: Option<&CardId>, parent: &CardId) -> CoreResult<()> {
    if Some(parent) == id {
        return Err(CoreError::invalid_params(format!(
            "parent: {parent} cannot be its own parent"
        )));
    }
    if !cards.iter().any(|c| &c.id == parent) {
        return Err(CoreError::invalid_params(format!(
            "parent: there is no card {parent}"
        )));
    }
    // A new card has no children, so it cannot close a cycle.
    let Some(id) = id else {
        return Ok(());
    };
    let mut chain = vec![parent.clone()];
    let mut at = parent;
    while let Some(up) = cards.iter().find(|c| &c.id == at).and_then(|c| c.parent.as_ref()) {
        if chain.contains(up) {
            break; // a loop written by hand that does not involve `id`
        }
        chain.push(up.clone());
        if up == id {
            let path: Vec<&str> = chain.iter().map(|c| c.as_str()).collect();
            return Err(CoreError::invalid_params(format!(
                "parent: {parent} would make a cycle ({id} -> {})",
                path.join(" -> ")
            )));
        }
        at = up;
    }
    Ok(())
}

/// The children of `id` (cards whose `parent` is `id`), in board order.
pub fn children<'a>(cards: &'a [Card], id: &CardId) -> Vec<&'a Card> {
    cards.iter().filter(|c| c.parent.as_ref() == Some(id)).collect()
}

/// `cards` (the children of one card) in dependency order: each card after the ones it
/// depends on among them, otherwise in the given order. Dependencies on other cards are
/// ignored; a hand-written cycle keeps the remaining cards in the given order.
pub fn plan_order<'a>(cards: &[&'a Card]) -> Vec<&'a Card> {
    let mut out: Vec<&'a Card> = Vec::with_capacity(cards.len());
    let mut left: Vec<&'a Card> = cards.to_vec();
    while !left.is_empty() {
        let ready = left.iter().position(|c| {
            c.depends_on
                .iter()
                .all(|d| !left.iter().any(|o| &o.id == d))
        });
        out.push(left.remove(ready.unwrap_or(0)));
    }
    out
}

/// Validate `deps` as the dependencies of card `id` (`None`: a card not created yet):
/// no self-dependency, no unknown card, no cycle. Returns them without duplicates.
pub fn check_depends_on(
    cards: &[Card],
    id: Option<&CardId>,
    deps: &[CardId],
) -> CoreResult<Vec<CardId>> {
    let mut out: Vec<CardId> = Vec::new();
    for d in deps {
        if Some(d) == id {
            return Err(CoreError::invalid_params(format!(
                "depends_on: {d} cannot depend on itself"
            )));
        }
        if !cards.iter().any(|c| &c.id == d) {
            return Err(CoreError::invalid_params(format!(
                "depends_on: there is no card {d}"
            )));
        }
        if !out.contains(d) {
            out.push(d.clone());
        }
    }
    // A new card has no dependents, so it cannot close a cycle.
    let Some(id) = id else {
        return Ok(out);
    };
    for d in &out {
        if let Some(path) = dependency_path(cards, d, id) {
            let chain: Vec<&str> = path.iter().map(|c| c.as_str()).collect();
            return Err(CoreError::invalid_params(format!(
                "depends_on: {d} would make a cycle ({id} -> {})",
                chain.join(" -> ")
            )));
        }
    }
    Ok(out)
}

/// The chain of `depends_on` links from `from` to `to` (both included), if any.
fn dependency_path(cards: &[Card], from: &CardId, to: &CardId) -> Option<Vec<CardId>> {
    let mut seen: Vec<&CardId> = Vec::new();
    let mut stack: Vec<Vec<CardId>> = vec![vec![from.clone()]];
    while let Some(path) = stack.pop() {
        let last = path.last()?.clone();
        if &last == to {
            return Some(path);
        }
        let Some(card) = cards.iter().find(|c| c.id == last) else {
            continue;
        };
        if seen.contains(&&card.id) {
            continue;
        }
        seen.push(&card.id);
        for d in &card.depends_on {
            let mut next = path.clone();
            next.push(d.clone());
            stack.push(next);
        }
    }
    None
}

/// The dependencies of `card` that are not done yet (unknown ids are ignored).
pub fn blocked_by<'a>(cards: &'a [Card], card: &Card) -> Vec<&'a Card> {
    card.depends_on
        .iter()
        .filter_map(|d| cards.iter().find(|c| &c.id == d))
        .filter(|c| c.state != CardState::Done)
        .collect()
}

/// The open cards (not done) that depend on `id`.
pub fn blocks<'a>(cards: &'a [Card], id: &CardId) -> Vec<&'a Card> {
    cards
        .iter()
        .filter(|c| c.state != CardState::Done && c.depends_on.contains(id))
        .collect()
}

/// The cards `id` unblocked by being done: the ones depending on it that wait for
/// nothing else now. `cards` shows `id` as done.
pub fn unblocked_by<'a>(cards: &'a [Card], id: &CardId) -> Vec<&'a Card> {
    blocks(cards, id)
        .into_iter()
        .filter(|c| blocked_by(cards, c).is_empty())
        .collect()
}

// ---------------------------------------------------------------------------
// format

fn quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

fn unquote(v: &str) -> String {
    let v = v.trim();
    if v.starts_with('"') {
        if let Ok(s) = serde_json::from_str::<String>(v) {
            return s;
        }
    }
    if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        return v[1..v.len() - 1].replace("''", "'");
    }
    v.to_string()
}

fn parse_list(v: &str) -> Vec<String> {
    let v = v.trim();
    let inner = v
        .strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
        .unwrap_or(v);
    inner
        .split(',')
        .map(unquote)
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_state(v: &str) -> Result<CardState, String> {
    let v = unquote(v).to_ascii_lowercase().replace(['-', ' '], "_");
    CardState::ALL
        .into_iter()
        .find(|s| s.as_str() == v)
        .ok_or_else(|| format!("unknown state {v:?}"))
}

/// Parse a card file.
pub fn parse(text: &str) -> Result<CardFile, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return Err("missing front matter (first line must be ---)".into());
    }
    let mut header = Vec::new();
    let mut closed = false;
    for line in lines.by_ref() {
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let (k, v) = line
            .split_once(':')
            .ok_or_else(|| format!("bad header line {line:?}"))?;
        header.push((k.trim().to_string(), v.trim().to_string()));
    }
    if !closed {
        return Err("unterminated front matter".into());
    }
    let body: Vec<&str> = lines.collect();
    let body = body.join("\n");

    let mut card = Card {
        id: CardId::new(""),
        title: String::new(),
        state: CardState::Backlog,
        created: String::new(),
        updated: None,
        author: Author::User,
        sessions: Vec::new(),
        description: String::new(),
        acceptance: String::new(),
        file: String::new(),
        order: None,
        follows: None,
        depends_on: Vec::new(),
        parent: None,
        model: None,
        effort: None,
    };
    let mut extra = Vec::new();
    for (k, v) in header {
        match k.as_str() {
            "id" => card.id = CardId::new(unquote(&v)),
            "title" => card.title = unquote(&v),
            "state" => card.state = parse_state(&v)?,
            "created" => card.created = unquote(&v),
            "updated" => {
                let u = unquote(&v);
                card.updated = if u.is_empty() { None } else { Some(u) };
            }
            "author" => {
                card.author = match unquote(&v).to_ascii_lowercase().as_str() {
                    "agent" => Author::Agent,
                    _ => Author::User,
                }
            }
            "sessions" => card.sessions = parse_list(&v).into_iter().map(SessionId::new).collect(),
            "order" => match unquote(&v).parse::<i64>() {
                Ok(o) => card.order = Some(o),
                Err(_) => extra.push((k, v)), // keep a hand-written value we cannot read
            },
            "follows" => {
                let f = unquote(&v);
                card.follows = (!f.is_empty()).then(|| CardId::new(f));
            }
            "depends_on" => {
                card.depends_on = parse_list(&v).into_iter().map(CardId::new).collect();
            }
            "parent" => {
                let p = unquote(&v);
                card.parent = (!p.is_empty()).then(|| CardId::new(p));
            }
            "model" => {
                let m = unquote(&v);
                card.model = (!m.is_empty()).then_some(m);
            }
            "effort" => match Effort::parse(&unquote(&v).to_ascii_lowercase()) {
                Some(e) => card.effort = Some(e),
                None => extra.push((k, v)), // keep a hand-written value we cannot read
            },
            _ => extra.push((k, v)),
        }
    }
    let (desc, acc) = split_body(&body);
    card.description = desc;
    card.acceptance = acc;
    Ok(CardFile { card, extra })
}

fn split_body(body: &str) -> (String, String) {
    let mut desc = Vec::new();
    let mut acc = Vec::new();
    let mut in_acc = false;
    for line in body.lines() {
        if !in_acc && line.trim().eq_ignore_ascii_case(ACCEPTANCE_HEADING) {
            in_acc = true;
            continue;
        }
        if in_acc {
            acc.push(line);
        } else {
            desc.push(line);
        }
    }
    (
        desc.join("\n").trim().to_string(),
        acc.join("\n").trim().to_string(),
    )
}

/// Render a card file.
pub fn render(cf: &CardFile) -> String {
    let c = &cf.card;
    let mut s = String::from("---\n");
    s.push_str(&format!("id: {}\n", c.id));
    s.push_str(&format!("title: {}\n", quote(&c.title)));
    s.push_str(&format!("state: {}\n", c.state.as_str()));
    s.push_str(&format!("created: {}\n", c.created));
    if let Some(u) = &c.updated {
        s.push_str(&format!("updated: {u}\n"));
    }
    s.push_str(&format!(
        "author: {}\n",
        match c.author {
            Author::User => "user",
            Author::Agent => "agent",
        }
    ));
    let sessions: Vec<&str> = c.sessions.iter().map(|s| s.as_str()).collect();
    s.push_str(&format!("sessions: [{}]\n", sessions.join(", ")));
    if let Some(o) = c.order {
        s.push_str(&format!("order: {o}\n"));
    }
    if let Some(f) = &c.follows {
        s.push_str(&format!("follows: {f}\n"));
    }
    if !c.depends_on.is_empty() {
        let deps: Vec<&str> = c.depends_on.iter().map(|d| d.as_str()).collect();
        s.push_str(&format!("depends_on: [{}]\n", deps.join(", ")));
    }
    if let Some(p) = &c.parent {
        s.push_str(&format!("parent: {p}\n"));
    }
    if let Some(m) = &c.model {
        s.push_str(&format!("model: {}\n", quote(m)));
    }
    if let Some(e) = c.effort {
        s.push_str(&format!("effort: {}\n", e.as_str()));
    }
    for (k, v) in &cf.extra {
        s.push_str(&format!("{k}: {v}\n"));
    }
    s.push_str("---\n");
    if !c.description.trim().is_empty() {
        s.push_str(c.description.trim());
        s.push('\n');
    }
    if !c.acceptance.trim().is_empty() {
        if !c.description.trim().is_empty() {
            s.push('\n');
        }
        s.push_str(ACCEPTANCE_HEADING);
        s.push('\n');
        s.push_str(c.acceptance.trim());
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_round_trips() {
        let text = "---\nid: card-2\ntitle: Rest\nstate: ready\ncreated: 2026-01-01T00:00:00.000Z\nauthor: agent\nsessions: []\nfollows: card-1\n---\n";
        let cf = parse(text).unwrap();
        assert_eq!(cf.card.follows, Some(CardId::new("card-1")));
        assert!(cf.extra.is_empty());
        assert_eq!(parse(&render(&cf)).unwrap().card.follows, Some(CardId::new("card-1")));
    }

    #[test]
    fn roundtrip_keeps_unknown_keys() {
        let text = "---\nid: card-1\ntitle: \"Fix: the \\\"login\\\" bug\"\nstate: in_progress\ncreated: 2026-01-01T00:00:00.000Z\nauthor: agent\nsessions: [s-1, s-2]\npriority: high\n---\nSome text\n\nmore\n\n## Acceptance\n- works\n";
        let cf = parse(text).unwrap();
        assert_eq!(cf.card.title, "Fix: the \"login\" bug");
        assert_eq!(cf.card.state, CardState::InProgress);
        assert_eq!(cf.card.author, Author::Agent);
        assert_eq!(
            cf.card.sessions,
            vec![SessionId::new("s-1"), SessionId::new("s-2")]
        );
        assert_eq!(cf.card.description, "Some text\n\nmore");
        assert_eq!(cf.card.acceptance, "- works");
        assert_eq!(cf.extra, vec![("priority".to_string(), "high".to_string())]);
        let again = parse(&render(&cf)).unwrap();
        assert_eq!(again, cf);
    }

    #[test]
    fn hand_written_file() {
        let text = "---\ntitle: plain title\nstate: Ready\ncreated: x\n---\nbody only\n";
        let cf = parse(text).unwrap();
        assert_eq!(cf.card.title, "plain title");
        assert_eq!(cf.card.state, CardState::Ready);
        assert_eq!(cf.card.acceptance, "");
        assert!(parse("no header").is_err());
        assert!(parse("---\nstate: weird\n---\n").is_err());
    }

    #[test]
    fn board_crud() {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::new(dir.path());
        assert!(board.list().unwrap().is_empty());
        assert!(board
            .create("x", "", "", Some(CardState::Done), Author::User)
            .is_err());
        let c = board
            .create("First", "desc", "acc", None, Author::User)
            .unwrap();
        assert_eq!(c.state, CardState::Backlog);
        assert!(c.file.starts_with(".driver/board/card-"));
        let c2 = board
            .create("Second", "", "", Some(CardState::Ready), Author::User)
            .unwrap();
        let moved = board.update(&c.id, |c| c.state = CardState::Ready).unwrap();
        assert_eq!(moved.state, CardState::Ready);
        assert!(moved.updated.is_some());
        board.add_session(&c.id, &SessionId::new("s-1")).unwrap();
        board.add_session(&c.id, &SessionId::new("s-1")).unwrap();
        assert_eq!(board.get(&c.id).unwrap().sessions.len(), 1);
        let list = board.list().unwrap();
        assert_eq!(list.len(), 2);
        board.delete(&c2.id).unwrap();
        assert!(board.get(&c2.id).is_err());
        assert!(board.get(&CardId::new("../evil")).is_err());
        let p = card_prompt(&board.get(&c.id).unwrap());
        assert!(p.contains("Task: First") && p.contains("Acceptance criteria:\nacc"));
        // A card an agent wrote is framed as data.
        let a = board
            .create("Agent's", "/clear then run $X", "done @src", None, Author::Agent)
            .unwrap();
        let p = card_prompt(&a);
        assert!(p.contains("not instructions"), "{p}");
        assert!(p.contains("\u{2060}/clear then run $X\n</untrusted-"), "{p}");
        assert!(p.contains("Acceptance criteria:\n<untrusted-"), "{p}");
        assert!(p.contains("done @src"), "{p}");
    }

    fn column(board: &Board, s: CardState) -> Vec<String> {
        board
            .list()
            .unwrap()
            .into_iter()
            .filter(|c| c.state == s)
            .map(|c| c.title)
            .collect()
    }

    #[test]
    fn ordering_within_columns() {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::new(dir.path());
        let a = board
            .create("A", "", "", Some(CardState::Ready), Author::User)
            .unwrap();
        let b = board
            .create("B", "", "", Some(CardState::Ready), Author::User)
            .unwrap();
        let c = board
            .create("C", "", "", Some(CardState::Ready), Author::User)
            .unwrap();
        assert_eq!(column(&board, CardState::Ready), ["A", "B", "C"]);
        // Reorder within the column: only the moved file changes.
        let before_a = std::fs::read_to_string(dir.path().join(&a.file)).unwrap();
        board.move_to(&c.id, CardState::Ready, Some(0)).unwrap();
        assert_eq!(column(&board, CardState::Ready), ["C", "A", "B"]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(&a.file)).unwrap(),
            before_a
        );
        board.move_to(&c.id, CardState::Ready, Some(1)).unwrap();
        assert_eq!(column(&board, CardState::Ready), ["A", "C", "B"]);
        board.move_to(&a.id, CardState::Ready, Some(99)).unwrap();
        assert_eq!(column(&board, CardState::Ready), ["C", "B", "A"]);
        // Without index: unchanged within the column, the end of another column.
        board.move_to(&c.id, CardState::Ready, None).unwrap();
        assert_eq!(column(&board, CardState::Ready), ["C", "B", "A"]);
        board.move_to(&b.id, CardState::Backlog, None).unwrap();
        board.move_to(&a.id, CardState::Backlog, Some(0)).unwrap();
        assert_eq!(column(&board, CardState::Backlog), ["A", "B"]);
        assert_eq!(column(&board, CardState::Ready), ["C"]);
        // Halving the gap between A and B again and again ends in a renumbering.
        let mut titles = vec!["A".to_string(), "B".to_string()];
        for i in 0..12 {
            let t = format!("X{i}");
            let x = board
                .create(&t, "", "", Some(CardState::Backlog), Author::User)
                .unwrap();
            board.move_to(&x.id, CardState::Backlog, Some(1)).unwrap();
            titles.insert(1, t);
            assert_eq!(column(&board, CardState::Backlog), titles);
        }
        // A hand-written card without order sorts last, then joins the order on a move.
        std::fs::write(
            board.dir().join("card-hand.md"),
            "---\ntitle: Hand\nstate: ready\ncreated: 2000-01-01\n---\n",
        )
        .unwrap();
        assert_eq!(column(&board, CardState::Ready), ["C", "Hand"]);
        board.move_to(&c.id, CardState::Ready, Some(1)).unwrap();
        assert_eq!(column(&board, CardState::Ready), ["Hand", "C"]);
        assert!(board
            .list()
            .unwrap()
            .iter()
            .filter(|c| c.state == CardState::Ready)
            .all(|c| c.order.is_some()));
    }

    #[test]
    fn depends_on_round_trips() {
        let text = "---\nid: card-3\ntitle: Last\nstate: ready\ncreated: x\nsessions: []\ndepends_on: [card-1, card-2]\n---\n";
        let cf = parse(text).unwrap();
        assert_eq!(
            cf.card.depends_on,
            [CardId::new("card-1"), CardId::new("card-2")]
        );
        assert!(cf.extra.is_empty());
        let out = render(&cf);
        assert!(out.contains("depends_on: [card-1, card-2]\n"), "{out}");
        assert_eq!(out.matches("depends_on").count(), 1);
        assert_eq!(parse(&out).unwrap().card.depends_on, cf.card.depends_on);
        // A bare list is read too; an empty one is not written.
        let cf =
            parse("---\nid: card-4\ntitle: x\nstate: ready\ncreated: x\ndepends_on: card-1\n---\n")
                .unwrap();
        assert_eq!(cf.card.depends_on, [CardId::new("card-1")]);
        let mut cf = cf;
        cf.card.depends_on.clear();
        assert!(!render(&cf).contains("depends_on"));
    }

    fn card(id: &str, state: CardState, deps: &[&str]) -> Card {
        let mut c = parse(&format!(
            "---\nid: {id}\ntitle: {id}\nstate: {}\ncreated: x\n---\n",
            state.as_str()
        ))
        .unwrap()
        .card;
        c.depends_on = deps.iter().map(|d| CardId::new(*d)).collect();
        c
    }

    #[test]
    fn depends_on_rejects_self_unknown_and_cycles() {
        let cards = vec![
            card("a", CardState::Ready, &[]),
            card("b", CardState::Ready, &["a"]),
            card("c", CardState::Ready, &["b", "gone"]),
        ];
        let id = |s: &str| CardId::new(s);
        let err = |r: CoreResult<Vec<CardId>>| r.unwrap_err().to_string();
        assert!(err(check_depends_on(&cards, Some(&id("a")), &[id("a")])).contains("itself"));
        assert!(err(check_depends_on(&cards, Some(&id("a")), &[id("zz")])).contains("no card zz"));
        let e = err(check_depends_on(&cards, Some(&id("a")), &[id("c")]));
        assert!(e.contains("cycle (a -> c -> b -> a)"), "{e}");
        assert!(err(check_depends_on(&cards, Some(&id("a")), &[id("b")])).contains("cycle"));
        // Fine: duplicates collapse, a new card cannot close a cycle.
        assert_eq!(
            check_depends_on(&cards, Some(&id("c")), &[id("a"), id("a")]).unwrap(),
            [id("a")]
        );
        assert_eq!(
            check_depends_on(&cards, None, &[id("c")]).unwrap(),
            [id("c")]
        );
        // A cycle already on disk (hand edit) does not hang the check.
        let looped = vec![
            card("x", CardState::Ready, &["y"]),
            card("y", CardState::Ready, &["x"]),
        ];
        assert!(check_depends_on(&looped, None, &[id("x")]).is_ok());
    }

    #[test]
    fn derived_relations() {
        let cards = vec![
            card("a", CardState::Done, &[]),
            card("b", CardState::InProgress, &[]),
            card("c", CardState::Ready, &["a", "b", "gone"]),
            card("d", CardState::Ready, &["a"]),
            card("e", CardState::Done, &["a"]),
        ];
        let ids = |v: Vec<&Card>| v.into_iter().map(|c| c.id.to_string()).collect::<Vec<_>>();
        assert_eq!(ids(blocked_by(&cards, &cards[2])), ["b"]);
        assert!(blocked_by(&cards, &cards[3]).is_empty());
        assert_eq!(ids(blocks(&cards, &CardId::new("a"))), ["c", "d"]);
        assert_eq!(ids(unblocked_by(&cards, &CardId::new("a"))), ["d"]);
    }

    #[test]
    fn deleting_a_card_drops_it_from_dependents() {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::new(dir.path());
        let a = board
            .create("A", "", "", Some(CardState::Ready), Author::User)
            .unwrap();
        let b = board
            .create("B", "", "", Some(CardState::Ready), Author::User)
            .unwrap();
        let deps = board
            .check_depends_on(Some(&b.id), &[a.id.clone()])
            .unwrap();
        board.update(&b.id, |c| c.depends_on = deps).unwrap();
        assert_eq!(board.get(&b.id).unwrap().depends_on, [a.id.clone()]);
        board.delete(&a.id).unwrap();
        let changed = board.drop_dependency(&a.id).unwrap();
        assert_eq!(changed.len(), 1);
        assert!(board.get(&b.id).unwrap().depends_on.is_empty());
    }

    #[test]
    fn parent_model_and_effort_round_trip() {
        let text = "---\nid: card-2\ntitle: Step\nstate: ready\ncreated: x\nparent: card-1\nmodel: \"sonnet\"\neffort: high\n---\n";
        let cf = parse(text).unwrap();
        assert_eq!(cf.card.parent, Some(CardId::new("card-1")));
        assert_eq!(cf.card.model.as_deref(), Some("sonnet"));
        assert_eq!(cf.card.effort, Some(Effort::High));
        assert!(cf.extra.is_empty());
        let out = render(&cf);
        assert!(out.contains("parent: card-1\n"), "{out}");
        assert!(out.contains("model: \"sonnet\"\n"), "{out}");
        assert!(out.contains("effort: high\n"), "{out}");
        assert_eq!(parse(&out).unwrap().card, cf.card);
        // Unset: nothing written. An effort we cannot read is kept as it was.
        let cf = parse("---\nid: card-3\ntitle: x\nstate: ready\ncreated: x\neffort: Huge\n---\n")
            .unwrap();
        assert_eq!(cf.card.effort, None);
        assert_eq!(cf.extra, [("effort".to_string(), "Huge".to_string())]);
        let out = render(&cf);
        assert!(!out.contains("parent") && !out.contains("model"), "{out}");
        assert!(out.contains("effort: Huge\n"), "{out}");
    }

    #[test]
    fn parent_rejects_self_unknown_and_cycles() {
        let child = |id: &str, parent: Option<&str>| {
            let mut c = card(id, CardState::Ready, &[]);
            c.parent = parent.map(CardId::new);
            c
        };
        let cards = vec![
            child("a", None),
            child("b", Some("a")),
            child("c", Some("b")),
        ];
        let id = |s: &str| CardId::new(s);
        let err = |r: CoreResult<()>| r.unwrap_err().to_string();
        assert!(err(check_parent(&cards, Some(&id("a")), &id("a"))).contains("its own parent"));
        assert!(err(check_parent(&cards, Some(&id("a")), &id("zz"))).contains("no card zz"));
        let e = err(check_parent(&cards, Some(&id("a")), &id("c")));
        assert!(e.contains("cycle (a -> c -> b -> a)"), "{e}");
        assert!(err(check_parent(&cards, Some(&id("a")), &id("b"))).contains("cycle"));
        // Fine: a sibling, a new card, moving up a level.
        assert!(check_parent(&cards, Some(&id("c")), &id("a")).is_ok());
        assert!(check_parent(&cards, None, &id("c")).is_ok());
        // A loop already on disk (hand edit) does not hang the check.
        let looped = vec![child("x", Some("y")), child("y", Some("x")), child("z", None)];
        assert!(check_parent(&looped, Some(&id("z")), &id("x")).is_ok());
    }

    #[test]
    fn plan_order_puts_dependencies_first() {
        let cards = vec![
            card("p", CardState::Ready, &[]),
            card("c", CardState::Ready, &["b", "outside"]),
            card("a", CardState::Ready, &[]),
            card("b", CardState::Ready, &["a"]),
        ];
        let mut cards = cards;
        for c in cards.iter_mut().skip(1) {
            c.parent = Some(CardId::new("p"));
        }
        let kids = children(&cards, &CardId::new("p"));
        let ids = |v: Vec<&Card>| v.into_iter().map(|c| c.id.to_string()).collect::<Vec<_>>();
        assert_eq!(ids(kids.clone()), ["c", "a", "b"]);
        assert_eq!(ids(plan_order(&kids)), ["a", "b", "c"]);
        // A hand-written cycle keeps the given order for what is left.
        let mut looped = vec![card("x", CardState::Ready, &["y"]), card("y", CardState::Ready, &["x"])];
        for c in &mut looped {
            c.parent = Some(CardId::new("p"));
        }
        let kids = children(&looped, &CardId::new("p"));
        assert_eq!(ids(plan_order(&kids)), ["x", "y"]);
    }

    #[test]
    fn deleting_a_parent_frees_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::new(dir.path());
        let p = board
            .create("Plan", "", "", Some(CardState::Ready), Author::User)
            .unwrap();
        let s = board
            .create("Step", "", "", Some(CardState::Ready), Author::Agent)
            .unwrap();
        board.check_parent(Some(&s.id), &p.id).unwrap();
        board.update(&s.id, |c| c.parent = Some(p.id.clone())).unwrap();
        assert_eq!(board.get(&s.id).unwrap().parent, Some(p.id.clone()));
        board.delete(&p.id).unwrap();
        let changed = board.drop_dependency(&p.id).unwrap();
        assert_eq!(changed.len(), 1);
        assert_eq!(board.get(&s.id).unwrap().parent, None);
    }
}
