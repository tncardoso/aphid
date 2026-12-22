//! What an alate was asked to do, and how far it got, in SQLite.
//!
//! The rest of an alate's home is files somebody can open in an editor. This
//! is not, because it has to survive the process at any instruction: an event
//! is taken by a run, and a run ends with its events, in one transaction or
//! not at all.
//!
//! An [`Event`] is one reason to run. A [`Run`] is one period of work in one
//! session, and holds the events it was started with. Every change of state is
//! one method here and one transaction inside it, so there is no order of
//! calls in which a crash leaves half a change behind.
//!
//! A [`Message`] is the other direction: something somebody must get, kept
//! until it was delivered. Together these are the outbox. A run ends in the
//! same transaction that stores what it said.
//!
//! A [`Question`] is a tool call that needs a person's answer. One that nobody
//! has answered yet is kept, and the answer is an event as any other.
//!
//! One connection behind a mutex, as in `aphid-colony`'s store. There are a
//! handful of writes in a minute, so whoever has one calls straight in.

mod question;
mod schema;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::gateway::Origin;
use crate::sessions::Kind;

pub use question::{Answered, Asked, NewQuestion, Question, QuestionId, QuestionState, Start};
pub use schema::SCHEMA;

/// How many times a run is started, counting the first, before its events are
/// given up on. A crash and a provider that fails count the same.
pub const ATTEMPTS: u32 = 3;

/// How long a finished record is kept.
pub const KEPT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// What the name of a colony's client begins with: `colony: #general`.
pub const COLONY: &str = "colony: ";

/// Why the store would not answer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{path}: {source}")]
    Open {
        path: PathBuf,
        #[source]
        source: rusqlite::Error,
    },
    #[error("{path}: {reason}")]
    Corrupt { path: PathBuf, reason: String },
    #[error("{path}: schema {found} was written by a newer aphid; this one understands {SCHEMA}")]
    Version { path: PathBuf, found: u32 },
    #[error("the alate database: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("the alate database holds a row this build cannot read: {0}")]
    Malformed(String),
}

/// What makes an event itself and no other: a second insert under the same key
/// does nothing.
///
/// Whoever sends an event derives the key from what it is about, so that
/// sending it again after a crash computes the same one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EventKey(String);

impl EventKey {
    /// Longer than any key this crate makes. A client chooses its own.
    const LONGEST: usize = 256;

    /// Read a key a client sent. `None` when it is empty or too long to be one.
    #[must_use]
    pub fn parse(said: &str) -> Option<Self> {
        (!said.is_empty() && said.len() <= Self::LONGEST).then(|| Self(said.to_owned()))
    }

