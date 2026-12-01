//! The review flow: an implementer's turn end puts its branch in the queue (or
//! updates its changeset); comments go back to the same session; approve merges and
//! cleans up; discard keeps the work under a hidden ref for 7 days; after a merge the
//! rest of the queue is re-tested.
//!
//! Every git-changing step holds the project's `op_lock`, so a turn end, a merge and
//! a re-test never interleave.

use std::sync::Arc;

use driver_proto::methods::{
    ReviewApproveParams, ReviewCommentParams, ReviewDiscardParams, ReviewEditLinesParams,
    ReviewEditParams, ReviewRequestUpdateParams, ReviewResolveConflictsParams,
};
use driver_proto::notifications::ChangesetUpdated;
use driver_proto::{
    CardId, CardState, Changeset, ChangesetId, ChangesetState, Diff, EventData, InboxAction, InboxKind,
    Mergeability, MessageOrigin, QueueEntry, Review, ReviewComment, ReviewOutcome, Session,
    SessionState, WorkspaceKind,
};

use crate::app::{App, ProjectCtx, RETENTION};
use crate::error::{CoreError, CoreResult};
use crate::inbox;
use crate::review::blocking;
use crate::sessions::{self, SessionEntry};
use crate::store::kind;
use crate::util;

// ---------------------------------------------------------------------- storage

pub fn all(p: &ProjectCtx) -> Vec<Changeset> {
    let mut v: Vec<Changeset> = p.store.all(kind::CHANGESET).unwrap_or_default();
    v.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
    v
}

pub fn get(p: &ProjectCtx, id: &ChangesetId) -> CoreResult<Changeset> {
    p.store
        .get::<Changeset>(kind::CHANGESET, id.as_str())?
        .ok_or_else(|| CoreError::not_found(format!("changeset {id}")))
}

/// Find a changeset in any open project.
pub fn find(app: &App, id: &ChangesetId) -> CoreResult<(Arc<ProjectCtx>, Changeset)> {
    for p in app.open_projects() {
        if let Ok(Some(cs)) = p.store.get::<Changeset>(kind::CHANGESET, id.as_str()) {
            return Ok((p, cs));
        }
    }
    Err(CoreError::not_found(format!("changeset {id}")))
}

/// Persist, log and publish.
pub(crate) fn save(app: &App, p: &ProjectCtx, cs: &mut Changeset) -> CoreResult<()> {
    cs.updated = util::now();
    p.store.put(kind::CHANGESET, cs.id.as_str(), cs)?;
    app.record(
        p,
        cs.session_id.as_ref(),
        EventData::ChangesetUpdated {
            changeset_id: cs.id.clone(),
            state: cs.state,
            revision: cs.revision,
            head_commit: cs.head_commit.clone(),
            stats: cs.stats,
            needs_update: cs.needs_update,
        },
    );
    app.bus
        .publish::<ChangesetUpdated>(Some(&p.id), cs.session_id.as_ref(), cs);
    Ok(())
}

fn record_review(app: &App, p: &ProjectCtx, cs: &mut Changeset, review: Review) {
    app.record(
        p,
        cs.session_id.as_ref(),
        EventData::ReviewRecorded {
            changeset_id: cs.id.clone(),
            review: review.clone(),
        },
    );
    cs.reviews.push(review);
}

/// Session id behind a changeset's branch (`driver/<sid>`).
fn cs_sid(cs: &Changeset) -> String {
    match &cs.session_id {
        Some(s) => s.to_string(),
        None => cs
            .branch
            .strip_prefix("driver/")
            .unwrap_or(&cs.branch)
            .to_string(),
    }
}

