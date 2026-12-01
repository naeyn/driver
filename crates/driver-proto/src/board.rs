//! Board cards (spec "Task (card)"). Stored as `.driver/board/<id>.md`.

use serde::{Deserialize, Serialize};

use crate::ids::{CardId, SessionId};
use crate::session::Effort;
use crate::Timestamp;

/// Columns of the board.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardState {
    Backlog,
    Ready,
    /// Set by the core when a session starts on the card, and when review comments
    /// send it back to its session.
    InProgress,
    /// Set by the core when the card's changeset enters the review queue.
    Review,
    /// Set only by a merge of the card's changeset or by the user (`card.move`).
    Done,
}

impl CardState {
    pub const ALL: [CardState; 5] = [
        CardState::Backlog,
        CardState::Ready,
        CardState::InProgress,
        CardState::Review,
        CardState::Done,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            CardState::Backlog => "backlog",
            CardState::Ready => "ready",
            CardState::InProgress => "in_progress",
            CardState::Review => "review",
            CardState::Done => "done",
        }
    }
}

/// Who created a card.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Author {
    #[default]
    User,
    Agent,
}

/// A card. `description` and `acceptance` come from the Markdown body: everything
/// before a `## Acceptance` heading is the description, everything after it the
/// acceptance notes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Card {
    pub id: CardId,
    pub title: String,
    pub state: CardState,
    pub created: Timestamp,
    #[serde(default)]
    pub updated: Option<Timestamp>,
    pub author: Author,
    /// Sessions started on this card, oldest first.
    #[serde(default)]
    pub sessions: Vec<SessionId>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub acceptance: String,
    /// Path of the card file relative to the checkout root.
    #[serde(default)]
    pub file: String,
    /// Position within its column, lower first (header key `order`). Cards without
    /// one (hand-written files) come after the ordered ones, by creation time.
    /// `card.list` returns cards in board order; group by `state` keeping it.
    #[serde(default)]
    pub order: Option<i64>,
    /// The earlier card this one follows up (a fix, or the rest of its work), set by
    /// `board.create { follows }` (header key `follows`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follows: Option<CardId>,
    /// Cards that must be done before this one (header key `depends_on`). Only this
    /// side is stored: who a card blocks, and which of its dependencies are not done
    /// yet, are derived from the whole board. Ids of deleted cards are dropped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<CardId>,
    /// The card this one is part of (header key `parent`): its plan is the set of cards
    /// naming it. Never a cycle; cleared on the children when the parent is deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<CardId>,
    /// Model for sessions started on this card without their own (header key `model`);
    /// before the project's `default_model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Reasoning effort for sessions started on this card without their own (header key
    /// `effort`); before the project's `default_effort`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
}
