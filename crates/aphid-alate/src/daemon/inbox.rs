//! From an event to a run, and from a run to its end.
//!
//! Everything said to an alate is stored before anything is done about it, and
//! everything a session does is a run the [`store`](crate::store) knows. What
//! is here is the order in which the two are kept in step: stored first, then
//! started, so that a process that stops anywhere leaves a file the next one
//! can go on from.

use std::time::Duration;

use aphid_code::session::{self, Progress};
use aphid_core::StopReason;
use chrono::{DateTime, Local, Utc};

use super::Alate;
use crate::approval::Approval;
use crate::config::Permissions;
use crate::cron;
use crate::gateway::Patience;
use crate::gateway::wire::{Envelope, Frame, Heard};
use crate::sessions::{Ended, Kind, Session, Step};
use crate::store::{
    ATTEMPTS, Accepted, Body, Claimed, Ending, Event, EventKey, JobName, Left, NewEvent, Run,
    SessionId, Source, Target,
};

/// What a tool call is told when the process stopped before it answered.
const INTERRUPTED: &str = "Interrupted: alate stopped before this call returned, so its result \
                           is not known. It can have run in part or in full. Check what it did \
                           before you run it again.";

/// How often the finished records are looked over.
const PRUNE: chrono::Duration = chrono::Duration::days(1);

/// How long the inbox and the outbox wait for things. Tests shorten these.
#[derive(Copy, Clone, Debug)]
pub struct Timing {
    /// Before the second attempt of a run, and before the third.
    pub retry: [Duration; 2],
    /// Before a run starts on something its client said more is coming after.
    pub gather: Duration,
    /// Before a session found after a restart goes on without its client.
    pub adoption: Duration,
    /// Between two looks at the clock. A heartbeat and a crontab are measured
    /// in minutes, so the usual one is finer than either needs.
    pub clock: Duration,
    /// How long a client has to answer for a message it was handed.
    pub answer: Duration,
    /// Before a message is tried a second time. It doubles from there.
    pub resend: Duration,
    /// How long a message is tried at all.
    pub patience: Duration,
    /// How long people have to answer for a tool.
    pub question: Patience,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            retry: [Duration::from_secs(60), Duration::from_secs(5 * 60)],
            gather: Duration::from_secs(2),
            adoption: Duration::from_secs(5),
            clock: Duration::from_secs(5),
            answer: Duration::from_secs(60),
            resend: Duration::from_secs(5),
            patience: Duration::from_secs(7 * 24 * 60 * 60),
            question: Patience::default(),
        }
    }
}

/// `at` and then some.
pub(super) fn after(at: DateTime<Utc>, wait: Duration) -> DateTime<Utc> {
    at + chrono::Duration::from_std(wait).unwrap_or_default()
}

impl Alate {
    // --- starting ---------------------------------------------------------

    /// Put right what the last process left, open again what it had not
    /// finished, and make sure there is a resident session.
    pub(super) fn recover(&mut self) -> Result<(), String> {
        let found = self
            .store
            .recover(Utc::now())
            .map_err(|error| error.to_string())?;
        for dead in found.dead {
            tracing::error!(%dead, "gave up on a run");
            self.announce(format!("gave up on {dead}"));
        }
        for left in found.sessions {
            let id = left.id.clone();
            let label = left.kind.label();
            if let Err(why) = self.reopen(left) {
                tracing::error!(session = %id.as_str(), %why, "session not opened again");
                self.announce(format!(
                    "{label} had work left, and its session could not be opened again: {why}"
                ));
                let abandoned = self.store.abandon(&id, &why);
                self.kept(abandoned);
            }
        }
        if self.sessions.resident().is_none() {
            let resident = self.blueprint.open(Kind::Resident, None)?;
            self.admit(resident)?;
        }
        self.prune(Utc::now());
        Ok(())
    }

