//! The conversations an alate is having at once.
//!
//! A session is one agent context: one [`Agent`], one transcript, one file
//! under `~/.aphid/sessions`. An alate hosts several rather than being one, which
//! is what lets a scheduled job run without landing in the middle of what you
//! were saying.
//!
//! Three kinds, and each ends differently:
//!
//! - [`Kind::Resident`] is made at start-up and never closed. The heartbeat
//!   wakes here, so context builds up across the day.
//! - [`Kind::Attached`] is made by a client and dies with it, and is named
//!   after the channel that client said it was. Work that should outlive a
//!   terminal does not belong here. A **durable** client is a bridge, and its
//!   session lives as long as there is work left in it, connection or not.
//! - [`Kind::Cron`] is made by a job and ends when its run ends. It starts
//!   empty every time.
//!
//! A follow-up keeps its session open until it has run, and a question until it
//! is answered. The session of a terminal still goes with its terminal, and its
//! questions with it.
//!
//! What waits to run in a session is not here. It is in the
//! [`store`](crate::store), and the daemon starts a run when the session can
//! take one.
//!
//! What they share is everything that is *the alate* rather than a
//! conversation: the memory, the crontab, the plugin host, the model and the
//! permission gate. A cron job can write a fact the resident session recalls an
//! hour later, which is the point of sharing a memory and not a transcript.
//!
//! A session's id is its **session file's** id, so one name identifies a
//! conversation whether it is running or long finished on disk, and `/session
//! <id>` needs no second namespace.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aphid_agent::{Agent, AgentHandle, RunOutcome, StreamFn};
use aphid_code::harness::{self, HarnessOptions};
use aphid_code::plugins::permissions::{AllowAll, Confirmer, DenyAll, PermissionGate, Permissions};
use aphid_code::session::{self, SessionComponent};
use aphid_code::tools::Workspace;
use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use crate::approval::Approval;
use crate::config::{Config, Permissions as Wanted};
use crate::cron::{self, Caller, CronComponent};
use crate::gateway::message::Route;
use crate::gateway::reply::{self, ReplyComponent};
use crate::gateway::{GatewayComponent, Inbox, Origin, Outbox, Outlet, Owner, Publisher};
use crate::home::Home;
use crate::memory::{self, MemoryComponent};
use crate::store::{COLONY, Claimed, Reply, SessionId, Target};

/// Why a session exists, and therefore when it ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Kind {
    /// Made at start-up, never closed. Where the heartbeat wakes.
    Resident,
    /// Made by a client, and ended when that connection closes — or, for a
    /// durable one, when nothing is left to do in it either.
    ///
    /// `channel` is what that client said it was — `telegram: 42` — and is
    /// absent for a terminal, which says nothing. It exists so a listing says
    /// **where** a conversation is being had: an alate with a bot on it has
    /// sessions that nobody at this keyboard opened.
    ///
    /// Which connection is not here: a durable session is given from one to
    /// the next, and the kind is written down.
    Attached {
        channel: Option<String>,
        attachments: bool,
        durable: bool,
    },
    /// Made by a job, or by a follow-up whose session is gone, and ended when
    /// its run ends.
    ///
    /// `origin` is the conversation the job was scheduled in, and the only one
    /// this session can speak into: nobody is watching a job's own session.
    /// Absent for a job written by hand, or scheduled somewhere that is not a
    /// conversation anybody returns to.
    Cron {
        name: String,
        origin: Option<crate::gateway::Origin>,
    },
}

impl Kind {
    /// A word for the status line and the session list.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Kind::Resident => "resident".to_owned(),
            Kind::Attached {
                channel: Some(channel),
                ..
            } => channel.clone(),
            Kind::Attached { .. } => "attached".to_owned(),
            Kind::Cron { name, .. } => format!("cron: {name}"),
        }
    }

    /// The address a job scheduled in this session should answer to.
    ///
    /// A job's own session is not one: it is closed when its run ends, and
    /// nobody watches it while it lives, so a job scheduled by a job answers
    /// where the first one answers rather than into a conversation that has
    /// already gone.
    #[must_use]
    pub fn origin(&self, id: &str) -> Option<crate::gateway::Origin> {
        match self {
            Kind::Cron { origin, .. } => origin.clone(),
            _ => Some(crate::gateway::Origin::new(id, self.label())),
        }
    }

    /// The name of the client that must get what the agent says here, even
    /// when it is not attached at that moment.
    ///
    /// None for a terminal, which reads along or does not. None for a group of
    /// a colony either, although its client is durable: the prose of a turn
    /// never goes to a colony. Refer to [`crate::colony`].
    #[must_use]
    pub fn answers_to(&self) -> Option<&str> {
        match self {
            Kind::Attached {
                channel: Some(channel),
                durable: true,
                ..
            } if !channel.starts_with(COLONY) => Some(channel),
            Kind::Attached { .. } | Kind::Resident | Kind::Cron { .. } => None,
        }
    }
}