    /// A key for something said once, that nobody will say again: a line typed
    /// at a terminal.
    #[must_use]
    pub fn unique() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        Self(format!(
            "local:{}-{}-{}",
            Utc::now().timestamp_micros(),
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// One occurrence of a job. `since` tells a rewritten job from the one
    /// before it under the same name.
    #[must_use]
    pub fn cron(entry: &crate::cron::Entry, occurrence: DateTime<chrono::Local>) -> Self {
        Self(format!(
            "cron:{}:{}:{}",
            entry.name,
            entry.since.map_or(0, |since| since.timestamp_micros()),
            occurrence.timestamp()
        ))
    }

    /// The wake that was due at `at`.
    #[must_use]
    pub fn heartbeat(at: DateTime<Utc>) -> Self {
        Self(format!("heartbeat:{}", at.timestamp_micros()))
    }

    /// Something a session told itself to come back to, `created` then.
    #[must_use]
    pub fn follow_up(session: &SessionId, name: &JobName, created: DateTime<Utc>) -> Self {
        Self(format!(
            "follow-up:{}:{}:{}",
            session.0,
            name.0,
            created.timestamp_micros()
        ))
    }

    /// What became of a question.
    #[must_use]
    pub fn answer(question: QuestionId) -> Self {
        Self(format!("answer:{}", question.get()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A session, by the id of its file.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A job, by its name in the crontab, or a follow-up.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobName(String);

impl JobName {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct RunId(i64);

/// Who asked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "from", rename_all = "snake_case")]
pub enum Source {
    /// A terminal, a window or a chat. `channel` is what it said it was.
    Client {
        channel: Option<String>,
    },
    /// Something said in a colony, to an agent that may be alone with it.
    Colony {
        channel: String,
    },
    Plugin {
        name: String,
    },
    Heartbeat,
    Cron {
        name: JobName,
        origin: Option<Origin>,
    },
    /// Something the agent told itself to come back to, once. `origin` is for
    /// when the session it was said in is gone by then.
    FollowUp {
        name: JobName,
        origin: Option<Origin>,
    },
    /// A question that was answered, or that expired, after its call had
    /// stopped waiting.
    Answer {
        question: QuestionId,
    },
}

impl Source {
    /// The source a connection speaks for, by the name it attached under.
    #[must_use]
    pub fn client(channel: Option<String>) -> Self {
        match channel {
            Some(channel) if channel.starts_with(COLONY) => Self::Colony { channel },
            channel => Self::Client { channel },
        }
    }

    /// Whether nobody is waiting at a screen for the answer. Such a run is
    /// tried again when the provider fails; anybody else sees the error, and
    /// can decide for themselves.
    #[must_use]
    pub fn unattended(&self) -> bool {
        match self {
            // An answer comes long after the question, from somebody who has
            // moved on, and what the call gave must still reach the agent.
            Self::Colony { .. }
            | Self::Heartbeat
            | Self::Cron { .. }
            | Self::FollowUp { .. }
            | Self::Answer { .. } => true,
            Self::Client { .. } | Self::Plugin { .. } => false,
        }
    }
}

/// Where an event runs.
///
/// A job is named and not given a session, because its session is made when
/// its run starts. The resident session is named for the same kind of reason:
/// the one that is there tomorrow may be another.
///
/// A follow-up is for the session that made it. When that session closes, the
/// follow-up gets a target of its own, which a job of the same name is not.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "to", content = "id", rename_all = "snake_case")]
pub enum Target {
    Resident,
    Session(SessionId),
    Job(JobName),
    /// A follow-up whose session is gone. It gets a new one, as a job does.
    FollowUp(JobName),
}

/// What an event says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    Text(String),
    /// Audio that nobody has read yet, under the name its bridge knows it by.
    /// No run can take it until [`Store::heard`] puts words in its place.
    Recording {
        file: String,
    },
}

/// An event that nobody has stored yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewEvent {
    pub key: EventKey,
    pub source: Source,
    pub target: Target,
    pub body: Body,
    pub not_before: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventState {
    Pending,
    Claimed {
        run: RunId,
    },
    Done {
        run: RunId,
    },
    Cancelled,
    /// Given up on. Kept until somebody looks.
    Dead {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub key: EventKey,
    pub source: Source,
    pub target: Target,
    pub body: Body,
    pub state: EventState,
    pub not_before: DateTime<Utc>,
}

impl Event {
    /// What the agent is told, or `None` for a recording that nobody has read.
    ///
    /// A follow-up says what it is, and so does an answer. They come into a
    /// conversation where the other lines are a person's, and nobody has just
    /// written this one.
    #[must_use]
    pub fn prompt(&self) -> Option<String> {
        let Body::Text(text) = &self.body else {
            return None;
        };
        let name = match &self.source {
            Source::Client { .. }
            | Source::Colony { .. }
            | Source::Plugin { .. }
            | Source::Heartbeat
            | Source::Cron { .. } => return Some(text.clone()),
            Source::Answer { .. } => return Some(answered(text, None)),
            Source::FollowUp { name, .. } => name,
        };
        let moved = match &self.target {
            Target::FollowUp(_) => {
                " The session you scheduled it in has ended, so this one starts empty."
            }
            Target::Resident | Target::Session(_) | Target::Job(_) => "",
        };
        Some(format!(
            "<follow_up name=\"{}\" due=\"{}\">\nYou scheduled this for yourself with `cron`. \
             Nobody has just written it.{moved}\n\n{text}\n</follow_up>",
            name.0,
            self.not_before
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M"),
        ))
    }
}

/// What the agent is told of a question that is over: `text`, and what the call
/// gave when it ran.
pub(crate) fn answered(text: &str, result: Option<&str>) -> String {
    let result = result.map_or_else(String::new, |result| format!("\n\n{result}"));
    format!(
        "<approval>\nThis is about a call of yours that waited for permission. Nobody has just \
         written it.\n\n{text}{result}\n</approval>"
    )
}

/// A follow-up whose time has not come.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FollowUp {
    pub name: JobName,
    pub origin: Option<Origin>,
    pub prompt: String,
    pub at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunState {
    Running,
    /// To be started again at this time, after a crash or a provider failure.
    Waiting {
        until: DateTime<Utc>,
    },
    Finished,
    Cancelled,
    Failed {
        error: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub id: RunId,
    pub session: SessionId,
    /// The last message of the transcript before this run added any.
    pub start_tip: Option<String>,
    /// Which attempt this is, from 1.
    pub attempt: u32,
    /// When its first attempt began.
    pub started: DateTime<Utc>,
    pub state: RunState,
}

/// A run, and what it is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claimed {
    pub run: Run,
    pub events: Vec<Event>,
}

impl Claimed {
    /// Every event of the run, as one prompt.
    #[must_use]
    pub fn prompt(&self) -> String {
        self.events
            .iter()
            .filter_map(Event::prompt)
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    #[must_use]
    pub fn unattended(&self) -> bool {
        self.events.iter().all(|event| event.source.unattended())
    }
}

/// What became of an event that was offered.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Accepted {
    Stored,
    /// Already here under this key, whatever has happened to it since.
    Duplicate,
    /// A job that already has one event waiting. This one is not kept.
    Skipped,
    /// Its session is not open, so nothing would ever run it.
    NoSession,
}

/// How a run ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ending {
    Finished,
    Cancelled,
    /// It failed in front of whoever asked, so its events are over with it.
    Failed {
        error: String,
    },
    /// It failed where nobody was looking, so its events stay to be found.
    Dead {
        error: String,
    },
}

/// What makes a message itself and no other, for the reason an [`EventKey`]
/// exists: whoever writes the same message again after a crash computes the
/// same key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MessageKey(String);

impl MessageKey {
    /// A key as a client or the database gives it back.
    #[must_use]
    pub fn new(said: impl Into<String>) -> Self {
        Self(said.into())
    }

    /// What the agent said in one message of a transcript.
    #[must_use]
    pub fn reply(session: &SessionId, message: &str) -> Self {
        Self(format!("reply:{}:{message}", session.0))
    }

    /// How a run failed.
    fn error(run: RunId) -> Self {
        Self(format!("error:{}", run.0))
    }

    /// One call of a tool. The id of a call is the provider's, and some
    /// providers start again from the same one in each turn, so the message
    /// `tip` that holds the call is part of it.
    #[must_use]
    pub fn call(session: &SessionId, tip: Option<&str>, call: &str) -> Self {
        Self(format!("call:{}:{}:{call}", session.0, tip.unwrap_or("")))
    }

    /// A signed Nostr event, whose id is a hash of all it says.
    #[must_use]
    pub fn colony(event: &str) -> Self {
        Self(format!("colony:{event}"))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Where a message goes.
///
/// A name, and never a session or a connection: both are gone after a restart,
/// and a chat that started a new conversation is still the same chat.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "to", content = "name", rename_all = "snake_case")]
pub enum Destination {
    /// The client that attaches under this name.
    Channel(String),
    /// A group of a colony, on the relay that has it.
    Colony { relay: String, group: String },
}

impl std::fmt::Display for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Channel(name) => f.write_str(name),
            Self::Colony { group, .. } => write!(f, "colony: {group}"),
        }
    }
}

/// A message that nobody has stored yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewMessage {
    pub key: MessageKey,
    pub to: Destination,
    /// Which conversation speaks, when it is not the destination's own.
    pub from: Option<String>,
    /// The words. For a colony, the signed event as JSON: sending the same
    /// event again is what lets the relay see that it has it.
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageState {
    /// Not delivered yet, and to be tried from `next` on. `attempts` is how
    /// often that has failed.
    Pending {
        next: DateTime<Utc>,
        attempts: u32,
    },
    Sent,
    /// Given up on. Kept until somebody looks.
    Failed {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub key: MessageKey,
    pub to: Destination,
    pub from: Option<String>,
    pub body: String,
    /// The question it asks, for one that wants an answer and not a reader.
    pub question: Option<QuestionId>,
    pub state: MessageState,
}

/// The longest wait between two attempts to deliver a message.
const LONGEST: Duration = Duration::from_secs(10 * 60);

/// How long to wait after an attempt failed that `failures` came before, when
/// the first wait is `first`.
#[must_use]
pub fn resend(first: Duration, failures: u32) -> Duration {
    first
        .saturating_mul(2u32.saturating_pow(failures))
        .min(LONGEST)
}

/// What the agent said in one message of its transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    /// The id of that message.
    pub message: String,
    pub text: String,
}

/// What could start now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Due {
    pub runs: Vec<Run>,
    pub targets: Vec<Target>,
}

/// A session the last process left open, with something still to do in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Left {
    pub id: SessionId,
    pub kind: Kind,
    /// Its client moved to another conversation, and does not come back to it.
    pub released: bool,
    /// Where its branch of the file ended when its last run started or ended.
    pub tip: Option<String>,
    pub run: Option<Claimed>,
}

/// What [`Store::recover`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recovery {
    pub sessions: Vec<Left>,
    /// The runs that were given up on, one sentence for each.
    pub dead: Vec<String>,
}

/// The events, the runs and the messages of one alate.
#[derive(Debug)]
pub struct Store {
    connection: Mutex<Connection>,
    /// Told when a message was delivered or given up on.
    over: Notify,
}

impl Store {
    /// Open the file at `path`, creating it if it is not there.
    ///
    /// # Errors
    ///
    /// Fails when the file cannot be opened, is damaged, or was written by a
    /// newer aphid. Each error names the file.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let connection = Connection::open(path).map_err(|source| Error::Open {
            path: path.to_path_buf(),
            source,
        })?;
        Self::prepare(connection, path)
    }

    /// A store that lives only as long as it is held.
    ///
    /// # Errors
    ///
    /// Fails when the schema cannot be made.
    pub fn open_in_memory() -> Result<Self, Error> {
        Self::prepare(Connection::open_in_memory()?, Path::new(":memory:"))
    }

    fn prepare(mut connection: Connection, path: &Path) -> Result<Self, Error> {
        let open = |source| Error::Open {
            path: path.to_path_buf(),
            source,
        };
        let corrupt = |reason: String| Error::Corrupt {
            path: path.to_path_buf(),
            reason,
        };

        // Looked at before anything is written, so a file this build must not
        // touch is left as it was found.
        let sound: String = connection
            .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
            .map_err(open)?;
        if sound != "ok" {
            return Err(corrupt(format!("the database is damaged: {sound}")));
        }
        let tables: u32 = connection
            .query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| row.get(0))
            .map_err(open)?;
        if tables > 0 {
            let found: String = connection
                .query_row(
                    "SELECT value FROM meta WHERE key = ?1",
                    [schema::KEY],
                    |row| row.get(0),
                )
                .map_err(|error| corrupt(format!("this is not an alate database: {error}")))?;
            match found.parse::<u32>() {
                Ok(SCHEMA) => {}
                Ok(found) if found > SCHEMA => {
                    return Err(Error::Version {
                        path: path.to_path_buf(),
                        found,
                    });
                }
                Ok(_) | Err(_) => {
                    return Err(corrupt(format!("{found:?} is not a schema version")));
                }
            }
        }

        connection.execute_batch(schema::PRAGMAS).map_err(open)?;
        if tables == 0 {
            let transaction = connection.transaction().map_err(open)?;
            transaction.execute_batch(schema::CREATE).map_err(open)?;
            transaction
                .execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                    params![schema::KEY, SCHEMA.to_string()],
                )
                .map_err(open)?;
            transaction.commit().map_err(open)?;
        }

        Ok(Self {
            connection: Mutex::new(connection),
            over: Notify::new(),
        })
    }

    /// Take the lock, and take it even when another thread panicked holding
    /// it: a transaction that did not commit is not in the file.
    fn lock(&self) -> MutexGuard<'_, Connection> {
        match self.connection.lock() {
            Ok(connection) => connection,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Run `change` as one transaction.
    fn change<T>(
        &self,
        change: impl FnOnce(&Transaction<'_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut connection = self.lock();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let done = change(&transaction)?;
        transaction.commit()?;
        Ok(done)
    }

    // --- sessions ---------------------------------------------------------

    /// Record a session that was just opened.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn open_session(&self, id: &SessionId, kind: &Kind) -> Result<(), Error> {
        let durable = matches!(kind, Kind::Attached { durable: true, .. });
        self.lock().execute(
            "INSERT INTO sessions (id, label, kind, durable, opened_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (id) DO UPDATE SET open = 1, closed_at = NULL",
            params![
                id.0,
                kind.label(),
                encode(kind)?,
                durable,
                millis(Utc::now())
            ],
        )?;
        Ok(())
    }

    /// Record that the client of a session has moved to another one.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn release(&self, session: &SessionId) -> Result<(), Error> {
        self.lock().execute(
            "UPDATE sessions SET released = 1 WHERE id = ?1",
            [&session.0],
        )?;
        Ok(())
    }

    /// Close a session, and cancel what it was doing and what it had waiting.
    /// Its follow-ups are not cancelled: each gets a session of its own. Its
    /// questions are: there is nobody left who asks them.
    ///
    /// Returns how many waiting events were cancelled.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn close(&self, session: &SessionId) -> Result<usize, Error> {
        self.change(|transaction| close(transaction, session, Utc::now()))
    }

    /// Close a session that cannot be opened again, and give up on what it
    /// still had to do. Its follow-ups stay, as in [`close`](Self::close).
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn abandon(&self, session: &SessionId, reason: &str) -> Result<(), Error> {
        self.change(|transaction| {
            let now = Utc::now();
            if let Some(run) = active(transaction, session)? {
                let error = reason.to_owned();
                end(transaction, run.id, &Ending::Dead { error }, &[], now)?;
            }
            detach(transaction, session)?;
            transaction.execute(
                "UPDATE events SET state = 'dead', reason = ?2, ended_at = ?3
                  WHERE state = 'pending' AND target = ?1",
                params![
                    encode(&Target::Session(session.clone()))?,
                    reason,
                    millis(now)
                ],
            )?;
            close(transaction, session, now)?;
            Ok(())
        })
    }

    /// Whether a session has a run going, one to start again, an event waiting
    /// for it, however far ahead that is, or a question that is still open.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn unfinished(&self, session: &SessionId, kind: &Kind) -> Result<bool, Error> {
        unfinished(&self.lock(), session, *kind == Kind::Resident, None)
    }

    /// Whether a session has something to do at `now`. A follow-up for next
    /// week leaves it free until then.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn busy(
        &self,
        session: &SessionId,
        kind: &Kind,
        now: DateTime<Utc>,
    ) -> Result<bool, Error> {
        unfinished(&self.lock(), session, *kind == Kind::Resident, Some(now))
    }

    // --- events -----------------------------------------------------------

    /// Store an event, unless it is here already. A follow-up takes the place
    /// of one that waits under the same name.
    ///
    /// Somebody who is there does not wait for a run that waits for its next
    /// attempt: what they say makes that attempt due.
    ///
    /// # Errors
    ///
    /// Fails when the write fails, and then nothing was accepted.
    pub fn accept(&self, event: &NewEvent) -> Result<Accepted, Error> {
        self.change(|transaction| {
            let known = transaction
                .query_row(
                    "SELECT 1 FROM events WHERE key = ?1",
                    [&event.key.0],
                    |_| Ok(()),
                )
                .optional()?;
            if known.is_some() {
                return Ok(Accepted::Duplicate);
            }

            match &event.target {
                Target::Resident | Target::FollowUp(_) => {}
                Target::Session(session) => {
                    let open = transaction
                        .query_row(
                            "SELECT 1 FROM sessions WHERE id = ?1 AND open = 1",
                            [&session.0],
                            |_| Ok(()),
                        )
                        .optional()?;
                    if open.is_none() {
                        return Ok(Accepted::NoSession);
                    }
                }
                Target::Job(_) => {
                    let held = transaction
                        .query_row(
                            "SELECT 1 FROM events WHERE state = 'pending' AND target = ?1",
                            [encode(&event.target)?],
                            |_| Ok(()),
                        )
                        .optional()?;
                    if held.is_some() {
                        return Ok(Accepted::Skipped);
                    }
                }
            }

            let now = Utc::now();
            insert(transaction, event, now)?;
            if !event.source.unattended() {
                hurry(transaction, &event.target, now)?;
            }
            if let Source::FollowUp { name, .. } = &event.source {
                forget(transaction, name, Some(&event.key))?;
            }
            Ok(Accepted::Stored)
        })
    }

    /// Put the words of a recording in its place, and send them to `target`.
    ///
    /// Returns the event as it was, or `None` when nothing was waiting to be
    /// read under this key.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn heard(
        &self,
        key: &EventKey,
        text: &str,
        target: &Target,
    ) -> Result<Option<Event>, Error> {
        self.change(|transaction| {
            let Some(event) = unread(transaction, key)? else {
                return Ok(None);
            };
            transaction.execute(
                "UPDATE events SET body = 'text', content = ?2, target = ?3 WHERE key = ?1",
                params![key.0, text, encode(target)?],
            )?;
            if !event.source.unattended() {
                hurry(transaction, target, Utc::now())?;
            }
            Ok(Some(event))
        })
    }

    /// Give up on a recording that could not be read. Returns the event as it
    /// was, as [`heard`](Self::heard) does.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn unheard(&self, key: &EventKey, reason: &str) -> Result<Option<Event>, Error> {
        self.change(|transaction| {
            let Some(event) = unread(transaction, key)? else {
                return Ok(None);
            };
            transaction.execute(
                "UPDATE events SET state = 'dead', reason = ?2, ended_at = ?3 WHERE key = ?1",
                params![key.0, reason, millis(Utc::now())],
            )?;
            Ok(Some(event))
        })
    }

    /// The recordings one channel sent that nobody has read yet, oldest first.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn recordings(&self, channel: &str) -> Result<Vec<Event>, Error> {
        let source = Source::client(Some(channel.to_owned()));
        select(
            &self.lock(),
            "state = 'pending' AND body = 'recording' AND source = ?1",
            [encode(&source)?],
        )
    }

    /// The follow-ups that wait for their time, the next one first.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn follow_ups(&self) -> Result<Vec<FollowUp>, Error> {
        let mut waiting: Vec<FollowUp> = select(&self.lock(), FOLLOW_UP, [])?
            .into_iter()
            .filter_map(|event| {
                let Source::FollowUp { name, origin } = event.source else {
                    return None;
                };
                let Body::Text(prompt) = event.body else {
                    return None;
                };
                Some(FollowUp {
                    name,
                    origin,
                    prompt,
                    at: event.not_before,
                })
            })
            .collect();
        waiting.sort_by_key(|follow_up| follow_up.at);
        Ok(waiting)
    }

    /// Cancel the follow-up that waits under a name. `false` when there is
    /// none.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn forget(&self, name: &JobName) -> Result<bool, Error> {
        forget(&self.lock(), name, None)
    }

    /// Cancel what a job that is no longer in the crontab has waiting.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn cancel_job(&self, job: &JobName) -> Result<(), Error> {
        self.lock().execute(
            "UPDATE events SET state = 'cancelled', ended_at = ?2
              WHERE state = 'pending' AND target = ?1",
            params![encode(&Target::Job(job.clone()))?, millis(Utc::now())],
        )?;
        Ok(())
    }

    /// Give up on what waits for a target.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn give_up(&self, target: &Target, reason: &str) -> Result<(), Error> {
        self.lock().execute(
            "UPDATE events SET state = 'dead', reason = ?2, ended_at = ?3
              WHERE state = 'pending' AND target = ?1",
            params![encode(target)?, reason, millis(Utc::now())],
        )?;
        Ok(())
    }

    /// Send what waits for one session to another. What became of a question is
    /// not sent: only the session that asked it knows the call.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn redirect(&self, from: &SessionId, to: &SessionId) -> Result<(), Error> {
        self.lock().execute(
            "UPDATE events SET target = ?2
              WHERE state = 'pending' AND target = ?1 AND source ->> '$.from' <> 'answer'",
            params![
                encode(&Target::Session(from.clone()))?,
                encode(&Target::Session(to.clone()))?
            ],
        )?;
        Ok(())
    }

    /// The oldest event that waits for a target and could run at `now`.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn first(&self, target: &Target, now: DateTime<Utc>) -> Result<Option<Event>, Error> {
        Ok(select(
            &self.lock(),
            "state = 'pending' AND body = 'text' AND target = ?1 AND not_before <= ?2",
            params![encode(target)?, millis(now)],
        )?
        .into_iter()
        .next())
    }

    /// The event under a key.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn event(&self, key: &EventKey) -> Result<Option<Event>, Error> {
        Ok(select(&self.lock(), "key = ?1", [&key.0])?.pop())
    }

    /// Every event, oldest first.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn events(&self) -> Result<Vec<Event>, Error> {
        select(&self.lock(), "1 = 1", [])
    }

    // --- runs -------------------------------------------------------------

    /// What could start at `now`: the runs to start again, and the targets
    /// with an event whose time has come and no run that is for them already.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn due(&self, now: DateTime<Utc>) -> Result<Due, Error> {
        let connection = self.lock();
        let runs = connection
            .prepare_cached(&format!(
                "SELECT {RUN} FROM runs WHERE state = 'waiting' AND until <= ?1 ORDER BY id"
            ))?
            .query_map([millis(now)], |row| Ok(run(row)))?
            .collect::<Result<Result<Vec<_>, _>, _>>()??;
        let targets = connection
            .prepare_cached(
                "SELECT target FROM events AS waiting
                  WHERE state = 'pending' AND body = 'text' AND not_before <= ?1
                    AND NOT EXISTS (SELECT 1 FROM events
                         WHERE state = 'claimed' AND target = waiting.target)
                  GROUP BY target ORDER BY MIN(id)",
            )?
            .query_map([millis(now)], |row| row.get::<_, String>(0))?
            .map(|target| decode(&target?))
            .collect::<Result<_, _>>()?;
        Ok(Due { runs, targets })
    }

    /// When something that waits on the clock comes due after `now`.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn next(&self, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>, Error> {
        let next: Option<i64> = self.lock().query_row(
            "SELECT MIN(at) FROM (
                SELECT MIN(until) AS at FROM runs WHERE state = 'waiting' AND until > ?1
                UNION ALL
                SELECT MIN(not_before) FROM events
                 WHERE state = 'pending' AND body = 'text' AND not_before > ?1
                UNION ALL
                SELECT MIN(next) FROM messages WHERE state = 'pending' AND next > ?1
                UNION ALL
                SELECT MIN(expires_at) FROM questions
                 WHERE state = 'deferred' AND expires_at > ?1
             )",
            [millis(now)],
            |row| row.get(0),
        )?;
        next.map(moment).transpose()
    }

    /// Start a run in `session` with every event that waits for `target`.
    ///
    /// `gather` is how far ahead of `now` an event may still be due and join:
    /// messages that came in together are each held for a moment, and the
    /// first one's moment ends before the last one's.
    ///
    /// `None` when nothing is due, and when the session or the job has a run
    /// already.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn claim(
        &self,
        session: &SessionId,
        target: &Target,
        start_tip: Option<&str>,
        now: DateTime<Utc>,
        gather: Duration,
    ) -> Result<Option<Claimed>, Error> {
        self.change(|transaction| {
            let encoded = encode(target)?;
            if active(transaction, session)?.is_some() {
                return Ok(None);
            }
            // A job's session is new each time, so it is the target that is
            // busy and not the session.
            let due: bool = transaction.query_row(
                "SELECT EXISTS (SELECT 1 FROM events
                         WHERE state = 'pending' AND body = 'text'
                           AND target = ?1 AND not_before <= ?2)
                    AND NOT EXISTS (SELECT 1 FROM events
                         WHERE state = 'claimed' AND target = ?1)",
                params![encoded, millis(now)],
                |row| row.get(0),
            )?;
            if !due {
                return Ok(None);
            }

            transaction.execute(
                "INSERT INTO runs (session, start_tip, attempt, state, started_at)
                 VALUES (?1, ?2, 1, 'running', ?3)",
                params![session.0, start_tip, millis(now)],
            )?;
            let id = transaction.last_insert_rowid();
            let latest = now + chrono::Duration::from_std(gather).unwrap_or_default();
            transaction.execute(
                "UPDATE events SET state = 'claimed', run = ?1
                  WHERE state = 'pending' AND body = 'text' AND target = ?2 AND not_before <= ?3",
                params![id, encoded, millis(latest)],
            )?;
            transaction.execute(
                "UPDATE sessions SET tip = ?2 WHERE id = ?1",
                params![session.0, start_tip],
            )?;
            claimed(transaction, RunId(id)).map(Some)
        })
    }

    /// Start a waiting run again, as its next attempt. `None` when it is not
    /// waiting.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn retry(&self, run: RunId) -> Result<Option<Claimed>, Error> {
        self.change(|transaction| {
            let changed = transaction.execute(
                "UPDATE runs SET state = 'running', until = NULL, attempt = attempt + 1
                  WHERE id = ?1 AND state = 'waiting'",
                [run.0],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            claimed(transaction, run).map(Some)
        })
    }

    /// Put a run aside until `until`. `false` when it is not running.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn wait(&self, run: RunId, until: DateTime<Utc>) -> Result<bool, Error> {
        let changed = self.lock().execute(
            "UPDATE runs SET state = 'waiting', until = ?2 WHERE id = ?1 AND state = 'running'",
            params![run.0, millis(until)],
        )?;
        Ok(changed > 0)
    }

    /// End a run, and its events with it. `tip` is where its session's branch
    /// of the file now ends.
    ///
    /// `replies` is everything the run said. What is not in the outbox yet goes
    /// there in the same transaction, and so does the error of a run that
    /// failed: a run that has ended is never looked at again, so what it did
    /// not leave behind by then is lost.
    ///
    /// `false` when the run had already ended, which changes nothing: a run
    /// that was cancelled still reports back when it stops.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn end(
        &self,
        run: RunId,
        ending: &Ending,
        tip: Option<&str>,
        replies: &[Reply],
    ) -> Result<bool, Error> {
        self.change(|transaction| {
            transaction.execute(
                "UPDATE sessions SET tip = COALESCE(?2, tip)
                  WHERE id = (SELECT session FROM runs WHERE id = ?1)",
                params![run.0, tip],
            )?;
            end(transaction, run, ending, replies, Utc::now())
        })
    }

    /// Cancel the run a session has, going or waiting. Its waiting events stay.
    /// Returns whether there was one.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn cancel(&self, session: &SessionId) -> Result<bool, Error> {
        self.change(|transaction| match active(transaction, session)? {
            Some(run) => end(transaction, run.id, &Ending::Cancelled, &[], Utc::now()),
            None => Ok(false),
        })
    }

    /// One run, by id.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn run(&self, id: RunId) -> Result<Option<Run>, Error> {
        self.lock()
            .query_row(
                &format!("SELECT {RUN} FROM runs WHERE id = ?1"),
                [id.0],
                |row| Ok(run(row)),
            )
            .optional()?
            .transpose()
    }

    // --- messages ---------------------------------------------------------

    /// Put a message in the outbox. `false` when it is there already.
    ///
    /// # Errors
    ///
    /// Fails when the write fails, and then nothing was kept.
    pub fn post(&self, message: &NewMessage) -> Result<bool, Error> {
        post(&self.lock(), message, Utc::now())
    }

    /// Put what the agent just said in the outbox, when its session belongs to
    /// a client that must get it. `false` when it does not, or has it already.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn reply(&self, session: &SessionId, reply: &Reply) -> Result<bool, Error> {
        self.change(|transaction| match answers_to(transaction, session)? {
            Some(to) => post(transaction, &reply.to(session, to), Utc::now()),
            None => Ok(false),
        })
    }

    /// What could be delivered at `now`: the oldest message of each
    /// destination, when its time has come. The ones behind it wait for it, so
    /// nothing overtakes a message that has to be tried again.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn outgoing(&self, now: DateTime<Utc>) -> Result<Vec<Message>, Error> {
        messages(
            &self.lock(),
            "state = 'pending' AND next <= ?1
             AND id IN (SELECT MIN(id) FROM messages WHERE state = 'pending'
                         GROUP BY destination)",
            [millis(now)],
        )
    }

    /// A message was delivered. `false` when nobody was waiting to hear so.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn sent(&self, key: &MessageKey) -> Result<bool, Error> {
        let changed = self.lock().execute(
            "UPDATE messages SET state = 'sent', reason = NULL, ended_at = ?2
              WHERE key = ?1 AND state = 'pending'",
            params![key.0, millis(Utc::now())],
        )?;
        self.over.notify_waiters();
        Ok(changed > 0)
    }

    /// An attempt to deliver a message failed, and the next one is at `next`.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn later(&self, key: &MessageKey, next: DateTime<Utc>, reason: &str) -> Result<(), Error> {
        self.lock().execute(
            "UPDATE messages SET next = ?2, attempts = attempts + 1, reason = ?3
              WHERE key = ?1 AND state = 'pending'",
            params![key.0, millis(next), reason],
        )?;
        Ok(())
    }

    /// Give up on a message that its destination refuses. `false` when it was
    /// over already.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn refused(&self, key: &MessageKey, reason: &str) -> Result<bool, Error> {
        let changed = self.lock().execute(
            "UPDATE messages SET state = 'failed', reason = ?2, ended_at = ?3
              WHERE key = ?1 AND state = 'pending'",
            params![key.0, reason, millis(Utc::now())],
        )?;
        self.over.notify_waiters();
        Ok(changed > 0)
    }

    /// Give up on what has waited since before `oldest`. Returns those
    /// messages, as they are now.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn expire(&self, oldest: DateTime<Utc>) -> Result<Vec<Message>, Error> {
        let expired = self.change(|transaction| {
            let old = messages(
                transaction,
                "state = 'pending' AND created_at < ?1",
                [millis(oldest)],
            )?;
            let mut expired = Vec::with_capacity(old.len());
            for message in old {
                transaction.execute(
                    "UPDATE messages SET state = 'failed', ended_at = ?2,
                            reason = 'it waited too long: '
                                     || COALESCE(reason, 'its destination was not there')
                      WHERE key = ?1",
                    params![message.key.0, millis(Utc::now())],
                )?;
                expired.extend(messages(transaction, "key = ?1", [&message.key.0])?);
            }
            Ok(expired)
        })?;
        if !expired.is_empty() {
            self.over.notify_waiters();
        }
        Ok(expired)
    }

    /// The message under a key.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn message(&self, key: &MessageKey) -> Result<Option<Message>, Error> {
        Ok(messages(&self.lock(), "key = ?1", [&key.0])?.pop())
    }

    /// Every message, oldest first.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn messages(&self) -> Result<Vec<Message>, Error> {
        messages(&self.lock(), "1 = 1", [])
    }

    /// Wait until a message is delivered or given up on, but no longer than
    /// `patience`. Returns how it stands then.
    ///
    /// # Errors
    ///
    /// Fails when the query fails, or when there is no such message.
    pub async fn settled(
        &self,
        key: &MessageKey,
        patience: Duration,
    ) -> Result<MessageState, Error> {
        let deadline = tokio::time::Instant::now() + patience;
        loop {
            // Listening before it looks, so that what happens between the two
            // is not missed.
            let mut over = std::pin::pin!(self.over.notified());
            over.as_mut().enable();
            let state = self
                .message(key)?
                .ok_or_else(|| Error::Malformed(format!("there is no message {}", key.0)))?
                .state;
            match state {
                MessageState::Sent | MessageState::Failed { .. } => return Ok(state),
                MessageState::Pending { .. } => {
                    if tokio::time::timeout_at(deadline, over).await.is_err() {
                        return Ok(state);
                    }
                }
            }
        }
    }

    // --- starting and tidying ---------------------------------------------

    /// Put right what the last process left behind, and say what is still to
    /// do.
    ///
    /// Only to be called by the process that holds the socket: that is what
    /// makes every run marked as running a run that nobody is running.
    ///
    /// What it changes is chosen by what it finds, so calling it again changes
    /// nothing. In particular it does not count an attempt; [`retry`] does,
    /// when the run starts.
    ///
    /// [`retry`]: Self::retry
    ///
    /// # Errors
    ///
    /// Fails when a write fails, or when a row cannot be read.
    pub fn recover(&self, now: DateTime<Utc>) -> Result<Recovery, Error> {
        self.change(|transaction| {
            question::recover(transaction)?;
            let mut found = Recovery::default();
            let open: Vec<Left> = transaction
                .prepare(
                    "SELECT id, kind, released, tip FROM sessions WHERE open = 1 ORDER BY rowid",
                )?
                .query_map([], |row| Ok(left(row)))?
                .collect::<Result<Result<Vec<_>, _>, _>>()??;
            // There is one resident session. An older one is still marked as
            // open only when a process died between the two writes.
            let resident = open
                .iter()
                .rfind(|session| session.kind == Kind::Resident)
                .map(|session| session.id.clone());

            for mut session in open {
                // A terminal that is gone does not come back for its session.
                if let Kind::Attached { durable: false, .. } = session.kind {
                    close(transaction, &session.id, now)?;
                    continue;
                }

                if let Some(run) = active(transaction, &session.id)?
                    && run.state == RunState::Running
                {
                    if run.attempt >= ATTEMPTS {
                        let error = format!("alate stopped during each of {ATTEMPTS} attempts");
                        found
                            .dead
                            .push(format!("the run in {}: {error}", session.kind.label()));
                        end(transaction, run.id, &Ending::Dead { error }, &[], now)?;
                    } else {
                        transaction.execute(
                            "UPDATE runs SET state = 'waiting', until = ?2 WHERE id = ?1",
                            params![run.id.0, millis(now)],
                        )?;
                    }
                }

                if unfinished(
                    transaction,
                    &session.id,
                    resident.as_ref() == Some(&session.id),
                    None,
                )? {
                    session.run = active(transaction, &session.id)?
                        .map(|run| claimed(transaction, run.id))
                        .transpose()?;
                    found.sessions.push(session);
                } else {
                    close(transaction, &session.id, now)?;
                }
            }
            Ok(found)
        })
    }

    /// Forget what finished more than [`KEPT`] before `now`. What failed, what
    /// was given up on and what is not finished all stay.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn prune(&self, now: DateTime<Utc>) -> Result<usize, Error> {
        let before = millis(now - chrono::Duration::from_std(KEPT).unwrap_or_default());
        self.change(|transaction| {
            let mut removed = transaction.execute(
                "DELETE FROM events WHERE state IN ('done', 'cancelled') AND ended_at < ?1",
                [before],
            )?;
            removed += transaction.execute(
                "DELETE FROM runs WHERE state IN ('finished', 'cancelled') AND ended_at < ?1
                    AND NOT EXISTS (SELECT 1 FROM events WHERE events.run = runs.id)",
                [before],
            )?;
            removed += transaction.execute(
                "DELETE FROM questions
                  WHERE state IN ('done', 'denied', 'expired', 'void') AND created_at < ?1",
                [before],
            )?;
            removed += transaction.execute(
                "DELETE FROM sessions WHERE open = 0 AND closed_at < ?1
                    AND NOT EXISTS (SELECT 1 FROM runs WHERE runs.session = sessions.id)
                    AND NOT EXISTS (SELECT 1 FROM questions
                         WHERE questions.session = sessions.id)",
                [before],
            )?;
            removed += transaction.execute(
                "DELETE FROM messages WHERE state = 'sent' AND ended_at < ?1",
                [before],
            )?;
            Ok(removed)
        })
    }

    // --- cursors ----------------------------------------------------------

    /// How far `name` has read, which is `first` when it never has.
    ///
    /// The first answer is kept, so that what arrives between the first start
    /// and the first message is not passed over by the second start.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn cursor(&self, name: &str, first: u64) -> Result<u64, Error> {
        self.advance(name, 0)?;
        self.change(|transaction| {
            transaction.execute(
                "UPDATE cursors SET at = ?2 WHERE name = ?1 AND at = 0",
                params![name, first],
            )?;
            Ok(
                transaction.query_row("SELECT at FROM cursors WHERE name = ?1", [name], |row| {
                    row.get(0)
                })?,
            )
        })
    }

    /// Move a cursor forward. It never moves back.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn advance(&self, name: &str, at: u64) -> Result<(), Error> {
        self.lock().execute(
            "INSERT INTO cursors (name, at) VALUES (?1, ?2)
             ON CONFLICT (name) DO UPDATE SET at = MAX(at, excluded.at)",
            params![name, at],
        )?;
        Ok(())
    }
}

