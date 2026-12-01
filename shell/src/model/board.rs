//! Board layout and keyboard navigation/moving. Pure.

use crate::core::{Card, CardId, Column, Session};

/// Card ids per column, ordered by rank.
pub fn columns(cards: &[Card]) -> Vec<Vec<CardId>> {
    let mut cols: Vec<Vec<&Card>> = vec![Vec::new(); Column::ALL.len()];
    for c in cards {
        cols[c.column.index()].push(c);
    }
    cols.into_iter()
        .map(|mut col| {
            col.sort_by(|a, b| a.rank.cmp(&b.rank).then_with(|| a.id.cmp(&b.id)));
            col.into_iter().map(|c| c.id.clone()).collect()
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Up,
    Down,
    Left,
    Right,
}

/// Keyboard cursor on the board: a column and a row within it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    pub column: usize,
    pub row: usize,
}

impl Cursor {
    /// Where the cursor sits for card `id`, if present.
    pub fn of(cols: &[Vec<CardId>], id: &str) -> Option<Cursor> {
        cols.iter().enumerate().find_map(|(ci, col)| col.iter().position(|c| c == id).map(|row| Cursor { column: ci, row }))
    }

    pub fn card<'a>(&self, cols: &'a [Vec<CardId>]) -> Option<&'a CardId> {
        cols.get(self.column)?.get(self.row)
    }

    /// Clamps to existing cards (an empty column keeps row 0).
    pub fn clamp(self, cols: &[Vec<CardId>]) -> Cursor {
        let column = self.column.min(cols.len().saturating_sub(1));
        let len = cols.get(column).map_or(0, Vec::len);
        Cursor { column, row: self.row.min(len.saturating_sub(1)) }
    }

    pub fn step(self, cols: &[Vec<CardId>], dir: Dir) -> Cursor {
        let c = self.clamp(cols);
        let moved = match dir {
            Dir::Up => Cursor { row: c.row.saturating_sub(1), ..c },
            Dir::Down => Cursor { row: c.row + 1, ..c },
            Dir::Left => Cursor { column: c.column.saturating_sub(1), ..c },
            Dir::Right => Cursor { column: c.column + 1, ..c },
        };
        moved.clamp(cols)
    }
}

/// Target `(column, index)` for moving the card under the cursor one step in `dir`: left/right
/// to the neighbouring column at the same height, up/down within the column.
pub fn move_target(cols: &[Vec<CardId>], cursor: Cursor, dir: Dir) -> Option<(Column, usize)> {
    let c = cursor.clamp(cols);
    c.card(cols)?;
    let len = cols[c.column].len();
    match dir {
        Dir::Up if c.row > 0 => Some((Column::from_index(c.column)?, c.row - 1)),
        Dir::Down if c.row + 1 < len => Some((Column::from_index(c.column)?, c.row + 1)),
        Dir::Left if c.column > 0 => {
            let target = c.column - 1;
            Some((Column::from_index(target)?, c.row.min(cols[target].len())))
        }
        Dir::Right if c.column + 1 < cols.len() => {
            let target = c.column + 1;
            Some((Column::from_index(target)?, c.row.min(cols[target].len())))
        }
        _ => None,
    }
}

/// Index for dropping a card dragged from `from` onto position `index` of `column` (index counts
/// cards as currently displayed, including the dragged one if it is in that column).
pub fn drop_index(cols: &[Vec<CardId>], dragged: &str, column: Column, index: usize) -> usize {
    let col = &cols[column.index()];
    match col.iter().position(|c| c == dragged) {
        Some(pos) if pos < index => index - 1,
        _ => index,
    }
    .min(col.len())
}

// ---------------------------------------------------------------------------------------------
// Relations: only `depends_on` is stored; the rest is derived here.

/// The cards `card` depends on that are not done yet. Ids of deleted cards are ignored.
pub fn blocked_by<'a>(cards: &'a [Card], card: &Card) -> Vec<&'a Card> {
    card.depends_on.iter().filter_map(|d| cards.iter().find(|c| &c.id == d)).filter(|c| c.column != Column::Done).collect()
}

/// The cards not done yet that depend on `id`.
pub fn blocks<'a>(cards: &'a [Card], id: &str) -> Vec<&'a Card> {
    cards.iter().filter(|c| c.column != Column::Done && c.depends_on.iter().any(|d| d == id)).collect()
}