    /// Open a session the last process left, at the end of its own branch.
    fn reopen(&mut self, left: Left) -> Result<(), String> {
        // A fork is written in the file of the conversation it came from.
        let (file, _) = session::split_address(left.id.as_str());
        let path = session::resolve(&self.sessions_dir, file)
            .ok_or("its file is gone")?
            .path;
        let at = match &left.run {
            Some(claimed) => {
                let start = claimed.run.start_tip.as_deref();
                session::read(&path)
                    .map_err(|error| error.to_string())?
                    .continued(start, claimed.run.started)
                    .or_else(|| start.map(ToOwned::to_owned))
            }
            None => left.tip,
        };
        let resume = session::Resume { path, at };
        let mut session =
            self.blueprint
                .open_at(left.kind.clone(), None, Some((&resume, left.id.as_str())))?;
        session.released = left.released;
        if matches!(left.kind, Kind::Attached { .. }) && !left.released {
            session.held = Some(after(Utc::now(), self.timing.adoption));
        }
        if left.run.is_none() {
            // A run that was cancelled can have been cut off before its tools
            // answered, and what waits here is a prompt that comes after it.
            session.repair(INTERRUPTED)?;
        }
        self.admit(session)
    }

    /// Hold a session that was just made, and tell everybody.
    ///
    /// Written down first: an event for a session the store does not know is
    /// an event it refuses.
    pub(super) fn admit(&mut self, session: Session) -> Result<(), String> {
        let id = session.id.clone();
        self.store
            .open_session(&SessionId::new(&id), &session.kind)
            .map_err(|error| error.to_string())?;
        self.sessions.insert(session);
        self.opened(&id);
        Ok(())
    }

    // --- accepting --------------------------------------------------------

    /// The target that means the session `id`.
    fn target(&self, id: &str) -> Target {
        if self.sessions.resident() == Some(id) {
            Target::Resident
        } else {
            Target::Session(SessionId::new(id))
        }
    }

    /// A client said something into the session it watches.
    ///
    /// Everything but success is said to that client alone, and a client that
    /// gave a key and hears no `Accepted` knows to say it again.
    pub(super) fn said(
        &mut self,
        connection: u64,
        session: Option<&str>,
        body: Body,
        key: Option<String>,
        gather: bool,
    ) {
        let refuse = |alate: &Self, why: String| {
            tracing::warn!(connection, %why, "nothing accepted");
            alate
                .server
                .reply(connection, Envelope::daemon(Frame::Notice { text: why }));
        };
        let Some(id) = session else {
            refuse(self, "this connection is in no session yet".to_owned());
            return;
        };
        let stored = match &key {
            None => EventKey::unique(),
            Some(said) => match EventKey::parse(said) {
                Some(key) => key,
                None => {
                    refuse(self, "that key is empty or too long".to_owned());
                    return;
                }
            },
        };
        let now = Utc::now();
        let event = NewEvent {
            key: stored,
            source: Source::client(self.server.channel(connection)),
            target: self.target(id),
            body,
            not_before: if gather {
                after(now, self.timing.gather)
            } else {
                now
            },
        };
        let stored = match self.store.accept(&event) {
            Ok(Accepted::Stored) => true,
            // A job holds one event, and a client never speaks for a job.
            Ok(Accepted::Duplicate | Accepted::Skipped) => false,
            Ok(Accepted::NoSession) => {
                refuse(
                    self,
                    format!("the session {id} is not open, so nothing was said"),
                );
                return;
            }
            Err(error) => {
                refuse(self, format!("nothing was said: {error}"));
                return;
            }
        };
        if let Some(key) = key {
            self.server
                .reply(connection, Envelope::from(id, Frame::Accepted { key }));
        }
        if !stored {
            return;
        }
        tracing::info!(session = %id, "message accepted");
        match event.body {
            Body::Text(text) => self.server.send(Envelope::from(id, Frame::Prompt { text })),
            Body::Recording { file } => self.server.reply(
                connection,
                Envelope::from(
                    id,
                    Frame::Recording {
                        key: event.key.as_str().to_owned(),
                        file,
                    },
                ),
            ),
        }
    }

    /// A plugin called `prompt`.
    pub(super) fn plugin(&mut self, name: String, text: String) {
        tracing::info!(plugin = %name, "plugin prompt");
        let accepted = self.store.accept(&NewEvent {
            key: EventKey::unique(),
            source: Source::Plugin { name },
            target: Target::Resident,
            body: Body::Text(text.clone()),
            not_before: Utc::now(),
        });
        if self.kept(accepted) == Some(Accepted::Stored)
            && let Some(id) = self.sessions.resident()
        {
            self.server.send(Envelope::from(id, Frame::Prompt { text }));
        }
    }