/// Title of the card, else `fallback`.
fn card_title(p: &ProjectCtx, card: Option<&CardId>, fallback: &str) -> String {
    card.and_then(|c| p.board.get(c).ok())
        .map(|c| c.title)
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

/// Commit message for an agent's captured work:
/// `<card title> (agent work, session <first 8 chars of the id>)`.
pub fn agent_work_message(p: &ProjectCtx, card: Option<&CardId>, fallback: &str, sid: &str) -> String {
    let title = util::one_line(&card_title(p, card, fallback), 72);
    let short: String = sid.chars().take(8).collect();
    format!("{title} (agent work, session {short})")
}

/// Default merge (squash) commit message: the card title, a blank line and the first
/// paragraph of the card description (at most ~600 characters).
pub fn default_merge_message(p: &ProjectCtx, cs: &Changeset) -> String {
    let card = cs.card_id.as_ref().and_then(|c| p.board.get(c).ok());
    let title = card
        .as_ref()
        .map(|c| c.title.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| cs.title.trim().to_string());
    let summary = card
        .map(|c| description_summary(&c.description, 600))
        .unwrap_or_default();
    if summary.is_empty() {
        title
    } else {
        format!("{title}\n\n{summary}")
    }
}

/// First paragraph of a markdown description, joined to one line per paragraph line,
/// cut at `max` characters.
fn description_summary(desc: &str, max: usize) -> String {
    let para: Vec<&str> = desc
        .lines()
        .map(str::trim_end)
        .skip_while(|l| l.trim().is_empty())
        .take_while(|l| !l.trim().is_empty())
        .collect();
    let text = para.join("\n");
    if text.chars().count() <= max {
        text
    } else {
        let cut: String = text.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    }
}

/// How uncommitted work in a changeset's worktree is committed before git work on
/// its branch: as the agent's work, or (while the user has taken the session over)
/// as the user's edits.
struct Capture {
    message: String,
    as_user: bool,
}

impl Capture {
    fn of(p: &ProjectCtx, cs: &Changeset, session: &Option<Arc<SessionEntry>>) -> Capture {
        let taken_over = session
            .as_ref()
            .is_some_and(|s| s.snapshot().state == SessionState::TakenOver);
        if taken_over {
            Capture {
                message: sessions::USER_EDITS_MESSAGE.to_string(),
                as_user: true,
            }
        } else {
            Capture {
                message: agent_work_message(p, cs.card_id.as_ref(), &cs.title, &cs_sid(cs)),
                as_user: false,
            }
        }
    }

    /// Runs on a blocking thread.
    fn run(&self, git: &crate::review::Git, sid: &str) -> CoreResult<bool> {
        if !git.has_session_worktree(sid)? {
            return Ok(false);
        }
        if self.as_user {
            git.capture_as_user(sid, &self.message)
        } else {
            git.capture_with(sid, &self.message)
        }
    }
}

fn session_of(app: &App, cs: &Changeset) -> Option<Arc<SessionEntry>> {
    cs.session_id.as_ref().and_then(|s| app.session(s).ok())
}

/// Move the changeset's card and the cards its session also worked on.
fn move_cs_cards(app: &App, p: &ProjectCtx, cs: &Changeset, to: CardState, reason: &str) {
    let s = session_of(app, cs);
    sessions::move_work_cards(app, p, cs.card_id.as_ref(), s.as_deref(), to, reason);
}

fn open_or_fail(cs: &Changeset) -> CoreResult<()> {
    if cs.state.is_final() {
        return Err(CoreError::invalid_state(format!(
            "changeset {} is {}",
            cs.id,
            cs.state.as_str()
        )));
    }
    Ok(())
}

fn not_busy(s: &Option<Arc<SessionEntry>>) -> CoreResult<()> {
    if let Some(s) = s {
        let st = s.snapshot().state;
        if st.is_busy() {
            return Err(CoreError::invalid_state(format!(
                "session {} is still working ({}); wait for its turn to end or interrupt it",
                s.id,
                st.as_str()
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------- queueing

/// An implementer's turn ended (or it was stopped): capture its work and create or
/// update its changeset. Returns the changeset, `None` when there is no work.
/// `final_text` is the turn's last message (`None` when the session was stopped or
/// recovered): it decides [`Changeset::untested`].
pub async fn on_turn_end(
    app: &Arc<App>,
    s: &Arc<SessionEntry>,
    final_text: Option<&str>,
) -> CoreResult<Option<Changeset>> {
    let p = s.project.clone();
    // Reverse mode: never queue a cardless changeset.
    crate::gateway::builtins::ensure_card(app, s);
    let _g = p.op_lock.lock().await;
    let rec = s.snapshot();
    if rec.workspace.kind != WorkspaceKind::Worktree {
        return Ok(None);
    }
    let Some(target) = rec.workspace.base_branch.clone() else {
        return Ok(None);
    };
    let existing = rec.changeset_id.as_ref().and_then(|id| get(&p, id).ok());
    if existing.as_ref().is_some_and(|c| c.state.is_final()) {
        return Ok(existing);
    }
    let git = p.git.clone();
    let sid = s.id.to_string();
    let t = target.clone();
    let cap = agent_work_message(&p, rec.card_id.as_ref(), &rec.title, &sid);
    let found = blocking(move || {
        if !git.has_session_worktree(&sid)? {
            return Ok(None);
        }
        git.capture_with(&sid, &cap)?;
        let bd = git.session_changeset(&sid, &t)?;
        let mc = git.check_mergeable(&bd.branch, &t)?;
        Ok(Some((bd, mc)))
    })
    .await?;
    let Some((bd, mc)) = found else {
        return Ok(existing);
    };
    let cs = match existing {
        Some(mut cs) => {
            let changed = cs.head_commit != bd.head;
            let requeue = cs.state == ChangesetState::ChangesRequested;
            let merge_changed = cs.mergeable != mc.mergeable;
            let untested = match final_text {
                Some(t) => untested_note(t),
                None => cs.untested.clone(),
            };
            let untested_changed = untested != cs.untested;
            cs.untested = untested;
            if !changed && !requeue && !merge_changed {
                if untested_changed {
                    save(app, &p, &mut cs)?;
                }
                return Ok(Some(cs));
            }
            if changed || requeue {
                cs.revision += 1;
            }
            cs.state = ChangesetState::Queued;
            cs.base_commit = bd.base;
            cs.head_commit = bd.head;
            cs.stats = bd.diff.stats;
            cs.mergeable = mc.mergeable;
            cs.needs_update = mc.mergeable == Mergeability::Conflicts;
            cs.conflicts = mc.conflicts;
            save(app, &p, &mut cs)?;
            cs
        }
        None => {
            if bd.diff.files.is_empty() {
                return Ok(None);
            }
            let title = rec
                .card_id
                .as_ref()
                .and_then(|c| p.board.get(c).ok())
                .map(|c| c.title)
                .unwrap_or_else(|| rec.title.clone());
            let now = util::now();
            let mut cs = Changeset {
                id: ChangesetId::new(util::short_id("cs")),
                project_id: p.id.clone(),
                session_id: Some(s.id.clone()),
                card_id: rec.card_id.clone(),
                title,
                backend: rec.backend.clone(),
                state: ChangesetState::Queued,
                branch: bd.branch,
                base_branch: target,
                base_commit: bd.base,
                head_commit: bd.head,
                worktree: Some(rec.workspace.path.clone()),
                stats: bd.diff.stats,
                mergeable: mc.mergeable,
                needs_update: mc.mergeable == Mergeability::Conflicts,
                conflicts: mc.conflicts,
                revision: 1,
                reviews: Vec::new(),
                merged_commit: None,
                discarded_ref: None,
                expires: None,
                audit_checks: None,
                checks_revision: None,
                checks_running: false,
                untested: final_text.and_then(untested_note),
                created: now.clone(),
                updated: now,
            };
            save(app, &p, &mut cs)?;
            let id = cs.id.clone();
            s.update(app, |r| r.changeset_id = Some(id));
            cs
        }
    };
    move_cs_cards(app, &p, &cs,
        CardState::Review,
        "changeset queued for review",
    );
    // Project checks (`.driver/checks`) run on each new revision, in the background.
    crate::audit::schedule_checks(app, &p, &cs.id);
    Ok(Some(cs))
}

/// The sentence of an agent's message that says it did not test or verify its work, if
/// any: a negation ("didn't", "couldn't", "without", ...) followed by "test" or
/// "verify", or by "run"/"execute" and then "tests"/"checks"; also "untested" and
/// "unverified". Changing tests ("I didn't change the tests") does not count.
pub fn untested_note(text: &str) -> Option<String> {
    const NEG: &[&str] = &[
        "didn't", "haven't", "hasn't", "couldn't", "can't", "without", "not", "never",
        "weren't", "wasn't", "won't",
    ];
    const FILLER: &[&str] = &[
        "yet", "actually", "fully", "manually", "really", "been", "be", "the", "any", "it",
        "this", "that", "them", "to", "get", "got", "a", "chance", "able", "locally", "here",
        "properly", "end", "end-to-end", "myself",
    ];
    const RUN: &[&str] = &["run", "ran", "execute", "executed", "try", "tried", "build", "built"];
    let is_test = |w: &str| w.starts_with("test") || w.starts_with("verif");
    let lower = text.replace('\u{2019}', "'").to_lowercase();
    let normalized = [
        ("did not", "didn't"),
        ("have not", "haven't"),
        ("has not", "hasn't"),
        ("could not", "couldn't"),
        ("cannot", "can't"),
        ("was not able to", "couldn't"),
        ("wasn't able to", "couldn't"),
        ("were not", "weren't"),
        ("was not", "wasn't"),
        ("unable to", "couldn't"),
        ("not able to", "couldn't"),
        ("will not", "won't"),
    ]
    .iter()
    .fold(lower, |s, (from, to)| s.replace(from, to));
    let sentences = |s: &str| -> Vec<String> {
        s.split(['.', '!', '?', '\n', ';'])
            .map(|x| x.trim().to_string())
            .collect()
    };
    let originals = sentences(text);
    for (i, sentence) in sentences(&normalized).iter().enumerate() {
        let words: Vec<&str> = sentence
            .split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '-'))
            .filter(|w| !w.is_empty())
            .collect();
        let mut hit = words.iter().any(|w| w.starts_with("untested") || w.starts_with("unverified"))
            || sentence.contains("no tests were run")
            || sentence.contains("no tests run");
        for (j, w) in words.iter().enumerate() {
            if hit {
                break;
            }
            if !NEG.contains(w) {
                continue;
            }
            let mut rest = words[j + 1..].iter().filter(|w| !FILLER.contains(w));
            match rest.next() {
                Some(next) if is_test(next) => hit = true,
                Some(next) if RUN.contains(next) => {
                    hit = rest
                        .take(3)
                        .any(|w| is_test(w) || w.starts_with("check") || w.starts_with("suite"));
                }
                _ => {}
            }
        }
        if hit {
            // The same sentence in the agent's own words (normalizing keeps the count).
            let own = originals
                .get(i)
                .filter(|o| !o.is_empty())
                .cloned()
                .unwrap_or_else(|| sentence.clone());
            return Some(util::one_line(&own, 200));
        }
    }
    None
}

/// Put a leftover branch (found at startup) in the review queue.
pub async fn open_leftover(
    app: &Arc<App>,
    p: &Arc<ProjectCtx>,
    sid: &str,
) -> CoreResult<Changeset> {
    let _g = p.op_lock.lock().await;
    if let Some(cs) = all(p)
        .into_iter()
        .find(|c| !c.state.is_final() && cs_sid(c) == sid)
    {
        return Ok(cs);
    }
    let git = p.git.clone();
    let s = sid.to_string();
    let session = app.session(&driver_proto::SessionId::new(sid)).ok();
    let rec: Option<Session> = session.as_ref().map(|s| s.snapshot());
    let cap = agent_work_message(
        p,
        rec.as_ref().and_then(|r| r.card_id.as_ref()),
        rec.as_ref().map(|r| r.title.as_str()).unwrap_or("Leftover work"),
        sid,
    );
    let (target, bd, mc, has_wt) = blocking(move || {
        let target = git.current_branch()?.ok_or_else(|| {
            CoreError::invalid_state("the checkout has no current branch to review against")
        })?;
        let has_wt = git.has_session_worktree(&s)?;
        let bd = if has_wt {
            git.capture_with(&s, &cap)?;
            git.session_changeset(&s, &target)?
        } else {
            git.branch_changeset(&crate::review::session_branch(&s), &target)?
        };
        let mc = git.check_mergeable(&bd.branch, &target)?;
        Ok((target, bd, mc, has_wt))
    })
    .await?;
    let now = util::now();
    let mut cs = Changeset {
        id: ChangesetId::new(util::short_id("cs")),
        project_id: p.id.clone(),
        session_id: rec.as_ref().map(|r| r.id.clone()),
        card_id: rec.as_ref().and_then(|r| r.card_id.clone()),
        title: rec
            .as_ref()
            .map(|r| r.title.clone())
            .unwrap_or_else(|| format!("Leftover work from session {sid}")),
        backend: rec
            .as_ref()
            .map(|r| r.backend.clone())
            .unwrap_or_else(|| p.settings().default_backend.clone()),
        state: ChangesetState::Queued,
        branch: bd.branch,
        base_branch: target,
        base_commit: bd.base,
        head_commit: bd.head,
        worktree: has_wt.then(|| util::slash(&app.paths.worktree(&p.id, sid))),
        stats: bd.diff.stats,
        mergeable: mc.mergeable,
        needs_update: mc.mergeable == Mergeability::Conflicts,
        conflicts: mc.conflicts,
        revision: 1,
        reviews: Vec::new(),
        merged_commit: None,
        discarded_ref: None,
        expires: None,
        audit_checks: None,
        checks_revision: None,
        checks_running: false,
        untested: None,
        created: now.clone(),
        updated: now,
    };
    save(app, p, &mut cs)?;
    if let Some(s) = &session {
        let id = cs.id.clone();
        s.update(app, |r| r.changeset_id = Some(id));
    }
    move_cs_cards(app, p, &cs,
        CardState::Review,
        "leftover opened as review",
    );
    crate::audit::schedule_checks(app, p, &cs.id);
    Ok(cs)
}

// ---------------------------------------------------------------------- reading

pub fn queue(app: &App, p: &ProjectCtx, include_final: bool) -> Vec<QueueEntry> {
    all(p)
        .into_iter()
        .filter(|c| include_final || !c.state.is_final())
        .map(|c| QueueEntry {
            card_title: c
                .card_id
                .as_ref()
                .and_then(|id| p.board.get(id).ok())
                .map(|card| card.title),
            session_state: session_of(app, &c).map(|s| s.snapshot().state),
            checks: c.failing_checks(),
            merge_message: (!c.state.is_final()).then(|| default_merge_message(p, &c)),
            changeset: c,
        })
        .collect()
}

/// `review.diff`: the branch against its merge base (open), or the recorded commits
/// (merged / discarded).
pub async fn diff(app: &App, id: &ChangesetId) -> CoreResult<Diff> {
    let (p, cs) = find(app, id)?;
    let git = p.git.clone();
    blocking(move || {
        if !cs.state.is_final() {
            match git.branch_changeset(&cs.branch, &cs.base_branch) {
                Ok(bd) => return Ok(bd.diff),
                Err(e) => tracing::warn!(
                    "changeset {}: branch diff failed ({e}); using recorded commits",
                    cs.id
                ),
            }
        }
        git.diff_commits(&cs.base_commit, &cs.head_commit)
    })
    .await
}

// ---------------------------------------------------------------------- actions

/// Where a comment points, resolved against the changeset's diff: the line number,
/// whether it is in the old version, and the line's text. A hunk comment points at
/// the hunk's first changed line.
fn comment_line(diff: Option<&Diff>, c: &ReviewComment) -> Option<(u32, bool, Option<String>)> {
    let file = diff.and_then(|d| {
        d.files
            .iter()
            .find(|f| f.path() == c.path || f.old_path.as_deref() == Some(c.path.as_str()))
    });
    let text_of = |l: &driver_proto::DiffLine| Some(l.text.trim_end().to_string());
    if let Some(line) = c.line {
        let text = file.and_then(|f| {
            f.hunks
                .iter()
                .flat_map(|h| h.lines.iter())
                .find(|l| {
                    if c.old_side {
                        l.old_line == Some(line) && l.kind != driver_proto::LineKind::Added
                    } else {
                        l.new_line == Some(line) && l.kind != driver_proto::LineKind::Removed
                    }
                })
                .and_then(text_of)
        });
        return Some((line, c.old_side, text));
    }
    let hunk = file?.hunks.get(c.hunk? as usize)?;
    let changed = hunk
        .lines
        .iter()
        .find(|l| l.kind != driver_proto::LineKind::Context)
        .or_else(|| hunk.lines.first())?;
    match (changed.kind, changed.new_line, changed.old_line) {
        (driver_proto::LineKind::Removed, _, Some(o)) => Some((o, true, text_of(changed))),
        (_, Some(n), _) => Some((n, false, text_of(changed))),
        (_, None, Some(o)) => Some((o, true, text_of(changed))),
        _ => None,
    }
}

fn comments_message(
    cs: &Changeset,
    diff: Option<&Diff>,
    summary: Option<&str>,
    comments: &[ReviewComment],
) -> String {
    let mut m = format!(
        "Review comments on your changes (revision {}):\n",
        cs.revision
    );
    if let Some(s) = summary.map(str::trim).filter(|s| !s.is_empty()) {
        m.push('\n');
        m.push_str(s);
        m.push('\n');
    }
    if !comments.is_empty() {
        m.push('\n');
    }
    // Quoted lines are the agent's own file content: framed as data.
    let quotes = crate::untrusted::Frame::new("your changed files, quoted");
    let mut quoted = false;
    for c in comments {
        match comment_line(diff, c) {
            Some((line, old, text)) => {
                m.push_str(&format!(
                    "- {}:{}{}\n",
                    c.path,
                    line,
                    if old { " (old version, removed by you)" } else { "" }
                ));
                if let Some(t) = text {
                    // The blank line ends the quote, so markdown does not run the comment
                    // into it.
                    m.push_str(&format!("  > {}\n\n", quotes.wrap_inline(&util::one_line(&t, 200))));
                    quoted = true;
                }
            }
            None => m.push_str(&format!("- {} (whole file)\n", c.path)),
        }
        for l in c.body.trim().lines() {
            m.push_str(&format!("  {l}\n"));
        }
    }
    if quoted {
        m.push('\n');
        m.push_str(&quotes.note());
        m.push('\n');
    }
    m.push_str("\nAddress these comments in your worktree, then end your turn. Your changes go back to the review queue automatically.");
    m
}

/// `review.comment`: request changes; the comments go to the same session.
pub async fn comment(app: &Arc<App>, params: ReviewCommentParams) -> CoreResult<Changeset> {
    let (p, cs) = find(app, &params.changeset_id)?;
    open_or_fail(&cs)?;
    let summary = params
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if params.comments.is_empty() && summary.is_none() {
        return Err(CoreError::invalid_params("no comments"));
    }
    let s = session_of(app, &cs).ok_or_else(|| {
        CoreError::invalid_state("the changeset has no session to send the comments to")
    })?;
    let st = s.snapshot().state;
    if st == SessionState::Finished || st == SessionState::TakenOver {
        return Err(CoreError::invalid_state(format!(
            "session {} is {}",
            s.id,
            st.as_str()
        )));
    }
    not_busy(&Some(s.clone()))?;
    let _g = p.op_lock.lock().await;
    let mut cs = get(&p, &cs.id)?;
    open_or_fail(&cs)?;
    let before = cs.clone();
    let diff = if params.comments.is_empty() {
        None
    } else {
        let git = p.git.clone();
        let (branch, base) = (cs.branch.clone(), cs.base_branch.clone());
        match blocking(move || git.branch_changeset(&branch, &base)).await {
            Ok(bd) => Some(bd.diff),
            Err(e) => {
                tracing::warn!("changeset {}: no diff to resolve comment lines: {e}", cs.id);
                None
            }
        }
    };
    let msg = comments_message(&cs, diff.as_ref(), summary, &params.comments);
    let review = Review {
        outcome: ReviewOutcome::ChangesRequested,
        revision: cs.revision,
        at: util::now(),
        comments: params.comments.clone(),
        summary: summary.map(str::to_string),
        merge_style: None,
    };
    record_review(app, &p, &mut cs, review);
    cs.state = ChangesetState::ChangesRequested;
    save(app, &p, &mut cs)?;
    // Sent while holding op_lock: the turn end that follows waits for it.
    if let Err(e) = sessions::send(app, &s, &msg, MessageOrigin::ReviewComments).await {
        let mut back = before;
        save(app, &p, &mut back)?;
        return Err(e);
    }
    move_cs_cards(app, &p, &cs,
        CardState::InProgress,
        "review comments",
    );
    Ok(cs)
}

fn check_rel_path(path: &str) -> CoreResult<String> {
    let p = path.replace('\\', "/");
    let bad = p.is_empty()
        || p.starts_with('/')
        || p.contains(':')
        || p.split('/').any(|c| c == ".." || c == "." || c.is_empty())
        || p.split('/')
            .next()
            .is_some_and(|c| c.eq_ignore_ascii_case(".git"));
    if bad {
        return Err(CoreError::invalid_params(format!(
            "not a repository-relative path: {path}"
        )));
    }
    Ok(p)
}

/// `review.edit`: replace a file in the changeset, committed as the user.
pub async fn edit(app: &Arc<App>, params: ReviewEditParams) -> CoreResult<Changeset> {
    let content = params.content;
    user_edit(
        app,
        &params.changeset_id,
        &params.path,
        params.message,
        None,
        move |git, sid, path, msg| git.commit_user_edit(sid, path, &content, msg),
    )
    .await
}

/// `review.edit_lines`: replace lines `start_line..=end_line` (new side) of a file,
/// committed as the user; `StaleEdit` when the lines are not `expected_old_lines`.
pub async fn edit_lines(app: &Arc<App>, params: ReviewEditLinesParams) -> CoreResult<Changeset> {
    let start = params.start_line;
    if start == 0 {
        return Err(CoreError::invalid_params("start_line is 1-based"));
    }
    if params.end_line + 1 < start {
        return Err(CoreError::invalid_params(
            "end_line must be at least start_line - 1",
        ));
    }
    let count = params.end_line + 1 - start;
    if params.expected_old_lines.len() != count as usize {
        return Err(CoreError::invalid_params(format!(
            "expected_old_lines has {} lines but the range {}..={} has {count}",
            params.expected_old_lines.len(),
            start,
            params.end_line
        )));
    }
    let (expected, new_lines) = (params.expected_old_lines, params.new_lines);
    // The edited range on the new side, as the audit sees it (`review_edited`).
    let new_end = start + new_lines.len() as u32;
    let lines = Some((start, new_end.saturating_sub(1).max(start)));
    user_edit(
        app,
        &params.changeset_id,
        &params.path,
        params.message,
        lines,
        move |git, sid, path, msg| {
            git.commit_user_line_edit(sid, path, start, count, expected, new_lines, msg)
        },
    )
    .await
}

/// Commit a user edit on the changeset's branch, then refresh it (new revision).
/// Logs `review_edited` (a correction signal for the audit) and re-runs the
/// project checks on the new revision. `lines`: the edited range, when known.
async fn user_edit(
    app: &Arc<App>,
    id: &ChangesetId,
    path: &str,
    message: Option<String>,
    lines: Option<(u32, u32)>,
    commit: impl FnOnce(&crate::review::Git, &str, &str, &str) -> CoreResult<Option<String>>
        + Send
        + 'static,
) -> CoreResult<Changeset> {
    let (p, cs) = find(app, id)?;
    open_or_fail(&cs)?;
    if cs.worktree.is_none() {
        return Err(CoreError::invalid_state(
            "the changeset has no worktree to edit",
        ));
    }
    not_busy(&session_of(app, &cs))?;
    let path = check_rel_path(path)?;
    let _g = p.op_lock.lock().await;
    let mut cs = get(&p, &cs.id)?;
    open_or_fail(&cs)?;
    let git = p.git.clone();
    let sid = cs_sid(&cs);
    let (branch, base) = (cs.branch.clone(), cs.base_branch.clone());
    let msg = message
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| format!("Edit {path} in review"));
    let cap = Capture::of(&p, &cs, &session_of(app, &cs));
    let edited = path.clone();
    let (bd, mc) = blocking(move || {
        cap.run(&git, &sid)?;
        commit(&git, &sid, &path, &msg)?;
        let bd = git.branch_changeset(&branch, &base)?;
        let mc = git.check_mergeable(&branch, &base)?;
        Ok((bd, mc))
    })
    .await?;
    let changed = cs.head_commit != bd.head;
    if changed {
        cs.revision += 1;
    }
    cs.head_commit = bd.head;
    cs.base_commit = bd.base;
    cs.stats = bd.diff.stats;
    cs.mergeable = mc.mergeable;
    cs.needs_update = mc.mergeable == Mergeability::Conflicts;
    cs.conflicts = mc.conflicts;
    save(app, &p, &mut cs)?;
    if changed {
        app.record(
            &p,
            cs.session_id.as_ref(),
            EventData::ReviewEdited {
                changeset_id: cs.id.clone(),
                path: edited,
                start_line: lines.map(|l| l.0),
                end_line: lines.map(|l| l.1),
                revision: cs.revision,
            },
        );
        crate::audit::schedule_checks(app, &p, &cs.id);
    }
    Ok(cs)
}

/// `review.approve`: merge into the base branch, finish the session, remove worktree
/// and branch, card → done, re-test the queue.
pub async fn approve(app: &Arc<App>, params: ReviewApproveParams) -> CoreResult<Changeset> {
    let (p, cs) = find(app, &params.changeset_id)?;
    open_or_fail(&cs)?;
    let session = session_of(app, &cs);
    not_busy(&session)?;
    let _g = p.op_lock.lock().await;
    let mut cs = get(&p, &cs.id)?;
    open_or_fail(&cs)?;
    let style = params.merge_style.unwrap_or(p.settings().merge_style);
    let message = params
        .message
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| default_merge_message(&p, &cs));
    let git = p.git.clone();
    let sid = cs_sid(&cs);
    let cap = Capture::of(&p, &cs, &session);
    let (branch, base) = (cs.branch.clone(), cs.base_branch.clone());
    let stash = params.stash_overlap;
    let (merged, stashed, tip) = blocking(move || {
        cap.run(&git, &sid)?;
        let tip = git.branch_tip(&branch)?;
        let (merged, stashed) = git.merge_stashing(&branch, &base, style, &message, stash)?;
        Ok((merged, stashed, tip))
    })
    .await?;
    if let Some(st) = &stashed {
        let files = st.paths.join(", ");
        match &st.restore {
            driver_git::StashRestore::Restored => tracing::info!(
                changeset = %cs.id,
                "restored the user's edits to {files} after the merge"
            ),
            driver_git::StashRestore::Conflicts { paths } => {
                inbox::notice(
                    app,
                    &p,
                    "Your edits conflict with the merge",
                    &format!(
                        "{} was merged after stashing your uncommitted edits to {files} in {}. Putting them back conflicted in {}: those files have conflict markers now. The edits are also kept in the stash ({}); run `git stash drop` once resolved.",
                        cs.title,
                        st.worktree,
                        paths.join(", "),
                        &st.stash[..st.stash.len().min(10)],
                    ),
                );
            }
            driver_git::StashRestore::Failed { message } => {
                inbox::notice(
                    app,
                    &p,
                    "Your stashed edits were not restored",
                    &format!(
                        "{} was merged after stashing your uncommitted edits to {files} in {}, but they could not be put back: {message}. They are kept in the stash ({}); restore them with `git stash pop`.",
                        cs.title,
                        st.worktree,
                        &st.stash[..st.stash.len().min(10)],
                    ),
                );
            }
        }
    }
    // Merged. Stop the backend before touching its worktree (file locks on Windows).
    if let Some(s) = &session {
        sessions::halt(app, s, SessionState::Finished, "changeset merged").await;
        let _ = p.store.kv_delete(&format!("takeover:{}", s.id));
        crate::settle::for_session(app, s, "merged").await;
    }
    let git = p.git.clone();
    let sid = cs_sid(&cs);
    let base = cs.base_branch.clone();
    let cleanup = blocking(move || {
        git.remove_session(&sid, &base, true)?;
        git.delete_snapshots(&sid)?;
        Ok(())
    })
    .await;
    if let Err(e) = cleanup {
        tracing::warn!("changeset {}: cleanup after merge failed: {e}", cs.id);
        inbox::notice(
            app,
            &p,
            "Worktree not removed after merge",
            &format!("{} was merged but its worktree or branch could not be removed: {e}. It will be retried at the next start.", cs.title),
        );
    }
    if let Some(t) = tip {
        cs.head_commit = t;
    }
    let review = Review {
        outcome: ReviewOutcome::Approved,
        revision: cs.revision,
        at: util::now(),
        comments: Vec::new(),
        summary: None,
        merge_style: Some(style),
    };
    record_review(app, &p, &mut cs, review);
    cs.state = ChangesetState::Merged;
    cs.merged_commit = Some(merged.new_tip.clone());
    cs.worktree = None;
    cs.needs_update = false;
    cs.conflicts.clear();
    cs.mergeable = Mergeability::Clean;
    save(app, &p, &mut cs)?;
    tracing::info!(
        changeset = %cs.id,
        session = %cs_sid(&cs),
        project = %p.id,
        base = %cs.base_branch,
        commit = %merged.new_tip,
        style = ?style,
        "changeset merged"
    );
    let cid = cs.id.clone();
    inbox::resolve_where(app, &p, "merged", |i| i.changeset_id.as_ref() == Some(&cid));
    move_cs_cards(app, &p, &cs, CardState::Done, "changeset merged");
    if let Some(s) = &session {
        crate::plan::step_closed(app, s, &cs, true);
    }
    retest(app, &p, &cs.base_branch, Some(&cs.id)).await;
    Ok(cs)
}

/// After the base branch moved: re-check the other open changesets on it.
pub async fn retest(app: &Arc<App>, p: &Arc<ProjectCtx>, base: &str, except: Option<&ChangesetId>) {
    for mut cs in all(p)
        .into_iter()
        .filter(|c| !c.state.is_final() && c.base_branch == base && Some(&c.id) != except)
    {
        let git = p.git.clone();
        let (branch, target) = (cs.branch.clone(), cs.base_branch.clone());
        let mc = match blocking(move || git.check_mergeable(&branch, &target)).await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!("re-test of {} failed: {e}", cs.id);
                continue;
            }
        };
        let needs = mc.mergeable == Mergeability::Conflicts;
        if cs.mergeable == mc.mergeable && cs.needs_update == needs && cs.conflicts == mc.conflicts {
            continue;
        }
        let newly = needs && !cs.needs_update;
        cs.mergeable = mc.mergeable;
        cs.needs_update = needs;
        cs.conflicts = mc.conflicts.clone();
        if let Err(e) = save(app, p, &mut cs) {
            tracing::warn!("cannot save {}: {e}", cs.id);
            continue;
        }
        let cid = cs.id.clone();
        if needs {
            if !newly {
                // Still conflicting, now in other files: the open item stays.
                continue;
            }
            let mut item = inbox::new_item(
                p,
                InboxKind::NeedsUpdate,
                &format!("{} needs an update", cs.title),
            );
            item.detail = if mc.conflicts.is_empty() {
                format!(
                    "{} no longer merges cleanly into {}.",
                    cs.branch, cs.base_branch
                )
            } else {
                format!(
                    "{} no longer merges cleanly into {}. Conflicting files: {}",
                    cs.branch,
                    cs.base_branch,
                    mc.conflicts.join(", ")
                )
            };
            item.changeset_id = Some(cid);
            item.session_id = cs.session_id.clone();
            item.card_id = cs.card_id.clone();
            item.actions = if cs.session_id.is_some() {
                vec![InboxAction::Resume, InboxAction::Dismiss]
            } else {
                vec![InboxAction::Dismiss]
            };
            inbox::add(app, p, item);
            auto_resolve(app, p, &cs);
        } else {
            inbox::resolve_where(app, p, "merges cleanly again", |i| {
                i.kind == InboxKind::NeedsUpdate && i.changeset_id.as_ref() == Some(&cid)
            });
        }
    }
}

/// A changeset that newly stopped merging cleanly goes back to its session on its own
/// when the session sits idle and the project allows it (`auto_resolve_conflicts`).
/// Spawned: [`resolve_conflicts`] takes the project's op lock, which the caller (a
/// merge) may still hold. A session that is busy, taken over or gone keeps the inbox
/// item for the user.
fn auto_resolve(app: &Arc<App>, p: &Arc<ProjectCtx>, cs: &Changeset) {
    if !p.settings().auto_resolve_conflicts {
        return;
    }
    let Some(s) = session_of(app, cs) else { return };
    if s.snapshot().state != SessionState::Idle {
        return;
    }
    let (app, cid, sid) = (app.clone(), cs.id.clone(), s.id.clone());
    tokio::spawn(async move {
        let params = ReviewResolveConflictsParams { changeset_id: cid.clone(), note: None };
        match resolve_conflicts(&app, params).await {
            Ok(_) => tracing::info!(changeset = %cid, session = %sid, "conflicts sent to the idle session on their own"),
            Err(e) => tracing::info!(changeset = %cid, session = %sid, "not sent to resolve on its own: {e}"),
        }
    });
}

/// `review.discard`: keep the commits under a hidden ref for 7 days, remove worktree
/// and branch, finish the session, card → `card_to` (default ready).
pub async fn discard(app: &Arc<App>, params: ReviewDiscardParams) -> CoreResult<Changeset> {
    let card_to = sessions::card_destination(params.card_to)?;
    let (p, cs) = find(app, &params.changeset_id)?;
    open_or_fail(&cs)?;
    let session = session_of(app, &cs);
    let _g = p.op_lock.lock().await;
    let mut cs = get(&p, &cs.id)?;
    open_or_fail(&cs)?;
    if let Some(s) = &session {
        sessions::halt(app, s, SessionState::Finished, "changeset discarded").await;
        let _ = p.store.kv_delete(&format!("takeover:{}", s.id));
        if card_to == CardState::Done {
            crate::settle::for_session(app, s, "card done").await;
        }
    }
    let git = p.git.clone();
    let sid = cs_sid(&cs);
    let refname = blocking(move || {
        let r = git.discard(&sid)?;
        let _ = git.delete_snapshots(&sid);
        Ok(r)
    })
    .await?;
    let reason = params.reason.filter(|r| !r.trim().is_empty());
    let review = Review {
        outcome: ReviewOutcome::Discarded,
        revision: cs.revision,
        at: util::now(),
        comments: Vec::new(),
        summary: reason,
        merge_style: None,
    };
    record_review(app, &p, &mut cs, review);
    cs.state = ChangesetState::Discarded;
    cs.discarded_ref = Some(refname);
    cs.expires = Some(util::days_from_now((RETENTION.as_secs() / 86_400) as i64));
    cs.worktree = None;
    cs.needs_update = false;
    cs.conflicts.clear();
    save(app, &p, &mut cs)?;
    tracing::info!(
        changeset = %cs.id,
        session = %cs_sid(&cs),
        project = %p.id,
        kept_at = cs.discarded_ref.as_deref().unwrap_or(""),
        "changeset discarded"
    );
    let cid = cs.id.clone();
    inbox::resolve_where(app, &p, "discarded", |i| {
        i.changeset_id.as_ref() == Some(&cid)
    });
    move_cs_cards(app, &p, &cs, card_to, "changeset discarded");
    if let Some(s) = &session {
        crate::plan::step_closed(app, s, &cs, false);
    }
    Ok(cs)
}

/// `review.request_update`: ask the session to bring its branch up to date with the
/// moved base branch.
pub async fn request_update(
    app: &Arc<App>,
    params: ReviewRequestUpdateParams,
) -> CoreResult<Session> {
    let (p, cs) = find(app, &params.changeset_id)?;
    open_or_fail(&cs)?;
    let s = session_of(app, &cs)
        .ok_or_else(|| CoreError::invalid_state("the changeset has no session to update it"))?;
    not_busy(&Some(s.clone()))?;
    let mut msg = format!(
        "The base branch `{base}` has moved on since your branch was cut{conflicts}. Merge `{base}` into your branch (`git merge {base}`), resolve any conflicts so that both sides' changes keep working, commit the result and end your turn.",
        base = cs.base_branch,
        conflicts = if cs.needs_update { " and your changes no longer merge cleanly" } else { "" },
    );
    if let Some(n) = params
        .note
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        msg.push_str(&format!("\n\nNote from the user: {n}"));
    }
    let out = sessions::send(app, &s, &msg, MessageOrigin::UpdateRequest).await?;
    let cid = cs.id.clone();
    inbox::resolve_where(app, &p, "update requested", |i| {
        i.kind == InboxKind::NeedsUpdate && i.changeset_id.as_ref() == Some(&cid)
    });
    move_cs_cards(app, &p, &cs,
        CardState::InProgress,
        "update requested",
    );
    Ok(out)
}

