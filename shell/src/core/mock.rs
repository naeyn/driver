//! In-memory stand-in for `driver-core`.
//!
//! It keeps a project in memory, answers `CoreClient` calls immediately, and plays scripted agent
//! activity on background threads (streamed text, tool calls, permission requests) so the shell
//! can be exercised end to end without a backend.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use driver_proto::agreement::WorkingAgreement;
use driver_proto::methods::AgreementView;
use futures::FutureExt;
use parking_lot::Mutex;
use smol::channel::{Receiver, Sender};

use serde_json::{json, Value};

use super::fixtures;
use super::types::*;
use super::{fixtures_audit, fixtures_mcp, fixtures_plugins};
use super::{ChangesetDiff, CoreClient, CoreError, CoreResult, PluginFiles};

/// Quick chats of the mock project, as `quick.list` returns them.
fn quick_chats(sessions: &[Session]) -> QuickChats {
    let mut out = QuickChats::default();
    let mut chats: Vec<Session> = sessions.iter().filter(|s| s.is_quick()).cloned().collect();
    chats.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    for s in chats {
        out.upsert(s);
    }
    out
}

/// What the core answers when a quick chat is asked to stop or be taken over.
fn quick_refusal(what: &str) -> CoreError {
    CoreError { code: -32602, message: format!("a quick chat cannot be {what}; start another with quick.new"), refusal: None }
}

/// A creation time that sorts in creation order (sessions made within the same second too).
fn now_rfc3339() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!("2026-11-20T12:00:00.{:09}Z", N.fetch_add(1, Ordering::Relaxed))
}

/// The panel fixtures the mock serves (`panel.fetch`).
const WEBGL_HTML: &str = include_str!("../panels/fixtures/webgl.html");
const BRIDGE_HTML: &str = include_str!("../panels/fixtures/bridge_test.html");

#[derive(Clone, Debug)]
pub struct MockOptions {
    /// Play live agent activity after a project opens. Off for deterministic screenshots.
    pub live: bool,
    /// Delay multiplier for scripted activity (1.0 = realistic pacing).
    pub pace: f64,
    /// Replace session s-2's transcript with a long synthetic one (virtualization check).
    pub long_transcript: Option<usize>,
    /// Start with no project open (first start).
    pub first_start: bool,
    /// Open projects as new ones: no cards, sessions, changesets or inbox items.
    pub empty_board: bool,
}

impl Default for MockOptions {
    fn default() -> Self {
        Self { live: true, pace: 1.0, long_transcript: None, first_start: false, empty_board: false }
    }
}

#[derive(Clone)]
pub struct MockCore {
    inner: Arc<Inner>,
}

struct Inner {
    options: MockOptions,
    state: Mutex<State>,
    subscribers: Mutex<Vec<Sender<CoreEvent>>>,
}

#[derive(Default)]
struct State {
    recent: Vec<RecentProject>,
    project: Option<ProjectInfo>,
    cards: Vec<Card>,
    sessions: Vec<Session>,
    changesets: Vec<Changeset>,
    inbox: Vec<InboxItem>,
    /// Per-session transcript with the project-wide event seq of each entry.
    transcripts: HashMap<SessionId, Vec<(i64, TranscriptEvent)>>,
    /// When live events were pushed (unix ms), by seq. Fixture history has none: its times are
    /// made up on fetch.
    times: HashMap<i64, i64>,
    /// Last event seq handed out (project-wide, like the core's event log).
    seq: i64,
    diffs: HashMap<ChangesetId, String>,
    /// Review guides written by `review.write_guide`, and why the last one failed.
    guides: HashMap<ChangesetId, ReviewGuide>,
    guide_errors: HashMap<ChangesetId, String>,
    agreement: WorkingAgreement,
    /// Bumped to cancel a session's running script (interrupt, take over).
    generation: HashMap<SessionId, u64>,
    next_id: u64,
    turns: usize,
    plugins: Vec<PluginInfo>,
    library: Vec<LibraryPlugin>,
    proposals: Vec<audit::Proposal>,
    skills: Vec<audit::SkillInfo>,
    checks: Vec<CheckEntry>,
    guidelines: Vec<GuidelineInfo>,
    manual: Option<ManualInfo>,
    init_outcomes: HashMap<SessionId, audit::InitOutcome>,
    init_status: InitStatusInfo,
    /// CLI sessions an import has read (`imported` in the next preview).
    imported: Vec<String>,
    /// Skill files saved through `skill.save` (otherwise the fixture files).
    skill_files: HashMap<String, Vec<audit::ProposalFile>>,
    /// Steps of audit/import sessions paused at their token limit, played on Continue.
    paused: HashMap<SessionId, Vec<Step>>,
    /// External MCP servers of the project.
    mcp: Vec<McpServerInfo>,
    /// Names of the secrets in the (fake) keychain. Values are never kept.
    mcp_secrets: std::collections::BTreeSet<String>,
    /// `.driver/manager.md`.
    manager_md: String,
    /// The project manager's reports, oldest first (as `events.query` returns them).
    manager_reports: Vec<ManagerReport>,
}

/// One step of scripted agent activity.
enum Step {
    Wait(u64),
    Event(TranscriptEvent),
    /// Streams `text` into assistant block `id` word by word.
    Stream { id: String, parent: Option<String>, text: String },
    State(SessionState),
    AskPermission(InboxItem),
    /// The agent asks the user (`AskUserQuestion` / plan approval): the item lands in the inbox
    /// and the session waits for the answer.
    AskQuestion(InboxItem),
    Notice(NoticeLevel, String),
    /// Audit/import sessions: tokens used so far; pauses the script at the limit.
    Gate(u64),
    /// Reverse mode: the session writes a card (agent-authored); `focus` makes it the card the
    /// session works on.
    CreateCard { draft: CardDraft, focus: bool },
    /// An audit files proposals (they land in the inbox).
    Proposals(Vec<audit::Proposal>),
    /// An import session's validated results.
    Outcome(Box<audit::InitOutcome>),
    /// The project manager reports to the user (`manage.report`).
    Report { summary: String, details: String, needs_user: bool },
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// What the real core would say about this event (the mock only has its transcript lines).
fn mock_signal(e: &TranscriptEvent) -> Option<Signal> {
    match e {
        TranscriptEvent::TurnEnded { usage } => Some(Signal::TurnEnded { completed: true, output_tokens: usage.output_tokens }),
        TranscriptEvent::System { text } if text.starts_with("Permission asked") => Some(Signal::Waiting),
        TranscriptEvent::System { text } if text.starts_with("Allowed") || text.starts_with("Denied") => Some(Signal::Answered),
        _ => None,
    }
}

impl MockCore {
    pub fn new(options: MockOptions) -> Self {
        let state = State {
            recent: if options.first_start { Vec::new() } else { fixtures::recent_projects() },
            next_id: 200,
            ..Default::default()
        };
        Self {
            inner: Arc::new(Inner { options, state: Mutex::new(state), subscribers: Mutex::new(Vec::new()) }),
        }
    }
}

impl Inner {
    fn emit(&self, event: CoreEvent) {
        let mut subs = self.subscribers.lock();
        subs.retain(|tx| tx.try_send(event.clone()).is_ok());
    }

    /// What `manager.get` answers.
    fn manager_info(&self) -> ManagerInfo {
        let st = self.state.lock();
        let root = st.project.as_ref().map(|p| p.root.clone()).unwrap_or_default();
        ManagerInfo {
            instructions: st.manager_md.clone(),
            path: MANAGER_INSTRUCTIONS_FILE.split('/').fold(root, |a, c| a.join(c)).display().to_string(),
            session: crate::model::manager::manager(&st.sessions).map(|s| s.id.clone()),
        }
    }

    fn guide_state(&self, changeset: &str) -> anyhow::Result<ReviewGuideState> {
        let st = self.state.lock();
        let Some(cs) = st.changesets.iter().find(|c| c.id == changeset) else {
            anyhow::bail!("unknown changeset {changeset}");
        };
        let guide = st.guides.get(changeset).cloned();
        Ok(ReviewGuideState {
            stale: guide.as_ref().is_some_and(|g| g.revision != cs.revision),
            guide,
            writing: false,
            error: st.guide_errors.get(changeset).cloned(),
        })
    }

    fn next_id(&self, prefix: &str) -> String {
        let mut st = self.state.lock();
        st.next_id += 1;
        format!("{prefix}-{}", st.next_id)
    }

    fn session(&self, id: &str) -> Option<Session> {
        self.state.lock().sessions.iter().find(|s| s.id == id).cloned()
    }

    fn update_session(&self, id: &str, f: impl FnOnce(&mut Session)) {
        let updated = {
            let mut st = self.state.lock();
            st.sessions.iter_mut().find(|s| s.id == id).map(|s| {
                f(s);
                s.clone()
            })
        };
        if let Some(s) = updated {
            self.emit(CoreEvent::SessionUpserted(s));
        }
    }

    fn update_card(&self, id: &str, f: impl FnOnce(&mut Card)) {
        let updated = {
            let mut st = self.state.lock();
            st.cards.iter_mut().find(|c| c.id == id).map(|c| {
                f(c);
                c.clone()
            })
        };
        if let Some(c) = updated {
            self.emit(CoreEvent::CardUpserted(c));
        }
    }