/// What a session looks like from outside.
///
/// The kind is a word and not a [`Kind`], because a session read off the disk
/// has no kind to report — the file records what was said, not why the session
/// existed — and a client only ever prints it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    pub id: String,
    /// Cut when it is long, so this is nothing to find a session by.
    pub kind: String,
    /// When it started, as a local time somebody can read.
    pub started: String,
    /// Whether a run is in flight. Always false for one read off the disk.
    pub running: bool,
}

/// One conversation.
pub struct Session {
    pub id: String,
    pub kind: Kind,
    pub created: DateTime<Local>,
    /// The connection it belongs to, for one made by a client.
    pub owner: Owner,
    /// Its client asked for a new conversation, and does not come back here.
    pub released: bool,
    /// Runs nothing before this. A session found after a restart waits for its
    /// client a moment, so that somebody is there to hear the answer.
    pub held: Option<DateTime<Utc>>,
    /// `Some` while idle. The run in flight takes it and hands it back.
    agent: Option<Agent>,
    handle: AgentHandle,
    /// Kept so its transcript can be flushed when the session closes.
    plugin: Arc<SessionComponent>,
}

/// How a run begins.
pub enum Step {
    /// Say this, and go on until the model stops.
    Prompt(String),
    /// Go on from the transcript as it is.
    Resume,
    /// Make the calls that were approved, and say what came of them with
    /// whatever else the run is for.
    Approve(Approval),
}

/// A run that stopped.
pub struct Ended {
    pub session: String,
    pub claimed: Claimed,
    /// `None` when it panicked. The agent went with it, so its session can
    /// never run anything again.
    pub outcome: Option<RunOutcome>,
}

/// A label that fits in a column beside an id and a time.
fn short(label: String) -> String {
    const LONGEST: usize = 32;
    if label.chars().count() <= LONGEST {
        return label;
    }
    let mut cut: String = label.chars().take(LONGEST - 1).collect();
    cut.push('…');
    cut
}

impl Session {
    #[must_use]
    pub fn info(&self) -> Info {
        Info {
            id: self.id.clone(),
            kind: short(self.kind.label()),
            started: self.created.format("%Y-%m-%d %H:%M").to_string(),
            running: self.agent.is_none(),
        }
    }

    /// Where this session's transcript is written.
    #[must_use]
    pub fn path(&self) -> Option<std::path::PathBuf> {
        self.plugin.path()
    }

    /// The message this session's next one hangs from: where its branch of
    /// the file ends.
    #[must_use]
    pub fn tip(&self) -> Option<String> {
        self.plugin
            .with_store(|store| store.tip().map(ToOwned::to_owned))
            .ok()
            .flatten()
    }

    /// Move this session within its file, while it is idle.
    ///
    /// # Errors
    ///
    /// Fails while a run is in flight, and as [`session::checkout`] does.
    pub fn checkout(
        &mut self,
        node: &str,
        how: session::Move,
    ) -> Result<session::Checkout, String> {
        let agent = self
            .agent
            .as_mut()
            .ok_or("a run is going: wait for it to end, or cancel it")?;
        session::checkout(&self.plugin, agent, node, how)
    }

    /// Ask the run in flight to stop at its next checkpoint.
    pub fn cancel(&self) {
        self.handle.cancel();
    }

    /// Whether no run is in flight.
    #[must_use]
    pub fn idle(&self) -> bool {
        self.agent.is_some()
    }

    /// Whether a run could start here at `now`.
    #[must_use]
    pub fn ready(&self, now: DateTime<Utc>) -> bool {
        self.idle() && self.held.is_none_or(|until| until <= now)
    }

    /// How far the run that began after the message `start` got.
    ///
    /// # Errors
    ///
    /// Fails as [`session::progress`] does.
    pub fn progress(&self, start: Option<&str>) -> Result<session::Progress, String> {
        session::progress(&self.plugin, start)
    }

