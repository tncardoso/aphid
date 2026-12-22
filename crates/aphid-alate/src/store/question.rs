//! What a tool asked permission for, and what became of it.
//!
//! A question outlives the call that asked it. The call is told that it waits
//! and did not run, and what is kept here is enough to run it when a person
//! says yes. So the order of the states is what keeps a command from running
//! twice, or for nobody: each change of one is a transaction, and only
//! [`Allowed`](QuestionState::Allowed), which only a person's answer makes,
//! leads to [`Running`](QuestionState::Running).

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};

use super::{
    Body, COLONY, Error, EventKey, NewEvent, RunId, RunState, SessionId, Source, Store, Target,
    decode, encode, insert, millis, moment, run,
};
use crate::gateway::wire::{Answer, Risk};
use crate::sessions::Kind;

/// What the agent is told of an approved call that was cut off.
const INTERRUPTED: &str = "Interrupted: alate stopped, or closed the conversation, before the call \
                           returned, so its result is not known. It can have run in part or in \
                           full, and it was not run again. Check what it did before you ask for \
                           it again.";

/// The cursor that holds the last id given to a question.
const LAST: &str = "questions";

/// Names one question, for ever.
///
/// Microseconds since the epoch, and always more than the last one. A button
/// under an old message carries one of these, and it must never come to mean
/// another command: not after a restart, and not when `alate.db` was removed.
/// Below 2^53, so that JSON readers with one kind of number read it whole.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct QuestionId(u64);

impl QuestionId {
    /// An id as a client gives it back.
    #[must_use]
    pub fn new(said: u64) -> Self {
        Self(said)
    }

    #[must_use]
    pub fn get(self) -> u64 {
        self.0
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum QuestionState {
    /// The call that asked still waits for the answer.
    Live,
    /// That call was told it did not run. The answer can still come.
    Deferred,
    /// Approved after it was deferred, and not started.
    Allowed,
    /// Started, once. Nothing leads back from here.
    Running,
    /// It ran, or a call that still waited was let through.
    Done,
    Denied,
    /// Nobody answered in time.
    Expired,
    /// Whoever asked is gone, so there is nothing left to answer.
    Void,
}

impl QuestionState {
    fn read(state: &str) -> Result<Self, Error> {
        Ok(match state {
            "live" => Self::Live,
            "deferred" => Self::Deferred,
            "allowed" => Self::Allowed,
            "running" => Self::Running,
            "done" => Self::Done,
            "denied" => Self::Denied,
            "expired" => Self::Expired,
            "void" => Self::Void,
            state => return Err(Error::Malformed(format!("a question is {state:?}"))),
        })
    }

    fn word(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Deferred => "deferred",
            Self::Allowed => "allowed",
            Self::Running => "running",
            Self::Done => "done",
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::Void => "void",
        }
    }

    /// Whether an answer still changes anything.
    #[must_use]
    pub fn open(self) -> bool {
        match self {
            Self::Live | Self::Deferred => true,
            Self::Allowed
            | Self::Running
            | Self::Done
            | Self::Denied
            | Self::Expired
            | Self::Void => false,
        }
    }
}

/// A question that nobody has stored yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewQuestion {
    pub session: SessionId,
    pub call: String,
    pub tool: String,
    /// What the tool gets when it runs, to the byte.
    pub arguments: String,
    /// The same, as a person reads it. All of it.
    pub summary: String,
    pub risk: Risk,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub id: QuestionId,
    pub session: SessionId,
    /// The client that is asked, whether it is there or not. Never a colony.
    pub to: Option<String>,
    /// Who asks, when it is not the conversation with that client.
    pub from: Option<String>,
    pub call: String,
    pub tool: String,
    pub arguments: String,
    pub summary: String,
    pub risk: Risk,
    pub state: QuestionState,
    pub answer: Option<Answer>,
    /// When a deferred one is refused.
    pub expires: Option<DateTime<Utc>>,
    /// What the agent is told that the call gave.
    pub result: Option<String>,
}