/// The blocked cards that wait on `ids` only: moving all of `ids` to done unblocks them.
pub fn unblocked_by<'a>(cards: &'a [Card], ids: &[CardId]) -> Vec<&'a Card> {
    cards
        .iter()
        .filter(|c| c.column != Column::Done && !ids.contains(&c.id))
        .filter(|c| {
            let open = blocked_by(cards, c);
            !open.is_empty() && open.iter().all(|b| ids.contains(&b.id))
        })
        .collect()
}

/// The notice after `ids` moved to done, when that unblocked cards.
pub fn unblocked_notice(cards: &[Card], ids: &[CardId]) -> Option<String> {
    let freed: Vec<String> = unblocked_by(cards, ids).into_iter().map(|c| format!("#{} {}", c.id, c.title)).collect();
    (!freed.is_empty()).then(|| format!("Unblocked {} {}: {}", freed.len(), if freed.len() == 1 { "card" } else { "cards" }, freed.join(", ")))
}

/// Whether `from` depends on `to`, directly or through other cards.
fn reaches(cards: &[Card], from: &str, to: &str) -> bool {
    let mut seen: Vec<&str> = Vec::new();
    let mut stack = vec![from];
    while let Some(id) = stack.pop() {
        if id == to {
            return true;
        }
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        if let Some(c) = cards.iter().find(|c| c.id == id) {
            stack.extend(c.depends_on.iter().map(String::as_str));
        }
    }
    false
}

/// Cards `id` (`None`: a new card) may depend on: not itself, not done, not chosen yet, and none
/// that already depends on it (a cycle, which the core refuses). In board order.
pub fn dependency_candidates<'a>(cards: &'a [Card], id: Option<&str>, chosen: &[CardId]) -> Vec<&'a Card> {
    let mut v: Vec<&Card> = cards
        .iter()
        .filter(|c| c.column != Column::Done && Some(c.id.as_str()) != id && !chosen.contains(&c.id))
        .filter(|c| id.is_none_or(|id| !reaches(cards, &c.id, id)))
        .collect();
    v.sort_by(|a, b| a.column.index().cmp(&b.column.index()).then(a.rank.cmp(&b.rank)).then_with(|| a.id.cmp(&b.id)));
    v
}

/// The core's checks on a new `depends_on` (the mock core uses it): no self-dependency, no
/// unknown card, no cycle.
pub fn check_depends_on(cards: &[Card], id: Option<&str>, deps: &[CardId]) -> Result<(), String> {
    for d in deps {
        if Some(d.as_str()) == id {
            return Err(format!("depends_on: {d} cannot depend on itself"));
        }
        if !cards.iter().any(|c| &c.id == d) {
            return Err(format!("depends_on: there is no card {d}"));
        }
        if let Some(id) = id {
            if reaches(cards, d, id) {
                return Err(format!("depends_on: {d} would make a cycle"));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Plans: a card's plan is the cards whose `parent` is that card.

/// The cards whose parent is `id`, in board order.
pub fn children<'a>(cards: &'a [Card], id: &str) -> Vec<&'a Card> {
    let mut v: Vec<&Card> = cards.iter().filter(|c| c.parent.as_deref() == Some(id)).collect();
    v.sort_by(|a, b| a.column.index().cmp(&b.column.index()).then(a.rank.cmp(&b.rank)).then_with(|| a.id.cmp(&b.id)));
    v
}

/// "n/m done" for a card with a plan; `None` without one.
pub fn plan_progress(cards: &[Card], id: &str) -> Option<(usize, usize)> {
    let kids = children(cards, id);
    (!kids.is_empty()).then(|| (kids.iter().filter(|c| c.column == Column::Done).count(), kids.len()))
}

/// Like the core: each child after the siblings it depends on, otherwise in the given order.
/// Dependencies outside the plan are ignored; a cycle keeps the given order for what is left.
pub fn plan_order<'a>(cards: &[&'a Card]) -> Vec<&'a Card> {
    let mut left: Vec<&Card> = cards.to_vec();
    let mut out: Vec<&Card> = Vec::with_capacity(left.len());
    while !left.is_empty() {
        let ready = left.iter().position(|c| {
            c.depends_on.iter().all(|d| !left.iter().any(|o| &o.id == d) || out.iter().any(|o| &o.id == d))
        });
        match ready {
            Some(ix) => out.push(left.remove(ix)),
            None => {
                out.append(&mut left);
            }
        }
    }
    out
}