    /// A client read a recording, or could not.
    ///
    /// The words go to the conversation that client is in now, which is not
    /// always the one the recording came into: `/new` can have been said while
    /// it was being read.
    pub(super) fn heard(
        &mut self,
        connection: u64,
        session: Option<&str>,
        key: &str,
        heard: Heard,
    ) {
        let Some(key) = EventKey::parse(key) else {
            return;
        };
        let was = match heard {
            Heard::Error(why) => {
                tracing::warn!(key = %key.as_str(), %why, "recording not read");
                self.store.unheard(&key, &why)
            }
            Heard::Text(text) => {
                let Some(id) = session.filter(|id| self.sessions.contains(id)) else {
                    self.server.reply(
                        connection,
                        Envelope::daemon(Frame::Notice {
                            text: "a recording was read, and its session is not open".to_owned(),
                        }),
                    );
                    return;
                };
                let heard = self.store.heard(&key, &text, &self.target(id));
                if matches!(heard, Ok(Some(_))) {
                    self.server.send(Envelope::from(id, Frame::Prompt { text }));
                }
                heard
            }
        };
        if let Some(Some(Event {
            target: Target::Session(id),
            ..
        })) = self.kept(was)
        {
            self.settle(id.as_str());
        }
    }

    /// Ask a client again for the recordings it brought and nobody has read.
    pub(super) fn ask_again(&mut self, connection: u64, session: &str, channel: &str) {
        let unread = self.store.recordings(channel);
        for event in self.kept(unread).unwrap_or_default() {
            if let Body::Recording { file } = event.body {
                self.server.reply(
                    connection,
                    Envelope::from(
                        session,
                        Frame::Recording {
                            key: event.key.as_str().to_owned(),
                            file,
                        },
                    ),
                );
            }
        }
    }

    /// The clock: the heartbeat, and anything the crontab has come due.
    pub(super) fn wake(&mut self) {
        let now = Local::now();
        self.heartbeat(now);

        // Stored first, and marked as run after. A crash in between finds the
        // same occurrence again, and its key says it is here already.
        let crontab = std::sync::Arc::clone(&self.crontab);
        let mut crontab = cron::lock(&crontab);
        let mut stored = true;
        for (entry, occurrence) in crontab.missed(now) {
            let name = JobName::new(&entry.name);
            let accepted = self.store.accept(&NewEvent {
                key: EventKey::cron(&entry, occurrence),
                source: Source::Cron {
                    name: name.clone(),
                    origin: entry.origin,
                },
                target: Target::Job(name),
                body: Body::Text(entry.prompt),
                not_before: now.with_timezone(&Utc),
            });
            match self.kept(accepted) {
                Some(Accepted::Skipped) => {
                    tracing::warn!(job = %entry.name, "job skipped: one is waiting already");
                }
                Some(_) => {}
                None => stored = false,
            }
        }
        if stored {
            crontab.due(now);
        }
        drop(crontab);

        self.expire(now.with_timezone(&Utc));
        if self.pruned + PRUNE <= now {
            self.prune(now.with_timezone(&Utc));
        }
    }

    /// Wake the resident session, when it is time and it has nothing to do.
    ///
    /// A heartbeat that queued behind a running turn would arrive with its
    /// moment already past.
    fn heartbeat(&mut self, now: DateTime<Local>) {
        let at = now.with_timezone(&Utc);
        let Some(due) = self.schedule.next().filter(|due| *due <= at) else {
            return;
        };
        let Some(id) = self.sessions.resident().map(ToOwned::to_owned) else {
            return;
        };
        if !self.sessions.get(&id).is_some_and(Session::idle) {
            return;
        }
        let busy = self.store.busy(&SessionId::new(&id), &Kind::Resident, at);
        if self.kept(busy).unwrap_or(true) {
            return;
        }
        let note = self.schedule.prompt().to_owned();
        let accepted = self.store.accept(&NewEvent {
            key: EventKey::heartbeat(due),
            source: Source::Heartbeat,
            target: Target::Resident,
            body: Body::Text(note.clone()),
            not_before: at,
        });
        let Some(accepted) = self.kept(accepted) else {
            return;
        };
        self.schedule.due(at);
        if accepted == Accepted::Stored {
            self.server.send(Envelope::daemon(Frame::Heartbeat {
                at: now.format("%Y-%m-%d %H:%M %Z").to_string(),
                note: note.clone(),
            }));
            self.server
                .send(Envelope::from(&id, Frame::Prompt { text: note }));
        }
    }

    // --- running ----------------------------------------------------------