/// What came of asking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asked {
    New(Question),
    /// The same call is not over yet: it waits for an answer, or for its turn.
    Already(Question),
}

/// What an answer did.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Answered {
    /// The call that waits for it can go on.
    Live,
    /// The session was given an event that says so.
    Deferred,
    /// Somebody was first.
    Already,
    Expired,
    /// It is no longer open, or this alate never asked it.
    Closed,
}

/// What a run does about a question that was answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Start {
    /// Run it. Nobody else is told this, now or later.
    Go(Question),
    /// It is over, and this is what it gave.
    Told(String),
    /// There is nothing to run: it was declined, or it expired.
    Nothing,
    /// The run itself was cancelled.
    Cancelled,
}

impl Store {
    /// An id that no question has had.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn mint(&self, now: DateTime<Utc>) -> Result<QuestionId, Error> {
        self.change(|transaction| mint(transaction, now))
    }

    /// Store a question that a call waits for, unless the same job or session
    /// has asked the same and it is not over.
    ///
    /// # Errors
    ///
    /// Fails when the write fails, or when there is no such session.
    pub fn ask(&self, asked: &NewQuestion, now: DateTime<Utc>) -> Result<Asked, Error> {
        self.change(|transaction| {
            let kind: String = transaction.query_row(
                "SELECT kind FROM sessions WHERE id = ?1",
                [&asked.session.0],
                |row| row.get(0),
            )?;
            // A job is new in each run, and still the same one asking.
            let asker = match decode(&kind)? {
                Kind::Cron { name, .. } => format!("job:{name}"),
                Kind::Resident | Kind::Attached { .. } => format!("session:{}", asked.session.0),
            };
            let same = questions(
                transaction,
                "asker = ?1 AND tool = ?2 AND arguments = ?3
                 AND questions.state IN ('live', 'deferred', 'allowed', 'running')",
                params![asker, asked.tool, asked.arguments],
            )?
            .pop();
            if let Some(same) = same {
                return Ok(Asked::Already(same));
            }

            let id = mint(transaction, now)?;
            transaction.execute(
                "INSERT INTO questions
                    (id, session, asker, tool, call, arguments, summary, risk, state, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'live', ?9)",
                params![
                    id.0,
                    asked.session.0,
                    asker,
                    asked.tool,
                    asked.call,
                    asked.arguments,
                    asked.summary,
                    encode(&asked.risk)?,
                    millis(now)
                ],
            )?;
            Ok(Asked::New(expect(transaction, id)?))
        })
    }

    /// The call stops waiting. A question that nobody has answered by now stays
    /// open until `expires`, and goes to the client it is for.
    ///
    /// Returns the question as it is then. An answer that came first is in it.
    ///
    /// # Errors
    ///
    /// Fails when the write fails, or when there is no such question.
    pub fn defer(
        &self,
        id: QuestionId,
        now: DateTime<Utc>,
        expires: DateTime<Utc>,
    ) -> Result<Question, Error> {
        self.change(|transaction| {
            let changed = transaction.execute(
                "UPDATE questions SET state = 'deferred', expires_at = ?2
                  WHERE id = ?1 AND state = 'live'",
                params![id.0, millis(expires)],
            )?;
            let question = expect(transaction, id)?;
            if changed > 0
                && let Some(to) = &question.to
            {
                transaction.execute(
                    "INSERT INTO messages
                        (key, destination, sender, body, question, state, next, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?6)",
                    params![
                        format!("question:{}", id.0),
                        encode(&super::Destination::Channel(to.clone()))?,
                        question.from,
                        format!(
                            "{} waits for permission: {}",
                            question.tool, question.summary
                        ),
                        id.0,
                        millis(now)
                    ],
                )?;
            }
            Ok(question)
        })
    }

    /// Somebody answered. The first answer is the one that counts.
    ///
    /// # Errors
    ///
    /// Fails when the write fails, and then nothing was answered.
    pub fn answer(
        &self,
        id: QuestionId,
        answer: Answer,
        now: DateTime<Utc>,
    ) -> Result<Answered, Error> {
        self.change(|transaction| {
            let Some(question) = question(transaction, id)? else {
                return Ok(Answered::Closed);
            };
            let (state, answered) = match (question.state, answer) {
                (QuestionState::Live, Answer::Allow | Answer::AllowAlways) => {
                    (QuestionState::Done, Answered::Live)
                }
                (QuestionState::Live, Answer::Deny) => (QuestionState::Denied, Answered::Live),
                (QuestionState::Deferred, _) if question.over(now) => {
                    expire(transaction, &question, now)?;
                    return Ok(Answered::Expired);
                }
                (QuestionState::Deferred, Answer::Allow | Answer::AllowAlways) => {
                    (QuestionState::Allowed, Answered::Deferred)
                }
                (QuestionState::Deferred, Answer::Deny) => {
                    (QuestionState::Denied, Answered::Deferred)
                }
                (
                    QuestionState::Allowed
                    | QuestionState::Running
                    | QuestionState::Done
                    | QuestionState::Denied,
                    _,
                ) => return Ok(Answered::Already),
                (QuestionState::Expired, _) => return Ok(Answered::Expired),
                (QuestionState::Void, _) => return Ok(Answered::Closed),
            };
            transaction.execute(
                "UPDATE questions SET state = ?2, answer = ?3 WHERE id = ?1",
                params![id.0, state.word(), encode(&answer)?],
            )?;
            if answered == Answered::Deferred {
                let said = match answer {
                    Answer::Allow | Answer::AllowAlways => {
                        "The user approved this call, which had waited for an answer"
                    }
                    Answer::Deny => {
                        "The user declined this call, so it did not run. Ask before trying it again"
                    }
                };
                tell(transaction, &question, said, now)?;
                untold(transaction)?;
            }
            Ok(answered)
        })
    }

    /// Refuse what nobody has answered by `now`. Returns those questions.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn expire_questions(&self, now: DateTime<Utc>) -> Result<Vec<Question>, Error> {
        let late = "questions.state = 'deferred' AND expires_at <= ?1";
        // Asked in every pass of the loop, and nearly always for nothing.
        if questions(&self.lock(), late, [millis(now)])?.is_empty() {
            return Ok(Vec::new());
        }
        self.change(|transaction| {
            let late = questions(transaction, late, [millis(now)])?;
            for question in &late {
                expire(transaction, question, now)?;
            }
            Ok(late)
        })
    }

    /// Take an approved call, for `run` to do now.
    ///
    /// Written down before the call starts, so a process that stops in the
    /// middle leaves a call that has started and not one that is still to do.
    ///
    /// # Errors
    ///
    /// Fails when the write fails, and then the call must not run.
    pub fn start(&self, id: QuestionId, by: RunId) -> Result<Start, Error> {
        self.change(|transaction| {
            let state = transaction.query_row(
                &format!("SELECT {} FROM runs WHERE id = ?1", super::RUN),
                [by.0],
                |row| Ok(run(row)),
            )??;
            if state.state != RunState::Running {
                return Ok(Start::Cancelled);
            }
            let question = expect(transaction, id)?;
            Ok(match question.state {
                QuestionState::Allowed => {
                    transaction.execute(
                        "UPDATE questions SET state = 'running' WHERE id = ?1",
                        [id.0],
                    )?;
                    Start::Go(expect(transaction, id)?)
                }
                QuestionState::Running => Start::Told(INTERRUPTED.to_owned()),
                QuestionState::Done => {
                    Start::Told(question.result.unwrap_or_else(|| INTERRUPTED.to_owned()))
                }
                QuestionState::Denied | QuestionState::Expired => Start::Nothing,
                QuestionState::Live | QuestionState::Deferred | QuestionState::Void => {
                    Start::Told("It did not run: the question is no longer open.".to_owned())
                }
            })
        })
    }

    /// An approved call is over, and this is what the agent is told of it.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn ran(&self, id: QuestionId, result: &str) -> Result<(), Error> {
        self.lock().execute(
            "UPDATE questions SET state = 'done', result = ?2 WHERE id = ?1 AND state = 'running'",
            params![id.0, result],
        )?;
        Ok(())
    }

    /// The question under an id.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn question(&self, id: QuestionId) -> Result<Option<Question>, Error> {
        question(&self.lock(), id)
    }

    /// The questions that can still be answered, oldest first.
    ///
    /// # Errors
    ///
    /// Fails when the query fails.
    pub fn open_questions(&self) -> Result<Vec<Question>, Error> {
        questions(&self.lock(), "questions.state IN ('live', 'deferred')", [])
    }
}