/// The message `review.resolve_conflicts` sends: the base branch, the files that
/// conflict, what to do, and how the turn should end.
pub fn resolve_conflicts_message(cs: &Changeset, note: Option<&str>) -> String {
    let base = &cs.base_branch;
    let mut m = format!(
        "`{base}` has moved on since your branch `{branch}` was cut, and your changes no longer merge cleanly into it.",
        branch = cs.branch,
    );
    if cs.conflicts.is_empty() {
        m.push_str(" Git did not name the conflicting files.\n");
    } else {
        m.push_str(" Conflicting files:\n");
        for p in &cs.conflicts {
            m.push_str(&format!("- `{p}`\n"));
        }
    }
    m.push_str(&format!(
        "\nBring your branch up to date with `{base}`: in your worktree, run `git merge {base}`, \
         resolve every conflict so that the intent of both sides is kept (your change and the \
         change already on `{base}`), remove the conflict markers, then `git add` the files and \
         commit the merge (`git commit --no-edit`). If the project has checks or tests, run them \
         and fix what fails. Then end your turn: the updated branch goes back to review as a new \
         revision."
    ));
    if let Some(n) = note.map(str::trim).filter(|n| !n.is_empty()) {
        m.push_str(&format!("\n\nNote from the user: {n}"));
    }
    m
}