    /// Keeps a message's images as files (as the core keeps blobs) and shows them under it.
    fn push_images(&self, session: &str, message: &str, images: &[Attachment]) {
        if images.is_empty() {
            return;
        }
        let dir = fixtures::mock_blob_dir();
        std::fs::create_dir_all(&dir).ok();
        let files = images
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let ext = a.media_type.strip_prefix("image/").unwrap_or("png").replace("jpeg", "jpg");
                let path = dir.join(format!("{message}-{i}.{ext}"));
                std::fs::write(&path, &a.bytes).ok();
                ImageFile { path, media_type: a.media_type.clone() }
            })
            .collect();
        self.push_transcript(session, TranscriptEvent::Images { target: message.into(), images: files });
    }

    /// A project manager's report: a line in its transcript and an entry of the Manager view.
    fn push_report(&self, session: &str, summary: String, details: String, needs_user: bool) {
        let (seq, at_ms) = {
            let mut st = self.state.lock();
            st.seq += 1;
            (st.seq, now_ms())
        };
        let line = TranscriptEvent::AssistantText {
            id: format!("report{seq}"),
            parent: None,
            delta: super::convert::manager_report_markdown(&summary, &details, needs_user),
        };
        let report = ManagerReport { seq, session_id: session.to_string(), at_ms, summary, details, needs_user };
        {
            let mut st = self.state.lock();
            st.transcripts.entry(session.to_string()).or_default().push((seq, line.clone()));
            st.times.insert(seq, at_ms);
            st.manager_reports.push(report.clone());
        }
        self.emit(CoreEvent::Transcript { session_id: session.to_string(), seq, meta: EventMeta { at_ms, signal: None }, events: vec![line] });
        self.emit(CoreEvent::ManagerReport(report));
    }

    fn push_transcript(&self, session: &str, event: TranscriptEvent) {
        let turn_ended = matches!(event, TranscriptEvent::TurnEnded { .. });
        let seq = {
            let mut st = self.state.lock();
            if let TranscriptEvent::TurnEnded { usage } = &event {
                if let Some(s) = st.sessions.iter_mut().find(|s| s.id == session) {
                    s.usage.add(usage);
                }
            }
            st.seq += 1;
            let seq = st.seq;
            st.transcripts.entry(session.to_string()).or_default().push((seq, event.clone()));
            st.times.insert(seq, now_ms());
            seq
        };
        let meta = EventMeta { at_ms: now_ms(), signal: mock_signal(&event) };
        self.emit(CoreEvent::Transcript { session_id: session.to_string(), seq, meta, events: vec![event] });
        if turn_ended {
            // Usage changed.
            if let Some(s) = self.session(session) {
                self.emit(CoreEvent::SessionUpserted(s));
            }
        }
    }

    fn generation(&self, session: &str) -> u64 {
        *self.state.lock().generation.get(session).unwrap_or(&0)
    }

    fn cancel(&self, session: &str) {
        *self.state.lock().generation.entry(session.to_string()).or_default() += 1;
    }

    fn remove_inbox(&self, id: &str) -> Option<InboxItem> {
        let item = {
            let mut st = self.state.lock();
            let pos = st.inbox.iter().position(|i| i.id == id)?;
            Some(st.inbox.remove(pos))
        };
        if item.is_some() {
            self.emit(CoreEvent::InboxRemoved(id.to_string()));
        }
        item
    }

    fn remove_changeset(&self, id: &str) -> Option<Changeset> {
        let cs = {
            let mut st = self.state.lock();
            let pos = st.changesets.iter().position(|c| c.id == id)?;
            Some(st.changesets.remove(pos))
        };
        if cs.is_some() {
            self.emit(CoreEvent::ChangesetRemoved(id.to_string()));
        }
        cs
    }

    fn notice(&self, level: NoticeLevel, text: impl Into<String>) {
        self.emit(CoreEvent::Notice { level, text: text.into() });
    }

    fn apply_step(&self, session: &str, step: Step, gen: u64) -> bool {
        let pace = self.options.pace;
        let live = self.options.live;
        let sleep = |ms: u64| {
            if live {
                thread::sleep(Duration::from_millis((ms as f64 * pace) as u64));
            }
        };
        if self.generation(session) != gen {
            return false;
        }
        match step {
            Step::Wait(ms) => sleep(ms),
            Step::Event(e) => self.push_transcript(session, e),
            Step::Stream { id, parent, text } => {
                // Chunk by words, as a streaming backend would.
                let mut chunk = String::new();
                for (i, word) in text.split_inclusive(' ').enumerate() {
                    chunk.push_str(word);
                    if i % 3 == 2 {
                        if self.generation(session) != gen {
                            return false;
                        }
                        self.push_transcript(
                            session,
                            TranscriptEvent::AssistantText { id: id.clone(), parent: parent.clone(), delta: std::mem::take(&mut chunk) },
                        );
                        sleep(45);
                    }
                }
                if !chunk.is_empty() {
                    self.push_transcript(session, TranscriptEvent::AssistantText { id, parent, delta: chunk });
                }
            }
            Step::State(state) => self.update_session(session, |s| {
                s.state = state;
                if state.is_final() {
                    // The backend process is gone: no longer counted as running.
                    s.live = false;
                }
            }),
            Step::AskPermission(item) => {
                let id = item.id.clone();
                self.state.lock().inbox.push(item.clone());
                self.emit(CoreEvent::InboxUpserted(item));
                self.update_session(session, |s| {
                    s.state = SessionState::WaitingPermission;
                    s.pending_permission = Some(id);
                });
            }
            Step::AskQuestion(item) => {
                self.state.lock().inbox.push(item.clone());
                self.emit(CoreEvent::InboxUpserted(item));
                self.update_session(session, |s| s.state = SessionState::WaitingAnswer);
            }
            Step::Notice(level, text) => self.notice(level, text),
            Step::Gate(used) => {
                self.gate(session, used);
            }
            Step::CreateCard { draft, focus } => self.agent_card(session, draft, focus),
            Step::Proposals(list) => {
                for p in list {
                    self.add_proposal(p);
                }
            }
            Step::Outcome(outcome) => {
                // Skill proposals of an import go through the inbox like any other proposal.
                let fresh: Vec<audit::Proposal> = {
                    let st = self.state.lock();
                    outcome.skill_proposals.iter().filter(|p| !st.proposals.iter().any(|x| x.id == p.id)).cloned().collect()
                };
                for p in fresh {
                    self.add_proposal(p);
                }
                self.state.lock().init_outcomes.insert(session.to_string(), (*outcome).clone());
                self.emit(CoreEvent::InitOutcome { session_id: session.to_string(), outcome });
                self.set_init_status(|s| {
                    s.state = InitState::OutcomeReady;
                    s.completed_at = Some("2026-11-18T10:05:00Z".into());
                    s.runs += 1;
                });
            }
            Step::Report { summary, details, needs_user } => self.push_report(session, summary, details, needs_user),
        }
        true
    }

    /// Records `used` tokens of an audit or import session; at the limit the session pauses
    /// (returns true) until the user answers Continue or Stop.
    fn gate(&self, session: &str, used: u64) -> bool {
        let mut pause = false;
        self.update_session(session, |s| {
            if let Some(g) = &mut s.token_gate {
                g.used_tokens = used;
                if used >= g.limit_tokens {
                    g.pause = true;
                    pause = true;
                    s.state = SessionState::Idle;
                }
            }
        });
        if pause {
            self.push_transcript(session, TranscriptEvent::System { text: format!("Paused at the token limit ({} tokens used). Continue or stop.", crate::model::settings::fmt_number(used)) });
            if let Some(s) = self.session(session) {
                let item = InboxItem {
                    id: format!("in-gate-{session}"),
                    created: "just now".into(),
                    kind: InboxKind::TokenGate(TokenGateItem { session_id: s.id.clone(), session_title: s.title.clone(), status: s.token_gate }),
                    actions: vec![InboxAction::Continue, InboxAction::Stop],
                };
                {
                    let mut st = self.state.lock();
                    st.inbox.retain(|i| i.id != item.id);
                    st.inbox.push(item.clone());
                }
                self.emit(CoreEvent::InboxUpserted(item));
            }
        }
        pause
    }

    /// The project's audit/init token limit (`settings.audit.audit_token_limit`).
    fn audit_limit(&self) -> u64 {
        self.state.lock().project.as_ref().map(|p| p.settings.audit.audit_token_limit).unwrap_or(150_000)
    }

    fn set_init_status(&self, f: impl FnOnce(&mut InitStatusInfo)) {
        let status = {
            let mut st = self.state.lock();
            f(&mut st.init_status);
            st.init_status.clone()
        };
        self.emit(CoreEvent::InitStatus(status));
    }

    /// A card written by an init or audit session (agent-authored, linked to it). Init never
    /// creates cards past Ready.
    fn init_card(&self, session: &str, mut draft: CardDraft) -> CardId {
        if !matches!(draft.column, Some(Column::Backlog) | Some(Column::Ready)) {
            draft.column = Some(Column::Backlog);
        }
        let id = self.next_id("c");
        let column = draft.column.unwrap_or(Column::Backlog);
        let card = {
            let mut st = self.state.lock();
            let rank = st.cards.iter().filter(|c| c.column == column).map(|c| c.rank + 1).max().unwrap_or(0);
            let card = Card {
                id: id.clone(),
                title: draft.title,
                description_md: draft.description_md,
                acceptance_md: draft.acceptance_md,
                column,
                rank,
                // The user's cards: they chose them at confirm (core: `author: user`).
                agent_authored: false,
                session_id: None,
                created_by_session: Some(session.to_string()),
                follows: None,
                depends_on: draft.depends_on.unwrap_or_default(),
                parent: draft.parent.flatten(),
                model: draft.model.flatten(),
                effort: draft.effort.flatten(),
            };
            st.cards.push(card.clone());
            card
        };
        self.emit(CoreEvent::CardUpserted(card));
        id
    }

    /// Reverse mode: a card the session wrote, marked agent-authored and linked to it.
    fn agent_card(&self, session: &str, draft: CardDraft, focus: bool) {
        let id = self.next_id("c");
        let column = draft.column.unwrap_or(Column::Backlog);
        let card = {
            let mut st = self.state.lock();
            let rank = st.cards.iter().filter(|c| c.column == column).map(|c| c.rank + 1).max().unwrap_or(0);
            let card = Card {
                id: id.clone(),
                title: draft.title,
                description_md: draft.description_md,
                acceptance_md: draft.acceptance_md,
                column,
                rank,
                agent_authored: true,
                session_id: focus.then(|| session.to_string()),
                created_by_session: Some(session.to_string()),
                follows: None,
                depends_on: draft.depends_on.unwrap_or_default(),
                parent: draft.parent.flatten(),
                model: draft.model.flatten(),
                effort: draft.effort.flatten(),
            };
            st.cards.push(card.clone());
            card
        };
        self.emit(CoreEvent::CardUpserted(card.clone()));
        self.push_transcript(session, TranscriptEvent::System { text: format!("Created card {}: {}", card.id, card.title) });
        if focus {
            self.update_session(session, |s| {
                s.card_id = Some(id.clone());
                s.title = card.title.clone();
            });
        }
    }

    fn add_proposal(&self, p: audit::Proposal) {
        let item = InboxItem { id: format!("in-{}", p.id), created: "just now".into(), kind: InboxKind::Proposal(Box::new(p.clone())), actions: Vec::new() };
        {
            let mut st = self.state.lock();
            if let audit::ProposalTarget::Skill { name } = &p.target {
                if let Some(s) = st.skills.iter_mut().find(|s| &s.name == name && s.scope == audit::SkillScope::Project) {
                    s.pending_proposals.push(p.id.clone());
                }
            }
            st.proposals.retain(|x| x.id != p.id);
            st.proposals.push(p);
            st.inbox.retain(|i| i.id != item.id);
            st.inbox.push(item.clone());
        }
        self.emit(CoreEvent::InboxUpserted(item));
        self.emit(CoreEvent::InstructionsChanged);
    }

    fn upsert_plugin(&self, p: PluginInfo) {
        {
            let mut st = self.state.lock();
            match st.plugins.iter_mut().find(|x| x.name == p.name) {
                Some(slot) => *slot = p.clone(),
                None => st.plugins.push(p.clone()),
            }
        }
        self.emit(CoreEvent::PluginUpserted(Box::new(p)));
    }

    fn update_plugin(&self, name: &str, f: impl FnOnce(&mut PluginInfo)) -> Option<PluginInfo> {
        let updated = {
            let mut st = self.state.lock();
            st.plugins.iter_mut().find(|p| p.name == name).map(|p| {
                f(p);
                p.clone()
            })
        };
        if let Some(p) = &updated {
            self.emit(CoreEvent::PluginUpserted(Box::new(p.clone())));
        }
        updated
    }

    fn update_mcp(&self, name: &str, f: impl FnOnce(&mut McpServerInfo)) -> Option<McpServerInfo> {
        let updated = {
            let mut st = self.state.lock();
            st.mcp.iter_mut().find(|s| s.name == name).map(|s| {
                f(s);
                s.clone()
            })
        };
        if let Some(s) = &updated {
            self.emit(CoreEvent::McpUpserted(Box::new(s.clone())));
        }
        updated
    }

    /// Connects a server like the core does: `connecting`, then connected with its tools, or an
    /// error naming the first missing secret.
    fn connect_mcp(self: &Arc<Self>, name: &str) -> Option<McpServerInfo> {
        let starting = self.update_mcp(name, |s| {
            s.state = McpState::Connecting;
            s.error = None;
            s.pid = None;
        });
        let inner = self.clone();
        let name = name.to_string();
        let live = inner.options.live;
        let finish = move || {
            if live {
                thread::sleep(Duration::from_millis(900));
            }
            let set = inner.state.lock().mcp_secrets.clone();
            inner.update_mcp(&name, |s| {
                s.secrets = fixtures_mcp::secrets(&s.transport, &set);
                if let Some(missing) = s.secrets.iter().find(|x| !x.set) {
                    s.state = McpState::Error;
                    s.error = Some(format!("secret {} is not set (set it in Connections)", missing.name));
                    return;
                }
                if s.tools.is_empty() {
                    s.tools = fixtures_mcp::tools_for(&s.name);
                }
                s.tools_cached = false;
                s.est_tokens = s.tools.iter().map(|t| t.est_tokens).sum();
                s.state = McpState::Connected;
                s.pid = matches!(s.transport, McpTransport::Stdio { .. }).then_some(52_100);
            });
        };
        if live {
            thread::spawn(finish);
        } else {
            finish();
        }
        starting
    }

    /// Files the activation request of a pending plugin in the inbox.
    fn activation_item(&self, p: &PluginInfo) {
        let Some(req) = fixtures_plugins::activation_request(p) else { return };
        let item = InboxItem { id: format!("in-plugin-{}", p.name), created: "just now".into(), kind: InboxKind::PluginActivation(Box::new(req)), actions: vec![InboxAction::Dismiss] };
        {
            let mut st = self.state.lock();
            st.inbox.retain(|i| i.id != item.id);
            st.inbox.push(item.clone());
        }
        self.emit(CoreEvent::InboxUpserted(item));
    }

    /// An audit, import or extraction session (no card, read-only preset, token budget).
    fn tool_session(&self, title: &str, model: &str, scope: ToolScope) -> Session {
        let id = self.next_id("s");
        let root = self.state.lock().project.as_ref().map(|p| p.root.clone()).unwrap_or_default();
        let limit = self.audit_limit();
        let session = Session {
            id,
            card_id: None,
            title: title.into(),
            backend: Backend::ClaudeCode,
            preset: Preset::Advisor,
            model: model.into(),
            model_choice: Some(model.into()),
            effort: None,
            advisor_model: None,
            state: SessionState::Starting,
            workspace: root,
            branch: None,
            started: "just now".into(),
            created_at: now_rfc3339(),
            usage: Usage::default(),
            pending_permission: None,
            error: None,
            changeset_id: None,
            stopping: false,
            live: true,
            tool_scope: scope,
            parent_session: None,
            reverse: false,
            token_gate: Some(audit::TokenGateStatus { used_tokens: 0, limit_tokens: limit, pause: false }),
            permission_classifier: false,
            archived: false,
            usage_limit: None,
            goal: None,
        };
        self.state.lock().sessions.push(session.clone());
        self.emit(CoreEvent::SessionUpserted(session.clone()));
        session
    }

    /// The project's active quick chat (not archived, not finished).
    fn active_quick(&self) -> Option<Session> {
        self.state.lock().sessions.iter().filter(|s| s.is_quick() && !s.archived && s.state != SessionState::Finished).max_by(|a, b| a.created_at.cmp(&b.created_at)).cloned()
    }

    /// Archives a quick chat like the core: a running turn is cut off, open prompts go away.
    fn archive_quick(&self, id: &str) {
        self.cancel(id);
        self.withdraw_questions(id, "the quick chat was archived");
        let pending: Vec<InboxId> = self
            .state
            .lock()
            .inbox
            .iter()
            .filter(|i| matches!(&i.kind, InboxKind::Permission(p) if p.session_id == id))
            .map(|i| i.id.clone())
            .collect();
        for p in pending {
            self.remove_inbox(&p);
        }
        self.update_session(id, |s| {
            s.pending_permission = None;
            if s.state.is_active() {
                s.state = SessionState::Interrupted;
            }
            s.live = false;
            s.archived = true;
        });
    }

    /// One quick-chat turn, scripted like the core's fake backend: `@bash <command>` asks to run
    /// the command (Bash goes through the permission rules), `@ask` / `@plan` ask the user,
    /// anything else gets a short answer.
    fn quick_steps(&self, session: &Session, prompt: &str) -> Vec<Step> {
        if let Some(steps) = self.question_steps(&session.id, prompt) {
            return steps;
        }
        let turn = self.next_id("qt");
        let mut steps = vec![Step::State(SessionState::Running), Step::Wait(300)];
        if let Some(cmd) = prompt.trim().strip_prefix("@bash ").map(str::trim) {
            let input = serde_json::to_string_pretty(&json!({ "command": cmd })).unwrap_or_default();
            steps.push(Step::Stream { id: format!("live-{turn}"), parent: None, text: format!("Running `{cmd}`.") });
            steps.push(Step::Event(TranscriptEvent::ToolCallStarted { call_id: format!("call-{turn}"), parent: None, name: "Bash".into(), input: input.clone() }));
            steps.push(Step::AskPermission(InboxItem {
                id: self.next_id("in"),
                created: "just now".into(),
                kind: InboxKind::Permission(PermissionRequest {
                    session_id: session.id.clone(),
                    session_title: format!("Quick chat: {}", session.title),
                    tool: "Bash".into(),
                    input,
                    diff_preview: None,
                }),
                actions: vec![],
            }));
            return steps;
        }
        steps.push(Step::Stream { id: format!("live-{turn}"), parent: None, text: format!("(mock) You said: {}", prompt.trim()) });
        steps.push(Step::Event(TranscriptEvent::TurnEnded {
            usage: Usage { input_tokens: 1_200, output_tokens: 40, cache_read_tokens: 8_000, cost_usd: 0.004, duration_ms: 900 },
        }));
        steps.push(Step::State(SessionState::Idle));
        steps
    }

    /// Plays `steps` for `session` on a background thread (or inline when not live).
    fn play(self: &Arc<Self>, session: &str, steps: Vec<Step>) {
        let gen = self.generation(session);
        let this = self.clone();
        let name = format!("mock-{session}");
        let session = session.to_string();
        let run = move || {
            let mut steps = steps.into_iter();
            while let Some(step) = steps.next() {
                if let Step::Gate(used) = step {
                    if this.generation(&session) != gen {
                        break;
                    }
                    if this.gate(&session, used) {
                        let rest: Vec<Step> = steps.collect();
                        this.state.lock().paused.insert(session.clone(), rest);
                        break;
                    }
                    continue;
                }
                if !this.apply_step(&session, step, gen) {
                    break;
                }
            }
        };
        if self.options.live {
            thread::Builder::new().name(name).spawn(run).ok();
        } else {
            run();
        }
    }

    fn reply_steps(&self, prompt: &str) -> Vec<Step> {
        let turn = {
            let mut st = self.state.lock();
            st.turns += 1;
            st.turns
        };
        let (text, tools) = fixtures::scripted_reply(prompt, turn);
        let mut steps = vec![
            Step::State(SessionState::Running),
            Step::Wait(500),
            Step::Event(TranscriptEvent::Thinking {
                id: format!("live-th-{turn}"),
                parent: None,
                delta: "The user asked for a change. Find the code, change it, run the tests.".into(),
            }),
            Step::Wait(300),
            Step::Stream { id: format!("live-a-{turn}"), parent: None, text },
        ];
        for (call_id, name, input) in tools {
            steps.push(Step::Wait(250));
            steps.push(Step::Event(TranscriptEvent::ToolCallStarted { call_id: call_id.clone(), parent: None, name, input }));
            steps.push(Step::Wait(900));
            steps.push(Step::Event(TranscriptEvent::ToolCallFinished {
                call_id,
                result: "ok (mock result)".into(),
                is_error: false,
            }));
        }
        steps.push(Step::Stream { id: format!("live-b-{turn}"), parent: None, text: "Done. The change is in place and the tests pass.".into() });
        steps.push(Step::Event(TranscriptEvent::TurnEnded {
            usage: Usage { input_tokens: 21_400, output_tokens: 640, cache_read_tokens: 120_000, cost_usd: 0.07, duration_ms: 6_200 },
        }));
        steps.push(Step::State(SessionState::Idle));
        steps
    }

    /// `@ask`, `@ask {"questions": [...]}` or `@plan <plan>`: the agent asks the user, as the
    /// core's fake backend does. `None` for any other message.
    fn question_steps(&self, session: &str, prompt: &str) -> Option<Vec<Step>> {
        let t = prompt.trim();
        let (kind, rest) = match t.strip_prefix("@ask") {
            Some(r) => (QuestionKind::Ask, r.trim()),
            None => (QuestionKind::Plan, t.strip_prefix("@plan")?.trim()),
        };
        let (tool, input, questions, plan, lead) = match kind {
            QuestionKind::Ask => {
                let input = serde_json::from_str::<Value>(rest).ok().filter(|v| !mock_questions(v).is_empty()).unwrap_or_else(default_ask_input);
                let questions = mock_questions(&input);
                (MOCK_ASK_TOOL, input, questions, None, "Before I start I need a decision from you.")
            }
            QuestionKind::Plan => {
                let plan = if rest.is_empty() { DEFAULT_PLAN.to_string() } else { rest.to_string() };
                (MOCK_PLAN_TOOL, json!({ "plan": plan }), vec![mock_plan_question()], Some(plan), "Here is the plan. Approve it and I start.")
            }
        };
        let project_id = self.state.lock().project.as_ref().map(|p| p.id.clone()).unwrap_or_else(|| "prj-1".into());
        let n = self.next_id("q");
        let call_id = format!("tq-{n}");
        let req = QuestionRequest {
            id: driver_proto::ids::QuestionRequestId::new(n.clone()),
            project_id: driver_proto::ids::ProjectId::new(project_id),
            session_id: driver_proto::ids::SessionId::new(session),
            card_id: self.session(session).and_then(|s| s.card_id).map(driver_proto::ids::CardId::new),
            kind,
            tool_name: tool.into(),
            tool_use_id: Some(call_id.clone()),
            input: input.clone(),
            questions: questions.clone(),
            plan,
            plan_file: None,
            state: QuestionState::Pending,
            answers: Vec::new(),
            message: None,
            created: "2026-11-18T10:00:00.000Z".into(),
            resolved: None,
        };
        let item = InboxItem { id: format!("in-{n}"), created: "just now".into(), kind: InboxKind::Question(Box::new(req)), actions: vec![InboxAction::Dismiss] };
        let turn = self.next_id("qa");
        Some(vec![
            Step::State(SessionState::Running),
            Step::Wait(400),
            Step::Stream { id: format!("live-{turn}"), parent: None, text: lead.into() },
            Step::Wait(250),
            Step::Event(TranscriptEvent::ToolCallStarted {
                call_id,
                parent: None,
                name: tool.into(),
                input: serde_json::to_string_pretty(&input).unwrap_or_default(),
            }),
            Step::Event(TranscriptEvent::System { text: crate::core::convert::question_asked_line(kind, &questions) }),
            Step::AskQuestion(item),
        ])
    }

    /// Open questions of a session, as (inbox item id, question).
    fn open_questions(&self, session: &str) -> Vec<(InboxId, QuestionRequest)> {
        self.state
            .lock()
            .inbox
            .iter()
            .filter_map(|i| match &i.kind {
                InboxKind::Question(q) if q.session_id.0 == session => Some((i.id.clone(), (**q).clone())),
                _ => None,
            })
            .collect()
    }

    /// Interrupt, stop, take over: open questions are withdrawn (nobody answered).
    fn withdraw_questions(&self, session: &str, reason: &str) {
        for (item, q) in self.open_questions(session) {
            self.remove_inbox(&item);
            self.push_transcript(
                session,
                TranscriptEvent::System { text: crate::core::convert::question_resolved_line(q.kind, QuestionState::Cancelled, &[], Some(reason)) },
            );
        }
    }

    /// Live continuation of session s-1 after the project opens: fixes the failing test, then
    /// asks for permission to run the tests again.
    fn opening_script(&self) -> Vec<Step> {
        vec![
            Step::Wait(1200),
            Step::Event(TranscriptEvent::ToolCallStarted {
                call_id: "t8".into(),
                parent: None,
                name: "Edit".into(),
                input: "{\n  \"file_path\": \"crates/driver-git/src/retention.rs\",\n  \"old_string\": \"pinned.contains(&name)\",\n  \"new_string\": \"pinned.iter().any(|p| name.starts_with(p))\"\n}".into(),
            }),
            Step::Wait(700),
            Step::Event(TranscriptEvent::ToolCallFinished { call_id: "t8".into(), result: "Applied 1 edit".into(), is_error: false }),
            Step::Stream {
                id: "a6".into(),
                parent: None,
                text: "Fixed: a pinned ref is now matched by changeset-id prefix instead of the full ref name. Re-running the retention tests to confirm.".into(),
            },
            Step::Wait(400),
            Step::Event(TranscriptEvent::ToolCallStarted {
                call_id: "t9".into(),
                parent: None,
                name: "Bash".into(),
                input: "{\n  \"command\": \"cargo test -p driver-git retention\",\n  \"description\": \"Run retention tests\"\n}".into(),
            }),
            Step::AskPermission(InboxItem {
                id: "in-2".into(),
                created: "just now".into(),
                kind: InboxKind::Permission(PermissionRequest {
                    session_id: "s-1".into(),
                    session_title: "Retention: prune discarded changesets".into(),
                    tool: "Bash".into(),
                    input: "{\n  \"command\": \"cargo test -p driver-git retention\",\n  \"description\": \"Run retention tests\"\n}".into(),
                    diff_preview: None,
                }),
                actions: vec![],
            }),
        ]
    }

    /// An audit session: reads signals and events, pauses at the token limit, files a proposal.
    fn audit_steps(&self, hint: Option<&audit::Hint>) -> Vec<Step> {
        let brief = match hint {
            Some(h) => format!("Audit: {}\n\n{}\n\nEvidence: {} item(s). Propose changes to guidelines, skills, checks or the manual guide; every proposal cites evidence.", h.title, h.summary, h.evidence.len()),
            None => "Audit the project's instructions against the last sessions. Propose changes; every proposal cites evidence.".to_string(),
        };
        let n = self.next_id("prop");
        let mut proposal = fixtures_audit::proposals().into_iter().find(|p| p.id == "prop-3").expect("fixture");
        proposal.id = n;
        proposal.title = "rust-style: prefer `?` with context over match-and-return".into();
        proposal.content = audit::ProposalContent::Patch {
            edits: vec![audit::TextEdit { old: "- Keep modules under 800 lines.\n".into(), new: "- Keep modules under 800 lines.\n- Propagate errors with `?` and `.context(...)`; do not match and return.\n".into() }],
        };
        proposal.cost = audit::ContextCost { before_tokens: 42, after_tokens: 58, delta_tokens: 16 };
        let tool = |id: &str, name: &str, input: &str, result: &str| {
            vec![
                Step::Event(TranscriptEvent::ToolCallStarted { call_id: id.into(), parent: None, name: name.into(), input: input.into() }),
                Step::Wait(600),
                Step::Event(TranscriptEvent::ToolCallFinished { call_id: id.into(), result: result.into(), is_error: false }),
            ]
        };
        let mut steps = vec![Step::Wait(400), Step::Event(TranscriptEvent::UserMessage { id: "u1".into(), text: brief }), Step::State(SessionState::Running)];
        steps.push(Step::Event(TranscriptEvent::Thinking { id: "au-th".into(), parent: None, delta: "Start from the signals, then read the cited events.".into() }));
        steps.extend(tool("au1", "mcp__driver__audit_signals", "{}", "3 signals: 2 corrections (rust-style), 1 repetition"));
        steps.push(Step::Gate(38_400));
        steps.extend(tool("au2", "mcp__driver__audit_events", "{\n  \"session_id\": \"s-4\",\n  \"page\": 1\n}", "events 1180..1290 (4,000 tokens)"));
        steps.push(Step::Gate(97_100));
        steps.push(Step::Stream { id: "au-a1".into(), parent: None, text: "Both corrections ask for the same thing: error context instead of match-and-return. The guideline does not say it.".into() });
        steps.extend(tool("au3", "Read", "{\n  \"file_path\": \".driver/guidelines/rust-style.md\"\n}", "4 lines"));
        steps.push(Step::Gate(150_200));
        steps.extend(tool("au4", "mcp__driver__propose", "{\n  \"target\": {\"kind\": \"guideline\", \"name\": \"rust-style\"},\n  \"action\": \"edit\"\n}", "proposal filed"));
        steps.push(Step::Proposals(vec![proposal]));
        steps.push(Step::Gate(171_900));
        steps.push(Step::Stream { id: "au-a2".into(), parent: None, text: "Filed one proposal for the rust-style guideline. It is in your inbox.".into() });
        steps.push(Step::Event(TranscriptEvent::TurnEnded { usage: Usage { input_tokens: 171_900, output_tokens: 2_300, cache_read_tokens: 90_000, cost_usd: 0.61, duration_ms: 48_000 } }));
        steps.push(Step::State(SessionState::Finished));
        steps
    }

    /// Init mode: reads the CLI history (minus the excluded sessions), pauses at the limit, then
    /// reports its results.
    fn import_steps(&self, session: &str, read: &[CliSessionSummary]) -> Vec<Step> {
        let mut steps = vec![
            Step::Wait(400),
            Step::Event(TranscriptEvent::UserMessage { id: "u1".into(), text: format!("Import from Claude Code history: {} session(s). Suggest cards, skills and plugins with evidence; never mark anything done.", read.len()) }),
            Step::State(SessionState::Running),
        ];
        let mut used = 0u64;
        for (i, s) in read.iter().enumerate() {
            let id = format!("im{i}");
            steps.push(Step::Event(TranscriptEvent::ToolCallStarted {
                call_id: id.clone(),
                parent: None,
                name: "mcp__driver__history_read".into(),
                input: format!("{{\n  \"cli_session_id\": \"{}\"\n}}", s.id),
            }));
            steps.push(Step::Wait(350));
            steps.push(Step::Event(TranscriptEvent::ToolCallFinished { call_id: id, result: format!("{} messages, {} files (secrets redacted)", s.messages, s.files_touched.len()), is_error: false }));
            used += 4_000 + s.messages as u64 * 280;
            steps.push(Step::Gate(used));
        }
        // Over the limit once, so the pause prompt shows.
        steps.push(Step::Gate(used.max(150_400)));
        steps.push(Step::Stream { id: "im-a".into(), parent: None, text: "Read everything. 3 cards, 2 finished items, 2 skills and 1 plugin idea; details are in the results.".into() });
        steps.push(Step::Outcome(Box::new(fixtures_audit::init_outcome(session))));
        steps.push(Step::Event(TranscriptEvent::TurnEnded { usage: Usage { input_tokens: used, output_tokens: 3_100, cache_read_tokens: 40_000, cost_usd: 0.74, duration_ms: 61_000 } }));
        steps.push(Step::State(SessionState::Finished));
        steps
    }

    /// Reverse mode: the session writes its cards first, then works the first one.
    fn reverse_steps(&self, prompt: &str) -> Vec<Step> {
        let short: String = prompt.lines().next().unwrap_or("").chars().take(60).collect();
        let short = if short.trim().is_empty() { "New work".to_string() } else { short.trim().to_string() };
        let card = |title: String, column: Column, description: &str| CardDraft { title, description_md: description.into(), acceptance_md: String::new(), column: Some(column), ..Default::default() };
        let mut steps = vec![
            Step::Wait(400),
            Step::Event(TranscriptEvent::UserMessage { id: "u1".into(), text: prompt.to_string() }),
            Step::State(SessionState::Running),
            Step::Stream { id: "rv-a".into(), parent: None, text: "I'll split this into cards and start with the first one.".into() },
        ];
        let drafts = [
            (card(short.clone(), Column::InProgress, "The core change. Written from your prompt."), true),
            (card(format!("Tests: {short}"), Column::Ready, "Cover the change with tests."), false),
            (card(format!("Docs: {short}"), Column::Backlog, "Update the docs for the change."), false),
        ];
        for (i, (draft, focus)) in drafts.into_iter().enumerate() {
            let id = format!("rv{i}");
            steps.push(Step::Wait(500));
            steps.push(Step::Event(TranscriptEvent::ToolCallStarted {
                call_id: id.clone(),
                parent: None,
                name: "mcp__driver__card_create".into(),
                input: format!("{{\n  \"title\": {:?}\n}}", draft.title),
            }));
            steps.push(Step::CreateCard { draft, focus });
            steps.push(Step::Event(TranscriptEvent::ToolCallFinished { call_id: id, result: "card created".into(), is_error: false }));
        }
        steps.extend(self.reply_steps(&short));
        steps
    }
}

fn ready<T: Send + 'static>(value: anyhow::Result<T>) -> CoreResult<T> {
    futures::future::ready(value).boxed()
}

/// Transcript page size of the mock (small, so paging is exercised with `--long-transcript`).
const MOCK_PAGE: usize = 500;

// ---------------------------------------------------------------------------------------------
// Questions (`@ask` / `@plan` in a message, like the core's fake backend)

const MOCK_ASK_TOOL: &str = "AskUserQuestion";
const MOCK_PLAN_TOOL: &str = "ExitPlanMode";
const DEFAULT_PLAN: &str = "## Plan\n\n1. Add `retention.keep_days` to the project settings (default 30).\n2. Prune discarded changesets older than that on core start.\n3. Tests: prunes old refs, keeps pinned and recent ones.";

/// What `@ask` alone asks: one single-choice and one multiple-choice question.
fn default_ask_input() -> Value {
    json!({
        "questions": [
            {
                "question": "How should I fix the failing retention test?",
                "header": "Approach",
                "multiSelect": false,
                "options": [
                    { "label": "Minimal fix", "description": "Match pinned refs by prefix; no other changes." },
                    { "label": "Refactor", "description": "Move ref matching into one helper and use it everywhere." }
                ]
            },
            {
                "question": "What should I add while I am at it?",
                "header": "Extras",
                "multiSelect": true,
                "options": [
                    { "label": "Unit tests", "description": "Cover prefix matching." },
                    { "label": "Docs", "description": "Note the retention rule in docs/ARCHITECTURE.md." },
                    { "label": "Changelog", "description": "One line under Unreleased." }
                ]
            }
        ]
    })
}

