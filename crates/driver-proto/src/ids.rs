//! Opaque string identifiers. On the wire every id is a plain JSON string.

use serde::{Deserialize, Serialize};

macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub fn new(s: impl Into<String>) -> Self {
                $name(s.into())
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<String> for $name {
            fn from(s: String) -> Self {
                $name(s)
            }
        }

        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                $name(s.to_string())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}

id_type!(
    /// A project (one git checkout). Stable for a given checkout path on this machine,
    /// e.g. `p-3f9a1b2c4d5e`.
    ProjectId
);
id_type!(
    /// A board card, e.g. `card-3f9a1b2c`. Also the file stem in `.driver/board/`.
    CardId
);
id_type!(
    /// A session. A UUID; for Claude Code it doubles as the backend session id.
    SessionId
);
id_type!(
    /// A changeset in the review queue, e.g. `cs-3f9a1b2c`.
    ChangesetId
);
id_type!(
    /// A pending or decided permission request.
    PermissionRequestId
);
id_type!(
    /// A pending or answered question the agent asked the user (`AskUserQuestion`,
    /// plan approval), e.g. `q-3f9a1b2c`.
    QuestionRequestId
);
id_type!(
    /// An inbox item.
    InboxItemId
);
id_type!(
    /// A backend adapter, e.g. `claude-code`. See `backend.list`.
    BackendId
);

impl BackendId {
    /// The Claude Code adapter.
    pub fn claude_code() -> Self {
        BackendId("claude-code".into())
    }
}
