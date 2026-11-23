//! Board layout and keyboard navigation/moving. Pure.

use crate::core::{Card, CardId, Column};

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
}