/// Store an event that is known to be new.
fn insert(
    transaction: &Transaction<'_>,
    event: &NewEvent,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let (body, content) = match &event.body {
        Body::Text(text) => ("text", text),
        Body::Recording { file } => ("recording", file),
    };
    transaction.execute(
        "INSERT INTO events (key, source, target, body, content, state, not_before, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?7)",
        params![
            event.key.0,
            encode(&event.source)?,
            encode(&event.target)?,
            body,
            content,
            millis(event.not_before),
            millis(now)
        ],
    )?;
    Ok(())
}

/// Make the next attempt of the run that a session waits for due now. It still
/// counts as one.
fn hurry(transaction: &Transaction<'_>, target: &Target, now: DateTime<Utc>) -> Result<(), Error> {
    let session = match target {
        Target::Session(session) => Some(session.0.clone()),
        Target::Resident => transaction
            .query_row(
                "SELECT id FROM sessions WHERE open = 1 AND kind = ?1 ORDER BY rowid DESC LIMIT 1",
                [encode(&Kind::Resident)?],
                |row| row.get(0),
            )
            .optional()?,
        Target::Job(_) | Target::FollowUp(_) => None,
    };
    transaction.execute(
        "UPDATE runs SET until = MIN(until, ?2) WHERE state = 'waiting' AND session = ?1",
        params![session, millis(now)],
    )?;
    Ok(())
}