    /// Refuse the questions that nobody answered in time, and take back the
    /// ones that are no longer open.
    ///
    /// Asked before [`pump`](Self::pump), which starts what comes of it.
    pub(super) fn questions(&mut self) {
        let expired = self.store.expire_questions(Utc::now());
        for question in self.kept(expired).unwrap_or_default() {
            tracing::info!(question = question.id.get(), "question expired");
        }
        let tidied = self.server.tidy();
        self.kept(tidied);
    }

    /// Start everything that can start.
    ///
    /// Asked after every pass of the loop, so nothing has to say that a
    /// session became free: a long turn in one holds up nothing in another.
    pub(super) fn pump(&mut self) {
        let now = Utc::now();
        let due = match self.store.due(now) {
            Ok(due) => {
                self.trouble = None;
                due
            }
            Err(error) => {
                self.kept::<()>(Err(error));
                return;
            }
        };
        for run in due.runs {
            if self
                .sessions
                .get(run.session.as_str())
                .is_some_and(|session| session.ready(now))
            {
                self.again(&run);
            }
        }
        for target in due.targets {
            match &target {
                Target::Resident => {
                    if let Some(id) = self.sessions.resident().map(ToOwned::to_owned) {
                        self.begin(&id, &target, now);
                    }
                }
                Target::Session(id) => {
                    self.begin(id.as_str(), &target, now);
                }
                Target::Job(job) | Target::FollowUp(job) => self.job(job, &target, now),
            }
        }
    }

    /// When to look again, with nothing else to wake the loop.
    pub(super) fn alarm(&mut self) -> Option<Duration> {
        let now = Utc::now();
        let next = self.store.next(now);
        let next = self.kept(next).flatten();
        let until = [next, self.sessions.next_held(now), self.flights.next()]
            .into_iter()
            .flatten()
            .min()?;
        // The store keeps milliseconds, and a timer that fired a little early
        // would find nothing due.
        Some((until - now).to_std().unwrap_or_default() + Duration::from_millis(1))
    }

    /// Start a run in the session `id` with what waits for `target`. `false`
    /// when there is none to start.
    fn begin(&mut self, id: &str, target: &Target, now: DateTime<Utc>) -> bool {
        let Some(session) = self.sessions.get(id).filter(|session| session.ready(now)) else {
            return false;
        };
        let tip = session.tip();
        let claimed = self.store.claim(
            &SessionId::new(id),
            target,
            tip.as_deref(),
            now,
            self.timing.gather,
        );
        let Some(Some(claimed)) = self.kept(claimed) else {
            return false;
        };
        for event in &claimed.events {
            match event.source {
                // Said only now, because only now does it begin, and for a job
                // only now is there a session to say it in.
                Source::Cron { .. } | Source::FollowUp { .. } | Source::Answer { .. } => {
                    if let Some(text) = event.prompt() {
                        self.server.send(Envelope::from(id, Frame::Prompt { text }));
                    }
                }
                // Shown when it was accepted.
                Source::Client { .. }
                | Source::Colony { .. }
                | Source::Plugin { .. }
                | Source::Heartbeat => {}
            }
        }
        let step = self.first(&claimed);
        self.sessions.start(id, claimed, step);
        true
    }

    /// How a run begins that has said nothing yet.
    fn first(&self, claimed: &Claimed) -> Step {
        let answers = claimed
            .events
            .iter()
            .any(|event| matches!(event.source, Source::Answer { .. }));
        if answers {
            Step::Approve(Approval {
                store: std::sync::Arc::clone(&self.store),
                denied: self.blueprint.config.permissions == Permissions::Deny,
            })
        } else {
            Step::Prompt(claimed.prompt())
        }
    }

    /// Start a job in a session of its own, or a follow-up whose session has
    /// closed.
    ///
    /// Always its own: a job starts from nothing and leaves nothing behind in
    /// a conversation somebody else is having.
    fn job(&mut self, job: &JobName, target: &Target, now: DateTime<Utc>) {
        if self.sessions.working(target) {
            return;
        }
        let first = self.store.first(target, now);
        let Some(Some(Event { source, .. })) = self.kept(first) else {
            return;
        };
        let (name, origin) = match source {
            Source::Cron { name, origin } => {
                if cron::lock(&self.crontab).find(name.as_str()).is_none() {
                    tracing::info!(job = %job.as_str(), "job removed before it could run");
                    let cancelled = self.store.cancel_job(job);
                    self.kept(cancelled);
                    return;
                }
                (name, origin)
            }
            Source::FollowUp { name, origin } => (name, origin),
            Source::Client { .. }
            | Source::Colony { .. }
            | Source::Plugin { .. }
            | Source::Heartbeat
            | Source::Answer { .. } => return,
        };
        let kind = Kind::Cron {
            name: name.as_str().to_owned(),
            origin,
        };
        let Some(id) = self.open(kind, None) else {
            // Said by `open`. Left waiting, it would fail again on every pass.
            let given_up = self
                .store
                .give_up(target, "its session could not be opened");
            self.kept(given_up);
            return;
        };
        if !self.begin(&id, target, now) {
            self.close(&id);
        }
    }