/// The core's checks on a new `parent` (the mock core uses it): it exists, is not the card
/// itself and is not one of its descendants.
pub fn check_parent(cards: &[Card], id: Option<&str>, parent: &str) -> Result<(), String> {
    if Some(parent) == id {
        return Err(format!("parent: {parent} cannot be its own parent"));
    }
    if !cards.iter().any(|c| c.id == parent) {
        return Err(format!("parent: there is no card {parent}"));
    }
    if let Some(id) = id {
        let mut seen: Vec<&str> = Vec::new();
        let mut at = Some(parent);
        while let Some(cur) = at {
            if cur == id {
                return Err(format!("parent: {parent} would make a cycle"));
            }
            if seen.contains(&cur) {
                break;
            }
            seen.push(cur);
            at = cards.iter().find(|c| c.id == cur).and_then(|c| c.parent.as_deref());
        }
    }
    Ok(())
}

/// Cards `id` may be a step of: not itself, not one of its own steps (at any depth). In board order.
pub fn parent_candidates<'a>(cards: &'a [Card], id: Option<&str>) -> Vec<&'a Card> {
    let mut v: Vec<&Card> = cards.iter().filter(|c| check_parent(cards, id, &c.id).is_ok()).collect();
    v.sort_by(|a, b| a.column.index().cmp(&b.column.index()).then(a.rank.cmp(&b.rank)).then_with(|| a.id.cmp(&b.id)));
    v
}

/// Where each child sits in its plan graph: `(card, column, row)`. The column is the longest
/// chain of siblings the child waits on (0: waits on none); the row is its place in that column,
/// in plan order. A cycle cannot loop: only siblings placed before count.
pub fn plan_layout<'a>(kids: &[&'a Card]) -> Vec<(&'a Card, usize, usize)> {
    let mut depth: Vec<(&'a str, usize)> = Vec::new();
    let mut rows: Vec<usize> = Vec::new();
    let mut out = Vec::new();
    for c in plan_order(kids) {
        let d = c.depends_on.iter().filter_map(|d| depth.iter().find(|(id, _)| *id == d.as_str()).map(|(_, n)| n + 1)).max().unwrap_or(0);
        depth.push((c.id.as_str(), d));
        if rows.len() <= d {
            rows.resize(d + 1, 0);
        }
        out.push((c, d, rows[d]));
        rows[d] += 1;
    }
    out
}

/// What the plan graph lets you change on a step, by its state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StepEdit {
    /// In review or done: nothing.
    Locked,
    /// A session was started on it: its text and what it waits on.
    TextAndDeps,
    /// Not started: everything, and it may be deleted.
    All,
}

pub fn step_edit(card: &Card) -> StepEdit {
    match card.column {
        Column::Review | Column::Done => StepEdit::Locked,
        _ if card.session_id.is_some() => StepEdit::TextAndDeps,
        _ => StepEdit::All,
    }
}

/// The steps "Start all" starts, in plan order: not started, not in review or done, and not
/// waiting on an open card.
pub fn startable<'a>(cards: &'a [Card], parent: &str) -> Vec<&'a Card> {
    plan_order(&children(cards, parent)).into_iter().filter(|c| step_edit(c) == StepEdit::All && blocked_by(cards, c).is_empty()).collect()
}

/// The orchestrator running a card's plan: a session on the card in the plan scope that has not
/// ended. The core allows one at a time.
pub fn orchestrator<'a>(sessions: &'a [Session], card: &str) -> Option<&'a Session> {
    sessions.iter().find(|s| s.is_orchestrator() && s.card_id.as_deref() == Some(card) && !s.state.is_final())
}

/// An arrow drawn from `from` to `to` in a plan: `to` waits on `from`. Returns `to`'s new
/// `depends_on` (its others kept, also those outside the plan), or why it cannot be drawn.
pub fn link(cards: &[Card], from: &str, to: &str) -> Result<Vec<CardId>, String> {
    let target = cards.iter().find(|c| c.id == to).ok_or_else(|| format!("There is no card {to}."))?;
    if from == to {
        return Err("A step cannot wait on itself.".into());
    }
    if step_edit(target) == StepEdit::Locked {
        return Err(format!("#{to} is in {}; what it waits on is settled.", target.column.label().to_lowercase()));
    }
    if target.depends_on.iter().any(|d| d == from) {
        return Err(format!("#{to} already waits on #{from}."));
    }
    if reaches(cards, from, to) {
        return Err(format!("#{from} already waits on #{to}, so this would make a cycle."));
    }
    let mut deps = target.depends_on.clone();
    deps.push(from.to_string());
    Ok(deps)
}