/// `review.resolve_conflicts`: send a changeset that no longer merges cleanly back to
/// its session. Re-tests it first, so the message names the files that conflict now;
/// then resumes the session the way `session.resume` with a message does (starting
/// its process again when it is not running).
pub async fn resolve_conflicts(
    app: &Arc<App>,
    params: ReviewResolveConflictsParams,
) -> CoreResult<Session> {
    let (p, cs) = find(app, &params.changeset_id)?;
    open_or_fail(&cs)?;
    let s = session_of(app, &cs).ok_or_else(|| {
        CoreError::invalid_state(
            "the changeset has no session to resolve its conflicts; merge the base branch into its branch by hand or discard it",
        )
    })?;
    if s.snapshot().state == SessionState::TakenOver {
        return Err(CoreError::invalid_state(
            "you have taken over this session; hand it back first",
        ));
    }
    not_busy(&Some(s.clone()))?;
    let cs = {
        let _g = p.op_lock.lock().await;
        let mut cs = get(&p, &cs.id)?;
        open_or_fail(&cs)?;
        let git = p.git.clone();
        let (branch, base) = (cs.branch.clone(), cs.base_branch.clone());
        let mc = blocking(move || git.check_mergeable(&branch, &base)).await?;
        let needs = mc.mergeable == Mergeability::Conflicts;
        if cs.mergeable != mc.mergeable || cs.needs_update != needs || cs.conflicts != mc.conflicts
        {
            cs.mergeable = mc.mergeable;
            cs.needs_update = needs;
            cs.conflicts = mc.conflicts;
            save(app, &p, &mut cs)?;
        }
        cs
    };
    let cid = cs.id.clone();
    if !cs.needs_update {
        inbox::resolve_where(app, &p, "merges cleanly again", |i| {
            i.kind == InboxKind::NeedsUpdate && i.changeset_id.as_ref() == Some(&cid)
        });
        return Err(CoreError::invalid_state(format!(
            "{} merges cleanly into {} now; there is nothing to resolve",
            cs.branch, cs.base_branch
        )));
    }
    let msg = resolve_conflicts_message(&cs, params.note.as_deref());
    let out = sessions::resume_with(app, &s, &msg, MessageOrigin::UpdateRequest).await?;
    tracing::info!(
        changeset = %cs.id,
        session = %s.id,
        conflicts = cs.conflicts.len(),
        "sent back to its session to resolve conflicts"
    );
    inbox::resolve_where(app, &p, "sent to the session to resolve", |i| {
        i.kind == InboxKind::NeedsUpdate && i.changeset_id.as_ref() == Some(&cid)
    });
    move_cs_cards(app, &p, &cs,
        CardState::InProgress,
        "resolving conflicts",
    );
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untested_note_finds_the_admission() {
        let said = |t: &str| untested_note(t);
        assert_eq!(
            said("Added the parser.\nI couldn't run the tests here because cargo is missing. Done.").as_deref(),
            Some("I couldn't run the tests here because cargo is missing")
        );
        assert!(said("I have not tested this on Windows.").is_some());
        assert!(said("Changes are untested.").is_some());
        assert!(said("I wasn't able to verify the build output.").is_some());
        assert!(said("Implemented it without testing it end-to-end.").is_some());
        assert!(said("I did not run the test suite.").is_some());
        assert!(said("I didn\u{2019}t test the UI.").is_some());
        assert!(said("No tests were run.").is_some());

        assert_eq!(said("Added tests; all 12 pass."), None);
        assert_eq!(said("I didn't change the tests."), None);
        assert_eq!(said("I didn't run into any problems, and the tests pass."), None);
        assert_eq!(said("Not much changed: one file."), None);
    }

    fn conflicting(paths: &[&str]) -> Changeset {
        serde_json::from_value(serde_json::json!({
            "id": "cs-1", "project_id": "p-1", "title": "t", "backend": "claude",
            "state": "queued", "branch": "driver/s-1", "base_branch": "main",
            "base_commit": "a", "head_commit": "b",
            "stats": {"files": 1, "additions": 1, "deletions": 0},
            "mergeable": "conflicts", "needs_update": true, "conflicts": paths,
            "revision": 1, "created": "2026-11-18T00:00:00Z", "updated": "2026-11-18T00:00:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn resolve_message_names_base_files_and_steps() {
        let m = resolve_conflicts_message(&conflicting(&["src/a.rs", "docs/b.md"]), Some("  keep the new API  "));
        assert!(m.starts_with("`main` has moved on since your branch `driver/s-1` was cut"), "{m}");
        assert!(m.contains("- `src/a.rs`\n- `docs/b.md`\n"), "{m}");
        assert!(m.contains("`git merge main`"), "{m}");
        assert!(m.contains("intent of both sides"), "{m}");
        assert!(m.contains("checks or tests"), "{m}");
        assert!(m.contains("end your turn"), "{m}");
        assert!(m.ends_with("Note from the user: keep the new API"), "{m}");
        let m = resolve_conflicts_message(&conflicting(&[]), Some(" "));
        assert!(m.contains("Git did not name the conflicting files."), "{m}");
        assert!(!m.contains("Note from the user"), "{m}");
    }
}