    /// What the agent said after the message `start`, for whoever must get it.
    /// Empty when nobody must, and while a run is in flight.
    #[must_use]
    pub fn replies(&self, start: Option<&str>) -> Vec<Reply> {
        match &self.agent {
            Some(agent) if self.kind.answers_to().is_some() => {
                reply::since(&self.plugin, agent.transcript(), start)
            }
            Some(_) | None => Vec::new(),
        }
    }

    /// Make the transcript one a run can go on from, while the session is idle.
    ///
    /// # Errors
    ///
    /// Fails while a run is in flight, and as [`session::repair`] does.
    pub fn repair(&mut self, reason: &str) -> Result<usize, String> {
        let agent = self.agent.as_mut().ok_or("a run is going")?;
        session::repair(&self.plugin, agent, reason)
    }
}

/// Every session the daemon is holding, and every run in flight.
pub struct Sessions {
    open: HashMap<String, Session>,
    /// Runs in flight, each yielding the agent it borrowed and what the run
    /// produced.
    running: JoinSet<(Agent, RunOutcome)>,
    /// What each running task is doing. A task that panics gives back its id
    /// and nothing else, so this has to be kept out here.
    tasks: HashMap<tokio::task::Id, (String, Claimed)>,
    resident: Option<String>,
}

impl Sessions {
    #[must_use]
    pub fn new() -> Self {
        Self {
            open: HashMap::new(),
            running: JoinSet::new(),
            tasks: HashMap::new(),
            resident: None,
        }
    }

    /// The resident session's id, once one has been opened.
    #[must_use]
    pub fn resident(&self) -> Option<&str> {
        self.resident.as_deref()
    }