    /// Go on with a run that a crash or a provider stopped.
    fn again(&mut self, run: &Run) {
        let id = run.session.as_str();
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        let step = session
            .progress(run.start_tip.as_deref())
            .and_then(|progress| match progress {
                Progress::Answered => Ok(None),
                Progress::NotStarted => Ok(Some(None)),
                Progress::Unfinished => {
                    session.repair(INTERRUPTED)?;
                    Ok(Some(Some(Step::Resume)))
                }
            });
        let ending = match step {
            Ok(Some(step)) => {
                let claimed = self.store.retry(run.id);
                if let Some(Some(claimed)) = self.kept(claimed) {
                    tracing::info!(session = %id, attempt = claimed.run.attempt, "run started again");
                    let step = step.unwrap_or_else(|| self.first(&claimed));
                    self.sessions.start(id, claimed, step);
                }
                return;
            }
            // It had said everything, and stopped before that was written down.
            Ok(None) => Ending::Finished,
            Err(error) => {
                self.announce(format!("the run in {id} cannot go on: {error}"));
                Ending::Dead { error }
            }
        };
        let session = self.sessions.get(id);
        let tip = session.and_then(Session::tip);
        let replies = session
            .map(|session| session.replies(run.start_tip.as_deref()))
            .unwrap_or_default();
        let ended = self.store.end(run.id, &ending, tip.as_deref(), &replies);
        self.kept(ended);
        self.settle(id);
    }

    /// A run stopped.
    pub(super) fn finish(&mut self, ended: Ended) {
        let Ended {
            session: id,
            claimed,
            outcome,
        } = ended;
        let Some(outcome) = outcome else {
            self.panicked(&id, &claimed);
            return;
        };
        let session = self.sessions.get(&id);
        let label = session.map_or_else(|| id.clone(), |session| session.kind.label());
        let tip = session.and_then(Session::tip);
        let run = &claimed.run;
        let replies = session
            .map(|session| session.replies(run.start_tip.as_deref()))
            .unwrap_or_default();

        let ending = match outcome.stop {
            StopReason::Error => {
                let error = outcome
                    .error
                    .unwrap_or_else(|| "the provider failed".to_owned());
                if !claimed.unattended() {
                    Ending::Failed { error }
                } else if run.attempt < ATTEMPTS {
                    let step = usize::from(run.attempt > 1);
                    let until = after(Utc::now(), self.timing.retry[step]);
                    let waiting = self.store.wait(run.id, until);
                    if self.kept(waiting) == Some(true) {
                        self.announce(format!(
                            "the run in {label} failed, and starts again at {}: {error}",
                            until.with_timezone(&Local).format("%H:%M:%S")
                        ));
                    } else {
                        // Cancelled, or closed, while it was failing.
                        self.settle(&id);
                    }
                    return;
                } else {
                    self.announce(format!(
                        "gave up on the run in {label} after {ATTEMPTS} attempts: {error}"
                    ));
                    Ending::Dead { error }
                }
            }
            // A plugin turned the prompt away, so there was no run to cancel.
            StopReason::Aborted => match outcome.error {
                Some(error) if outcome.turns == 0 => Ending::Failed { error },
                _ => Ending::Cancelled,
            },
            _ => Ending::Finished,
        };
        let ended = self.store.end(run.id, &ending, tip.as_deref(), &replies);
        self.kept(ended);
        self.settle(&id);
    }