/// The columns [`run`] reads, in its order.
const RUN: &str = "id, session, start_tip, attempt, state, until, error, started_at";

fn run(row: &Row<'_>) -> Result<Run, Error> {
    let state: String = row.get(4)?;
    let state = match (
        state.as_str(),
        row.get::<_, Option<i64>>(5)?,
        row.get::<_, Option<String>>(6)?,
    ) {
        ("running", _, _) => RunState::Running,
        ("waiting", Some(until), _) => RunState::Waiting {
            until: moment(until)?,
        },
        ("finished", _, _) => RunState::Finished,
        ("cancelled", _, _) => RunState::Cancelled,
        ("failed", _, Some(error)) => RunState::Failed { error },
        (state, _, _) => return Err(Error::Malformed(format!("a run is {state:?}"))),
    };
    Ok(Run {
        id: RunId(row.get(0)?),
        session: SessionId(row.get(1)?),
        start_tip: row.get(2)?,
        attempt: row.get(3)?,
        started: moment(row.get(7)?)?,
        state,
    })
}

fn event(row: &Row<'_>) -> Result<Event, Error> {
    let state: String = row.get(5)?;
    let state = match (
        state.as_str(),
        row.get::<_, Option<i64>>(6)?.map(RunId),
        row.get::<_, Option<String>>(7)?,
    ) {
        ("pending", _, _) => EventState::Pending,
        ("claimed", Some(run), _) => EventState::Claimed { run },
        ("done", Some(run), _) => EventState::Done { run },
        ("cancelled", _, _) => EventState::Cancelled,
        ("dead", _, Some(reason)) => EventState::Dead { reason },
        (state, _, _) => return Err(Error::Malformed(format!("an event is {state:?}"))),
    };
    let content: String = row.get(4)?;
    Ok(Event {
        key: EventKey(row.get(0)?),
        source: decode(&row.get::<_, String>(1)?)?,
        target: decode(&row.get::<_, String>(2)?)?,
        body: match row.get::<_, String>(3)?.as_str() {
            "text" => Body::Text(content),
            "recording" => Body::Recording { file: content },
            body => return Err(Error::Malformed(format!("an event holds {body:?}"))),
        },
        state,
        not_before: moment(row.get(8)?)?,
    })
}

