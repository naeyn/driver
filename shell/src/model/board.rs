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
}