    pub fn insert(&mut self, session: Session) {
        if session.kind == Kind::Resident {
            self.resident = Some(session.id.clone());
        }
        self.open.insert(session.id.clone(), session);
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Session> {
        self.open.get(id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Session> {
        self.open.get_mut(id)
    }

    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.open.contains_key(id)
    }

    /// Every open session, newest first.
    #[must_use]
    pub fn list(&self) -> Vec<Info> {
        let mut infos: Vec<Info> = self.open.values().map(Session::info).collect();
        infos.sort_by(|left, right| right.started.cmp(&left.started));
        infos
    }

    /// The ids of the sessions a closing connection owned.
    #[must_use]
    pub fn owned_by(&self, connection: u64) -> Vec<String> {
        self.open
            .values()
            .filter(|session| session.owner.get() == Some(connection))
            .map(|session| session.id.clone())
            .collect()
    }

    /// The session a durable client that calls itself `channel` left behind:
    /// the newest, when there is more than one.
    #[must_use]
    pub fn adoptable(&self, channel: &str) -> Option<String> {
        self.open
            .values()
            .filter(|session| {
                matches!(&session.kind, Kind::Attached { durable: true, channel: Some(name), .. }
                    if name == channel)
                    && !session.released
                    && session.owner.get().is_none()
            })
            .max_by_key(|session| session.created)
            .map(|session| session.id.clone())
    }

    /// Whether a run for `target` is in flight, even one that was cancelled
    /// and has not stopped yet.
    ///
    /// Asked of the run and not of the session: a follow-up can run in the
    /// session that a job left open for it, and that is not the job.
    #[must_use]
    pub fn working(&self, target: &Target) -> bool {
        self.tasks
            .values()
            .any(|(_, claimed)| claimed.events.iter().any(|event| event.target == *target))
    }

    /// When the next session stops waiting for its client.
    #[must_use]
    pub fn next_held(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.open
            .values()
            .filter_map(|session| session.held)
            .filter(|until| *until > now)
            .min()
    }

    /// Close a session, cancelling anything it had in flight.
    ///
    /// The transcript is already on disk — the session plugin appends as
    /// messages are committed — so this loses nothing but the context.
    pub fn close(&mut self, id: &str) -> Option<Session> {
        let session = self.open.remove(id)?;
        session.cancel();
        Some(session)
    }

    /// Start a run in a session. Nothing happens when it is not idle.
    ///
    /// This is what makes jobs concurrent: each run is a task of its own, and
    /// a long conversation in one session holds up nothing in another.
    pub fn start(&mut self, id: &str, claimed: Claimed, step: Step) {
        let Some(session) = self.open.get_mut(id) else {
            return;
        };
        let Some(agent) = session.agent.take() else {
            return;
        };
        let plugin = Arc::clone(&session.plugin);
        let events = claimed.clone();
        let handle = self.running.spawn(async move {
            let mut agent = agent;
            let outcome = match step {
                Step::Prompt(text) => agent.prompt(&text).await,
                Step::Resume => agent.resume().await,
                Step::Approve(approval) => approval.run(&mut agent, &plugin, &events).await,
            };
            (agent, outcome)
        });
        self.tasks.insert(handle.id(), (id.to_owned(), claimed));
    }

    /// Wait for the next run to finish.
    ///
    /// Pending for ever when nothing is running, which is what a `select!` arm
    /// wants: an empty [`JoinSet`] returning `None` at once would spin the loop.
    pub async fn finished(&mut self) -> Ended {
        loop {
            // With the id, because a panicked task carries nothing else that
            // says which session it was.
            let Some(joined) = self.running.join_next_with_id().await else {
                std::future::pending::<()>().await;
                continue;
            };
            let (task, returned) = match joined {
                Ok((task, returned)) => (task, Some(returned)),
                Err(error) => (error.id(), None),
            };
            let Some((session, claimed)) = self.tasks.remove(&task) else {
                continue;
            };
            let outcome = returned.map(|(agent, outcome)| {
                // Give the agent back, unless the session went while it ran.
                if let Some(session) = self.open.get_mut(&session) {
                    session.agent = Some(agent);
                }
                outcome
            });
            return Ended {
                session,
                claimed,
                outcome,
            };
        }
    }

    /// Stop everything, on the way out.
    ///
    /// Aborted first: a tool that hears it was cancelled writes that down, and
    /// the next process would read it as something the user did.
    pub fn shutdown(&mut self) {
        self.running.abort_all();
        for session in self.open.values() {
            session.cancel();
        }
    }
}

impl Default for Sessions {
    fn default() -> Self {
        Self::new()
    }
}

/// Everything needed to make a session, held once and used many times.
///
/// The parts that must happen exactly once for the whole daemon — discovering
/// and loading the scripts, installing a script backend, telling the host a
/// session began — are done by the caller and their results handed here. What
/// is left is per-session: a fresh transcript, a fresh file, and a system
/// prompt built from the memory and the crontab **as they are now**, so a job
/// that fires at nine knows what the alate learned at eight.
pub struct Blueprint {
    pub home: Home,
    pub config: Config,
    pub model: aphid_core::Model,
    pub api_key: Option<String>,
    pub workspace: Workspace,
    /// The shared, global sessions directory — computed once at the edge
    /// (`aphid-cli`), not derived here, so tests can sandbox it exactly as
    /// they already sandbox `home`.
    pub sessions_dir: PathBuf,
    pub publisher: Publisher,
    /// Where a session puts what somebody must get.
    pub outbox: Outbox,
    /// Where a session puts what it wants to come back to.
    pub inbox: Inbox,
    pub memory: memory::Shared,
    pub crontab: cron::Shared,
    /// One composition for the whole alate, not one per session.
    ///
    /// The plugin host is shared, the memory is shared, and a tick is a
    /// property of the daemon rather than of whichever conversation happens to
    /// be open. A composition per session would mean a plugin subscribed N
    /// times and a daemon-level announcement with nowhere to go.
    pub composition: aphid_agent::rt::Composition,
    pub stream_fn: Option<StreamFn>,
    pub processes: Arc<aphid_agent::exec::Registry>,
    /// The permission gate. One for the whole alate, so "allow always" answered
    /// in one session is remembered in the next.
    pub permissions: Arc<Permissions>,
    /// The colony, when there is one.
    ///
    /// One of the two `cfg`s the bridge costs. Telegram needed none because a
    /// chat is a gateway client and touches nothing inside a run; colony tools
    /// do run inside one.
    #[cfg(feature = "colony")]
    pub colony: Option<crate::colony::Shared>,
}

impl Blueprint {
    /// The gate a configuration asks for.
    ///
    /// `gateway` is what asks whoever is attached; the other two answer without
    /// asking anybody.
    #[must_use]
    pub fn permissions(config: &Config, gateway: Arc<dyn Confirmer>) -> Arc<Permissions> {
        let confirmer: Arc<dyn Confirmer> = match config.permissions {
            Wanted::Ask => gateway,
            Wanted::Allow => Arc::new(AllowAll),
            Wanted::Deny => Arc::new(DenyAll),
        };
        Arc::new(Permissions::new(confirmer))
    }

    /// Open a session of this kind, for the connection that owns it.
    ///
    /// # Errors
    ///
    /// Fails when the session file cannot be opened.
    pub fn open(&self, kind: Kind, owner: Option<u64>) -> Result<Session, String> {
        self.open_at(kind, owner, None)
    }

    /// Open a session of this kind that continues a stored one, at the message
    /// `resume` names, under the id `id`.
    ///
    /// The file is the stored session's own. A fork of a conversation that is
    /// still open is a second writer of the same file, which is safe: each
    /// writes whole lines at the end, and each message names its parent.
    ///
    /// # Errors
    ///
    /// Fails when the session file cannot be opened or the message is not in
    /// it.
    pub fn open_at(
        &self,
        kind: Kind,
        owner: Option<u64>,
        resume: Option<(&session::Resume, &str)>,
    ) -> Result<Session, String> {
        let owner = Owner::new(owner);
        let mut options = HarnessOptions::new(self.workspace.clone(), self.model.clone());
        options.system = Some(crate::prompts::SYSTEM.to_owned());
        options.cwd = self.workspace.root().to_path_buf();
        options.thinking = self
            .config
            .thinking
            .and_then(crate::config::Thinking::level);
        options.api_key = self.api_key.clone().map(Into::into);
        options.stream_fn = self.stream_fn.clone();
        options.processes = Arc::clone(&self.processes);
        options.composition = self.composition.clone();

        // The session file is opened first, because its id *is* the session's,
        // and the plugins below have to be told which session they speak for
        // before any of them can send a frame.
        let directory = &self.sessions_dir;
        let model_id = options.model.id.to_string();
        let (plugin, resumed) = session::attach(
            directory,
            self.workspace.root(),
            &options.cwd,
            Some(&model_id),
            resume.map(|(resume, _)| resume),
            Arc::clone(&options.composition.transcript),
        )
        .map_err(|error| {
            format!(
                "could not open a session in {}: {error}",
                directory.display()
            )
        })?;
        let id = match resume {
            Some((_, id)) => id.to_owned(),
            None => plugin.id().ok_or("the new session has no id")?,
        };

        // The scope every announcement from this session is stamped with, so
        // its gateway, its transcript and its memory notes reach its own
        // clients and nobody else's. The id exists only now, which is why the
        // session component is told after it was built rather than in its
        // constructor.
        plugin.set_scope(Some(id.clone().into()));
        options.scope = Some(id.clone());

        // The map of the memory and the list of the jobs, never their contents:
        // the agent sees what exists and calls `recall` for the rest.
        let mut appended = String::new();
        let paths = memory::lock(&self.memory).paths().unwrap_or_default();
        if let Some(section) = memory::prompt_section(&paths) {
            appended.push_str(&section);
        }
        if let Some(section) = cron::lock(&self.crontab).prompt_section() {
            appended.push_str(&section);
        }
        let waiting = self
            .inbox
            .store()
            .follow_ups()
            .map_err(|error| error.to_string())?;
        if let Some(section) = cron::follow_up_section(&waiting) {
            appended.push_str(&section);
        }
        #[cfg(feature = "colony")]
        if let Some(section) = self
            .colony
            .as_ref()
            .and_then(|colony| colony.prompt_section())
        {
            appended.push_str(&section);
        }
        if !appended.is_empty() {
            options.append_system = Some(appended);
        }

        options.composition.mount(
            Arc::new(GatewayComponent::new(
                Some(id.clone().into()),
                self.publisher.for_session(&id),
                &options.composition,
            )),
            serde_json::Value::Null,
        )?;
        if let Kind::Attached {
            ref channel,
            attachments: true,
            ..
        } = kind
            && self.config.gateway.attachment_limit > 0
        {
            options.composition.mount(
                Arc::new(crate::gateway::attachment::AttachmentComponent::new(
                    self.workspace.clone(),
                    id.clone(),
                    channel
                        .clone()
                        .unwrap_or_else(|| "attached gateway".to_owned()),
                    Outlet::new(self.publisher.clone(), owner.clone()),
                    self.permissions.clone(),
                    self.config.gateway.attachment_limit,
                    &options.composition,
                )),
                serde_json::Value::Null,
            )?;
        }
        // The `cron` tool this conversation offers, carrying its own address, so
        // a job scheduled here knows where to answer, and a follow-up where to
        // come back to.
        options.composition.mount(
            Arc::new(CronComponent::new(
                self.crontab.clone(),
                self.inbox.clone(),
                Caller::new(SessionId::new(&id), &kind),
                &options.composition,
            )),
            serde_json::Value::Null,
        )?;
        // A job speaks in the conversation that scheduled it, and only there.
        // Nobody is watching a job's own session, so without this its findings
        // reach the transcript and no person.
        if let Kind::Cron {
            origin: Some(ref origin),
            ..
        } = kind
        {
            options.composition.mount(
                Arc::new(crate::gateway::message::MessageComponent::new(
                    id.clone(),
                    kind.label(),
                    origin.clone(),
                    self.route(origin, &id, &plugin),
                    &options.composition,
                )),
                serde_json::Value::Null,
            )?;
        }
        options.composition.mount(
            Arc::new(MemoryComponent::new(
                Some(id.clone().into()),
                self.memory.clone(),
                &self.config.memory,
                &options.composition,
            )),
            serde_json::Value::Null,
        )?;
        // One `Permissions` for the whole alate, so "allow always" answered in
        // one session is remembered in the next. The gate around it is
        // per-session, because that is what a composition is.
        options.composition.mount(
            Arc::new(PermissionGate::new(
                Some(id.clone().into()),
                self.permissions.clone(),
                &options.composition,
            )),
            serde_json::Value::Null,
        )?;

        options
            .composition
            .mount(plugin.clone(), serde_json::Value::Null)?;
        if kind.answers_to().is_some() {
            options.composition.mount(
                Arc::new(ReplyComponent::new(
                    SessionId::new(&id),
                    plugin.clone(),
                    self.outbox.clone(),
                    &options.composition,
                )),
                serde_json::Value::Null,
            )?;
        }

        let mut harness = harness::build(options);
        if let Some(restored) = &resumed {
            session::splice(&mut harness.agent, restored, Some(&plugin));
        }
        Ok(Session {
            id,
            kind,
            created: Local::now(),
            owner,
            released: false,
            held: None,
            handle: harness.agent.handle(),
            agent: Some(harness.agent),
            plugin,
        })
    }
}

impl Blueprint {
    /// How a job reaches the conversation that scheduled it.
    fn route(&self, origin: &Origin, id: &str, plugin: &Arc<SessionComponent>) -> Route {
        #[cfg(feature = "colony")]
        if let Some(colony) = &self.colony
            && let Some(group) = origin.label.strip_prefix(COLONY)
        {
            return Route::Colony {
                colony: colony.clone(),
                group: group.to_owned(),
            };
        }
        match origin.channel() {
            // An alate that left the colony has nobody to bring it there.
            Some(channel) if channel.starts_with(COLONY) => Route::Now(self.publisher.clone()),
            Some(channel) => Route::Kept {
                outbox: self.outbox.clone(),
                channel: channel.to_owned(),
                session: SessionId::new(id),
                transcript: plugin.clone(),
            },
            None => Route::Now(self.publisher.clone()),
        }
    }
}

/// How many stored sessions a client is told about.
///
/// A machine that has run an alate for a month has hundreds of session files,
/// and a list that long is of no use to anybody: what a reader looks for is
/// nearly always among the last few. The open sessions are not counted against
/// this, because a conversation that runs now must never be missing from a
/// list of what there is.
///
/// The cut is only in what is listed. [`aphid_code::session::resolve`] still
/// reads the whole directory, so `/session <id>` opens an older conversation
/// that this no longer names.
pub const RECENT: usize = 20;

/// The most recent sessions on disk that are not open, newest first.
///
/// The open ones are filtered out so a list never shows one conversation twice.
/// At most [`RECENT`] of them come back.
#[must_use]
pub fn stored(workspace: &Workspace, sessions_dir: &Path, open: &Sessions) -> Vec<Info> {
    session::list_for(sessions_dir, workspace.root())
        .into_iter()
        .filter(|summary| !open.contains(&summary.header.id))
        .take(RECENT)
        .map(|summary| Info {
            id: summary.header.id.clone(),
            kind: "stored".to_owned(),
            started: summary
                .header
                .started
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            running: false,
        })
        .collect()
}