impl Question {
    fn over(&self, now: DateTime<Utc>) -> bool {
        self.expires.is_some_and(|expires| expires <= now)
    }
}

/// Close the questions of a session that is closing, and give up on what it was
/// running: nobody is left to hear of it.
pub(super) fn close(transaction: &Transaction<'_>, session: &SessionId) -> Result<(), Error> {
    transaction.execute(
        "UPDATE questions SET state = 'void'
          WHERE session = ?1 AND state IN ('live', 'deferred', 'allowed')",
        [&session.0],
    )?;
    transaction.execute(
        "UPDATE questions SET state = 'done', result = ?2 WHERE session = ?1 AND state = 'running'",
        params![session.0, INTERRUPTED],
    )?;
    untold(transaction)
}

/// Close what goes with a run that ends: the question it still waited for, and
/// an approved call it was to make and did not.
pub(super) fn end(transaction: &Transaction<'_>, run: RunId) -> Result<(), Error> {
    transaction.execute(
        "UPDATE questions SET state = 'void'
          WHERE (state = 'live' AND session = (SELECT session FROM runs WHERE id = ?1))
             OR (state = 'allowed' AND id IN (SELECT source ->> '$.question' FROM events
                  WHERE run = ?1 AND source ->> '$.from' = 'answer'))",
        [run.0],
    )?;
    Ok(())
}

