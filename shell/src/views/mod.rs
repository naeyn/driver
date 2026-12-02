//! One module per view. Views read the `Store` and call the core through it; pure logic lives in
//! `crate::model`.

pub mod agreement;
pub mod attachments;
pub mod audit_start;
pub mod board;
pub mod card_editor;
pub mod code_viewer;
pub mod common;
pub mod connections;
pub mod import;
pub mod inbox;
pub mod instructions;
pub mod manager;
pub mod palette;
pub mod plan;
pub mod plugins;
pub mod project;
pub mod proposal;
pub mod question;
pub mod quick;
pub mod review;
pub mod review_queue;
pub mod run_options;
pub mod run_picker;
pub mod session;
pub mod sessions;
pub mod sidebar;
pub mod skills;
pub mod start_session;
pub mod trails;
pub mod usage;
pub mod skill_picker;