/// The board with steps folded into their parent: a card whose parent is on the board is left out.
pub fn fold(cols: &[Vec<CardId>], cards: &[Card]) -> Vec<Vec<CardId>> {
    let folded = |id: &CardId| {
        cards.iter().find(|c| &c.id == id).and_then(|c| c.parent.as_ref()).is_some_and(|p| cards.iter().any(|c| &c.id == p))
    };
    cols.iter().map(|col| col.iter().filter(|id| !folded(id)).cloned().collect()).collect()
}

/// A move target counted on the folded board (`index` within `column`, without `moved`) as the
/// index the core takes: within the full column, without `moved`. The card lands before the
/// visible card it was put before, or at the end.
pub fn unfold_index(full: &[Vec<CardId>], folded: &[Vec<CardId>], moved: &str, column: Column, index: usize) -> usize {
    let all: Vec<&CardId> = full[column.index()].iter().filter(|c| *c != moved).collect();
    let shown: Vec<&CardId> = folded[column.index()].iter().filter(|c| *c != moved).collect();
    shown.get(index).and_then(|before| all.iter().position(|c| c == before)).unwrap_or(all.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fixtures;

    fn cols() -> Vec<Vec<CardId>> {
        columns(&fixtures::cards())
    }

    #[test]
    fn groups_by_column_in_rank_order() {
        let c = cols();
        assert_eq!(c.len(), 5);
        assert_eq!(c[Column::InProgress.index()], vec!["c-101", "c-102", "c-103"]);
        assert_eq!(c[Column::Done.index()], vec!["c-113", "c-114"]);
    }

    #[test]
    fn navigation_clamps() {
        let c = cols();
        let cur = Cursor { column: 2, row: 2 };
        assert_eq!(cur.step(&c, Dir::Down), Cursor { column: 2, row: 2 });
        assert_eq!(cur.step(&c, Dir::Right), Cursor { column: 3, row: 2 });
        assert_eq!(cur.step(&c, Dir::Right).step(&c, Dir::Right), Cursor { column: 4, row: 1 });
        assert_eq!(Cursor { column: 0, row: 0 }.step(&c, Dir::Left), Cursor { column: 0, row: 0 });
        assert_eq!(Cursor::of(&c, "c-108"), Some(Cursor { column: 1, row: 1 }));
    }

    #[test]
    fn move_targets() {
        let c = cols();
        let cur = Cursor { column: 1, row: 2 };
        assert_eq!(move_target(&c, cur, Dir::Up), Some((Column::Ready, 1)));
        assert_eq!(move_target(&c, cur, Dir::Down), None);
        assert_eq!(move_target(&c, cur, Dir::Left), Some((Column::Backlog, 2)));
        assert_eq!(move_target(&c, cur, Dir::Right), Some((Column::InProgress, 2)));
        assert_eq!(move_target(&c, Cursor { column: 4, row: 0 }, Dir::Right), None);
        let empty: Vec<Vec<CardId>> = vec![vec![]; 5];
        assert_eq!(move_target(&empty, Cursor::default(), Dir::Right), None);
    }

    #[test]
    fn drop_index_accounts_for_self() {
        let c = cols();
        // Dragging c-101 (row 0) below c-102 (drop before row 2) lands at index 1.
        assert_eq!(drop_index(&c, "c-101", Column::InProgress, 2), 1);
        assert_eq!(drop_index(&c, "c-103", Column::InProgress, 0), 0);
        assert_eq!(drop_index(&c, "c-110", Column::InProgress, 9), 3);
    }

    fn ids(v: Vec<&Card>) -> Vec<&str> {
        v.into_iter().map(|c| c.id.as_str()).collect()
    }

    #[test]
    fn relations_are_derived_from_depends_on() {
        let cards = fixtures::cards();
        let card = |id: &str| cards.iter().find(|c| c.id == id).unwrap();
        // c-109 waits on c-107 (ready) and c-113 (done: satisfied).
        assert_eq!(ids(blocked_by(&cards, card("c-109"))), ["c-107"]);
        assert_eq!(ids(blocks(&cards, "c-107")), ["c-109", "c-112"]);
        assert!(blocks(&cards, "c-109").is_empty());
        // c-112 also waits on c-110, so finishing c-107 frees only c-109.
        assert_eq!(ids(unblocked_by(&cards, &["c-107".into()])), ["c-109"]);
        assert_eq!(ids(unblocked_by(&cards, &["c-110".into()])), Vec::<&str>::new());
        assert_eq!(ids(unblocked_by(&cards, &["c-107".into(), "c-110".into()])), ["c-109", "c-112"]);
        assert_eq!(unblocked_notice(&cards, &["c-107".into()]).unwrap(), format!("Unblocked 1 card: #c-109 {}", card("c-109").title));
        assert_eq!(unblocked_notice(&cards, &["c-110".into()]), None);
        // A deleted dependency counts as satisfied.
        let mut gone = cards.clone();
        gone.retain(|c| c.id != "c-107");
        assert_eq!(ids(blocked_by(&gone, card("c-109"))), Vec::<&str>::new());
    }

    #[test]
    fn candidates_and_checks_refuse_cycles() {
        let cards = fixtures::cards();
        let cand = ids(dependency_candidates(&cards, Some("c-107"), &[]));
        // c-109 and c-112 depend on c-107: choosing them would close a cycle.
        assert!(!cand.contains(&"c-109") && !cand.contains(&"c-112") && !cand.contains(&"c-107"), "{cand:?}");
        assert!(!cand.contains(&"c-113"), "done cards block nothing");
        assert!(cand.contains(&"c-110"));
        assert!(!ids(dependency_candidates(&cards, None, &["c-110".into()])).contains(&"c-110"));
        assert!(check_depends_on(&cards, Some("c-107"), &["c-110".into()]).is_ok());
        assert!(check_depends_on(&cards, Some("c-107"), &["c-107".into()]).unwrap_err().contains("itself"));
        assert!(check_depends_on(&cards, Some("c-107"), &["c-109".into()]).unwrap_err().contains("cycle"));
        assert!(check_depends_on(&cards, None, &["c-999".into()]).unwrap_err().contains("no card"));
    }

    // The fixture plan: c-111's steps are c-107, c-109, c-110, c-112 and c-113 (done); c-109
    // waits on c-107 (and c-113), c-112 on c-107 and c-110.

    #[test]
    fn plans_list_order_and_lay_out_steps() {
        let cards = fixtures::cards();
        assert_eq!(ids(children(&cards, "c-111")), ["c-110", "c-112", "c-107", "c-109", "c-113"]);
        assert_eq!(plan_progress(&cards, "c-111"), Some((1, 5)));
        assert_eq!(plan_progress(&cards, "c-107"), None);
        let kids = children(&cards, "c-111");
        assert_eq!(ids(plan_order(&kids)), ["c-110", "c-107", "c-112", "c-113", "c-109"]);
        let layout: Vec<(&str, usize, usize)> = plan_layout(&kids).into_iter().map(|(c, col, row)| (c.id.as_str(), col, row)).collect();
        assert_eq!(layout, [("c-110", 0, 0), ("c-107", 0, 1), ("c-112", 1, 0), ("c-113", 0, 2), ("c-109", 1, 1)]);
        // A longer chain pushes a step further right: c-110 now waits on c-112.
        let mut chain = cards.clone();
        chain.iter_mut().find(|c| c.id == "c-110").unwrap().depends_on = vec!["c-107".into()];
        chain.iter_mut().find(|c| c.id == "c-112").unwrap().depends_on = vec!["c-110".into()];
        let kids = children(&chain, "c-111");
        let cols: Vec<(&str, usize)> = plan_layout(&kids).into_iter().map(|(c, col, _)| (c.id.as_str(), col)).collect();
        assert!(cols.contains(&("c-107", 0)) && cols.contains(&("c-110", 1)) && cols.contains(&("c-112", 2)), "{cols:?}");
        // A cycle (stored before the core refused such edits) still lays out every step once.
        let mut cyc = cards.clone();
        cyc.iter_mut().find(|c| c.id == "c-107").unwrap().depends_on = vec!["c-109".into()];
        let kids = children(&cyc, "c-111");
        let mut laid: Vec<&str> = plan_layout(&kids).into_iter().map(|(c, ..)| c.id.as_str()).collect();
        laid.sort();
        assert_eq!(laid, ["c-107", "c-109", "c-110", "c-112", "c-113"]);
    }

    #[test]
    fn step_edits_follow_state_and_start_all_skips_waiting_steps() {
        let cards = fixtures::cards();
        let card = |id: &str| cards.iter().find(|c| c.id == id).unwrap();
        assert_eq!(step_edit(card("c-107")), StepEdit::All);
        assert_eq!(step_edit(card("c-108")), StepEdit::TextAndDeps, "a session was started");
        assert_eq!(step_edit(card("c-104")), StepEdit::Locked, "in review");
        assert_eq!(step_edit(card("c-113")), StepEdit::Locked, "done");
        // c-109 and c-112 wait on open steps; c-113 is done.
        assert_eq!(ids(startable(&cards, "c-111")), ["c-110", "c-107"]);
        assert!(startable(&cards, "c-107").is_empty());
    }

    #[test]
    fn a_plans_orchestrator_is_its_open_plan_scope_session() {
        use crate::core::{SessionState, ToolScope};
        let mut sessions = fixtures::sessions();
        sessions[0].card_id = Some("c-111".into());
        assert!(orchestrator(&sessions, "c-111").is_none(), "a work session on the card is not one");
        sessions[0].tool_scope = ToolScope::Plan;
        assert_eq!(orchestrator(&sessions, "c-111").map(|s| s.id.as_str()), Some(sessions[0].id.as_str()));
        assert!(orchestrator(&sessions, "c-107").is_none(), "another card's");
        sessions[0].state = SessionState::Finished;
        assert!(orchestrator(&sessions, "c-111").is_none(), "ended");
    }

    #[test]
    fn drawn_arrows_add_a_dependency_or_say_why_not() {
        let cards = fixtures::cards();
        // Kept: c-113 (done) and c-107; added: c-110.
        assert_eq!(link(&cards, "c-110", "c-109").unwrap(), ["c-107", "c-113", "c-110"]);
        assert!(link(&cards, "c-109", "c-107").unwrap_err().contains("cycle"));
        assert!(link(&cards, "c-107", "c-109").unwrap_err().contains("already waits"));
        assert!(link(&cards, "c-107", "c-113").unwrap_err().contains("done"));
        assert!(link(&cards, "c-107", "c-107").unwrap_err().contains("itself"));
        assert!(link(&cards, "c-107", "c-999").unwrap_err().contains("no card"));
    }

    #[test]
    fn parents_refuse_cycles() {
        let cards = fixtures::cards();
        assert!(check_parent(&cards, Some("c-110"), "c-111").is_ok());
        assert!(check_parent(&cards, Some("c-111"), "c-107").unwrap_err().contains("cycle"));
        assert!(check_parent(&cards, Some("c-107"), "c-107").unwrap_err().contains("own parent"));
        assert!(check_parent(&cards, None, "c-999").unwrap_err().contains("no card"));
        let cand = ids(parent_candidates(&cards, Some("c-111")));
        assert!(!cand.contains(&"c-111") && !cand.contains(&"c-107") && cand.contains(&"c-101"), "{cand:?}");
    }

    #[test]
    fn folded_board_hides_steps_and_moves_land_right() {
        let cards = fixtures::cards();
        let full = cols();
        let folded = fold(&full, &cards);
        assert_eq!(folded[Column::Backlog.index()], ["c-111"]);
        assert_eq!(folded[Column::Ready.index()], ["c-108"]);
        assert_eq!(folded[Column::Done.index()], ["c-114"]);
        assert_eq!(folded[Column::InProgress.index()], full[Column::InProgress.index()]);
        // Ready is c-107, c-108, c-109 in full; only c-108 shows.
        assert_eq!(unfold_index(&full, &folded, "c-102", Column::Ready, 0), 1, "before c-108");
        assert_eq!(unfold_index(&full, &folded, "c-102", Column::Ready, 1), 3, "at the end");
        assert_eq!(unfold_index(&full, &folded, "c-108", Column::Ready, 0), 2, "c-108 itself is not counted");
        // A step whose parent was deleted shows again.
        let mut orphan = cards.clone();
        orphan.retain(|c| c.id != "c-111");
        assert!(fold(&columns(&orphan), &orphan)[Column::Ready.index()].contains(&"c-107".to_string()));
    }
}
