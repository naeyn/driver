//! Agentic Driver audit loop (M4) as a library: pure, synchronous logic the core
//! calls. Nothing here starts processes except [`checks`] runs, and nothing writes
//! outside the paths it is given.
//!
//! * [`signals`]: facts from the event log without a model call (corrections,
//!   repetition, unused weight, dead references, friction), each with evidence.
//! * [`hints`]: inbox hints (correction on a covered path, dead reference, session
//!   count), de-duplicated, and the audit state that keeps rejected proposals from
//!   coming back without new evidence.
//! * [`proposals`]: validation, cost, storage, decisions and `apply`; removal
//!   proposals computed without a model.
//! * [`checks`], [`guidelines`], [`skills`]: discovery, running, rendering, the
//!   skills view, library and placement.
//! * [`audit_run`]: the audit session's brief, paged event-log excerpts, the token
//!   gate, the reference-repository brief and citation validation.
//! * [`manual`]: the manual guide template.
//! * [`history`], [`init`]: the read-only Claude Code transcript importer and init
//!   mode (digests, aggregates, brief, output validation, the run-once marker).
//! * [`redact`]: the secret redaction pass applied to everything that leaves the
//!   importer and the excerpt pages.

use std::path::{Path, PathBuf};

pub mod audit_run;
pub mod checks;
pub mod commands;
pub mod deadref;
pub mod fsutil;
pub mod guidelines;
pub mod hints;
pub mod history;
pub mod init;
pub mod input;
pub mod instructions;
pub mod manual;
pub mod proposals;
pub mod redact;
pub mod signals;
pub mod similarity;
pub mod skills;
pub mod text;

/// `<appdata>/projects/<project_id>` (the core's project data folder). The id is
/// validated as a single path component.
pub fn project_dir(appdata: &Path, project_id: &str) -> Result<PathBuf, String> {
    fsutil::validate_component(project_id)?;
    Ok(appdata.join("projects").join(project_id))
}

/// `<appdata>/projects/<project_id>/proposals` (one JSON file per proposal).
pub fn proposals_dir(appdata: &Path, project_id: &str) -> Result<PathBuf, String> {
    Ok(project_dir(appdata, project_id)?.join("proposals"))
}

/// `<appdata>/projects/<project_id>/audit-state.json` ([`hints::AuditState`]).
pub fn audit_state_path(appdata: &Path, project_id: &str) -> Result<PathBuf, String> {
    Ok(project_dir(appdata, project_id)?.join("audit-state.json"))
}

/// `<appdata>/projects/<project_id>/init-state.json` ([`init::InitMarker`]).
pub fn init_marker_path(appdata: &Path, project_id: &str) -> Result<PathBuf, String> {
    Ok(project_dir(appdata, project_id)?.join("init-state.json"))
}

/// The current time as RFC 3339 UTC with milliseconds (`2026-11-17T10:00:00.000Z`).
pub fn now_timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout() {
        let app = Path::new("C:/app");
        assert_eq!(
            audit_state_path(app, "p1").unwrap(),
            app.join("projects").join("p1").join("audit-state.json")
        );
        assert!(project_dir(app, "..").is_err());
        assert!(project_dir(app, "a/b").is_err());
        let t = now_timestamp();
        assert!(t.ends_with('Z') && t.len() == 24, "{t}");
    }
}