/// The questions of an `AskUserQuestion` input (the CLI's camelCase field names).
fn mock_questions(input: &Value) -> Vec<Question> {
    input
        .get("questions")
        .and_then(Value::as_array)
        .map(|qs| {
            qs.iter()
                .filter_map(|q| {
                    let question = q.get("question").and_then(Value::as_str)?.trim().to_string();
                    let options = q
                        .get("options")
                        .and_then(Value::as_array)
                        .map(|os| {
                            os.iter()
                                .filter_map(|o| {
                                    Some(QuestionOption {
                                        label: o.get("label").and_then(Value::as_str)?.to_string(),
                                        description: o.get("description").and_then(Value::as_str).unwrap_or_default().to_string(),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(Question {
                        question,
                        header: q.get("header").and_then(Value::as_str).unwrap_or_default().to_string(),
                        options,
                        multi_select: q.get("multiSelect").and_then(Value::as_bool).unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn mock_plan_question() -> Question {
    Question {
        question: "Approve this plan?".into(),
        header: "Plan".into(),
        options: vec![
            QuestionOption { label: crate::core::convert::PLAN_APPROVE.into(), description: "Leave plan mode and start working on it.".into() },
            QuestionOption { label: crate::core::convert::PLAN_KEEP.into(), description: "Stay in plan mode; your note goes to the agent as feedback.".into() },
        ],
        multi_select: false,
    }
}

/// The core's checks on `question.answer` (one answer per question, known labels, one pick for
/// a single-choice question, nothing empty, no note with Approve).
fn mock_validate(q: &QuestionRequest, answers: &[QuestionAnswer]) -> Result<Vec<QuestionAnswer>, String> {
    if answers.len() != q.questions.len() {
        return Err(format!("expected {} answer(s), one per question, got {}", q.questions.len(), answers.len()));
    }
    let mut out = Vec::new();
    for (i, (question, a)) in q.questions.iter().zip(answers).enumerate() {
        let n = i + 1;
        if let Some(l) = a.selected.iter().find(|l| !question.options.iter().any(|o| o.label == **l)) {
            return Err(format!("question {n}: {l:?} is not one of its options"));
        }
        if !question.multi_select && a.selected.len() > 1 {
            return Err(format!("question {n} takes one option, got {}", a.selected.len()));
        }
        let a = QuestionAnswer { selected: a.selected.clone(), other: a.other.as_deref().map(str::trim).filter(|o| !o.is_empty()).map(str::to_string) };
        if a.is_empty() {
            return Err(format!("question {n} has no answer: pick an option or write one (or skip)"));
        }
        if q.kind == QuestionKind::Plan && a.selected.iter().any(|l| l == crate::core::convert::PLAN_APPROVE) && a.other.is_some() {
            return Err("Approve takes no note; to send feedback, pick \"Keep planning\"".into());
        }
        out.push(a);
    }
    Ok(out)
}

/// What the agent's tool call returns for a settled question, worded as Claude Code words it.
fn mock_question_result(q: &QuestionRequest, state: QuestionState, answers: &[QuestionAnswer], note: Option<&str>) -> (String, bool) {
    let note = note.map(str::trim).filter(|n| !n.is_empty()).map(|n| format!(" The user's note: {n}")).unwrap_or_default();
    match (q.kind, state) {
        (QuestionKind::Ask, QuestionState::Answered) => {
            let pairs: Vec<String> = q.questions.iter().zip(answers).map(|(q, a)| format!("\"{}\"=\"{}\"", q.question, a.text())).collect();
            (format!("Your questions have been answered: {}. You can now continue with these answers in mind.", pairs.join(", ")), false)
        }
        (QuestionKind::Plan, QuestionState::Answered) => {
            let a = answers.first().cloned().unwrap_or_default();
            if a.selected.iter().any(|l| l == crate::core::convert::PLAN_APPROVE) {
                ("User has approved exiting plan mode. You can now proceed.".into(), false)
            } else {
                let fb = a.other.map(|f| format!(" Their feedback: {f}")).unwrap_or_default();
                (format!("The user did not approve the plan; keep planning.{fb}"), true)
            }
        }
        (QuestionKind::Plan, _) => (format!("The user did not review the plan yet. Do not start implementing: stay in plan mode and end your turn.{note}"), true),
        (QuestionKind::Ask, _) => (format!("The user declined to answer. Proceed without these answers.{note}"), true),
    }
}

impl CoreClient for MockCore {
    fn subscribe(&self) -> Receiver<CoreEvent> {
        let (tx, rx) = smol::channel::unbounded();
        self.inner.subscribers.lock().push(tx);
        rx
    }

    fn connection(&self) -> Connection {
        Connection::Mock
    }

    fn recent_projects(&self) -> CoreResult<Vec<RecentProject>> {
        ready(Ok(self.inner.state.lock().recent.clone()))
    }

    fn init_git(&self, path: PathBuf) -> CoreResult<ProjectSnapshot> {
        self.open_project(path)
    }

    fn backends(&self) -> CoreResult<Vec<BackendStatus>> {
        ready(Ok(vec![BackendStatus {
            backend: Backend::ClaudeCode,
            available: true,
            version: Some("mock".into()),
            not_ready: None,
            efforts: Effort::ALL.to_vec(),
        }]))
    }

    fn open_project(&self, path: PathBuf) -> CoreResult<ProjectSnapshot> {
        let inner = &self.inner;
        if !path.exists() {
            return ready(Err(anyhow::anyhow!("{} does not exist", path.display())));
        }
        {
            let mut st = inner.state.lock();
            let project = fixtures::project(&path);
            // Quick chats outlive a reopen, as they outlive a restart of the real core.
            let same = st.project.as_ref().is_some_and(|p| p.root == project.root);
            let quick: Vec<(Session, Vec<(i64, TranscriptEvent)>)> = if same {
                st.sessions
                    .iter()
                    .filter(|s| s.is_quick())
                    .map(|s| (Session { state: if s.state.is_active() { SessionState::Interrupted } else { s.state }, ..s.clone() }, st.transcripts.get(&s.id).cloned().unwrap_or_default()))
                    .collect()
            } else {
                Vec::new()
            };
            st.recent.retain(|r| r.path != path);
            st.recent.insert(0, RecentProject { name: project.name.clone(), path: path.clone(), last_opened: "just now".into() });
            st.project = Some(project);
            st.cards = fixtures::cards();
            st.sessions = fixtures::sessions();
            st.changesets = fixtures::changesets();
            st.inbox = fixtures::inbox().into_iter().filter(|i| i.id != "in-2").collect();
            st.transcripts.clear();
            st.agreement = fixtures::agreement();
            st.manager_md = fixtures::manager_instructions();
            st.manager_reports.clear();
            for s in st.sessions.clone() {
                if s.is_manager() {
                    // Its turns, each ending in a report at the time it was made.
                    let mut numbered = Vec::new();
                    for turn in fixtures::manager_turns() {
                        let at = now_ms() - turn.minutes_ago * 60_000;
                        for (i, e) in turn.events.into_iter().enumerate() {
                            st.seq += 1;
                            let seq = st.seq;
                            st.times.insert(seq, at - 40_000 + i as i64 * 5_000);
                            numbered.push((seq, e));
                        }
                        st.seq += 1;
                        let seq = st.seq;
                        st.times.insert(seq, at);
                        let delta = super::convert::manager_report_markdown(turn.summary, turn.details, turn.needs_user);
                        numbered.push((seq, TranscriptEvent::AssistantText { id: format!("report{seq}"), parent: None, delta }));
                        st.manager_reports.push(ManagerReport {
                            seq,
                            session_id: s.id.clone(),
                            at_ms: at,
                            summary: turn.summary.into(),
                            details: turn.details.into(),
                            needs_user: turn.needs_user,
                        });
                        st.seq += 1;
                        let seq = st.seq;
                        st.times.insert(seq, at + 1_000);
                        numbered.push((seq, TranscriptEvent::TurnEnded { usage: Usage { input_tokens: 21_000, output_tokens: 640, cache_read_tokens: 90_000, cost_usd: 0.09, duration_ms: 18_000 } }));
                    }
                    st.transcripts.insert(s.id.clone(), numbered);
                    continue;
                }
                let events = match (&s.id[..], inner.options.long_transcript) {
                    ("s-2", Some(turns)) => fixtures::long_transcript(turns),
                    (id, _) => fixtures::transcript(id),
                };
                let mut numbered = Vec::with_capacity(events.len());
                for e in events {
                    st.seq += 1;
                    numbered.push((st.seq, e));
                }
                st.transcripts.insert(s.id.clone(), numbered);
            }
            st.diffs = st.changesets.iter().map(|c| (c.id.clone(), fixtures::diff_for(&c.id))).collect();
            // Plugins, audit and instructions.
            let (pid, root) = st.project.as_ref().map(|p| (p.id.clone(), p.root.display().to_string())).unwrap_or_default();
            st.plugins = fixtures_plugins::plugins(&pid, &root);
            st.library = fixtures_plugins::library();
            st.mcp = fixtures_mcp::servers(&pid, &root);
            st.mcp_secrets = fixtures_mcp::secrets_set();
            st.skills = fixtures_audit::skills();
            st.checks = fixtures_audit::checks();
            st.guidelines = fixtures_audit::guidelines();
            st.manual = Some(fixtures_audit::manual());
            st.proposals = fixtures_audit::proposals();
            st.init_outcomes.clear();
            st.init_status = InitStatusInfo::default();
            st.paused.clear();
            let mut extra = Vec::new();
            for p in st.plugins.iter().filter(|p| p.state == PluginState::Pending) {
                if let Some(req) = fixtures_plugins::activation_request(p) {
                    extra.push(InboxItem { id: format!("in-plugin-{}", p.name), created: "10 min ago".into(), kind: InboxKind::PluginActivation(Box::new(req)), actions: vec![InboxAction::Dismiss] });
                }
            }
            for s in &st.mcp {
                if let Some(req) = fixtures_mcp::request(s) {
                    extra.push(InboxItem { id: format!("in-mcp-{}", s.name), created: "5 min ago".into(), kind: InboxKind::McpApproval(Box::new(req)), actions: vec![InboxAction::Accept, InboxAction::Reject] });
                }
            }
            for h in fixtures_audit::hints() {
                extra.push(InboxItem { id: format!("in-{}", h.id), created: "1 h ago".into(), kind: InboxKind::Hint(Box::new(h)), actions: vec![InboxAction::StartAudit, InboxAction::Dismiss] });
            }
            for p in &st.proposals {
                extra.push(InboxItem { id: format!("in-{}", p.id), created: "30 min ago".into(), kind: InboxKind::Proposal(Box::new(p.clone())), actions: Vec::new() });
            }
            st.inbox.extend(extra);
            if inner.options.empty_board {
                st.cards.clear();
                st.sessions.clear();
                st.changesets.clear();
                st.inbox.clear();
                st.transcripts.clear();
                st.manager_reports.clear();
            }
            for (s, t) in quick {
                st.transcripts.insert(s.id.clone(), t);
                st.sessions.push(s);
            }
        }
        if inner.options.empty_board {
            // A new project: no opening session to play.
        } else if inner.options.live {
            inner.play("s-1", inner.opening_script());
        } else {
            // Deterministic: apply the end state of the opening script at once.
            for step in inner.opening_script() {
                inner.apply_step("s-1", step, 0);
            }
        }
        let st = inner.state.lock();
        ready(Ok(ProjectSnapshot {
            project: st.project.clone(),
            cards: st.cards.clone(),
            sessions: st.sessions.iter().filter(|s| !s.is_quick()).cloned().collect(),
            changesets: st.changesets.clone(),
            inbox: st.inbox.clone(),
            quick: quick_chats(&st.sessions),
        }))
    }

    fn update_project_settings(&self, settings: ProjectSettings) -> CoreResult<()> {
        let project = {
            let mut st = self.inner.state.lock();
            st.project.as_mut().map(|p| {
                p.settings = settings;
                p.clone()
            })
        };
        match project {
            Some(p) => {
                self.inner.emit(CoreEvent::ProjectUpdated(p));
                ready(Ok(()))
            }
            None => ready(Err(anyhow::anyhow!("no project open"))),
        }
    }

    fn create_card(&self, draft: CardDraft) -> CoreResult<CardId> {
        let deps = draft.depends_on.unwrap_or_default();
        if let Err(e) = crate::model::board::check_depends_on(&self.inner.state.lock().cards, None, &deps) {
            return ready(Err(anyhow::anyhow!(e)));
        }
        let parent = draft.parent.flatten();
        if let Some(p) = &parent {
            if let Err(e) = crate::model::board::check_parent(&self.inner.state.lock().cards, None, p) {
                return ready(Err(anyhow::anyhow!(e)));
            }
        }
        let model = draft.model.flatten().map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
        let id = self.inner.next_id("c");
        let column = draft.column.unwrap_or(Column::Backlog);
        let card = {
            let mut st = self.inner.state.lock();
            let rank = st.cards.iter().filter(|c| c.column == column).map(|c| c.rank + 1).max().unwrap_or(0);
            let card = Card {
                id: id.clone(),
                title: draft.title,
                description_md: draft.description_md,
                acceptance_md: draft.acceptance_md,
                column,
                rank,
                agent_authored: false,
                session_id: None,
                created_by_session: None,
                follows: None,
                depends_on: deps,
                parent,
                model,
                effort: draft.effort.flatten(),
            };
            st.cards.push(card.clone());
            card
        };
        self.inner.emit(CoreEvent::CardUpserted(card));
        ready(Ok(id))
    }

    fn update_card(&self, id: CardId, draft: CardDraft) -> CoreResult<()> {
        if draft.title.trim().is_empty() {
            return ready(Err(anyhow::anyhow!("a card needs a title")));
        }
        if let Some(deps) = &draft.depends_on {
            if let Err(e) = crate::model::board::check_depends_on(&self.inner.state.lock().cards, Some(&id), deps) {
                return ready(Err(anyhow::anyhow!(e)));
            }
        }
        if let Some(Some(p)) = &draft.parent {
            if let Err(e) = crate::model::board::check_parent(&self.inner.state.lock().cards, Some(&id), p) {
                return ready(Err(anyhow::anyhow!(e)));
            }
        }
        self.inner.update_card(&id, |c| {
            c.title = draft.title;
            c.description_md = draft.description_md;
            c.acceptance_md = draft.acceptance_md;
            if let Some(deps) = draft.depends_on {
                c.depends_on = deps;
            }
            if let Some(p) = draft.parent {
                c.parent = p;
            }
            if let Some(m) = draft.model {
                c.model = m.map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
            }
            if let Some(e) = draft.effort {
                c.effort = e;
            }
        });
        if let Some(column) = draft.column {
            return self.move_card(id, column, usize::MAX);
        }
        ready(Ok(()))
    }

    fn move_card(&self, id: CardId, column: Column, index: usize) -> CoreResult<()> {
        let changed = {
            let mut st = self.inner.state.lock();
            let Some(card) = st.cards.iter().find(|c| c.id == id).cloned() else {
                return ready(Err(anyhow::anyhow!("unknown card {id}")));
            };
            if column == Column::Done && card.column != Column::Done && card.agent_authored {
                // Trust boundary: Done is set by a merge or by the user; the user is moving it, so allow.
            }
            let mut target: Vec<Card> = st.cards.iter().filter(|c| c.column == column && c.id != id).cloned().collect();
            target.sort_by_key(|c| c.rank);
            let mut moved = card.clone();
            moved.column = column;
            let index = index.min(target.len());
            target.insert(index, moved);
            let mut changed = Vec::new();
            for (rank, c) in target.iter_mut().enumerate() {
                if c.rank != rank as i64 || c.id == id {
                    c.rank = rank as i64;
                    changed.push(c.clone());
                }
            }
            // Re-rank the source column too, so ranks stay dense.
            if card.column != column {
                let mut source: Vec<&mut Card> = st.cards.iter_mut().filter(|c| c.column == card.column && c.id != id).collect();
                source.sort_by_key(|c| c.rank);
                for (rank, c) in source.into_iter().enumerate() {
                    if c.rank != rank as i64 {
                        c.rank = rank as i64;
                        changed.push(c.clone());
                    }
                }
            }
            for c in &changed {
                if let Some(slot) = st.cards.iter_mut().find(|x| x.id == c.id) {
                    *slot = c.clone();
                }
            }
            changed
        };
        for c in changed {
            self.inner.emit(CoreEvent::CardUpserted(c));
        }
        ready(Ok(()))
    }

    fn delete_card(&self, id: CardId) -> CoreResult<()> {
        let removed = {
            let mut st = self.inner.state.lock();
            let busy = st.sessions.iter().any(|s| s.card_id.as_deref() == Some(id.as_str()) && s.state.is_active());
            if busy {
                return ready(Err(CoreError {
                    code: 1020,
                    message: "a session is still running on this card; stop it first".into(),
                    refusal: None,
                }
                .into()));
            }
            let before = st.cards.len();
            st.cards.retain(|c| c.id != id);
            before != st.cards.len()
        };
        if !removed {
            return ready(Err(anyhow::anyhow!("unknown card {id}")));
        }
        self.inner.emit(CoreEvent::CardRemoved(id.clone()));
        // Like the core: the deleted card leaves every `depends_on` naming it, and its steps lose
        // their parent.
        let touched: Vec<CardId> = self
            .inner
            .state
            .lock()
            .cards
            .iter()
            .filter(|c| c.depends_on.contains(&id) || c.parent.as_ref() == Some(&id))
            .map(|c| c.id.clone())
            .collect();
        for d in touched {
            self.inner.update_card(&d, |c| {
                c.depends_on.retain(|x| x != &id);
                if c.parent.as_ref() == Some(&id) {
                    c.parent = None;
                }
            });
        }
        ready(Ok(()))
    }

    fn agreement(&self) -> CoreResult<AgreementView> {
        let st = self.inner.state.lock();
        let id = st.project.as_ref().map(|p| p.id.clone()).unwrap_or_default();
        ready(Ok(fixtures::agreement_view(&id, &st.agreement)))
    }

    fn set_agreement(&self, agreement: WorkingAgreement) -> CoreResult<AgreementView> {
        let view = {
            let mut st = self.inner.state.lock();
            st.agreement = agreement.clone();
            let id = st.project.as_ref().map(|p| p.id.clone()).unwrap_or_default();
            fixtures::agreement_view(&id, &st.agreement)
        };
        self.inner.emit(CoreEvent::AgreementUpdated(agreement));
        ready(Ok(view))
    }

    fn start_session(&self, request: StartSession) -> CoreResult<SessionId> {
        let inner = &self.inner;
        let id = inner.next_id("s");
        let card = request.card_id.as_ref().and_then(|cid| inner.state.lock().cards.iter().find(|c| &c.id == cid).cloned());
        let root = inner.state.lock().project.as_ref().map(|p| p.root.clone()).unwrap_or_default();
        // Like the core: an orchestrator is an advisor on a card, one open per card.
        let orchestrate = request.orchestrate && card.is_some();
        if orchestrate {
            let running = inner.state.lock().sessions.iter().find(|s| s.is_orchestrator() && s.card_id == request.card_id && !s.state.is_final()).map(|s| s.id.clone());
            if let Some(o) = running {
                return ready(Err(anyhow::anyhow!("session {o} already runs the plan of this card; stop it first")));
            }
        }
        let mut request = request;
        if orchestrate {
            request.preset = Preset::Advisor;
            request.permission_classifier = None;
        }
        let implementer = request.preset == Preset::Implementer;
        let workspace = if implementer {
            dirs::data_dir().unwrap_or_default().join("agentic-driver").join("worktrees").join(&id)
        } else {
            root
        };
        let reverse = request.create_cards && card.is_none();
        // Like the core: only Pair and Implementer sessions use the classifier option.
        let project_classifier = inner.state.lock().project.as_ref().is_some_and(|p| p.settings.permission_classifier);
        let project_effort = inner.state.lock().project.as_ref().and_then(|p| p.settings.default_effort);
        let permission_classifier = request.permission_classifier.unwrap_or(project_classifier)
            && matches!(request.preset, Preset::Pair | Preset::Implementer);
        let model_choice = Some(request.model.clone()).filter(|m| !m.is_empty() && m != "default").or_else(|| card.as_ref().and_then(|c| c.model.clone()));
        let title = match (&card, reverse) {
            (Some(c), _) => c.title.clone(),
            (None, true) => request.extra_prompt.as_deref().and_then(|p| p.lines().next()).map(|l| l.chars().take(60).collect()).unwrap_or_else(|| "New session".into()),
            (None, false) => "Ad-hoc session".into(),
        };
        let session = Session {
            id: id.clone(),
            card_id: request.card_id.clone(),
            title: title.clone(),
            backend: request.backend,
            preset: request.preset,
            // Like the core: the session's own choice, then the card's, then the project's.
            model: model_choice.clone().unwrap_or_else(|| request.model.clone()),
            model_choice,
            effort: request.effort.or(card.as_ref().and_then(|c| c.effort)).or(project_effort),
            advisor_model: request.advisor_model.clone().filter(|a| !a.trim().is_empty()),
            state: SessionState::Starting,
            workspace,
            branch: implementer.then(|| format!("driver/{}", card.as_ref().map(|c| c.id.as_str()).unwrap_or(&id))),
            started: "just now".into(),
            created_at: now_rfc3339(),
            usage: Usage::default(),
            pending_permission: None,
            error: None,
            changeset_id: None,
            stopping: false,
            live: true,
            tool_scope: if orchestrate { ToolScope::Plan } else { ToolScope::Work },
            parent_session: None,
            reverse,
            token_gate: None,
            permission_classifier,
            archived: false,
            usage_limit: None,
            // Like the core: sent after the first turn, then reported back as set.
            goal: request.goal.as_deref().map(|g| g.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|g| !g.is_empty()).map(|condition| SessionGoal {
                condition,
                status: Some("not yet evaluated".into()),
                ..SessionGoal::default()
            }),
        };
        inner.state.lock().sessions.push(session.clone());
        inner.emit(CoreEvent::SessionUpserted(session));
        if reverse {
            let steps = inner.reverse_steps(request.extra_prompt.as_deref().unwrap_or(""));
            inner.play(&id, steps);
            return ready(Ok(id));
        }
        if let Some(card) = &card {
            inner.update_card(&card.id, |c| c.session_id = Some(id.clone()));
            if matches!(card.column, Column::Backlog | Column::Ready) {
                drop(self.move_card(card.id.clone(), Column::InProgress, 0));
            }
        }
        let mut prompt = match &card {
            Some(c) => format!("Work card {}: {}\n\n{}", c.id, c.title, c.description_md),
            None => String::new(),
        };
        if let Some(extra) = request.extra_prompt.filter(|s| !s.trim().is_empty()) {
            prompt.push_str("\n\n");
            prompt.push_str(&extra);
        }
        let mut steps = vec![Step::Wait(600), Step::Event(TranscriptEvent::UserMessage { id: "u1".into(), text: prompt.trim().to_string() })];
        steps.extend(inner.reply_steps(&title));
        inner.play(&id, steps);
        ready(Ok(id))
    }

    fn transcript(&self, session: SessionId, after_seq: Option<i64>) -> CoreResult<TranscriptPage> {
        let st = self.inner.state.lock();
        let after = after_seq.unwrap_or(0);
        let all = st.transcripts.get(&session).map(Vec::as_slice).unwrap_or(&[]);
        let rest: Vec<&(i64, TranscriptEvent)> = all.iter().filter(|(seq, _)| *seq > after).collect();
        let more = rest.len() > MOCK_PAGE;
        let events: Vec<(i64, TranscriptEvent)> = rest.into_iter().take(MOCK_PAGE).cloned().collect();
        let last_seq = if more { events.last().map(|(s, _)| *s).unwrap_or(after) } else { st.seq.max(after) };
        // Fixture history has no times: space it out over the minutes before now, a little
        // unevenly, so the Trails view has a pace to show.
        let n = all.len() as i64;
        let meta = events
            .iter()
            .map(|(seq, e)| {
                let ix = all.iter().position(|(s, _)| s == seq).unwrap_or(0) as i64;
                let made_up = now_ms() - (n - ix) * 2_500 - (seq * 7919 % 1_800);
                (*seq, EventMeta { at_ms: st.times.get(seq).copied().unwrap_or(made_up), signal: mock_signal(e) })
            })
            .collect();
        ready(Ok(TranscriptPage { events, meta, last_seq, more }))
    }

    fn send_message(&self, session: SessionId, text: String) -> CoreResult<()> {
        self.send_message_with(session, text, Vec::new())
    }

    fn send_message_with(&self, session: SessionId, text: String, images: Vec<Attachment>) -> CoreResult<()> {
        let inner = &self.inner;
        let Some(s) = inner.session(&session) else {
            return ready(Err(anyhow::anyhow!("unknown session {session}")));
        };
        if s.state == SessionState::WaitingPermission {
            return ready(Err(anyhow::anyhow!("answer the pending permission request first")));
        }
        if s.state == SessionState::WaitingAnswer {
            return ready(Err(anyhow::anyhow!("answer the agent's question first (or skip it)")));
        }
        inner.cancel(&session);
        let id = inner.next_id("u");
        inner.push_transcript(&session, TranscriptEvent::UserMessage { id: id.clone(), text: text.clone() });
        inner.push_images(&session, &id, &images);
        let steps = if s.is_quick() { inner.quick_steps(&s, &text) } else { inner.question_steps(&session, &text).unwrap_or_else(|| inner.reply_steps(&text)) };
        inner.play(&session, steps);
        ready(Ok(()))
    }

    fn set_session_options(
        &self,
        session: SessionId,
        model: Option<Option<String>>,
        effort: Option<Option<Effort>>,
        advisor: Option<Option<String>>,
    ) -> CoreResult<()> {
        let inner = &self.inner;
        let Some(s) = inner.session(&session) else {
            return ready(Err(anyhow::anyhow!("unknown session {session}")));
        };
        if s.state.is_final() {
            return ready(Err(CoreError { code: 1020, message: "the session has ended".into(), refusal: None }.into()));
        }
        inner.update_session(&session, |s| {
            if let Some(m) = model {
                let m = m.filter(|m| !m.trim().is_empty() && m != "default");
                s.model = m.clone().unwrap_or_else(|| "default".into());
                s.model_choice = m;
            }
            if let Some(e) = effort {
                s.effort = e;
            }
            if let Some(a) = advisor {
                s.advisor_model = a.filter(|a| !a.trim().is_empty());
            }
        });
        ready(Ok(()))
    }

    /// A canned answer after a moment; `@fail <why>` answers with an error.
    fn set_limit_action(&self, session: SessionId, action: LimitAction) -> CoreResult<()> {
        let inner = &self.inner;
        let Some(s) = inner.session(&session) else {
            return ready(Err(anyhow::anyhow!("unknown session {session}")));
        };
        if s.usage_limit.is_none() {
            return ready(Err(CoreError { code: 1020, message: "no usage limit stopped this session".into(), refusal: None }.into()));
        }
        inner.update_session(&session, |s| {
            if let Some(u) = s.usage_limit.as_mut() {
                u.action = action;
            }
        });
        ready(Ok(()))
    }

    /// Gives the message back for the composer and notes it in the transcript like the core
    /// (the mock has no files to restore).
    fn edit_from(&self, session: SessionId, seq: i64) -> CoreResult<EditFrom> {
        let inner = &self.inner;
        let Some(s) = inner.session(&session) else {
            return ready(Err(anyhow::anyhow!("unknown session {session}")));
        };
        if !s.can_edit_from() {
            return ready(Err(CoreError { code: 1020, message: "Edit from here needs an idle implementer in its own worktree".into(), refusal: None }.into()));
        }
        let (text, turn) = {
            let st = inner.state.lock();
            let events = st.transcripts.get(&session).map(Vec::as_slice).unwrap_or(&[]);
            let Some(ix) = events.iter().position(|(s, e)| *s == seq && matches!(e, TranscriptEvent::UserMessage { .. })) else {
                return ready(Err(CoreError { code: 1004, message: format!("no user message {seq} in this session"), refusal: None }.into()));
            };
            let TranscriptEvent::UserMessage { text, .. } = events[ix].1.clone() else { unreachable!() };
            let turns = events[..ix].iter().filter(|(_, e)| matches!(e, TranscriptEvent::TurnEnded { .. })).count() as u32;
            (text, (turns > 0).then_some(turns))
        };
        let note = turn.is_none().then(|| "This was the first message: the files are back at the session's base commit; the conversation is unchanged.".to_string());
        let line = super::convert::edit_from_line(turn, 0, 0, turn.is_some(), note.as_deref());
        inner.push_transcript(&session, TranscriptEvent::System { text: line });
        ready(Ok(EditFrom { draft: text, conversation_rewound: turn.is_some(), note }))
    }

    fn session_btw(&self, session: SessionId, question: String) -> CoreResult<String> {
        let inner = self.inner.clone();
        let Some(s) = inner.session(&session) else {
            return ready(Err(anyhow::anyhow!("unknown session {session}")));
        };
        if question.trim().is_empty() {
            return ready(Err(CoreError { code: -32602, message: "the side question is empty".into(), refusal: None }.into()));
        }
        let btw_id = inner.next_id("btw");
        let id = btw_id.clone();
        let finish = move || {
            if inner.options.live {
                thread::sleep(Duration::from_millis(1200));
            }
            let q = question.trim();
            let (text, error) = match q.strip_prefix("@fail") {
                Some(why) => (String::new(), Some(why.trim().to_string())),
                None => (
                    format!(
                        "**Side answer** about *{}*: the agent is working on it as asked.

- You asked: {q}
- Nothing was sent to the agent.",
                        s.title
                    ),
                    None,
                ),
            };
            inner.emit(CoreEvent::BtwDone(BtwAnswer { btw_id: id, session_id: s.id.clone(), text, cost_usd: 0.0021, error }));
        };
        if self.inner.options.live {
            thread::spawn(finish);
        } else {
            finish();
        }
        ready(Ok(btw_id))
    }

    fn quick_list(&self) -> CoreResult<QuickChats> {
        ready(Ok(quick_chats(&self.inner.state.lock().sessions)))
    }

    fn quick_send(&self, text: String, model: Option<String>, effort: Option<Effort>, advisor: Option<String>) -> CoreResult<SessionId> {
        self.quick_send_with(text, Vec::new(), model, effort, advisor)
    }

    fn quick_send_with(
        &self,
        text: String,
        images: Vec<Attachment>,
        model: Option<String>,
        effort: Option<Effort>,
        advisor: Option<String>,
    ) -> CoreResult<SessionId> {
        let inner = &self.inner;
        if text.trim().is_empty() && images.is_empty() {
            return ready(Err(CoreError { code: -32602, message: "empty message".into(), refusal: None }.into()));
        }
        let model = model.filter(|m| !m.trim().is_empty() && m != "default");
        if let Some(s) = inner.active_quick() {
            if model.is_some() || effort.is_some() || advisor.is_some() {
                let advisor = advisor.map(|a| Some(a).filter(|a| !a.trim().is_empty()));
                drop(self.set_session_options(s.id.clone(), model.map(Some), effort.map(Some), advisor));
            }
            let id = s.id.clone();
            if matches!(s.state, SessionState::Interrupted | SessionState::Failed) && images.is_empty() {
                // Like the core: a cut-off chat goes on through its resume.
                return self.resume_session(id.clone(), Some(text)).map(move |r| r.map(|()| id)).boxed();
            }
            return self.send_message_with(id.clone(), text, images).map(move |r| r.map(|()| id)).boxed();
        }
        // The first message starts the chat, in the checkout, with the Pair preset.
        let id = inner.next_id("s");
        let (root, branch, default_effort, default_advisor) = {
            let st = inner.state.lock();
            let p = st.project.as_ref();
            (
                p.map(|p| p.root.clone()).unwrap_or_default(),
                p.map(|p| p.base_branch.clone()),
                p.and_then(|p| p.settings.default_effort),
                p.and_then(|p| p.settings.default_advisor_model.clone()),
            )
        };
        let title: String = text.trim().lines().next().unwrap_or("").chars().take(60).collect();
        let session = Session {
            id: id.clone(),
            card_id: None,
            title,
            backend: Backend::ClaudeCode,
            preset: Preset::Pair,
            model: model.clone().unwrap_or_else(|| "default".into()),
            model_choice: model,
            effort: effort.or(default_effort),
            advisor_model: advisor.or(default_advisor).filter(|a| !a.trim().is_empty()),
            state: SessionState::Starting,
            workspace: root,
            branch,
            started: "just now".into(),
            created_at: now_rfc3339(),
            usage: Usage::default(),
            pending_permission: None,
            error: None,
            changeset_id: None,
            stopping: false,
            live: true,
            tool_scope: ToolScope::Quick,
            parent_session: None,
            reverse: false,
            token_gate: None,
            permission_classifier: false,
            archived: false,
            usage_limit: None,
            goal: None,
        };
        inner.state.lock().sessions.push(session.clone());
        inner.emit(CoreEvent::SessionUpserted(session.clone()));
        let uid = inner.next_id("u");
        inner.push_transcript(&id, TranscriptEvent::UserMessage { id: uid.clone(), text: text.clone() });
        inner.push_images(&id, &uid, &images);
        let steps = inner.quick_steps(&session, &text);
        inner.play(&id, steps);
        ready(Ok(id))
    }

    fn quick_new(&self) -> CoreResult<()> {
        if let Some(s) = self.inner.active_quick() {
            self.inner.archive_quick(&s.id);
        }
        ready(Ok(()))
    }

    fn quick_open(&self, session: SessionId) -> CoreResult<()> {
        let inner = &self.inner;
        let Some(s) = inner.session(&session).filter(|s| s.is_quick()) else {
            return ready(Err(CoreError { code: -32602, message: format!("{session} is not a quick chat of this project"), refusal: None }.into()));
        };
        if s.state == SessionState::Finished {
            return ready(Err(CoreError { code: 1020, message: "the chat has finished".into(), refusal: None }.into()));
        }
        if let Some(a) = inner.active_quick().filter(|a| a.id != session) {
            inner.archive_quick(&a.id);
        }
        inner.update_session(&session, |s| s.archived = false);
        ready(Ok(()))
    }

    fn interrupt(&self, session: SessionId) -> CoreResult<()> {
        let inner = &self.inner;
        inner.cancel(&session);
        inner.withdraw_questions(&session, "interrupted by the user");
        inner.push_transcript(&session, TranscriptEvent::System { text: "Interrupted by you".into() });
        inner.update_session(&session, |s| s.state = SessionState::Interrupted);
        ready(Ok(()))
    }

    fn stop_session(&self, session: SessionId, card_to: Option<Column>) -> CoreResult<()> {
        let inner = &self.inner;
        let Some(s) = inner.session(&session) else {
            return ready(Err(anyhow::anyhow!("unknown session {session}")));
        };
        if s.state.is_final() {
            return ready(Err(CoreError { code: 1020, message: "the session has already ended".into(), refusal: None }.into()));
        }
        if s.is_quick() {
            return ready(Err(quick_refusal("stopped").into()));
        }
        if inner.state.lock().paused.contains_key(&session) {
            // Paused at its token limit: Stop keeps what the session found.
            return self.gate_answer(&session, false);
        }
        inner.cancel(&session);
        let pending = s.pending_permission.clone();
        if let Some(p) = pending {
            inner.remove_inbox(&p);
        }
        inner.withdraw_questions(&session, "the session was stopped");
        inner.push_transcript(&session, TranscriptEvent::System { text: "Stopped by you".into() });
        // An implementer with work stays idle with its changeset queued (docs/RPC.md).
        let has_work = s.changeset_id.is_some();
        inner.update_session(&session, |s| {
            s.pending_permission = None;
            s.state = if has_work { SessionState::Idle } else { SessionState::Finished };
        });
        // Finished without work: its card leaves In progress for the column the user chose.
        if let (false, Some(card)) = (has_work, &s.card_id) {
            if inner.state.lock().cards.iter().any(|c| &c.id == card && c.column == Column::InProgress) {
                drop(self.move_card(card.clone(), card_to.unwrap_or(Column::Ready), 0));
            }
        }
        ready(Ok(()))
    }

    fn resume_session(&self, session: SessionId, text: Option<String>) -> CoreResult<()> {
        let inner = &self.inner;
        let Some(s) = inner.session(&session) else {
            return ready(Err(anyhow::anyhow!("unknown session {session}")));
        };
        if matches!(s.state, SessionState::Finished | SessionState::TakenOver) || s.state.is_active() {
            return ready(Err(CoreError { code: 1020, message: format!("a {} session cannot be resumed", s.state.label().to_lowercase()), refusal: None }.into()));
        }
        let failed: Vec<InboxId> = inner
            .state
            .lock()
            .inbox
            .iter()
            .filter(|i| matches!(&i.kind, InboxKind::FailedSession(f) if f.session_id == session))
            .map(|i| i.id.clone())
            .collect();
        for id in failed {
            inner.remove_inbox(&id);
        }
        inner.cancel(&session);
        inner.update_session(&session, |s| s.error = None);
        inner.push_transcript(&session, TranscriptEvent::System { text: "Resumed".into() });
        let prompt = text.filter(|t| !t.trim().is_empty());
        if let Some(t) = &prompt {
            let id = inner.next_id("u");
            inner.push_transcript(&session, TranscriptEvent::UserMessage { id, text: t.clone() });
        }
        let prompt = prompt.as_deref().unwrap_or("Continue where you left off");
        let steps = if s.is_quick() { inner.quick_steps(&s, prompt) } else { inner.reply_steps(prompt) };
        inner.play(&session, steps);
        ready(Ok(()))
    }

    fn take_over(&self, session: SessionId) -> CoreResult<HandoffBrief> {
        let inner = &self.inner;
        let Some(s) = inner.session(&session) else {
            return ready(Err(anyhow::anyhow!("unknown session {session}")));
        };
        if s.is_quick() {
            return ready(Err(quick_refusal("taken over").into()));
        }
        inner.cancel(&session);
        let asked: Vec<String> = inner.open_questions(&session).into_iter().map(|(_, q)| q.summary()).collect();
        inner.withdraw_questions(&session, "the user took over");
        inner.push_transcript(&session, TranscriptEvent::System { text: "Taken over: session interrupted, you are working by hand".into() });
        inner.update_session(&session, |s| s.state = SessionState::TakenOver);
        let card_title = s.card_id.as_ref().and_then(|cid| inner.state.lock().cards.iter().find(|c| &c.id == cid).map(|c| c.title.clone()));
        let mut brief = fixtures::handoff_brief(&s, card_title.as_deref());
        brief.open_permissions = inner
            .state
            .lock()
            .inbox
            .iter()
            .filter_map(|i| match &i.kind {
                InboxKind::Permission(p) if p.session_id == session => Some(format!("{}: {}", p.tool, first_line_of_json_value(&p.input))),
                _ => None,
            })
            .collect();
        brief.open_permissions.extend(asked.into_iter().map(|q| format!("Question to you: {q}")));
        ready(Ok(brief))
    }

    fn hand_back(&self, session: SessionId, note: String) -> CoreResult<()> {
        let inner = &self.inner;
        let text = if note.trim().is_empty() { "Handed back. I made changes by hand; check the workspace before continuing.".to_string() } else { format!("Handed back: {note}") };
        inner.push_transcript(&session, TranscriptEvent::System { text: "Handed back to the agent".into() });
        let id = inner.next_id("u");
        inner.push_transcript(&session, TranscriptEvent::UserMessage { id, text: text.clone() });
        let steps = inner.reply_steps(&text);
        inner.play(&session, steps);
        ready(Ok(()))
    }

    fn changeset_diff(&self, changeset: ChangesetId) -> CoreResult<ChangesetDiff> {
        match self.inner.state.lock().diffs.get(&changeset) {
            Some(d) => ready(Ok(ChangesetDiff { files: crate::model::diff::parse_unified(d) })),
            None => ready(Err(anyhow::anyhow!("unknown changeset {changeset}"))),
        }
    }

    fn review_guide(&self, changeset: ChangesetId) -> CoreResult<ReviewGuideState> {
        ready(self.inner.guide_state(&changeset))
    }

    /// One stop per file of the diff (a note on the first changed line), the last file as a
    /// mechanical change when there are several, and one open question. A changeset whose
    /// title contains "guide-fail" fails.
    fn write_review_guide(&self, changeset: ChangesetId) -> CoreResult<ReviewGuideState> {
        let inner = self.inner.clone();
        let Some(cs) = inner.state.lock().changesets.iter().find(|c| c.id == changeset).cloned() else {
            return ready(Err(anyhow::anyhow!("unknown changeset {changeset}")));
        };
        let files = crate::model::diff::parse_unified(inner.state.lock().diffs.get(&changeset).map(String::as_str).unwrap_or(""));
        let id = changeset.clone();
        let finish = move || {
            if inner.options.live {
                thread::sleep(Duration::from_millis(1500));
            }
            let n = files.len();
            let stops = files
                .iter()
                .enumerate()
                .map(|(i, f)| {
                    let lines: Vec<u32> = f.hunks.iter().flat_map(|h| h.lines.iter().filter_map(|l| l.new_no)).collect();
                    let first = f.hunks.iter().flat_map(|h| &h.lines).find(|l| l.kind == crate::model::diff::LineKind::Added).and_then(|l| l.new_no);
                    let (start, end) = (lines.iter().copied().min().unwrap_or(1), lines.iter().copied().max().unwrap_or(1));
                    let mechanical = n > 1 && i == n - 1;
                    GuideStop {
                        title: if mechanical { format!("Follow-up in {}", f.path()) } else { format!("What changed in {}", f.path()) },
                        summary: format!("Read `{}` first: the rest builds on it.", f.path()),
                        attention: if i == 0 { Attention::Risk } else if mechanical { Attention::None } else { Attention::Contract },
                        mechanical,
                        excerpts: vec![GuideExcerpt {
                            path: f.path().to_string(),
                            start_line: start,
                            end_line: end,
                            notes: first.map(|l| GuideLineNote { line: l, note: "The change starts here.".into() }).into_iter().collect(),
                        }],
                    }
                })
                .collect();
            let error = cs.title.contains("guide-fail").then(|| "the guide could not be read: the answer contains no JSON object".to_string());
            if error.is_none() {
                let guide = ReviewGuide {
                    changeset_id: id.clone().into(),
                    revision: cs.revision,
                    head_commit: String::new(),
                    created_at: "2026-11-30T12:00:00Z".into(),
                    stops,
                    questions: vec!["Is the empty case tested?".into()],
                    cost_usd: 0.012,
                };
                inner.state.lock().guides.insert(id.clone(), guide);
            }
            inner.state.lock().guide_errors.retain(|c, _| *c != id);
            if let Some(e) = &error {
                inner.state.lock().guide_errors.insert(id.clone(), e.clone());
            }
            inner.emit(CoreEvent::ReviewGuideDone { changeset_id: id, error });
        };
        let mut st = self.inner.guide_state(&changeset);
        if let Ok(s) = &mut st {
            s.writing = true;
            s.error = None;
        }
        if self.inner.options.live {
            thread::spawn(finish);
        } else {
            finish();
        }
        ready(st)
    }

    fn request_changes(&self, changeset: ChangesetId, comments: Vec<ReviewComment>, summary: Option<String>) -> CoreResult<()> {
        let inner = &self.inner;
        let Some(cs) = inner.remove_changeset(&changeset) else {
            return ready(Err(anyhow::anyhow!("unknown changeset {changeset}")));
        };
        let mut text = String::from("Changes requested in review:\n");
        if let Some(sum) = summary.filter(|s| !s.trim().is_empty()) {
            text.push_str(&format!("\n{sum}\n"));
        }
        for c in &comments {
            text.push_str(&format!("\n- {} {} (line {}): {}", c.file, c.hunk_header, c.new_line, c.text));
        }
        if let Some(card) = &cs.card_id {
            drop(self.move_card(card.clone(), Column::InProgress, 0));
        }
        let Some(session) = cs.session_id.clone() else {
            return ready(Err(anyhow::anyhow!("{changeset} has no session to send comments to")));
        };
        inner.push_transcript(&session, TranscriptEvent::UserMessage { id: inner.next_id("u"), text: text.clone() });
        let steps = inner.reply_steps("Address the review comments");
        inner.play(&session, steps);
        inner.notice(NoticeLevel::Info, format!("Sent {} comment(s) to the agent", comments.len()));
        ready(Ok(()))
    }

    fn save_user_edit(&self, changeset: ChangesetId, edit: LineEdit) -> CoreResult<()> {
        let inner = &self.inner;
        let updated = {
            let mut st = inner.state.lock();
            let Some(diff) = st.diffs.get(&changeset).cloned() else {
                return ready(Err(anyhow::anyhow!("unknown changeset {changeset}")));
            };
            match crate::model::diff::apply_line_edit(&diff, &edit) {
                Some(new_diff) => {
                    let (files, add, del) = fixtures::diff_stats(&new_diff);
                    st.diffs.insert(changeset.clone(), new_diff);
                    st.changesets.iter_mut().find(|c| c.id == changeset).map(|c| {
                        c.files_changed = files;
                        c.additions = add;
                        c.deletions = del;
                        c.revision += 1;
                        c.clone()
                    })
                }
                None => {
                    return ready(Err(CoreError {
                        code: 1041,
                        message: format!("line {} of {} changed since the diff was loaded", edit.new_line, edit.file),
                        refusal: Some(GitRefusal {
                            kind: "stale_edit".into(),
                            message: "The file changed since the diff was loaded; reload the review and edit again.".into(),
                            paths: vec![edit.file.clone()],
                            worktree: None,
                            detail: None,
                        }),
                    }
                    .into()))
                }
            }
        };
        if let Some(cs) = updated {
            inner.emit(CoreEvent::ChangesetUpserted(cs));
        }
        ready(Ok(()))
    }

    fn approve_and_merge(&self, changeset: ChangesetId, style: MergeStyle, message: Option<String>, _stash_overlap: bool) -> CoreResult<()> {
        let inner = &self.inner;
        let Some(cs) = inner.state.lock().changesets.iter().find(|c| c.id == changeset).cloned() else {
            return ready(Err(anyhow::anyhow!("unknown changeset {changeset}")));
        };
        if matches!(cs.mergeable, Mergeable::NeedsUpdate | Mergeable::Conflicts) {
            // As the core refuses it: `MergeConflicts` with the files.
            let message = format!("{} conflicts with main in {} file(s); nothing was merged.", cs.branch, cs.conflicts.len());
            return ready(Err(CoreError {
                code: 1033,
                message: message.clone(),
                refusal: Some(GitRefusal { kind: "conflicts".into(), message, paths: cs.conflicts.clone(), worktree: None, detail: None }),
            }
            .into()));
        }
        inner.remove_changeset(&changeset);
        if let Some(card) = &cs.card_id {
            drop(self.move_card(card.clone(), Column::Done, 0));
        }
        if let Some(sid) = &cs.session_id {
            inner.update_session(sid, |s| s.state = SessionState::Finished);
        }
        let subject = message.as_deref().and_then(|m| m.lines().next()).map(|l| format!(": \"{l}\"")).unwrap_or_default();
        inner.notice(NoticeLevel::Success, format!("Merged {} into main ({}){subject}", cs.branch, style.label().to_lowercase()));
        // Other changesets are re-tested against the new base.
        let others: Vec<Changeset> = inner.state.lock().changesets.clone();
        for mut other in others {
            if other.mergeable == Mergeable::Clean && other.files_changed > 2 {
                other.mergeable = Mergeable::NeedsUpdate;
                if let Some(slot) = inner.state.lock().changesets.iter_mut().find(|c| c.id == other.id) {
                    *slot = other.clone();
                }
                inner.emit(CoreEvent::ChangesetUpserted(other));
            }
        }
        ready(Ok(()))
    }

    fn discard(&self, changeset: ChangesetId, card_to: Option<Column>, _reason: Option<String>) -> CoreResult<()> {
        let inner = &self.inner;
        let Some(cs) = inner.remove_changeset(&changeset) else {
            return ready(Err(anyhow::anyhow!("unknown changeset {changeset}")));
        };
        if let Some(card) = &cs.card_id {
            drop(self.move_card(card.clone(), card_to.unwrap_or(Column::Ready), 0));
        }
        if let Some(sid) = &cs.session_id {
            inner.update_session(sid, |s| s.state = SessionState::Finished);
        }
        inner.notice(NoticeLevel::Info, format!("Discarded {}; kept as a hidden ref for 7 days", cs.branch));
        ready(Ok(()))
    }

    fn resolve_conflicts(&self, changeset: ChangesetId, note: Option<String>) -> CoreResult<SessionId> {
        let inner = self.inner.clone();
        let Some(mut cs) = inner.state.lock().changesets.iter().find(|c| c.id == changeset).cloned() else {
            return ready(Err(anyhow::anyhow!("unknown changeset {changeset}")));
        };
        if !matches!(cs.mergeable, Mergeable::NeedsUpdate | Mergeable::Conflicts) {
            return ready(Err(CoreError { code: 1020, message: format!("{} merges cleanly into main now; there is nothing to resolve", cs.branch), refusal: None }.into()));
        }
        let Some(session) = cs.session_id.clone() else {
            return ready(Err(CoreError { code: 1020, message: format!("{} has no session; merge main into it by hand or discard it", cs.branch), refusal: None }.into()));
        };
        // The prepared message, worded like the core's (`flow::resolve_conflicts_message`).
        let mut text = format!("`main` has moved on since your branch `{}` was cut, and your changes no longer merge cleanly into it.", cs.branch);
        if cs.conflicts.is_empty() {
            text.push_str(" Git did not name the conflicting files.\n");
        } else {
            text.push_str(" Conflicting files:\n");
            for p in &cs.conflicts {
                text.push_str(&format!("- `{p}`\n"));
            }
        }
        text.push_str("\nBring your branch up to date with `main`: in your worktree, run `git merge main`, resolve every conflict so that the intent of both sides is kept (your change and the change already on `main`), remove the conflict markers, then `git add` the files and commit the merge (`git commit --no-edit`). If the project has checks or tests, run them and fix what fails. Then end your turn: the updated branch goes back to review as a new revision.");
        if let Some(n) = note.filter(|n| !n.trim().is_empty()) {
            text.push_str(&format!("\n\nNote from the user: {n}"));
        }
        let id = inner.next_id("u");
        inner.update_session(&session, |s| s.state = SessionState::Running);
        inner.push_transcript(&session, TranscriptEvent::UserMessage { id, text });
        // The needs-update notice is answered.
        let notices: Vec<InboxId> = inner
            .state
            .lock()
            .inbox
            .iter()
            .filter(|i| matches!(&i.kind, InboxKind::Notice(n) if n.needs_update && n.changeset_id.as_deref() == Some(cs.id.as_str())))
            .map(|i| i.id.clone())
            .collect();
        for n in notices {
            inner.remove_inbox(&n);
        }
        let live = inner.options.live;
        let finish_session = session.clone();
        let finish = move || {
            if live {
                thread::sleep(Duration::from_millis(2500));
            }
            let session = finish_session;
            let reply = inner.next_id("a");
            inner.push_transcript(&session, TranscriptEvent::AssistantText { id: reply, parent: None, delta: "Merged main into the branch, kept both sides of each conflict, ran the tests (all pass) and committed the merge.".into() });
            cs.mergeable = Mergeable::Clean;
            cs.conflicts.clear();
            for check in &mut cs.checks {
                check.status = CheckStatus::Passed;
                check.summary = "passed after the update".into();
            }
            // The merge commit changed the branch: the diff changed.
            cs.revision += 1;
            if let Some(d) = inner.state.lock().diffs.get_mut(&cs.id) {
                *d = fixtures::rebased(d);
            }
            if let Some(slot) = inner.state.lock().changesets.iter_mut().find(|c| c.id == cs.id) {
                *slot = cs.clone();
            }
            inner.emit(CoreEvent::ChangesetUpserted(cs.clone()));
            inner.update_session(&session, |s| s.state = SessionState::InReview);
            inner.notice(NoticeLevel::Success, format!("{} is up to date with main; revision {} is in review", cs.branch, cs.revision));
        };
        if live {
            thread::spawn(finish);
        } else {
            finish();
        }
        ready(Ok(session))
    }

    fn answer_permission(&self, item: InboxId, decision: PermissionDecision, message: Option<String>) -> CoreResult<()> {
        let inner = &self.inner;
        let Some(removed) = inner.remove_inbox(&item) else {
            return ready(Err(anyhow::anyhow!("permission request {item} is no longer open")));
        };
        let InboxKind::Permission(req) = removed.kind else {
            return ready(Err(anyhow::anyhow!("{item} is not a permission request")));
        };
        let session = req.session_id.clone();
        let verdict = match decision {
            PermissionDecision::Allow => "Allowed",
            PermissionDecision::AllowForSession => "Allowed for this session",
            PermissionDecision::Deny => "Denied",
        };
        let mut note = format!("{verdict}: {}", req.tool);
        if let Some(m) = message.as_ref().filter(|m| !m.trim().is_empty()) {
            note.push_str(&format!(" with message \"{m}\""));
        }
        inner.push_transcript(&session, TranscriptEvent::System { text: note });
        inner.update_session(&session, |s| {
            s.pending_permission = None;
            s.state = SessionState::Running;
        });
        // Finish the call that was waiting.
        let call_id = inner.state.lock().transcripts.get(&session).and_then(|events| {
            let finished: Vec<&String> = events
                .iter()
                .filter_map(|(_, e)| match e {
                    TranscriptEvent::ToolCallFinished { call_id, .. } => Some(call_id),
                    _ => None,
                })
                .collect();
            events.iter().rev().find_map(|(_, e)| match e {
                TranscriptEvent::ToolCallStarted { call_id, .. } if !finished.contains(&call_id) => Some(call_id.clone()),
                _ => None,
            })
        });
        let mut steps = Vec::new();
        steps.push(Step::Wait(500));
        if let Some(call_id) = call_id {
            let (result, is_error) = match decision {
                PermissionDecision::Deny => (format!("Permission denied by the user{}", message.map(|m| format!(": {m}")).unwrap_or_default()), true),
                _ => ("running 3 tests\ntest retention::prunes_old_refs ... ok\ntest retention::keeps_recent_refs ... ok\ntest retention::keeps_referenced_refs ... ok\n\ntest result: ok. 3 passed".into(), false),
            };
            steps.push(Step::Event(TranscriptEvent::ToolCallFinished { call_id, result, is_error }));
        }
        let quick = inner.session(&session).is_some_and(|s| s.is_quick());
        let follow = match decision {
            PermissionDecision::Deny => "Understood, I won't do that. Tell me how you'd like to proceed.",
            _ if quick => "Done: the command ran and exited 0.",
            _ => "All green. The retention pass is ready for review.",
        };
        steps.push(Step::Stream { id: inner.next_id("a"), parent: None, text: follow.into() });
        steps.push(Step::Event(TranscriptEvent::TurnEnded {
            usage: Usage { input_tokens: 9_800, output_tokens: 210, cache_read_tokens: 64_000, cost_usd: 0.03, duration_ms: 3_100 },
        }));
        steps.push(Step::State(SessionState::Idle));
        steps.push(Step::Notice(NoticeLevel::Info, format!("{}: {}", req.session_title, verdict.to_lowercase())));
        inner.play(&session, steps);
        ready(Ok(()))
    }

    fn answer_question(&self, request: String, answers: Vec<QuestionAnswer>, skip: bool, message: Option<String>) -> CoreResult<()> {
        let inner = &self.inner;
        let open = inner.state.lock().inbox.iter().find_map(|i| match &i.kind {
            InboxKind::Question(q) if q.id.0 == request => Some((i.id.clone(), (**q).clone())),
            _ => None,
        });
        let Some((item, q)) = open else {
            return ready(Err(CoreError { code: 1020, message: format!("question {request} is no longer open"), refusal: None }.into()));
        };
        let (state, answers) = if skip {
            (QuestionState::Skipped, Vec::new())
        } else {
            match mock_validate(&q, &answers) {
                Ok(a) => (QuestionState::Answered, a),
                Err(m) => return ready(Err(CoreError { code: -32602, message: m, refusal: None }.into())),
            }
        };
        let note = if skip { message.as_deref() } else { None };
        inner.remove_inbox(&item);
        let session = q.session_id.0.clone();
        inner.push_transcript(&session, TranscriptEvent::System { text: crate::core::convert::question_resolved_line(q.kind, state, &answers, note) });
        inner.update_session(&session, |s| s.state = SessionState::Running);
        let (result, is_error) = mock_question_result(&q, state, &answers, note);
        let mut steps = vec![Step::Wait(300)];
        if let Some(call_id) = q.tool_use_id.clone() {
            steps.push(Step::Event(TranscriptEvent::ToolCallFinished { call_id, result, is_error }));
        }
        let follow = match (q.kind, state) {
            (QuestionKind::Ask, QuestionState::Answered) => {
                let picks: Vec<String> = answers.iter().map(QuestionAnswer::text).collect();
                format!("Going with {}. Starting now.", picks.join("; "))
            }
            (QuestionKind::Plan, QuestionState::Answered) if !is_error => "Plan approved. Starting with step 1.".to_string(),
            (QuestionKind::Plan, _) => "Understood, I stay in plan mode. Tell me how to go on.".to_string(),
            (QuestionKind::Ask, _) => "No answer, so I go with the minimal fix and say so in the summary.".to_string(),
        };
        steps.push(Step::Stream { id: inner.next_id("a"), parent: None, text: follow });
        steps.push(Step::Event(TranscriptEvent::TurnEnded {
            usage: Usage { input_tokens: 6_200, output_tokens: 140, cache_read_tokens: 40_000, cost_usd: 0.02, duration_ms: 2_400 },
        }));
        steps.push(Step::State(SessionState::Idle));
        inner.play(&session, steps);
        ready(Ok(()))
    }

    fn resolve_inbox(&self, item: InboxId, action: InboxAction) -> CoreResult<()> {
        let inner = &self.inner;
        let Some(open) = inner.state.lock().inbox.iter().find(|i| i.id == item).cloned() else {
            return ready(Err(anyhow::anyhow!("{item} is no longer open")));
        };
        if !open.actions.contains(&action) {
            return ready(Err(CoreError { code: -32602, message: format!("{action:?} does not apply to {item}"), refusal: None }.into()));
        }
        if action == InboxAction::Resume {
            if let InboxKind::FailedSession(f) = &open.kind {
                return self.resume_session(f.session_id.clone(), None);
            }
        }
        match (&open.kind, action) {
            (InboxKind::Hint(h), InboxAction::StartAudit) => {
                let run = RunSpec { backend: Backend::ClaudeCode, model: String::new() };
                return self.audit_start(AuditStart { hint_id: Some(h.id.clone()), ..AuditStart::general(run) }).map(|r| r.map(|_| ())).boxed();
            }
            (InboxKind::TokenGate(g), InboxAction::Continue) => return self.audit_continue(g.session_id.clone()),
            (InboxKind::TokenGate(g), InboxAction::Stop) => return self.stop_session(g.session_id.clone(), None),
            // Dismissing a question skips it: the agent is told the user declined to answer.
            (InboxKind::Question(q), InboxAction::Dismiss) => return self.answer_question(q.id.0.clone(), Vec::new(), true, None),
            // Accept approves exactly the definition the item shows; reject removes the request.
            (InboxKind::McpApproval(r), InboxAction::Accept) => return self.mcp_approve(r.name.clone(), Some(r.fingerprint.clone())).map(|r| r.map(|_| ())).boxed(),
            (InboxKind::McpApproval(r), InboxAction::Reject) => return self.mcp_remove(r.name.clone(), Some(McpScope::Project)),
            _ => {}
        }
        inner.remove_inbox(&item);
        match (&open.kind, action) {
            (InboxKind::Leftover(left), InboxAction::OpenAsReview) => {
                let id = inner.next_id("cs");
                let diff = fixtures::LEFTOVER_DIFF.to_string();
                let (files, add, del) = fixtures::diff_stats(&diff);
                let cs = Changeset {
                    id: id.clone(),
                    card_id: None,
                    session_id: None,
                    title: format!("Leftover {}", left.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()),
                    backend: Backend::ClaudeCode,
                    branch: left.branch.clone().unwrap_or_else(|| "(detached)".into()),
                    files_changed: files,
                    additions: add,
                    deletions: del,
                    checks: vec![CheckResult { name: "cargo test".into(), status: CheckStatus::NotRun, summary: "not run".into() }],
                    mergeable: Mergeable::Unknown,
                    conflicts: Vec::new(),
                    created: "recovered".into(),
                    revision: 1,
                    changes_requested: false,
                    audit_checks: None,
                    checks_running: false,
                    untested: None,
                    checks_revision: None,
                };
                {
                    let mut st = inner.state.lock();
                    st.diffs.insert(id, diff);
                    st.changesets.push(cs.clone());
                }
                inner.emit(CoreEvent::ChangesetUpserted(cs));
                inner.notice(NoticeLevel::Info, "Leftover opened as a review");
            }
            (InboxKind::Leftover(left), InboxAction::Keep) => inner.notice(NoticeLevel::Info, format!("Kept {}", left.path.display())),
            (InboxKind::Leftover(left), InboxAction::Delete) => inner.notice(NoticeLevel::Warning, format!("Deleted {}", left.path.display())),
            _ => {}
        }
        ready(Ok(()))
    }

    // -----------------------------------------------------------------------------------------
    // Plugins

    // -----------------------------------------------------------------------------------------
    // External MCP servers

    fn mcp_servers(&self) -> CoreResult<Vec<McpServerInfo>> {
        ready(Ok(self.inner.state.lock().mcp.clone()))
    }

    fn mcp_save(&self, scope: McpScope, server: McpServerConfig) -> CoreResult<McpServerInfo> {
        let inner = &self.inner;
        let name = server.name.trim().to_string();
        if !super::valid_mcp_name(&name) {
            return ready(Err(CoreError { code: -32602, message: format!("invalid server name {name:?}: lowercase letters, digits, - and _"), refusal: None }.into()));
        }
        let misplaced = match &server.transport {
            McpTransport::Stdio { command, args, cwd, .. } => command.contains("${secret:") || args.iter().any(|a| a.contains("${secret:")) || cwd.as_deref().is_some_and(|c| c.contains("${secret:")),
            McpTransport::Http { url, .. } => url.contains("${secret:"),
        };
        if misplaced {
            return ready(Err(CoreError { code: -32602, message: "${secret:NAME} is only allowed in env and header values".into(), refusal: None }.into()));
        }
        let (pid, set) = {
            let st = inner.state.lock();
            (st.project.as_ref().map(|p| p.id.clone()).unwrap_or_default(), st.mcp_secrets.clone())
        };
        let info = McpServerInfo {
            project_id: driver_proto::ProjectId::new(pid),
            name: name.clone(),
            scope,
            description: server.description,
            secrets: fixtures_mcp::secrets(&server.transport, &set),
            fingerprint: fixtures_mcp::fingerprint(&name, &server.transport),
            transport: server.transport,
            enabled: server.enabled,
            state: if server.enabled { McpState::Idle } else { McpState::Disabled },
            error: None,
            tools: Vec::new(),
            tools_cached: false,
            est_tokens: 0,
            calls: 0,
            result_tokens: 0,
            requested_by: None,
            pid: None,
            stderr_tail: None,
            log: None,
            updated: "just now".into(),
        };
        {
            let mut st = inner.state.lock();
            match st.mcp.iter_mut().find(|s| s.name == name) {
                Some(slot) => *slot = info.clone(),
                None => st.mcp.push(info.clone()),
            }
        }
        inner.emit(CoreEvent::McpUpserted(Box::new(info.clone())));
        inner.remove_inbox(&format!("in-mcp-{name}"));
        let info = if info.enabled { inner.connect_mcp(&name).unwrap_or(info) } else { info };
        ready(Ok(info))
    }

    fn mcp_remove(&self, name: String, _scope: Option<McpScope>) -> CoreResult<()> {
        let removed = {
            let mut st = self.inner.state.lock();
            let before = st.mcp.len();
            st.mcp.retain(|s| s.name != name);
            before != st.mcp.len()
        };
        if !removed {
            return ready(Err(CoreError { code: 1004, message: format!("no MCP server {name}"), refusal: None }.into()));
        }
        self.inner.remove_inbox(&format!("in-mcp-{name}"));
        self.inner.emit(CoreEvent::McpRemoved(name));
        ready(Ok(()))
    }

    fn mcp_set_enabled(&self, name: String, enabled: bool) -> CoreResult<McpServerInfo> {
        let updated = self.inner.update_mcp(&name, |s| {
            s.enabled = enabled;
            if s.state == McpState::Pending {
                return;
            }
            s.pid = None;
            s.error = None;
            if enabled {
                s.state = McpState::Idle;
                s.tools_cached = !s.tools.is_empty();
            } else {
                s.state = McpState::Disabled;
            }
        });
        ready(updated.ok_or_else(|| CoreError { code: 1004, message: format!("no MCP server {name}"), refusal: None }.into()))
    }

    fn mcp_approve(&self, name: String, fingerprint: Option<String>) -> CoreResult<McpServerInfo> {
        let inner = &self.inner;
        let Some(s) = inner.state.lock().mcp.iter().find(|s| s.name == name).cloned() else {
            return ready(Err(CoreError { code: 1004, message: format!("no MCP server {name}"), refusal: None }.into()));
        };
        if fingerprint.as_ref().is_some_and(|f| *f != s.fingerprint) {
            return ready(Err(CoreError { code: super::MCP_CHANGED, message: format!("{name} changed since it was shown; review it again"), refusal: None }.into()));
        }
        inner.remove_inbox(&format!("in-mcp-{name}"));
        inner.update_mcp(&name, |s| {
            s.requested_by = None;
            s.state = if s.enabled { McpState::Idle } else { McpState::Disabled };
        });
        let info = if s.enabled { inner.connect_mcp(&name) } else { inner.state.lock().mcp.iter().find(|s| s.name == name).cloned() };
        ready(info.ok_or_else(|| anyhow::anyhow!("no MCP server {name}")))
    }

    fn mcp_reconnect(&self, name: String) -> CoreResult<McpServerInfo> {
        let inner = &self.inner;
        let Some(s) = inner.state.lock().mcp.iter().find(|s| s.name == name).cloned() else {
            return ready(Err(CoreError { code: 1004, message: format!("no MCP server {name}"), refusal: None }.into()));
        };
        if matches!(s.state, McpState::Pending | McpState::Disabled) {
            return ready(Err(CoreError { code: 1020, message: format!("{name} is {}", s.state.as_str()), refusal: None }.into()));
        }
        ready(inner.connect_mcp(&name).ok_or_else(|| anyhow::anyhow!("no MCP server {name}")))
    }

    fn mcp_secret_set(&self, name: String, value: String) -> CoreResult<McpSecret> {
        // The mock keychain keeps the name only; the value is dropped here.
        drop(value);
        if !super::valid_secret_name(&name) {
            return ready(Err(CoreError { code: -32602, message: format!("invalid secret name {name:?}"), refusal: None }.into()));
        }
        let inner = &self.inner;
        let (set, users) = {
            let mut st = inner.state.lock();
            st.mcp_secrets.insert(name.clone());
            let users: Vec<(String, bool)> = st
                .mcp
                .iter()
                .filter(|s| s.secrets.iter().any(|x| x.name == name))
                .map(|s| (s.name.clone(), matches!(s.state, McpState::Error | McpState::Connected | McpState::Connecting)))
                .collect();
            (st.mcp_secrets.clone(), users)
        };
        // Like the core: connections that use it are dropped; failed or live ones connect again.
        for (server, again) in users {
            inner.update_mcp(&server, |s| s.secrets = fixtures_mcp::secrets(&s.transport, &set));
            if again {
                inner.connect_mcp(&server);
            }
        }
        ready(Ok(McpSecret { name, set: true }))
    }

    fn mcp_secret_delete(&self, name: String) -> CoreResult<McpSecret> {
        let inner = &self.inner;
        let (set, users) = {
            let mut st = inner.state.lock();
            st.mcp_secrets.remove(&name);
            let users: Vec<String> = st.mcp.iter().filter(|s| s.secrets.iter().any(|x| x.name == name)).map(|s| s.name.clone()).collect();
            (st.mcp_secrets.clone(), users)
        };
        for server in users {
            inner.update_mcp(&server, |s| s.secrets = fixtures_mcp::secrets(&s.transport, &set));
        }
        ready(Ok(McpSecret { name, set: false }))
    }

    fn mcp_secret_status(&self, names: Vec<String>) -> CoreResult<Vec<McpSecret>> {
        let st = self.inner.state.lock();
        ready(Ok(names.into_iter().map(|name| McpSecret { set: st.mcp_secrets.contains(&name), name }).collect()))
    }

    fn plugins(&self) -> CoreResult<Vec<PluginInfo>> {
        ready(Ok(self.inner.state.lock().plugins.clone()))
    }

    fn plugin_activate(&self, name: String, fingerprint: Option<String>) -> CoreResult<PluginInfo> {
        let inner = &self.inner;
        let Some(p) = inner.state.lock().plugins.iter().find(|p| p.name == name).cloned() else {
            return ready(Err(anyhow::anyhow!("unknown plugin {name}")));
        };
        if p.state == PluginState::Invalid {
            return ready(Err(CoreError { code: -32000, message: format!("{name} has an invalid manifest; fix plugin.toml first"), refusal: None }.into()));
        }
        if let Some(fp) = &fingerprint {
            if *fp != p.fingerprint {
                return ready(Err(CoreError { code: -32000, message: format!("{name} changed since you looked at it; review it again"), refusal: None }.into()));
            }
        }
        inner.remove_inbox(&format!("in-plugin-{name}"));
        let tools = match name.as_str() {
            "ticket-lookup" => vec![PluginTool { name: "lookup".into(), description: "Look up a Linear ticket by key, e.g. ENG-123.".into(), est_tokens: 74, model_visible: true, app_visible: true, resource_uri: Some("ui://ticket-lookup/tickets.html".into()) }],
            "db-browser" => vec![
                PluginTool { name: "tables".into(), description: "List tables with row counts.".into(), est_tokens: 52, model_visible: true, app_visible: true, resource_uri: None },
                PluginTool { name: "query".into(), description: "Run a read-only SQL query (LIMIT 200 enforced).".into(), est_tokens: 118, model_visible: true, app_visible: true, resource_uri: Some("ui://db-browser/tables.html".into()) },
            ],
            _ => p.tools.clone(),
        };
        let updated = inner.update_plugin(&name, |p| {
            p.state = PluginState::Active;
            p.approved = true;
            p.changes.clear();
            p.error = None;
            p.stderr_tail = None;
            p.pid = Some(40_000 + (p.name.len() as u32) * 37);
            if p.tools.is_empty() || name == "db-browser" {
                p.tools = tools;
            }
        });
        inner.notice(NoticeLevel::Success, format!("{name} activated"));
        ready(updated.ok_or_else(|| anyhow::anyhow!("unknown plugin")))
    }

    fn plugin_disable(&self, name: String) -> CoreResult<PluginInfo> {
        let updated = self.inner.update_plugin(&name, |p| {
            p.state = PluginState::Disabled;
            p.pid = None;
        });
        ready(updated.ok_or_else(|| anyhow::anyhow!("unknown plugin {name}")))
    }

    fn plugin_restart(&self, name: String) -> CoreResult<PluginInfo> {
        let inner = self.inner.clone();
        let Some(p) = inner.state.lock().plugins.iter().find(|p| p.name == name).cloned() else {
            return ready(Err(anyhow::anyhow!("unknown plugin {name}")));
        };
        if !p.approved {
            return ready(Err(CoreError { code: -32000, message: format!("{name} is not activated"), refusal: None }.into()));
        }
        let starting = inner.update_plugin(&name, |p| {
            p.state = PluginState::Starting;
            p.pid = None;
        });
        let live = inner.options.live;
        let finish = move || {
            if live {
                thread::sleep(Duration::from_millis(1500));
            }
            let fails = name == "screenshot-diff";
            inner.update_plugin(&name, |p| {
                if fails {
                    p.state = PluginState::Failed;
                    p.restarts += 1;
                } else {
                    p.state = PluginState::Active;
                    p.pid = Some(41_500);
                    p.error = None;
                }
            });
            if !fails {
                inner.emit(CoreEvent::PanelReload { plugin: name.clone() });
            }
        };
        if live {
            thread::spawn(finish);
        } else {
            finish();
        }
        ready(starting.ok_or_else(|| anyhow::anyhow!("unknown plugin")))
    }

    fn plugin_remove(&self, name: String) -> CoreResult<()> {
        let removed = {
            let mut st = self.inner.state.lock();
            let before = st.plugins.len();
            st.plugins.retain(|p| p.name != name);
            for l in st.library.iter_mut().filter(|l| l.name == name) {
                l.in_project = false;
            }
            before != st.plugins.len()
        };
        if !removed {
            return ready(Err(anyhow::anyhow!("unknown plugin {name}")));
        }
        self.inner.remove_inbox(&format!("in-plugin-{name}"));
        self.inner.emit(CoreEvent::PluginRemoved(name.clone()));
        self.inner.notice(NoticeLevel::Info, format!("Removed {name} from the project"));
        ready(Ok(()))
    }

    fn plugin_library(&self) -> CoreResult<Vec<LibraryPlugin>> {
        ready(Ok(self.inner.state.lock().library.clone()))
    }

    fn plugin_promote(&self, name: String) -> CoreResult<LibraryPlugin> {
        let inner = &self.inner;
        let Some(p) = inner.state.lock().plugins.iter().find(|p| p.name == name).cloned() else {
            return ready(Err(anyhow::anyhow!("unknown plugin {name}")));
        };
        let entry = LibraryPlugin {
            name: p.name.clone(),
            description: p.description.clone(),
            dir: format!(r"C:\Users\nikla\AppData\Local\agentic-driver\library\plugins\{}", p.name),
            manifest: p.manifest.clone(),
            fingerprint: p.fingerprint.clone(),
            files: p.files.clone(),
            updated: "2026-11-17T10:00:00Z".into(),
            in_project: true,
            newer: false,
        };
        {
            let mut st = inner.state.lock();
            st.library.retain(|l| l.name != name);
            st.library.push(entry.clone());
        }
        inner.update_plugin(&name, |p| {
            p.library = Some(driver_proto::gateway::LibraryLink { in_library: true, newer: false, library_fingerprint: Some(p.fingerprint.clone()), library_updated: Some(entry.updated.clone()) });
        });
        inner.notice(NoticeLevel::Success, format!("{name} copied to your library"));
        ready(Ok(entry))
    }

    fn plugin_library_add(&self, name: String) -> CoreResult<PluginInfo> {
        let inner = &self.inner;
        let Some(entry) = inner.state.lock().library.iter().find(|l| l.name == name).cloned() else {
            return ready(Err(anyhow::anyhow!("{name} is not in the library")));
        };
        if inner.state.lock().plugins.iter().any(|p| p.name == name) {
            return ready(Err(CoreError { code: -32000, message: format!("the project already has a plugin named {name}"), refusal: None }.into()));
        }
        let (pid, root) = inner.state.lock().project.as_ref().map(|p| (p.id.clone(), p.root.display().to_string())).unwrap_or_default();
        let manifest = driver_proto::gateway::PluginManifest {
            name: name.clone(),
            description: entry.description.clone(),
            server: driver_proto::gateway::PluginServer { command: "node".into(), args: vec!["server.mjs".into()], cwd: None },
            panels: Vec::new(),
            capabilities: PluginCapabilities { network: vec!["jira.example.com".into()], paths: Vec::new(), env: vec!["JIRA_TOKEN".into()] },
        };
        let p = PluginInfo {
            project_id: pid.as_str().into(),
            name: name.clone(),
            description: entry.description.clone(),
            state: PluginState::Pending,
            manifest: Some(manifest),
            dir: format!(r"{root}\.driver\plugins\{name}"),
            approved: false,
            changes: Vec::new(),
            tools: Vec::new(),
            error: None,
            stderr_tail: None,
            log: None,
            restarts: 0,
            pid: None,
            fingerprint: entry.fingerprint.clone(),
            files: entry.files.clone(),
            library: Some(driver_proto::gateway::LibraryLink { in_library: true, newer: false, library_fingerprint: Some(entry.fingerprint.clone()), library_updated: Some(entry.updated.clone()) }),
            updated: "2026-11-17T10:00:00Z".into(),
        };
        for l in inner.state.lock().library.iter_mut().filter(|l| l.name == name) {
            l.in_project = true;
        }
        inner.upsert_plugin(p.clone());
        inner.activation_item(&p);
        inner.notice(NoticeLevel::Info, format!("{name} added; activate it from the inbox"));
        ready(Ok(p))
    }

    fn plugin_library_update(&self, name: String) -> CoreResult<PluginInfo> {
        let inner = &self.inner;
        let Some(entry) = inner.state.lock().library.iter().find(|l| l.name == name).cloned() else {
            return ready(Err(anyhow::anyhow!("{name} is not in the library")));
        };
        let updated = inner.update_plugin(&name, |p| {
            p.state = PluginState::Pending;
            p.approved = false;
            p.pid = None;
            p.fingerprint = entry.fingerprint.clone();
            p.files = entry.files.clone();
            p.changes = vec!["files: replaced by the library copy".into(), "panels: + preview (ui://release-notes/preview.html)".into()];
            p.library = Some(driver_proto::gateway::LibraryLink { in_library: true, newer: false, library_fingerprint: Some(entry.fingerprint.clone()), library_updated: Some(entry.updated.clone()) });
        });
        for l in inner.state.lock().library.iter_mut().filter(|l| l.name == name) {
            l.newer = false;
        }
        if let Some(p) = &updated {
            inner.activation_item(p);
        }
        ready(updated.ok_or_else(|| anyhow::anyhow!("unknown plugin {name}")))
    }

    fn plugin_file(&self, from: PluginFiles, file: driver_proto::gateway::PluginFile) -> CoreResult<String> {
        // The mock's plugin folders do not exist on disk: serve the fixture text by plugin name.
        let plugin = match from {
            PluginFiles::Project(name) => name,
            PluginFiles::Library(dir) => dir.rsplit(['\\', '/']).next().unwrap_or("").to_string(),
        };
        ready(Ok(fixtures_plugins::file_text(&plugin, &file.path)))
    }

    // -----------------------------------------------------------------------------------------
    // Panels

    fn panel_fetch(&self, plugin: String, uri: String) -> CoreResult<PanelContent> {
        let st = self.inner.state.lock();
        let Some(p) = st.plugins.iter().find(|p| p.name == plugin) else {
            return ready(Err(anyhow::anyhow!("unknown plugin {plugin}")));
        };
        if p.state != PluginState::Active {
            return ready(Err(CoreError { code: -32000, message: format!("{plugin} is not active"), refusal: None }.into()));
        }
        let (html, csp) = match uri.as_str() {
            fixtures_plugins::WEBGL_URI => (WEBGL_HTML, PanelCsp::default()),
            fixtures_plugins::BRIDGE_URI => (BRIDGE_HTML, PanelCsp { connect_domains: vec![fixtures_plugins::BRIDGE_DECLARED.into()], ..Default::default() }),
            _ => return ready(Err(CoreError { code: -32002, message: format!("{plugin} has no resource {uri}"), refusal: None }.into())),
        };
        let csp_header = format!("connect-src {}", if csp.connect_domains.is_empty() { "'none'".to_string() } else { csp.connect_domains.join(" ") });
        ready(Ok(PanelContent {
            project_id: p.project_id.clone(),
            plugin,
            uri,
            mime_type: "text/html;profile=mcp-app".into(),
            html: html.into(),
            csp,
            csp_header,
            permissions: Value::Null,
            prefers_border: Some(false),
            meta: Value::Null,
        }))
    }

    fn panel_call_tool(&self, plugin: String, name: String, arguments: Value, session_id: Option<SessionId>) -> CoreResult<Value> {
        let inner = &self.inner;
        let tool = {
            let st = inner.state.lock();
            let Some(p) = st.plugins.iter().find(|p| p.name == plugin && p.state == PluginState::Active) else {
                return ready(Err(CoreError { code: -32000, message: format!("{plugin} is not active"), refusal: None }.into()));
            };
            p.tools.iter().find(|t| t.name == name).cloned()
        };
        let Some(tool) = tool else {
            return ready(Err(CoreError { code: -32602, message: format!("{plugin} has no tool {name}"), refusal: None }.into()));
        };
        if !tool.app_visible {
            return ready(Err(CoreError { code: -32000, message: format!("Policy violation: {name} is not visible to apps"), refusal: None }.into()));
        }
        let result = match name.as_str() {
            "echo" => fixtures_plugins::call_result(format!("echo: {arguments}"), json!({ "echo": arguments, "session": session_id })),
            "spin" => fixtures_plugins::call_result(format!("speed set to {}", arguments.get("speed").and_then(Value::as_f64).unwrap_or(1.0)), arguments.clone()),
            "scene_info" => fixtures_plugins::call_result("1 mesh (torus knot), 60 fps target".into(), json!({ "meshes": 1 })),
            _ => fixtures_plugins::call_result(format!("{name}: ok"), json!({})),
        };
        ready(Ok(result))
    }

    fn panel_read_resource(&self, plugin: String, uri: String) -> CoreResult<Value> {
        let st = self.inner.state.lock();
        if !st.plugins.iter().any(|p| p.name == plugin && p.state == PluginState::Active) {
            return ready(Err(CoreError { code: -32000, message: format!("{plugin} is not active"), refusal: None }.into()));
        }
        let prefix = format!("ui://{plugin}/");
        if !uri.starts_with(&prefix) {
            return ready(Err(CoreError { code: -32000, message: format!("Policy violation: {uri} does not belong to {plugin}"), refusal: None }.into()));
        }
        match uri.as_str() {
            "ui://bridge-test/data.txt" => ready(Ok(json!({ "contents": [{ "uri": uri, "mimeType": "text/plain", "text": "hello from bridge-test's server" }] }))),
            _ => ready(Err(CoreError { code: -32002, message: format!("resource not found: {uri}"), refusal: None }.into())),
        }
    }

    fn panel_message(&self, plugin: String, panel: Option<String>, session_id: Option<SessionId>, text: String) -> CoreResult<()> {
        let inner = &self.inner;
        if let Some(s) = &session_id {
            if inner.session(s).is_none() {
                return ready(Err(anyhow::anyhow!("unknown session {s}")));
            }
            inner.push_transcript(s, TranscriptEvent::System { text: format!("{plugin} offered a draft (not sent)") });
        }
        inner.emit(CoreEvent::SessionDraft { session_id, plugin, panel, text });
        ready(Ok(()))
    }

    // -----------------------------------------------------------------------------------------
    // Audit, proposals, checks

    fn audit_start(&self, request: AuditStart) -> CoreResult<SessionId> {
        let inner = &self.inner;
        if let Some(repo) = request.reference_repo.filter(|r| !r.trim().is_empty()) {
            let label = request.reference_label.unwrap_or_else(|| repo.rsplit(['\\', '/']).next().unwrap_or(&repo).to_string());
            return self.reference_audit(repo, label, request.run);
        }
        let hint = request.hint_id;
        let found = hint.as_ref().and_then(|h| {
            inner.state.lock().inbox.iter().find_map(|i| match &i.kind {
                InboxKind::Hint(x) if &x.id == h => Some((i.id.clone(), (**x).clone())),
                _ => None,
            })
        });
        if hint.is_some() && found.is_none() {
            return ready(Err(anyhow::anyhow!("hint {} is no longer open", hint.unwrap_or_default())));
        }
        let title = found.as_ref().map(|(_, h)| format!("Audit: {}", h.title)).unwrap_or_else(|| "Audit".into());
        if let Some((item, _)) = &found {
            inner.remove_inbox(item);
        }
        let session = inner.tool_session(&title, &request.run.model, ToolScope::Audit);
        let steps = inner.audit_steps(found.as_ref().map(|(_, h)| h));
        inner.play(&session.id, steps);
        ready(Ok(session.id))
    }

    fn audit_continue(&self, session: SessionId) -> CoreResult<()> {
        self.gate_answer(&session, true)
    }

    fn decide_proposal(&self, id: String, decision: ProposalDecision) -> CoreResult<()> {
        let inner = &self.inner;
        let Some(p) = inner.state.lock().proposals.iter().find(|p| p.id == id).cloned() else {
            return ready(Err(anyhow::anyhow!("unknown proposal {id}")));
        };
        if p.state != audit::ProposalState::Pending {
            return ready(Err(CoreError { code: -32000, message: "this proposal was already decided".into(), refusal: None }.into()));
        }
        let (state, content, note) = match decision {
            ProposalDecision::Accept => (audit::ProposalState::Accepted, p.content.clone(), None),
            ProposalDecision::AcceptEdited(c) => (audit::ProposalState::EditedAccepted, c, None),
            ProposalDecision::Reject { note } => (audit::ProposalState::Rejected, p.content.clone(), note),
        };
        if state != audit::ProposalState::Rejected {
            if let Err(e) = self.apply_proposal(&p, &content) {
                return ready(Err(CoreError { code: -32000, message: format!("could not apply: {e}"), refusal: None }.into()));
            }
        }
        let decided = {
            let mut st = inner.state.lock();
            let decided = st.proposals.iter_mut().find(|x| x.id == id).map(|x| {
                x.state = state;
                x.decided = Some("2026-11-17T10:00:00Z".into());
                x.decision_note = note;
                if state == audit::ProposalState::EditedAccepted {
                    x.edited_content = Some(content);
                }
                if state != audit::ProposalState::Rejected {
                    x.applied = Some("2026-11-17T10:00:00Z".into());
                }
                x.clone()
            });
            for s in st.skills.iter_mut() {
                s.pending_proposals.retain(|x| x != &id);
            }
            decided
        };
        inner.remove_inbox(&format!("in-{id}"));
        if let Some(d) = decided {
            inner.emit(CoreEvent::ProposalUpdated(Box::new(d)));
        }
        inner.emit(CoreEvent::InstructionsChanged);
        let verb = match state {
            audit::ProposalState::Rejected => "Rejected",
            audit::ProposalState::EditedAccepted => "Applied your edited version of",
            _ => "Applied",
        };
        inner.notice(NoticeLevel::Success, format!("{verb} \"{}\"", p.title));
        ready(Ok(()))
    }


    fn check_run(&self, target: Option<ChangesetId>) -> CoreResult<Vec<audit::CheckResult>> {
        let inner = self.inner.clone();
        let results = fixtures_audit::check_results(target.as_deref().unwrap_or("cs-6"));
        match &target {
            Some(cs) => {
                let running = {
                    let mut st = inner.state.lock();
                    st.changesets.iter_mut().find(|c| &c.id == cs).map(|c| {
                        c.checks_running = true;
                        c.clone()
                    })
                };
                let Some(running) = running else {
                    return ready(Err(anyhow::anyhow!("unknown changeset {cs}")));
                };
                let revision = running.revision;
                inner.emit(CoreEvent::ChecksUpdated { changeset_id: Some(cs.clone()), revision: Some(revision), running: true, results: None });
                let live = inner.options.live;
                let cs = cs.clone();
                let done = results.clone();
                let finish = move || {
                    if live {
                        thread::sleep(Duration::from_millis(1800));
                    }
                    let found = {
                        let mut st = inner.state.lock();
                        st.changesets.iter_mut().find(|c| c.id == cs).map(|c| {
                            c.checks_running = false;
                            c.audit_checks = Some(done.clone());
                            c.checks_revision = Some(revision);
                        })
                    };
                    if found.is_some() {
                        inner.emit(CoreEvent::ChecksUpdated { changeset_id: Some(cs), revision: Some(revision), running: false, results: Some(done) });
                    }
                };
                if live {
                    thread::spawn(finish);
                } else {
                    finish();
                }
            }
            None => {
                {
                    let mut st = inner.state.lock();
                    for c in st.checks.iter_mut() {
                        c.last = results.iter().find(|r| r.file == c.info.file).cloned();
                        c.last_run = Some("just now".into());
                    }
                }
                inner.emit(CoreEvent::ChecksUpdated { changeset_id: None, revision: None, running: false, results: Some(results.clone()) });
                inner.emit(CoreEvent::InstructionsChanged);
            }
        }
        ready(Ok(results))
    }

    fn check_list(&self) -> CoreResult<CheckList> {
        ready(Ok(CheckList { checks: self.inner.state.lock().checks.clone(), problems: Vec::new() }))
    }

    // -----------------------------------------------------------------------------------------
    // Skills, guidelines, manual

    fn skill_list(&self) -> CoreResult<Vec<audit::SkillInfo>> {
        ready(Ok(self.inner.state.lock().skills.clone()))
    }

    fn usage_summary(&self, session: Option<SessionId>) -> CoreResult<UsageSummary> {
        if let Some(s) = &session {
            if !self.inner.state.lock().sessions.iter().any(|x| &x.id == s) {
                return ready(Err(anyhow::anyhow!("session {s} not found")));
            }
        }
        ready(Ok(fixtures::usage_summary(session.as_deref())))
    }

    fn usage_limits(&self, _refresh: bool) -> CoreResult<UsageLimits> {
        ready(Ok(fixtures::usage_limits()))
    }

    fn skill_get(&self, name: String, _scope: Option<audit::SkillScope>) -> CoreResult<Vec<audit::ProposalFile>> {
        if !self.inner.state.lock().skills.iter().any(|s| s.name == name) {
            return ready(Err(anyhow::anyhow!("unknown skill {name}")));
        }
        let saved = self.inner.state.lock().skill_files.get(&name).cloned();
        ready(Ok(saved.unwrap_or_else(|| fixtures_audit::skill_files(&name))))
    }

    fn skill_promote(&self, name: String) -> CoreResult<()> {
        {
            let mut st = self.inner.state.lock();
            let Some(s) = st.skills.iter_mut().find(|s| s.name == name && s.scope == audit::SkillScope::Project) else {
                return ready(Err(anyhow::anyhow!("unknown project skill {name}")));
            };
            s.library = audit::LibraryStatus::Same;
        }
        self.inner.emit(CoreEvent::InstructionsChanged);
        self.inner.notice(NoticeLevel::Success, format!("{name} copied to your library"));
        ready(Ok(()))
    }

    fn skill_library_add(&self, name: String) -> CoreResult<()> {
        {
            let mut st = self.inner.state.lock();
            if st.skills.iter().any(|s| s.name == name && s.scope == audit::SkillScope::Project) {
                return ready(Err(CoreError { code: -32000, message: format!("the project already has a skill named {name}"), refusal: None }.into()));
            }
            let Some(lib) = st.skills.iter().find(|s| s.name == name && s.scope == audit::SkillScope::Library).cloned() else {
                return ready(Err(anyhow::anyhow!("{name} is not in the library")));
            };
            let mut s = lib;
            s.scope = audit::SkillScope::Project;
            s.path = format!(r"C:\Users\nikla\Documents\repos\driver\.driver\skills\{name}");
            s.library = audit::LibraryStatus::Same;
            s.usage = audit::SkillUsage { sessions_available: Some(0), sessions_since_last_use: Some(0), ..Default::default() };
            st.skills.retain(|x| !(x.name == name && x.scope == audit::SkillScope::Library));
            st.skills.push(s);
        }
        self.inner.emit(CoreEvent::InstructionsChanged);
        self.inner.notice(NoticeLevel::Success, format!("{name} added to the project"));
        ready(Ok(()))
    }

    fn skill_library_update(&self, name: String) -> CoreResult<()> {
        {
            let mut st = self.inner.state.lock();
            let Some(s) = st.skills.iter_mut().find(|s| s.name == name && s.scope == audit::SkillScope::Project) else {
                return ready(Err(anyhow::anyhow!("unknown project skill {name}")));
            };
            if s.library != audit::LibraryStatus::LibraryNewer {
                return ready(Err(CoreError { code: -32000, message: format!("the library copy of {name} is not newer"), refusal: None }.into()));
            }
            s.library = audit::LibraryStatus::Same;
        }
        self.inner.emit(CoreEvent::InstructionsChanged);
        self.inner.notice(NoticeLevel::Success, format!("{name} updated from your library"));
        ready(Ok(()))
    }

    fn skill_remove(&self, name: String) -> CoreResult<()> {
        {
            let mut st = self.inner.state.lock();
            let Some(pos) = st.skills.iter().position(|s| s.name == name && s.scope == audit::SkillScope::Project) else {
                return ready(Err(anyhow::anyhow!("unknown project skill {name}")));
            };
            let removed = st.skills.remove(pos);
            st.skill_files.remove(&name);
            // The library copy (if any) stays and is listed again as a library skill.
            if removed.library != audit::LibraryStatus::NotInLibrary {
                let mut lib = removed;
                lib.scope = audit::SkillScope::Library;
                lib.path = format!(r"C:\Users\nikla\AppData\Roaming\agentic-driver\library\skills\{name}");
                lib.library = audit::LibraryStatus::OnlyInLibrary;
                lib.usage = audit::SkillUsage::default();
                lib.pending_proposals.clear();
                st.skills.push(lib);
            }
        }
        self.inner.emit(CoreEvent::InstructionsChanged);
        self.inner.notice(NoticeLevel::Warning, format!("Removed the {name} skill"));
        ready(Ok(()))
    }

    fn skill_save(&self, name: String, content: String, files: Option<Vec<audit::ProposalFile>>) -> CoreResult<Vec<String>> {
        let valid = !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !valid {
            return ready(Err(CoreError { code: -32602, message: "a skill name uses lowercase letters, digits and dashes".into(), refusal: None }.into()));
        }
        let description = content
            .lines()
            .find_map(|l| l.strip_prefix("description:"))
            .map(|d| d.trim().to_string())
            .unwrap_or_default();
        if description.is_empty() {
            return ready(Err(CoreError { code: -32602, message: "SKILL.md needs a description in its front matter".into(), refusal: None }.into()));
        }
        let path = format!(r"C:\Users\nikla\Documents\repos\driver\.driver\skills\{name}");
        let mut all = vec![audit::ProposalFile { path: "SKILL.md".into(), text: content.clone() }];
        all.extend(files.clone().unwrap_or_default());
        let written: Vec<String> = all.iter().map(|f| format!(".driver/skills/{name}/{}", f.path)).collect();
        {
            let mut st = self.inner.state.lock();
            let standing_tokens = fixtures_audit::est(&name) + fixtures_audit::est(&description) + 4;
            match st.skills.iter_mut().find(|s| s.name == name && s.scope == audit::SkillScope::Project) {
                Some(s) => {
                    s.description = description;
                    s.standing_tokens = standing_tokens;
                    s.body_tokens = fixtures_audit::est(&content);
                    s.body_bytes = content.len() as u64;
                    if files.is_some() {
                        s.files = all.len() as u32;
                    }
                    if s.library == audit::LibraryStatus::Same {
                        s.library = audit::LibraryStatus::ProjectNewer;
                    }
                }
                None => st.skills.push(audit::SkillInfo {
                    name: name.clone(),
                    scope: audit::SkillScope::Project,
                    path,
                    standing_tokens,
                    description,
                    body_tokens: fixtures_audit::est(&content),
                    body_bytes: content.len() as u64,
                    files: all.len() as u32,
                    usage: audit::SkillUsage { sessions_available: Some(0), sessions_since_last_use: Some(0), ..Default::default() },
                    pending_proposals: Vec::new(),
                    problems: Vec::new(),
                    library: audit::LibraryStatus::NotInLibrary,
                }),
            }
            let mut keep = match files {
                Some(_) => Vec::new(),
                None => st.skill_files.get(&name).cloned().unwrap_or_default().into_iter().filter(|f| f.path != "SKILL.md").collect(),
            };
            let mut next = vec![all[0].clone()];
            next.append(&mut keep);
            next.extend(all.into_iter().skip(1));
            st.skill_files.insert(name.clone(), next);
        }
        self.inner.emit(CoreEvent::InstructionsChanged);
        self.inner.notice(NoticeLevel::Success, format!("Saved the {name} skill"));
        ready(Ok(written))
    }

    fn proposals(&self, include_decided: bool) -> CoreResult<Vec<audit::Proposal>> {
        let st = self.inner.state.lock();
        ready(Ok(st.proposals.iter().filter(|p| include_decided || p.state == audit::ProposalState::Pending).cloned().collect()))
    }

    fn guideline_list(&self) -> CoreResult<GuidelineSet> {
        let guidelines = self.inner.state.lock().guidelines.clone();
        let rendered: String = guidelines.iter().map(|g| g.rendered.as_str()).collect::<Vec<_>>().join("\n");
        let standing_tokens = guidelines.iter().map(|g| g.standing_tokens).sum();
        ready(Ok(GuidelineSet { guidelines, rendered, standing_tokens }))
    }

    fn manual_get(&self) -> CoreResult<Option<ManualInfo>> {
        ready(Ok(self.inner.state.lock().manual.clone()))
    }

    fn manager_start(&self, prompt: Option<String>) -> CoreResult<SessionId> {
        let inner = &self.inner;
        let (root, running, settings) = {
            let st = inner.state.lock();
            let Some(p) = st.project.as_ref() else { return ready(Err(anyhow::anyhow!("no project is open"))) };
            (p.root.clone(), crate::model::manager::manager(&st.sessions).map(|s| s.id.clone()), p.settings.clone())
        };
        // Like the core: one open manager per project.
        if let Some(id) = running {
            return ready(Err(CoreError { code: 1020, message: format!("the project manager already runs ({id}); stop it first"), refusal: None }.into()));
        }
        let id = inner.next_id("s");
        let model_choice = settings.manager.model.clone().or_else(|| Some(settings.default_model.clone()).filter(|m| !m.is_empty() && m != "default"));
        let session = Session {
            model: model_choice.clone().unwrap_or_else(|| "default".into()),
            model_choice,
            effort: settings.manager.effort.or(settings.default_effort),
            state: SessionState::Starting,
            workspace: root,
            started: "just now".into(),
            created_at: now_rfc3339(),
            usage: Usage::default(),
            live: true,
            tool_scope: ToolScope::Manage,
            ..fixtures::sessions().into_iter().find(|s| s.is_manager()).expect("fixture manager")
        };
        let session = Session { id: id.clone(), ..session };
        inner.state.lock().sessions.push(session.clone());
        inner.emit(CoreEvent::SessionUpserted(session));
        let prompt = prompt.filter(|p| !p.trim().is_empty()).unwrap_or_else(|| "Look at the board, start what can start (as dispatch allows) and report.".into());
        let steps = vec![
            Step::Wait(500),
            Step::State(SessionState::Running),
            Step::Event(TranscriptEvent::UserMessage { id: "u1".into(), text: format!("(from the core)\n{prompt}") }),
            Step::Stream { id: "a1".into(), parent: None, text: "Looking at the board: three cards are ready, one waits on another.".into() },
            Step::Wait(400),
            Step::Report {
                summary: "Looked at the board; nothing new to start".into(),
                details: "c-107 and c-109 are next once the usage limit resets. c-108 still needs your decision.".into(),
                needs_user: false,
            },
            Step::Event(TranscriptEvent::TurnEnded { usage: Usage { input_tokens: 18_000, output_tokens: 420, cache_read_tokens: 0, cost_usd: 0.07, duration_ms: 9_000 } }),
            Step::State(SessionState::Idle),
        ];
        inner.play(&id, steps);
        ready(Ok(id))
    }

    fn manager_get(&self) -> CoreResult<ManagerInfo> {
        ready(Ok(self.inner.manager_info()))
    }

    fn manager_save(&self, instructions: String) -> CoreResult<ManagerInfo> {
        // Like the core: empty text deletes the file.
        self.inner.state.lock().manager_md = if instructions.trim().is_empty() { String::new() } else { instructions };
        ready(Ok(self.inner.manager_info()))
    }

    fn manager_reports(&self) -> CoreResult<Vec<ManagerReport>> {
        ready(Ok(self.inner.state.lock().manager_reports.clone()))
    }

    fn manual_ensure(&self) -> CoreResult<ManualInfo> {
        let manual = {
            let mut st = self.inner.state.lock();
            st.manual
                .get_or_insert_with(|| ManualInfo {
                    path: r"C:\Users\nikla\Documents\repos\driver\.driver\manual.md".into(),
                    text: "# Working by hand\n\n## Build\n\n(How to build the project.)\n\n## Run\n\n(How to run it against scratch data.)\n".into(),
                    standing_tokens: 0,
                    template: true,
                })
                .clone()
        };
        self.inner.emit(CoreEvent::InstructionsChanged);
        ready(Ok(manual))
    }

    // -----------------------------------------------------------------------------------------
    // Init mode

    fn init_preview(&self, _extra_roots: Vec<String>) -> CoreResult<CliHistoryPreview> {
        let st = self.inner.state.lock();
        let mut preview = fixtures_audit::cli_history();
        preview.status = st.init_status.clone();
        if st.init_status.runs > 0 {
            for s in preview.sessions.iter_mut() {
                s.imported = st.imported.contains(&s.id);
            }
        }
        ready(Ok(preview))
    }

    fn init_start(&self, exclude: Vec<String>, _extra_roots: Vec<String>, run: RunSpec) -> CoreResult<SessionId> {
        let inner = &self.inner;
        if inner.state.lock().init_status.state == InitState::Running {
            return ready(Err(CoreError { code: -32000, message: "an import is already running".into(), refusal: None }.into()));
        }
        let read: Vec<CliSessionSummary> = fixtures_audit::cli_history().sessions.into_iter().filter(|s| !exclude.contains(&s.id)).collect();
        if read.is_empty() {
            return ready(Err(CoreError { code: -32602, message: "every session is excluded; nothing to import".into(), refusal: None }.into()));
        }
        let session = inner.tool_session("Import from Claude Code history", &run.model, ToolScope::Init);
        {
            let mut st = inner.state.lock();
            st.imported.extend(read.iter().map(|s| s.id.clone()));
        }
        let count = read.len() as u32;
        inner.set_init_status(|s| {
            s.state = InitState::Running;
            s.session_id = Some(session.id.as_str().into());
            s.started_at = Some("2026-11-18T10:00:00Z".into());
            s.completed_at = None;
            s.imported_files += count;
        });
        let steps = inner.import_steps(&session.id, &read);
        inner.play(&session.id, steps);
        ready(Ok(session.id))
    }

    fn init_status(&self) -> CoreResult<InitStatusInfo> {
        ready(Ok(self.inner.state.lock().init_status.clone()))
    }

    fn init_outcome(&self) -> CoreResult<InitOutcomeState> {
        let st = self.inner.state.lock();
        let session_id = st.init_status.session_id.as_ref().map(|s| s.0.clone());
        let outcome = session_id.as_ref().and_then(|s| st.init_outcomes.get(s).cloned());
        let applied = st.init_status.state == InitState::Done && outcome.is_some();
        ready(Ok(InitOutcomeState { session_id, outcome, applied }))
    }

    fn init_apply(&self, apply: InitApply) -> CoreResult<Vec<CardId>> {
        let inner = &self.inner;
        let (session, outcome) = {
            let st = inner.state.lock();
            if st.init_status.state != InitState::OutcomeReady {
                return ready(Err(CoreError { code: -32000, message: "no import results wait to be applied".into(), refusal: None }.into()));
            }
            let sid = st.init_status.session_id.as_ref().map(|s| s.0.clone()).unwrap_or_default();
            match st.init_outcomes.get(&sid).cloned() {
                Some(o) => (sid, o),
                None => return ready(Err(anyhow::anyhow!("no import results for {sid}"))),
            }
        };
        // Validated before the first card, like the core: all or nothing.
        let invalid = |message: String| ready(Err(CoreError { code: -32602, message, refusal: None }.into()));
        if let Some(bad) = apply.cards.iter().find(|i| outcome.cards.get(**i as usize).is_none()) {
            return invalid(format!("card suggestion {bad} does not exist"));
        }
        if let Some(bad) = apply.edits.iter().find(|e| !apply.cards.contains(&e.index)) {
            return invalid(format!("edit for card {} which is not in cards", bad.index));
        }
        if let Some(bad) = apply.plugin_suggestions.iter().find(|i| outcome.plugin_suggestions.get(**i as usize).is_none()) {
            return invalid(format!("plugin suggestion {bad} does not exist"));
        }
        let done = |c: &Option<Column>| matches!(c, Some(Column::Done));
        if apply.edits.iter().any(|e| done(&e.column)) || apply.extra.iter().any(|d| done(&d.column)) {
            return invalid("new cards cannot start in Done".into());
        }
        let mut ids = Vec::new();
        for &i in &apply.cards {
            let s = &outcome.cards[i as usize];
            let e = apply.edits.iter().rev().find(|e| e.index == i).cloned().unwrap_or_default();
            let draft = CardDraft {
                title: e.title.unwrap_or_else(|| s.title.clone()),
                description_md: e.description.unwrap_or_else(|| s.description.clone()),
                acceptance_md: e.acceptance.unwrap_or_else(|| s.acceptance.clone()),
                column: Some(e.column.unwrap_or(match s.suggested_state {
                    audit::SuggestedCardState::Ready => Column::Ready,
                    audit::SuggestedCardState::Backlog => Column::Backlog,
                })),
                ..Default::default()
            };
            ids.push(inner.init_card(&session, draft));
        }
        for i in apply.plugin_suggestions {
            let s = &outcome.plugin_suggestions[i as usize];
            let mut description = format!("{}\n\nTools: {}", s.summary, if s.tools.is_empty() { "(none named)".to_string() } else { s.tools.join(", ") });
            if let Some(panel) = &s.panel {
                description.push_str(&format!("\n\nPanel: {panel}"));
            }
            if !s.benefit.is_empty() {
                description.push_str(&format!("\n\nBenefit: {}", s.benefit));
            }
            let draft = CardDraft {
                title: format!("Build plugin {}", s.name),
                description_md: description,
                acceptance_md: format!("- `.driver/plugins/{}/plugin.toml` validates\n- The plugin activates and its tools answer", s.name),
                column: Some(Column::Backlog),
                ..Default::default()
            };
            ids.push(inner.init_card(&session, draft));
        }
        for draft in apply.extra {
            ids.push(inner.init_card(&session, draft));
        }
        inner.set_init_status(|s| s.state = InitState::Done);
        let outcome_items: Vec<String> = inner.state.lock().inbox.iter().filter(|i| matches!(i.kind, InboxKind::InitOutcome { .. })).map(|i| i.id.clone()).collect();
        for id in outcome_items {
            inner.remove_inbox(&id);
        }
        inner.notice(NoticeLevel::Success, format!("Created {} card(s) from your history", ids.len()));
        ready(Ok(ids))
    }
}

impl MockCore {
    /// Continue (`audit.continue`) or Stop at a session's token limit.
    fn gate_answer(&self, session: &str, proceed: bool) -> CoreResult<()> {
        let inner = &self.inner;
        let Some(rest) = inner.state.lock().paused.remove(session) else {
            return ready(Err(CoreError { code: -32000, message: format!("{session} is not paused at its token limit"), refusal: None }.into()));
        };
        inner.remove_inbox(&format!("in-gate-{session}"));
        let extra = inner.audit_limit();
        if proceed {
            inner.update_session(session, |s| {
                s.state = SessionState::Running;
                if let Some(g) = &mut s.token_gate {
                    g.pause = false;
                    g.limit_tokens += extra;
                }
            });
            inner.push_transcript(session, TranscriptEvent::System { text: format!("Continued by you (limit raised by {} tokens)", crate::model::settings::fmt_number(extra)) });
            inner.play(session, rest);
        } else {
            // Stop: keep what is there (an import still reports what it has).
            inner.push_transcript(session, TranscriptEvent::System { text: "Stopped at the token limit by you".into() });
            for step in rest {
                if let Step::Outcome(o) = step {
                    inner.apply_step(session, Step::Outcome(o), inner.generation(session));
                }
            }
            inner.update_session(session, |s| {
                s.state = SessionState::Finished;
                s.live = false;
                if let Some(g) = &mut s.token_gate {
                    g.pause = false;
                }
            });
            if inner.state.lock().init_status.state == InitState::Running {
                inner.set_init_status(|s| s.state = InitState::Done);
            }
        }
        ready(Ok(()))
    }

    /// `audit.start` with a reference repository: one extraction session that files proposals.
    fn reference_audit(&self, repo: String, label: String, run: RunSpec) -> CoreResult<SessionId> {
        let inner = &self.inner;
        let session = inner.tool_session(&format!("Extract from {label}"), &run.model, ToolScope::Audit);
        let id = inner.next_id("prop");
        let p = audit::Proposal {
            id,
            created: "2026-11-17T10:00:00Z".into(),
            title: format!("New guideline from {label}"),
            rationale: "Conventions found in the reference repository.".into(),
            target: audit::ProposalTarget::Guideline { name: "conventions".into() },
            action: audit::ProposalAction::Add,
            content: audit::ProposalContent::Full { text: "---\ntitle: Conventions\n---\n- Error types per crate with thiserror.\n- Integration tests under tests/ with temp dirs.\n".into(), files: Vec::new() },
            evidence: vec![audit::Evidence { source: audit::EvidenceSource::ReferenceFile { repo: label.clone(), path: "src/error.rs".into(), line: Some(1) }, note: "error type".into() }],
            cost: audit::ContextCost { before_tokens: 0, after_tokens: 24, delta_tokens: 24 },
            origin: audit::ProposalOrigin::ReferenceRepos { repos: vec![label.clone()], session_id: Some(session.id.as_str().into()) },
            state: audit::ProposalState::Pending,
            base_hash: None,
            fingerprint: format!("guideline/conventions/add/{label}"),
            edited_content: None,
            decided: None,
            decision_note: None,
            applied: None,
        };
        let steps = vec![
            Step::Wait(400),
            Step::Event(TranscriptEvent::UserMessage { id: "u1".into(), text: format!("Extract conventions from the reference repository {repo} (read-only).") }),
            Step::State(SessionState::Running),
            Step::Gate(22_000),
            Step::Stream { id: "rx-a".into(), parent: None, text: "Read the error handling and test layout. One guideline proposal is in your inbox.".into() },
            Step::Proposals(vec![p]),
            Step::Event(TranscriptEvent::TurnEnded { usage: Usage { input_tokens: 22_000, output_tokens: 900, cache_read_tokens: 0, cost_usd: 0.09, duration_ms: 14_000 } }),
            Step::State(SessionState::Finished),
        ];
        inner.play(&session.id, steps);
        ready(Ok(session.id))
    }
}

impl MockCore {
    /// Writes an accepted proposal into the mock's instructions (what `driver-audit::apply` does
    /// on disk). Working-agreement proposals add their rules to the agreement.
    fn apply_proposal(&self, p: &audit::Proposal, content: &audit::ProposalContent) -> anyhow::Result<()> {
        use audit::{ProposalAction as A, ProposalContent as C, ProposalTarget as T};
        let inner = &self.inner;
        let patch = |text: &str, edits: &[audit::TextEdit]| -> anyhow::Result<String> {
            let mut out = text.to_string();
            for e in edits {
                if out.matches(&e.old).count() != 1 {
                    anyhow::bail!("the text to replace is not in the file (it changed since the proposal)");
                }
                out = out.replacen(&e.old, &e.new, 1);
            }
            Ok(out)
        };
        match (&p.target, p.action, content) {
            (T::WorkingAgreement, _, C::Agreement { rules, .. }) => {
                let agreement = {
                    let mut st = inner.state.lock();
                    st.agreement.rules.extend(rules.iter().cloned());
                    st.agreement.clone()
                };
                inner.emit(CoreEvent::AgreementUpdated(agreement));
            }
            (T::Guideline { name }, _, c) => {
                let mut st = inner.state.lock();
                let existing = st.guidelines.iter().position(|g| &g.name == name);
                let text = match (c, existing) {
                    (C::Patch { edits }, Some(i)) => patch(&st.guidelines[i].text, edits)?,
                    (C::Full { text, .. }, _) => text.clone(),
                    (C::None, Some(i)) => {
                        st.guidelines.remove(i);
                        return Ok(());
                    }
                    _ => anyhow::bail!("nothing to apply"),
                };
                let title = text.lines().find_map(|l| l.strip_prefix("title: ")).unwrap_or(name).to_string();
                let body = text.splitn(3, "---").nth(2).unwrap_or(&text).trim_matches('\n').to_string();
                let rendered = format!("## {title}\n\n{body}\n");
                let g = GuidelineInfo { name: name.clone(), path: format!(r"C:\Users\nikla\Documents\repos\driver\.driver\guidelines\{name}.md"), standing_tokens: fixtures_audit::est(&rendered), rendered, text, problems: Vec::new() };
                match existing {
                    Some(i) => st.guidelines[i] = g,
                    None => st.guidelines.push(g),
                }
            }
            (T::Check { name }, A::Remove, _) => inner.state.lock().checks.retain(|c| &c.info.file != name),
            (T::Check { name }, _, C::Full { text, .. }) => {
                let mut st = inner.state.lock();
                st.checks.retain(|c| &c.info.file != name);
                st.checks.push(CheckEntry {
                    info: audit::CheckInfo {
                        name: name.trim_end_matches(".ps1").replace('-', " "),
                        file: name.clone(),
                        description: Some(p.title.clone()),
                        rule: None,
                        interpreter: Some("powershell".into()),
                        timeout_secs: 120,
                        applies_to: Vec::new(),
                        problems: Vec::new(),
                    },
                    script: text.clone(),
                    last: None,
                    last_run: None,
                });
            }
            (T::Skill { name }, A::Remove, _) => inner.state.lock().skills.retain(|s| !(&s.name == name && s.scope == audit::SkillScope::Project)),
            (T::Skill { name }, _, C::Full { text, .. }) => {
                let mut st = inner.state.lock();
                if !st.skills.iter().any(|s| &s.name == name && s.scope == audit::SkillScope::Project) {
                    let description = text.lines().find_map(|l| l.strip_prefix("description: ")).unwrap_or("").to_string();
                    st.skills.push(audit::SkillInfo {
                        name: name.clone(),
                        scope: audit::SkillScope::Project,
                        path: format!(r"C:\Users\nikla\Documents\repos\driver\.driver\skills\{name}"),
                        standing_tokens: fixtures_audit::est(name) + fixtures_audit::est(&description) + 4,
                        description,
                        body_tokens: fixtures_audit::est(text),
                        body_bytes: text.len() as u64,
                        files: 1,
                        usage: audit::SkillUsage { sessions_available: Some(0), sessions_since_last_use: Some(0), ..Default::default() },
                        pending_proposals: Vec::new(),
                        problems: Vec::new(),
                        library: audit::LibraryStatus::NotInLibrary,
                    });
                }
            }
            (T::Skill { .. }, _, C::Patch { .. }) => {}
            (T::ManualGuide, _, C::Patch { edits }) => {
                let mut st = inner.state.lock();
                if let Some(m) = st.manual.as_mut() {
                    m.text = patch(&m.text, edits)?;
                }
            }
            (T::ManualGuide, _, C::Full { text, .. }) => {
                let mut st = inner.state.lock();
                if let Some(m) = st.manual.as_mut() {
                    m.text = text.clone();
                }
            }
            _ => anyhow::bail!("this kind of change cannot be applied"),
        }
        Ok(())
    }
}

/// `{"command": "cargo test"}` -> `cargo test` (first string value), for one-line summaries.
pub fn first_line_of_json_value(input: &str) -> String {
    serde_json::from_str::<serde_json::Value>(input)
        .ok()
        .and_then(|v| v.as_object().and_then(|o| o.values().find_map(|v| v.as_str().map(str::to_string))))
        .unwrap_or_else(|| input.lines().next().unwrap_or("").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core() -> MockCore {
        MockCore::new(MockOptions { live: false, ..Default::default() })
    }

    fn open(core: &MockCore) -> ProjectSnapshot {
        smol::block_on(core.open_project(std::env::current_dir().unwrap())).unwrap()
    }

    #[test]
    fn opening_applies_the_scripted_permission_when_not_live() {
        let core = core();
        let snap = open(&core);
        let s1 = snap.sessions.iter().find(|s| s.id == "s-1").unwrap();
        assert_eq!(s1.state, SessionState::WaitingPermission);
        assert_eq!(s1.pending_permission.as_deref(), Some("in-2"));
        assert!(snap.inbox.iter().any(|i| i.id == "in-2"));
    }

    #[test]
    fn limit_action_needs_a_usage_limit_stop() {
        let core = core();
        open(&core);
        assert!(smol::block_on(core.set_limit_action("s-3".into(), LimitAction::Resume)).is_err());
        core.inner.update_session("s-3", |s| {
            s.usage_limit = Some(UsageLimitStop {
                resets_at: "2026-11-30T14:00:00Z".into(),
                turn: 2,
                action: LimitAction::Off,
                fire_at: "2026-11-30T14:01:30Z".into(),
                limit_type: Some("five_hour".into()),
            })
        });
        smol::block_on(core.set_limit_action("s-3".into(), LimitAction::Snooze)).unwrap();
        let st = core.inner.state.lock();
        let s3 = st.sessions.iter().find(|s| s.id == "s-3").unwrap();
        assert_eq!(s3.usage_limit.as_ref().unwrap().action, LimitAction::Snooze);
    }

    #[test]
    fn review_guides_are_written_from_the_diff_and_go_stale() {
        let core = core();
        let snap = open(&core);
        let events = core.subscribe();
        let cs = snap.changesets.iter().find(|c| core.inner.state.lock().diffs.get(&c.id).is_some_and(|d| d.matches("diff --git").count() > 1)).unwrap().clone();
        let before = smol::block_on(core.review_guide(cs.id.clone())).unwrap();
        assert!(before.guide.is_none() && !before.stale);
        let r = smol::block_on(core.write_review_guide(cs.id.clone())).unwrap();
        assert!(r.writing && r.error.is_none());
        let done = std::iter::from_fn(|| events.try_recv().ok()).find_map(|e| match e {
            CoreEvent::ReviewGuideDone { changeset_id, error } => Some((changeset_id, error)),
            _ => None,
        });
        assert_eq!(done, Some((cs.id.clone(), None)));
        let g = smol::block_on(core.review_guide(cs.id.clone())).unwrap();
        let guide = g.guide.unwrap();
        assert!(!g.stale && guide.stops.len() > 1);
        assert!(guide.stops.last().unwrap().mechanical && !guide.stops[0].mechanical, "mechanical changes last");
        let files = crate::model::diff::parse_unified(&core.inner.state.lock().diffs[&cs.id]);
        let m = crate::model::diff::ReviewModel::from_files(files);
        for s in &guide.stops {
            for e in &s.excerpts {
                assert!(m.row_of_line(&e.path, e.start_line).is_some(), "{} is in the diff", e.path);
            }
        }
        core.inner.state.lock().changesets.iter_mut().find(|c| c.id == cs.id).unwrap().revision += 1;
        assert!(smol::block_on(core.review_guide(cs.id)).unwrap().stale);
    }

    #[test]
    fn edit_from_gives_the_message_back_for_idle_implementers_only() {
        let core = core();
        let snap = open(&core);
        let advisor = snap.sessions.iter().find(|s| s.preset == Preset::Advisor).unwrap();
        assert!(!advisor.can_edit_from());
        let page = smol::block_on(core.transcript(advisor.id.clone(), None)).unwrap();
        let (seq, _) = page.events.iter().find(|(_, e)| matches!(e, TranscriptEvent::UserMessage { .. })).unwrap();
        assert!(smol::block_on(core.edit_from(advisor.id.clone(), *seq)).is_err());

        let imp = snap.sessions.iter().find(|s| s.preset == Preset::Implementer && s.branch.is_some()).unwrap().id.clone();
        core.inner.update_session(&imp, |s| s.state = SessionState::Idle);
        let page = smol::block_on(core.transcript(imp.clone(), None)).unwrap();
        let users: Vec<_> = page.events.iter().filter_map(|(seq, e)| match e {
            TranscriptEvent::UserMessage { text, .. } => Some((*seq, text.clone())),
            _ => None,
        }).collect();
        let (seq, text) = users[0].clone();
        let r = smol::block_on(core.edit_from(imp.clone(), seq)).unwrap();
        assert_eq!(r.draft, text);
        assert!(!r.conversation_rewound && r.note.is_some(), "the first message only puts the files back");
        assert!(smol::block_on(core.edit_from(imp.clone(), -5)).is_err(), "not a user message");
        core.inner.update_session(&imp, |s| s.state = SessionState::Running);
        assert!(smol::block_on(core.edit_from(imp, seq)).is_err(), "refused while the agent works");
    }

    #[test]
    fn move_card_keeps_ranks_dense() {
        let core = core();
        open(&core);
        smol::block_on(core.move_card("c-110".into(), Column::Ready, 1)).unwrap();
        let st = core.inner.state.lock();
        let mut ready: Vec<_> = st.cards.iter().filter(|c| c.column == Column::Ready).collect();
        ready.sort_by_key(|c| c.rank);
        assert_eq!(ready.iter().map(|c| c.rank).collect::<Vec<_>>(), vec![0, 1, 2, 3]);
        assert_eq!(ready[1].id, "c-110");
        let mut backlog: Vec<_> = st.cards.iter().filter(|c| c.column == Column::Backlog).collect();
        backlog.sort_by_key(|c| c.rank);
        assert_eq!(backlog.iter().map(|c| c.rank).collect::<Vec<_>>(), vec![0, 1]);
    }

    #[test]
    fn answering_permission_clears_session_and_inbox() {
        let core = core();
        let events = core.subscribe();
        open(&core);
        smol::block_on(core.answer_permission("in-1".into(), PermissionDecision::Allow, None)).unwrap();
        let st = core.inner.state.lock();
        assert!(!st.inbox.iter().any(|i| i.id == "in-1"));
        let s3 = st.sessions.iter().find(|s| s.id == "s-3").unwrap();
        assert_eq!(s3.pending_permission, None);
        drop(st);
        let mut saw_removed = false;
        while let Ok(e) = events.try_recv() {
            if matches!(e, CoreEvent::InboxRemoved(ref id) if id == "in-1") {
                saw_removed = true;
            }
        }
        assert!(saw_removed);
    }

    #[test]
    fn merge_blocked_when_needs_update() {
        let core = core();
        open(&core);
        let refused = smol::block_on(core.approve_and_merge("cs-5".into(), MergeStyle::Squash, None, false)).unwrap_err();
        let refusal = refused.downcast_ref::<CoreError>().and_then(|e| e.refusal.clone()).unwrap();
        assert_eq!(refusal.kind, "conflicts");
        assert_eq!(refusal.paths.len(), 2);
        let session = smol::block_on(core.resolve_conflicts("cs-5".into(), None)).unwrap();
        assert_eq!(session, "s-5");
        {
            let st = core.inner.state.lock();
            let cs = st.changesets.iter().find(|c| c.id == "cs-5").unwrap();
            assert_eq!(cs.mergeable, Mergeable::Clean);
            assert!(cs.conflicts.is_empty());
            assert_eq!(cs.revision, 4);
        }
        // Nothing left to resolve.
        assert!(smol::block_on(core.resolve_conflicts("cs-5".into(), None)).is_err());
        smol::block_on(core.approve_and_merge("cs-5".into(), MergeStyle::Squash, None, false)).unwrap();
        let st = core.inner.state.lock();
        assert!(!st.changesets.iter().any(|c| c.id == "cs-5"));
        assert_eq!(st.cards.iter().find(|c| c.id == "c-105").unwrap().column, Column::Done);
    }

    #[test]
    fn first_json_value() {
        assert_eq!(first_line_of_json_value("{\"command\": \"cargo test\"}"), "cargo test");
    }

    /// The open question of `session`, as (inbox item id, question).
    fn open_question(core: &MockCore, session: &str) -> Option<(InboxId, QuestionRequest)> {
        core.inner.open_questions(session).into_iter().next()
    }

    fn state(core: &MockCore, session: &str) -> SessionState {
        core.inner.session(session).unwrap().state
    }

    fn transcript_text(core: &MockCore, session: &str) -> String {
        core.inner
            .state
            .lock()
            .transcripts
            .get(session)
            .map(|t| {
                t.iter()
                    .map(|(_, e)| match e {
                        TranscriptEvent::System { text } => text.clone(),
                        TranscriptEvent::AssistantText { delta, .. } => delta.clone(),
                        TranscriptEvent::ToolCallFinished { result, .. } => result.clone(),
                        _ => String::new(),
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    }

    fn answer(core: &MockCore, id: &str, answers: Vec<QuestionAnswer>, skip: bool) -> anyhow::Result<()> {
        smol::block_on(core.answer_question(id.to_string(), answers, skip, None))
    }

    fn pick(labels: &[&str]) -> QuestionAnswer {
        QuestionAnswer { selected: labels.iter().map(|l| l.to_string()).collect(), other: None }
    }

    #[test]
    fn a_question_waits_for_the_answer_and_the_agent_goes_on_with_it() {
        let core = core();
        open(&core);
        smol::block_on(core.send_message("s-2".into(), "@ask".into())).unwrap();
        assert_eq!(state(&core, "s-2"), SessionState::WaitingAnswer);
        let (item, q) = open_question(&core, "s-2").expect("an open question");
        assert_eq!(q.kind, QuestionKind::Ask);
        assert_eq!(q.questions.len(), 2);
        assert!(q.questions[1].multi_select);
        // Nothing else gets through while the agent waits.
        assert!(smol::block_on(core.send_message("s-2".into(), "go on".into())).is_err());

        // The core's checks: one answer per question, known labels, one pick for a single choice.
        assert!(answer(&core, q.id.as_str(), vec![pick(&["Minimal fix"])], false).is_err());
        assert!(answer(&core, q.id.as_str(), vec![pick(&["Minimal fix", "Refactor"]), pick(&["Docs"])], false).is_err());
        assert!(answer(&core, q.id.as_str(), vec![pick(&["Nope"]), pick(&["Docs"])], false).is_err());
        assert!(answer(&core, q.id.as_str(), vec![pick(&[]), pick(&["Docs"])], false).is_err());
        assert_eq!(state(&core, "s-2"), SessionState::WaitingAnswer, "a refused answer leaves the question open");

        let other = QuestionAnswer { selected: vec![], other: Some("Fix it in the matcher only".into()) };
        answer(&core, q.id.as_str(), vec![other, pick(&["Unit tests", "Docs"])], false).unwrap();
        assert!(open_question(&core, "s-2").is_none());
        assert!(!core.inner.state.lock().inbox.iter().any(|i| i.id == item));
        assert_eq!(state(&core, "s-2"), SessionState::Idle);
        let text = transcript_text(&core, "s-2");
        assert!(text.contains("Your questions have been answered"), "{text}");
        assert!(text.contains("\"Fix it in the matcher only\""), "{text}");
        assert!(text.contains("Unit tests, Docs"), "{text}");
        // Answered once: a second answer is refused.
        assert!(answer(&core, q.id.as_str(), vec![pick(&["Refactor"]), pick(&["Docs"])], false).is_err());
    }

    #[test]
    fn dismissing_a_question_skips_it() {
        let core = core();
        open(&core);
        smol::block_on(core.send_message("s-2".into(), "@ask".into())).unwrap();
        let (item, _) = open_question(&core, "s-2").unwrap();
        smol::block_on(core.resolve_inbox(item, InboxAction::Dismiss)).unwrap();
        assert!(open_question(&core, "s-2").is_none());
        assert_eq!(state(&core, "s-2"), SessionState::Idle);
        assert!(transcript_text(&core, "s-2").contains("The user declined to answer"));
    }

    #[test]
    fn a_plan_is_approved_or_sent_back_with_feedback() {
        let core = core();
        open(&core);
        smol::block_on(core.send_message("s-2".into(), "@plan".into())).unwrap();
        let (_, q) = open_question(&core, "s-2").unwrap();
        assert_eq!(q.kind, QuestionKind::Plan);
        assert!(q.plan.as_deref().is_some_and(|p| p.contains("retention")));
        // Approve takes no note.
        let approve_with_note = QuestionAnswer { selected: vec![crate::core::convert::PLAN_APPROVE.into()], other: Some("but faster".into()) };
        assert!(answer(&core, q.id.as_str(), vec![approve_with_note], false).is_err());
        // Feedback alone sends the plan back.
        let feedback = QuestionAnswer { selected: vec![], other: Some("Keep the old refs too".into()) };
        answer(&core, q.id.as_str(), vec![feedback], false).unwrap();
        let text = transcript_text(&core, "s-2");
        assert!(text.contains("did not approve the plan; keep planning. Their feedback: Keep the old refs too"), "{text}");

        smol::block_on(core.send_message("s-2".into(), "@plan".into())).unwrap();
        let (_, q) = open_question(&core, "s-2").unwrap();
        answer(&core, q.id.as_str(), vec![pick(&[crate::core::convert::PLAN_APPROVE])], false).unwrap();
        assert!(transcript_text(&core, "s-2").contains("User has approved exiting plan mode"));
        assert_eq!(state(&core, "s-2"), SessionState::Idle);
    }

    /// Transcript text without the chunk boundaries (streamed text is split by words).
    fn said(core: &MockCore, session: &str) -> String {
        transcript_text(core, session).split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn code(e: &anyhow::Error) -> Option<i64> {
        e.downcast_ref::<CoreError>().map(|e| e.code)
    }

    #[test]
    fn quick_chat_lives_outside_the_sessions() {
        let core = core();
        open(&core);
        assert_eq!(smol::block_on(core.quick_list()).unwrap(), QuickChats::default());
        let id = smol::block_on(core.quick_send("what branch is this?
second line".into(), Some("haiku".into()), Some(Effort::Low), Some("opus".into()))).unwrap();
        let chat = core.inner.session(&id).unwrap();
        assert!(chat.is_quick());
        assert_eq!(chat.title, "what branch is this?");
        assert_eq!(chat.preset, Preset::Pair);
        assert_eq!((chat.model_choice.as_deref(), chat.effort), (Some("haiku"), Some(Effort::Low)));
        assert_eq!(chat.advisor_model.as_deref(), Some("opus"));
        assert_eq!(state(&core, &id), SessionState::Idle);
        assert!(said(&core, &id).contains("(mock) You said: what branch is this?"));
        // Not in the snapshot's sessions (Sessions list, board), but in its quick chats.
        let snap = open(&core);
        assert!(snap.sessions.iter().all(|s| s.id != id));
        assert_eq!(snap.quick.active.as_ref().map(|s| s.id.clone()), Some(id.clone()));
        // A second message goes to the same chat.
        let again = smol::block_on(core.quick_send("and now?".into(), None, None, None)).unwrap();
        assert_eq!(again, id);
        assert!(said(&core, &id).contains("(mock) You said: and now?"));
    }

    #[test]
    fn new_chat_archives_and_open_restores() {
        let core = core();
        open(&core);
        let first = smol::block_on(core.quick_send("first".into(), None, None, None)).unwrap();
        smol::block_on(core.quick_new()).unwrap();
        let list = smol::block_on(core.quick_list()).unwrap();
        assert!(list.active.is_none(), "new chat is lazy: nothing until the first message");
        assert_eq!(list.archived.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), vec![first.clone()]);
        let second = smol::block_on(core.quick_send("second".into(), None, None, None)).unwrap();
        assert_ne!(first, second);
        smol::block_on(core.quick_new()).unwrap();
        let list = smol::block_on(core.quick_list()).unwrap();
        assert_eq!(list.archived.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), vec![second.clone(), first.clone()], "newest first");
        // Reopening one makes it active again.
        smol::block_on(core.quick_open(first.clone())).unwrap();
        let list = smol::block_on(core.quick_list()).unwrap();
        assert_eq!(list.active.as_ref().map(|s| s.id.clone()), Some(first.clone()));
        assert_eq!(list.archived.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), vec![second.clone()]);
        assert_eq!(smol::block_on(core.quick_send("back".into(), None, None, None)).unwrap(), first);
        // Regular sessions are not quick chats.
        assert_eq!(code(&smol::block_on(core.quick_open("s-2".into())).unwrap_err()), Some(-32602));
    }

    #[test]
    fn quick_chat_asks_permission_and_cannot_be_stopped() {
        let core = core();
        open(&core);
        let id = smol::block_on(core.quick_send("@bash git status".into(), None, None, None)).unwrap();
        assert_eq!(state(&core, &id), SessionState::WaitingPermission);
        let item = core.inner.state.lock().inbox.iter().find_map(|i| match &i.kind {
            InboxKind::Permission(p) if p.session_id == id => Some((i.id.clone(), p.session_title.clone())),
            _ => None,
        });
        let (item, title) = item.expect("a permission prompt");
        assert_eq!(title, "Quick chat: @bash git status");
        assert_eq!(code(&smol::block_on(core.stop_session(id.clone(), None)).unwrap_err()), Some(-32602));
        assert_eq!(code(&smol::block_on(core.take_over(id.clone())).unwrap_err()), Some(-32602));
        smol::block_on(core.answer_permission(item, PermissionDecision::Allow, None)).unwrap();
        assert!(said(&core, &id).contains("exited 0"));
        // Archiving drops open prompts.
        smol::block_on(core.quick_send("@bash ls".into(), None, None, None)).unwrap();
        assert_eq!(state(&core, &id), SessionState::WaitingPermission);
        smol::block_on(core.quick_new()).unwrap();
        assert!(core.inner.state.lock().inbox.iter().all(|i| !matches!(&i.kind, InboxKind::Permission(p) if p.session_id == id)));
        assert!(core.inner.session(&id).unwrap().archived);
    }

    #[test]
    fn effort_is_recorded_and_changes_live() {
        let core = core();
        open(&core);
        let req = StartSession {
            card_id: Some("c-110".into()),
            backend: Backend::ClaudeCode,
            preset: Preset::Pair,
            model: "sonnet".into(),
            effort: Some(Effort::High),
            advisor_model: Some("opus".into()),
            extra_prompt: None,
            create_cards: false,
            permission_classifier: None,
            goal: Some("- tests pass\n- docs updated".into()),
            orchestrate: false,
        };
        let id = smol::block_on(core.start_session(req)).unwrap();
        let s = core.inner.session(&id).unwrap();
        assert_eq!(s.goal.as_ref().map(|g| g.condition.as_str()), Some("- tests pass - docs updated"));
        assert_eq!(s.effort, Some(Effort::High));
        assert_eq!(s.advisor_model.as_deref(), Some("opus"));
        smol::block_on(core.set_session_options(id.clone(), Some(Some("haiku".into())), Some(None), Some(Some("fable".into())))).unwrap();
        let s = core.inner.session(&id).unwrap();
        assert_eq!((s.model_choice.as_deref(), s.effort, s.advisor_model.as_deref()), (Some("haiku"), None, Some("fable")));
        // Absent fields stay as they are.
        smol::block_on(core.set_session_options(id.clone(), None, Some(Some(Effort::Max)), None)).unwrap();
        let s = core.inner.session(&id).unwrap();
        assert_eq!((s.model_choice.as_deref(), s.effort, s.advisor_model.as_deref()), (Some("haiku"), Some(Effort::Max), Some("fable")));
        smol::block_on(core.set_session_options(id.clone(), None, None, Some(None))).unwrap();
        assert_eq!(core.inner.session(&id).unwrap().advisor_model, None);
        let backends = smol::block_on(core.backends()).unwrap();
        assert!(backends.iter().any(|b| b.efforts.len() == Effort::ALL.len()));
    }

    #[test]
    fn quick_chats_upsert_keeps_history_newest_first() {
        let mk = |id: &str, at: &str, archived: bool| Session { id: id.into(), created_at: at.into(), archived, tool_scope: ToolScope::Quick, ..fixtures::sessions()[0].clone() };
        let mut q = QuickChats::default();
        q.upsert(mk("a", "2026-01-01T00:00:00Z", false));
        assert_eq!(q.active.as_ref().map(|s| s.id.as_str()), Some("a"));
        q.upsert(mk("a", "2026-01-01T00:00:00Z", true));
        q.upsert(mk("b", "2026-01-02T00:00:00Z", true));
        q.upsert(mk("c", "2026-01-03T00:00:00Z", false));
        assert!(q.active.as_ref().is_some_and(|s| s.id == "c"));
        assert_eq!(q.archived.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), vec!["b", "a"]);
        // Reopened: leaves the history.
        q.upsert(mk("a", "2026-01-01T00:00:00Z", false));
        assert_eq!(q.active.as_ref().map(|s| s.id.as_str()), Some("a"));
        assert_eq!(q.archived.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), vec!["b"]);
        assert!(q.find("b").is_some() && q.find("zzz").is_none());
    }

    #[test]
    fn interrupting_withdraws_the_question() {
        let core = core();
        open(&core);
        smol::block_on(core.send_message("s-2".into(), "@ask".into())).unwrap();
        let (_, q) = open_question(&core, "s-2").unwrap();
        smol::block_on(core.interrupt("s-2".into())).unwrap();
        assert!(open_question(&core, "s-2").is_none());
        assert_eq!(state(&core, "s-2"), SessionState::Interrupted);
        assert!(answer(&core, q.id.as_str(), vec![pick(&["Refactor"]), pick(&["Docs"])], false).is_err());
    }
}