fn left(row: &Row<'_>) -> Result<Left, Error> {
    Ok(Left {
        id: SessionId(row.get(0)?),
        kind: decode(&row.get::<_, String>(1)?)?,
        released: row.get(2)?,
        tip: row.get(3)?,
        run: None,
    })
}

/// The events a condition picks, oldest first.
fn select(
    connection: &Connection,
    condition: &str,
    values: impl rusqlite::Params,
) -> Result<Vec<Event>, Error> {
    connection
        .prepare_cached(&format!(
            "SELECT key, source, target, body, content, state, run, reason, not_before
               FROM events WHERE {condition} ORDER BY id"
        ))?
        .query_map(values, |row| Ok(event(row)))?
        .collect::<Result<Result<Vec<_>, _>, _>>()?
}

/// What picks the follow-ups that wait for their time.
const FOLLOW_UP: &str = "state = 'pending' AND source ->> '$.from' = 'follow_up'";

/// Cancel the follow-up that waits under a name, unless it is `except`.
/// `false` when there is none.
fn forget(
    connection: &Connection,
    name: &JobName,
    except: Option<&EventKey>,
) -> Result<bool, Error> {
    let changed = connection.execute(
        &format!(
            "UPDATE events SET state = 'cancelled', ended_at = ?3
              WHERE {FOLLOW_UP} AND source ->> '$.name' = ?1 AND key IS NOT ?2"
        ),
        params![name.0, except.map(EventKey::as_str), millis(Utc::now())],
    )?;
    Ok(changed > 0)
}