    /// A run panicked, and took its agent with it.
    ///
    /// Never tried again: what broke once on these words breaks on them again.
    /// Whoever was talking there gets a new conversation, with what else they
    /// had said.
    fn panicked(&mut self, id: &str, claimed: &Claimed) {
        tracing::error!(session = %id, "session panicked");
        let error = "the run panicked".to_owned();
        let ended = self
            .store
            .end(claimed.run.id, &Ending::Dead { error }, None, &[]);
        self.kept(ended);

        let Some(session) = self.sessions.get(id) else {
            return;
        };
        self.announce(format!(
            "the run in session {id} panicked; the session is closed"
        ));
        let kind = session.kind.clone();
        let owner = session.owner.get();
        match &kind {
            Kind::Resident => {
                self.close(id);
                self.open(kind, None);
            }
            Kind::Attached { durable: true, .. } if owner.is_some() => {
                session.owner.set(None);
                let next = self.open(kind, owner);
                if let Some(next) = &next {
                    let moved = self
                        .store
                        .redirect(&SessionId::new(id), &SessionId::new(next));
                    self.kept(moved);
                }
                self.close(id);
                if let (Some(connection), Some(next)) = (owner, next) {
                    self.watch(connection, &next);
                }
            }
            Kind::Attached { .. } | Kind::Cron { .. } => self.close(id),
        }
    }

    /// Stop the run a session has, and leave what waits behind it.
    ///
    /// Written down at once and not when the run stops: a process that dies in
    /// between must not bring back what somebody cancelled.
    pub(super) fn cancel(&mut self, id: &str) {
        let cancelled = self.store.cancel(&SessionId::new(id));
        self.kept(cancelled);
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        if session.idle() {
            // It was waiting for its next attempt, with a half-made turn at the
            // end that the next prompt would otherwise come after.
            let repaired = session.repair(INTERRUPTED);
            if let Err(error) = repaired {
                tracing::error!(session = %id, %error, "transcript not repaired");
            }
        } else {
            session.cancel();
        }
        self.settle(id);
    }

    // --- ending -----------------------------------------------------------

    /// Whether a session has something left to do. A store that cannot say
    /// counts as yes: closing cancels, and that cannot be taken back.
    fn unfinished(&mut self, id: &str) -> bool {
        let Some(session) = self.sessions.get(id) else {
            return false;
        };
        let unfinished = self.store.unfinished(&SessionId::new(id), &session.kind);
        self.kept(unfinished).unwrap_or(true)
    }

    /// Close a session that nobody comes back to, when nothing is left in it.
    pub(super) fn settle(&mut self, id: &str) {
        let Some(session) = self.sessions.get(id).filter(|session| session.idle()) else {
            return;
        };
        let over = match &session.kind {
            // A terminal's session is closed by its terminal going.
            Kind::Resident | Kind::Attached { durable: false, .. } => false,
            Kind::Attached { durable: true, .. } => session.owner.get().is_none(),
            Kind::Cron { .. } => true,
        };
        if over && !self.unfinished(id) {
            self.close(id);
        }
    }

    /// The follow-ups changed. One that was removed can have been the last
    /// thing a session stayed open for.
    pub(super) fn rescheduled(&mut self) {
        for info in self.sessions.list() {
            self.settle(&info.id);
        }
    }

    /// The connection of a session went, or moved to another conversation.
    pub(super) fn left(&mut self, id: &str) {
        let Some(session) = self.sessions.get(id) else {
            return;
        };
        if matches!(session.kind, Kind::Attached { durable: true, .. }) {
            session.owner.set(None);
            self.settle(id);
        } else {
            self.close(id);
        }
    }

    /// A durable client asked for a new conversation, and does not come back
    /// to this one.
    pub(super) fn release(&mut self, id: &str) {
        let released = self.store.release(&SessionId::new(id));
        self.kept(released);
        if let Some(session) = self.sessions.get_mut(id) {
            session.released = true;
        }
        self.left(id);
    }

    fn prune(&mut self, now: DateTime<Utc>) {
        self.pruned = now.with_timezone(&Local);
        let pruned = self.store.prune(now);
        if let Some(count) = self.kept(pruned)
            && count > 0
        {
            tracing::info!(count, "old records pruned");
        }
    }

    pub(super) fn announce(&self, text: String) {
        self.server.send(Envelope::daemon(Frame::Notice { text }));
    }

    /// What the store answered, or `None` and a word about why it did not.
    ///
    /// The same trouble is told once until it is over: the loop asks several
    /// times in a second, and a full disk would fill the log with itself.
    pub(super) fn kept<T>(&mut self, answer: Result<T, crate::store::Error>) -> Option<T> {
        match answer {
            Ok(answer) => Some(answer),
            Err(error) => {
                let text = error.to_string();
                if self.trouble.as_ref() != Some(&text) {
                    tracing::error!(%error, "store");
                    self.announce(text.clone());
                    self.trouble = Some(text);
                }
                None
            }
        }
    }
}