/// Put right what the last process was asking and running. Nobody waits for the
/// one any more, and nobody knows how the other ended.
pub(super) fn recover(transaction: &Transaction<'_>) -> Result<(), Error> {
    transaction.execute(
        "UPDATE questions SET state = 'void' WHERE state = 'live'",
        [],
    )?;
    transaction.execute(
        "UPDATE questions SET state = 'done', result = ?1 WHERE state = 'running'",
        [INTERRUPTED],
    )?;
    Ok(())
}

/// Whether a session has a question that can still be answered.
pub(super) fn waiting(connection: &Connection, session: &SessionId) -> Result<bool, Error> {
    Ok(connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM questions
          WHERE session = ?1 AND state IN ('live', 'deferred'))",
        [&session.0],
        |row| row.get(0),
    )?)
}

fn mint(transaction: &Transaction<'_>, now: DateTime<Utc>) -> Result<QuestionId, Error> {
    let clock = u64::try_from(now.timestamp_micros()).unwrap_or_default();
    let last: Option<u64> = transaction
        .query_row("SELECT at FROM cursors WHERE name = ?1", [LAST], |row| {
            row.get(0)
        })
        .optional()?;
    let id = clock.max(last.map_or(0, |last| last + 1));
    transaction.execute(
        "INSERT INTO cursors (name, at) VALUES (?1, ?2)
         ON CONFLICT (name) DO UPDATE SET at = excluded.at",
        params![LAST, id],
    )?;
    Ok(QuestionId(id))
}

fn expire(
    transaction: &Transaction<'_>,
    question: &Question,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    transaction.execute(
        "UPDATE questions SET state = 'expired' WHERE id = ?1 AND state = 'deferred'",
        [question.id.0],
    )?;
    tell(
        transaction,
        question,
        "Nobody answered in time, so this call was refused and did not run. Ask before trying it \
         again",
        now,
    )?;
    untold(transaction)
}