/// Give each follow-up that waits for a session a target of its own.
fn detach(transaction: &Transaction<'_>, session: &SessionId) -> Result<(), Error> {
    let target = encode(&Target::Session(session.clone()))?;
    let waiting = select(
        transaction,
        &format!("{FOLLOW_UP} AND target = ?1"),
        [target],
    )?;
    for event in waiting {
        if let Source::FollowUp { name, .. } = event.source {
            transaction.execute(
                "UPDATE events SET target = ?2 WHERE key = ?1",
                params![event.key.0, encode(&Target::FollowUp(name))?],
            )?;
        }
    }
    Ok(())
}

/// The recording that waits to be read under a key.
fn unread(connection: &Connection, key: &EventKey) -> Result<Option<Event>, Error> {
    Ok(select(
        connection,
        "key = ?1 AND state = 'pending' AND body = 'recording'",
        [&key.0],
    )?
    .pop())
}

/// The run a session has, going or waiting to go again.
fn active(connection: &Connection, session: &SessionId) -> Result<Option<Run>, Error> {
    connection
        .query_row(
            &format!(
                "SELECT {RUN} FROM runs WHERE session = ?1 AND state IN ('running', 'waiting')"
            ),
            [&session.0],
            |row| Ok(run(row)),
        )
        .optional()?
        .transpose()
}

