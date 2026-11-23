//! The inbox: things that need the user (permission requests, questions, leftovers
//! after a crash, failed sessions, changesets that need an update, notices, audit hints,
//! proposals, token gates, init outcomes). Items live in
//! the project's store; every change is published as `inbox.updated`.

use driver_proto::notifications::InboxUpdated;
use driver_proto::{InboxAction, InboxItem, InboxItemId, InboxKind, InboxState};

use crate::app::{App, ProjectCtx};
use crate::error::{CoreError, CoreResult};
use crate::store::kind;
use crate::util;

/// A new open item with a `dismiss` action.
pub fn new_item(p: &ProjectCtx, kind: InboxKind, title: &str) -> InboxItem {
    InboxItem {
        id: InboxItemId::new(util::short_id("inbox")),
        project_id: p.id.clone(),
        kind,
        title: title.to_string(),
        detail: String::new(),
        session_id: None,
        card_id: None,
        changeset_id: None,
        permission_request_id: None,
        leftover: None,
        plugin: None,
        hint: None,
        proposal: None,
        token_gate: None,
        question: None,
        mcp: None,
        actions: vec![InboxAction::Dismiss],
        state: InboxState::Open,
        resolution: None,
        created: util::now(),
        resolved: None,
    }
}

fn same_subject(a: &InboxItem, b: &InboxItem) -> bool {
    a.kind == b.kind
        && a.kind != InboxKind::Notice
        && a.session_id == b.session_id
        && a.changeset_id == b.changeset_id
        && a.permission_request_id == b.permission_request_id
        && a.leftover.as_ref().map(|l| (&l.worktree, &l.branch))
            == b.leftover.as_ref().map(|l| (&l.worktree, &l.branch))
        && a.plugin.as_ref().map(|r| &r.name) == b.plugin.as_ref().map(|r| &r.name)
        && a.hint.as_ref().map(|h| &h.id) == b.hint.as_ref().map(|h| &h.id)
        && a.proposal.as_ref().map(|p| &p.id) == b.proposal.as_ref().map(|p| &p.id)
        && a.question.as_ref().map(|q| &q.id) == b.question.as_ref().map(|q| &q.id)
        && a.mcp.as_ref().map(|r| (&r.name, r.scope)) == b.mcp.as_ref().map(|r| (&r.name, r.scope))
}

/// Add an item. An open item about the same thing is updated instead of duplicated.
pub fn add(app: &App, p: &ProjectCtx, mut item: InboxItem) -> InboxItem {
    if let Some(old) = list(p, false).into_iter().find(|o| same_subject(o, &item)) {
        item.id = old.id;
        item.created = old.created;
    }
    save(app, p, &item);
    item
}

/// A notice the user can dismiss.
pub fn notice(app: &App, p: &ProjectCtx, title: &str, detail: &str) -> InboxItem {
    let mut item = new_item(p, InboxKind::Notice, title);
    item.detail = detail.to_string();
    add(app, p, item)
}

fn save(app: &App, p: &ProjectCtx, item: &InboxItem) {
    if let Err(e) = p.store.put(kind::INBOX, item.id.as_str(), item) {
        tracing::error!("cannot store inbox item {}: {e}", item.id);
    }
    app.bus
        .publish::<InboxUpdated>(Some(&p.id), item.session_id.as_ref(), item);
}

/// Items, oldest first.
pub fn list(p: &ProjectCtx, include_resolved: bool) -> Vec<InboxItem> {
    let mut v: Vec<InboxItem> = p.store.all(kind::INBOX).unwrap_or_default();
    v.retain(|i| include_resolved || i.state == InboxState::Open);
    v.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
    v
}

pub fn get(p: &ProjectCtx, id: &InboxItemId) -> CoreResult<InboxItem> {
    p.store
        .get::<InboxItem>(kind::INBOX, id.as_str())?
        .ok_or_else(|| CoreError::not_found(format!("inbox item {id}")))
}

/// Mark an item resolved.
pub fn mark_resolved(
    app: &App,
    p: &ProjectCtx,
    mut item: InboxItem,
    resolution: &str,
) -> InboxItem {
    if item.state == InboxState::Resolved {
        return item;
    }
    item.state = InboxState::Resolved;
    item.resolution = Some(resolution.to_string());
    item.resolved = Some(util::now());
    save(app, p, &item);
    item
}

/// Resolve every open item matching `pred`.
pub fn resolve_where(
    app: &App,
    p: &ProjectCtx,
    resolution: &str,
    pred: impl Fn(&InboxItem) -> bool,
) {
    for item in list(p, false).into_iter().filter(|i| pred(i)) {
        mark_resolved(app, p, item, resolution);
    }
}