/// Wake the session that asked, with what became of its question.
fn tell(
    transaction: &Transaction<'_>,
    question: &Question,
    said: &str,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    /// Enough to know the call by. The agent wrote it, and has it already.
    const LONGEST: usize = 500;
    let kind: String = transaction.query_row(
        "SELECT kind FROM sessions WHERE id = ?1",
        [&question.session.0],
        |row| row.get(0),
    )?;
    let target = match decode(&kind)? {
        Kind::Resident => Target::Resident,
        Kind::Attached { .. } | Kind::Cron { .. } => Target::Session(question.session.clone()),
    };
    let mut call: String = question.summary.chars().take(LONGEST).collect();
    if call.len() < question.summary.len() {
        call.push('…');
    }
    let event = NewEvent {
        key: EventKey::answer(question.id),
        source: Source::Answer {
            question: question.id,
        },
        target,
        body: Body::Text(format!("{said}.\n\n{}: {call}", question.tool)),
        not_before: now,
    };
    insert(transaction, &event, now)
}

/// Drop the messages that ask what is no longer a question.
fn untold(transaction: &Transaction<'_>) -> Result<(), Error> {
    transaction.execute(
        "DELETE FROM messages WHERE state = 'pending'
            AND question IN (SELECT id FROM questions WHERE state <> 'deferred')",
        [],
    )?;
    Ok(())
}

fn question(connection: &Connection, id: QuestionId) -> Result<Option<Question>, Error> {
    // More than SQLite can hold is no id that was ever given out.
    let Ok(id) = i64::try_from(id.0) else {
        return Ok(None);
    };
    Ok(questions(connection, "questions.id = ?1", [id])?.pop())
}

fn expect(connection: &Connection, id: QuestionId) -> Result<Question, Error> {
    question(connection, id)?
        .ok_or_else(|| Error::Malformed(format!("there is no question {}", id.0)))
}

/// The questions a condition picks, oldest first.
fn questions(
    connection: &Connection,
    condition: &str,
    values: impl rusqlite::Params,
) -> Result<Vec<Question>, Error> {
    connection
        .prepare_cached(&format!(
            "SELECT questions.id, session, sessions.kind, call, tool, arguments, summary, risk,
                    state, answer, expires_at, result
               FROM questions JOIN sessions ON sessions.id = session
              WHERE {condition} ORDER BY questions.id"
        ))?
        .query_map(values, |row| Ok(read(row)))?
        .collect::<Result<Result<Vec<_>, _>, _>>()?
}

fn read(row: &Row<'_>) -> Result<Question, Error> {
    let kind: Kind = decode(&row.get::<_, String>(2)?)?;
    let to = match &kind {
        Kind::Cron { origin, .. } => origin
            .as_ref()
            .and_then(crate::gateway::Origin::channel)
            .filter(|channel| !channel.starts_with(COLONY)),
        Kind::Resident | Kind::Attached { .. } => kind.answers_to(),
    };
    Ok(Question {
        id: QuestionId(row.get(0)?),
        session: SessionId(row.get(1)?),
        to: to.map(ToOwned::to_owned),
        from: match &kind {
            Kind::Cron { .. } => Some(kind.label()),
            Kind::Resident | Kind::Attached { .. } => None,
        },
        call: row.get(3)?,
        tool: row.get(4)?,
        arguments: row.get(5)?,
        summary: row.get(6)?,
        risk: decode(&row.get::<_, String>(7)?)?,
        state: QuestionState::read(&row.get::<_, String>(8)?)?,
        answer: row
            .get::<_, Option<String>>(9)?
            .map(|answer| decode(&answer))
            .transpose()?,
        expires: row.get::<_, Option<i64>>(10)?.map(moment).transpose()?,
        result: row.get(11)?,
    })
}