fn claimed(connection: &Connection, id: RunId) -> Result<Claimed, Error> {
    let run = connection.query_row(
        &format!("SELECT {RUN} FROM runs WHERE id = ?1"),
        [id.0],
        |row| Ok(run(row)),
    )??;
    let events = select(connection, "run = ?1", [id.0])?;
    Ok(Claimed { run, events })
}

/// Whether a session has a run, an event that waits, or an open question. With
/// `by`, only what it could do by then: an event whose time has come, and no
/// question, because that waits for somebody else.
fn unfinished(
    connection: &Connection,
    session: &SessionId,
    resident: bool,
    by: Option<DateTime<Utc>>,
) -> Result<bool, Error> {
    if active(connection, session)?.is_some()
        || (by.is_none() && question::waiting(connection, session)?)
    {
        return Ok(true);
    }
    let resident = if resident {
        encode(&Target::Resident)?
    } else {
        String::new()
    };
    Ok(connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM events
          WHERE state = 'pending' AND (target = ?1 OR target = ?2)
            AND (?3 IS NULL OR not_before <= ?3))",
        params![
            encode(&Target::Session(session.clone()))?,
            resident,
            by.map(millis)
        ],
        |row| row.get(0),
    )?)
}

fn end(
    transaction: &Transaction<'_>,
    run: RunId,
    ending: &Ending,
    replies: &[Reply],
    now: DateTime<Utc>,
) -> Result<bool, Error> {
    let (run_state, event_state, error) = match ending {
        Ending::Finished => ("finished", "done", None),
        Ending::Cancelled => ("cancelled", "done", None),
        Ending::Failed { error } => ("failed", "done", Some(error)),
        Ending::Dead { error } => ("failed", "dead", Some(error)),
    };
    let changed = transaction.execute(
        "UPDATE runs SET state = ?2, error = ?3, until = NULL, ended_at = ?4
          WHERE id = ?1 AND state IN ('running', 'waiting')",
        params![run.0, run_state, error, millis(now)],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    question::end(transaction, run)?;
    transaction.execute(
        "UPDATE events SET state = ?2, reason = ?3, ended_at = ?4
          WHERE run = ?1 AND state = 'claimed'",
        params![run.0, event_state, error, millis(now)],
    )?;

    let session: String =
        transaction.query_row("SELECT session FROM runs WHERE id = ?1", [run.0], |row| {
            row.get(0)
        })?;
    let session = SessionId(session);
    let Some(to) = answers_to(transaction, &session)? else {
        return Ok(true);
    };
    for reply in replies {
        post(transaction, &reply.to(&session, to.clone()), now)?;
    }
    if let Some(error) = error {
        let message = NewMessage {
            key: MessageKey::error(run),
            to,
            from: None,
            body: format!("error: {error}"),
        };
        post(transaction, &message, now)?;
    }
    Ok(true)
}

impl Reply {
    fn to(&self, session: &SessionId, to: Destination) -> NewMessage {
        NewMessage {
            key: MessageKey::reply(session, &self.message),
            to,
            from: None,
            body: self.text.clone(),
        }
    }
}

/// Who gets what the agent says in a session, when somebody must.
fn answers_to(connection: &Connection, session: &SessionId) -> Result<Option<Destination>, Error> {
    let kind = connection
        .query_row(
            "SELECT kind FROM sessions WHERE id = ?1",
            [&session.0],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let Some(kind) = kind else {
        return Ok(None);
    };
    let kind: Kind = decode(&kind)?;
    Ok(kind
        .answers_to()
        .map(|channel| Destination::Channel(channel.to_owned())))
}

/// Put a message in the outbox. `false` when it is there already.
fn post(connection: &Connection, message: &NewMessage, now: DateTime<Utc>) -> Result<bool, Error> {
    let changed = connection.execute(
        "INSERT INTO messages (key, destination, sender, body, state, next, created_at)
         VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?5)
         ON CONFLICT (key) DO NOTHING",
        params![
            message.key.0,
            encode(&message.to)?,
            message.from,
            message.body,
            millis(now)
        ],
    )?;
    Ok(changed > 0)
}

/// The messages a condition picks, oldest first.
fn messages(
    connection: &Connection,
    condition: &str,
    values: impl rusqlite::Params,
) -> Result<Vec<Message>, Error> {
    connection
        .prepare_cached(&format!(
            "SELECT key, destination, sender, body, state, next, attempts, reason, question
               FROM messages WHERE {condition} ORDER BY id"
        ))?
        .query_map(values, |row| Ok(message(row)))?
        .collect::<Result<Result<Vec<_>, _>, _>>()?
}

fn message(row: &Row<'_>) -> Result<Message, Error> {
    let state: String = row.get(4)?;
    let state = match (state.as_str(), row.get::<_, Option<String>>(7)?) {
        ("pending", _) => MessageState::Pending {
            next: moment(row.get(5)?)?,
            attempts: row.get(6)?,
        },
        ("sent", _) => MessageState::Sent,
        ("failed", Some(reason)) => MessageState::Failed { reason },
        (state, _) => return Err(Error::Malformed(format!("a message is {state:?}"))),
    };
    Ok(Message {
        key: MessageKey(row.get(0)?),
        to: decode(&row.get::<_, String>(1)?)?,
        from: row.get(2)?,
        body: row.get(3)?,
        question: row.get::<_, Option<u64>>(8)?.map(QuestionId::new),
        state,
    })
}

fn close(
    transaction: &Transaction<'_>,
    session: &SessionId,
    now: DateTime<Utc>,
) -> Result<usize, Error> {
    if let Some(run) = active(transaction, session)? {
        end(transaction, run.id, &Ending::Cancelled, &[], now)?;
    }
    question::close(transaction, session)?;
    detach(transaction, session)?;
    let cancelled = transaction.execute(
        "UPDATE events SET state = 'cancelled', ended_at = ?2
          WHERE state = 'pending' AND target = ?1",
        params![encode(&Target::Session(session.clone()))?, millis(now)],
    )?;
    transaction.execute(
        "UPDATE sessions SET open = 0, closed_at = ?2 WHERE id = ?1 AND open = 1",
        params![session.0, millis(now)],
    )?;
    Ok(cancelled)
}

fn encode<T: Serialize>(value: &T) -> Result<String, Error> {
    serde_json::to_string(value).map_err(|error| Error::Malformed(error.to_string()))
}

fn decode<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, Error> {
    serde_json::from_str(text).map_err(|error| Error::Malformed(format!("{text}: {error}")))
}

fn millis(at: DateTime<Utc>) -> i64 {
    at.timestamp_millis()
}

fn moment(millis: i64) -> Result<DateTime<Utc>, Error> {
    DateTime::from_timestamp_millis(millis)
        .ok_or_else(|| Error::Malformed(format!("{millis} is not a time")))
}
