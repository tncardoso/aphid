//! Asking a person, and what to do until they answer.
//!
//! A question goes to everybody who is attached and could answer, and the call
//! waits for them a few minutes. After that it is **deferred**, and at once when
//! nobody is there: the call is told that it did not run, and the question is
//! kept. A chat gets it as a message, and a terminal that attaches later is
//! shown it. Nothing runs without the answer of a person, however long it takes.
//!
//! The [`store`](crate::store) says what is open, and what came first when an
//! answer and the end of the wait come together. What is here is only who is
//! told.
//!
//! The question goes to every terminal rather than only to the ones watching
//! that session. A permission question is about the machine, not about a
//! conversation, and being asked wherever you happen to be looking beats
//! finding out later that a job waited because nobody was in its window. A
//! colony is never asked: its members are not the owner of this machine.

use std::collections::HashMap;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aphid_agent::Blocked;
use aphid_code::plugins::permissions::{Call, Confirmer, Decision, Risk};
use chrono::{DateTime, Local, Utc};
use tokio::sync::mpsc::UnboundedSender;

use super::server::{Event, Shared};
use super::wire::{Answer, Envelope, Frame};
use crate::store::{
    Answered, Asked, Error, NewQuestion, Question, QuestionId, QuestionState, SessionId, Store,
};

/// How long people have. Tests shorten these.
#[derive(Copy, Clone, Debug)]
pub struct Patience {
    /// How long a call waits for the answer.
    pub live: Duration,
    /// How long the question stays open after that.
    pub deferred: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            // Long, because the answer is a person's, and a person may be
            // making tea. Finite, because a run that blocks for ever holds its
            // session, and whoever else speaks there waits behind it.
            live: Duration::from_secs(300),
            deferred: Duration::from_secs(24 * 60 * 60),
        }
    }
}

/// The questions that clients of this process were shown.
pub(super) struct Desk {
    pub store: Arc<Store>,
    pub patience: Patience,
    pub events: UnboundedSender<Event>,
    /// With whoever waits for the answer. Waking them says only that there is
    /// something to read in the store.
    shown: Mutex<HashMap<QuestionId, Option<Sender<()>>>>,
}

impl Desk {
    pub fn new(store: Arc<Store>, patience: Patience, events: UnboundedSender<Event>) -> Self {
        Self {
            store,
            patience,
            events,
            shown: Mutex::default(),
        }
    }

    fn shown(&self) -> MutexGuard<'_, HashMap<QuestionId, Option<Sender<()>>>> {
        self.shown.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The id under which an approved call runs.
///
/// Not its own, which some providers number from the same one in each turn. A
/// model that made this up would gain nothing: what is let through is what the
/// store says is running.
#[must_use]
pub fn approved(question: QuestionId) -> String {
    format!("approved:{}", question.get())
}

/// Asks whoever is attached.
pub(super) struct GatewayConfirmer {
    pub shared: Arc<Shared>,
}

impl Confirmer for GatewayConfirmer {
    /// Refuses. A question without its call is one that nobody could answer
    /// later, and this is not how the gate asks.
    fn confirm(&self, _tool: &str, _summary: &str, _risk: Risk) -> Decision {
        Decision::Deny
    }

    fn consider(&self, call: &Call<'_>) -> Result<Decision, Blocked> {
        let (Some(desk), Some(session)) = (self.shared.desk(), call.scope) else {
            return Ok(Decision::Deny);
        };
        self.shared
            .ask(desk, SessionId::new(session), call)
            .unwrap_or_else(|error| {
                Err(Blocked::new(format!(
                    "This did not run, because nobody could be asked: {error}"
                ))
                .and_stop())
            })
    }
}

impl Shared {
    /// Put the question, and wait for the answer as long as a call may.
    ///
    /// Blocking is correct here and matches `UiConfirmer`: this runs on the
    /// session's own task, and the loop that serves terminals is another one.
    fn ask(
        &self,
        desk: &Desk,
        session: SessionId,
        call: &Call<'_>,
    ) -> Result<Result<Decision, Blocked>, Error> {
        if let Some(decision) = running(&desk.store, &session, call)? {
            return Ok(decision);
        }
        let asked = NewQuestion {
            session,
            call: call.id.to_owned(),
            tool: call.tool.to_owned(),
            arguments: call.arguments.to_owned(),
            summary: whole(call.arguments, call.summary),
            risk: call.risk.into(),
        };
        let question = match desk.store.ask(&asked, Utc::now())? {
            Asked::New(question) => question,
            Asked::Already(question) => {
                return Ok(Err(Blocked::new(format!(
                    "This did not run. You asked for the same call before, and it is not over: \
                     {}. Its result comes to the conversation that asked first. Do not ask again.",
                    if question.state.open() {
                        "it waits for an answer"
                    } else {
                        "it was approved"
                    }
                ))
                .and_stop()));
            }
        };

        // Nobody there is nobody to wait for.
        if self.attended(question.to.as_deref()) {
            let (wake, woken) = channel();
            desk.shown().insert(question.id, Some(wake));
            self.publish(Envelope::daemon(shown(&question)));
            let _ = woken.recv_timeout(desk.patience.live);
        }

        let now = Utc::now();
        let expires = now + chrono::Duration::from_std(desk.patience.deferred).unwrap_or_default();
        let question = desk.store.defer(question.id, now, expires)?;
        Ok(match (question.state, question.answer) {
            (QuestionState::Done | QuestionState::Denied, Some(answer)) => Ok(answer.into()),
            (QuestionState::Deferred, _) => {
                tracing::info!(question = question.id.get(), "question deferred");
                desk.shown().insert(question.id, None);
                self.publish(Envelope::daemon(shown(&question)));
                let _ = desk.events.send(Event::Posted);
                Err(Blocked::new(format!(
                    "Awaiting approval: this did not run. Nobody has answered yet, and they can \
                     until {}. You are told here when they do, with the result if they approve. \
                     Do not ask again, and do not do it another way: {}",
                    until(expires),
                    call.summary
                ))
                .and_stop())
            }
            _ => Err(Blocked::new(
                "This did not run: the question was withdrawn before anybody answered",
            )
            .and_stop()),
        })
    }

    /// Somebody answered. What it changed is written down before anybody hears
    /// of it.
    pub(super) fn answer(&self, connection: u64, id: u64, answer: Answer) {
        let Some(desk) = self.desk() else {
            return;
        };
        let id = QuestionId::new(id);
        let why = match desk.store.answer(id, answer, Utc::now()) {
            Ok(Answered::Live | Answered::Deferred) => {
                tracing::info!(question = id.get(), ?answer, "question answered");
                self.settled(desk, id);
                let _ = desk.events.send(Event::Posted);
                return;
            }
            Ok(Answered::Already) => "that question was answered already".to_owned(),
            Ok(Answered::Expired) => {
                let _ = desk.events.send(Event::Posted);
                "that question has expired, so nothing was approved".to_owned()
            }
            Ok(Answered::Closed) => {
                "that question is no longer open, so nothing was approved".to_owned()
            }
            Err(error) => format!("your answer was not kept, so nothing was approved: {error}"),
        };
        tracing::warn!(connection, question = id.get(), %why, "answer not taken");
        self.tell(connection, Frame::Notice { text: why });
        self.tell(connection, Frame::Settled { id: id.get() });
    }

    /// Show a client that has just arrived what it can answer.
    ///
    /// A durable one is not shown what is deferred. That comes to it as a
    /// message, when it is the one to ask.
    pub(super) fn show(&self, connection: u64, durable: bool) -> Result<(), Error> {
        let Some(desk) = self.desk() else {
            return Ok(());
        };
        if self.colony(connection) {
            return Ok(());
        }
        for question in desk.store.open_questions()? {
            if durable && question.state == QuestionState::Deferred {
                continue;
            }
            desk.shown().entry(question.id).or_default();
            self.tell(connection, shown(&question));
        }
        Ok(())
    }

    /// Take back what was shown and is no longer open: a run was cancelled, a
    /// session closed, a day passed. Whoever waits for it stops waiting.
    pub(super) fn tidy(&self) -> Result<(), Error> {
        let Some(desk) = self.desk() else {
            return Ok(());
        };
        let shown: Vec<QuestionId> = desk.shown().keys().copied().collect();
        if shown.is_empty() {
            return Ok(());
        }
        let open = desk.store.open_questions()?;
        for id in shown {
            if !open.iter().any(|question| question.id == id) {
                self.settled(desk, id);
            }
        }
        Ok(())
    }

    fn settled(&self, desk: &Desk, id: QuestionId) {
        let waiting = desk.shown().remove(&id);
        if let Some(Some(waiting)) = waiting {
            let _ = waiting.send(());
        }
        self.publish(Envelope::daemon(Frame::Settled { id: id.get() }));
    }
}

/// The answer for a call that was approved before, when this is one.
///
/// Let through only while the store says that this call, of this session, with
/// these arguments, is the one that runs.
fn running(
    store: &Store,
    session: &SessionId,
    call: &Call<'_>,
) -> Result<Option<Result<Decision, Blocked>>, Error> {
    let Some(id) = call
        .id
        .strip_prefix("approved:")
        .and_then(|id| id.parse().ok())
    else {
        return Ok(None);
    };
    let Some(question) = store.question(QuestionId::new(id))?.filter(|question| {
        question.state == QuestionState::Running && question.session == *session
    }) else {
        return Ok(None);
    };
    let same = question.tool == call.tool && question.arguments == call.arguments;
    Ok(Some(match question.answer {
        Some(answer @ (Answer::Allow | Answer::AllowAlways)) if same => Ok(answer.into()),
        _ => Err(Blocked::new("it is not the call that was approved")),
    }))
}

/// The question, for whoever can answer it.
fn shown(question: &Question) -> Frame {
    Frame::Confirm {
        id: question.id.get(),
        tool: question.tool.clone(),
        summary: question.summary.clone(),
        risk: question.risk,
        to: question.to.clone(),
        until: question.expires,
    }
}

/// A moment, for somebody to read.
pub(crate) fn until(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

/// All that a call would do, for somebody to read.
///
/// The gate's own summary names the file a call writes and not what it writes,
/// and an answer that comes a day later is given with nothing else to look at.
fn whole(arguments: &str, summary: &str) -> String {
    let mut whole = summary.to_owned();
    let Ok(serde_json::Value::Object(arguments)) = serde_json::from_str(arguments) else {
        return format!("{whole}\n{arguments}");
    };
    for (name, value) in &arguments {
        // What the summary is made of.
        if matches!(name.as_str(), "command" | "path") {
            continue;
        }
        whole.push_str(&format!("\n\n{name}:"));
        match value {
            serde_json::Value::String(text) => whole.push_str(&format!("\n{text}")),
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                let text = serde_json::to_string_pretty(value).unwrap_or_default();
                whole.push_str(&format!("\n{text}"));
            }
            value => whole.push_str(&format!(" {value}")),
        }
    }
    whole
}

#[cfg(test)]
mod tests {
    use super::whole;

    #[test]
    fn a_question_shows_all_that_the_call_would_do() {
        assert_eq!(whole(r#"{"command":"ls -l"}"#, "ls -l"), "ls -l");
        assert_eq!(
            whole(r#"{"command":"ls","timeout":5}"#, "ls"),
            "ls\n\ntimeout: 5"
        );
        assert_eq!(
            whole(r#"{"path":"a","content":"one\ntwo"}"#, "write a"),
            "write a\n\ncontent:\none\ntwo"
        );
        let edit = whole(
            r#"{"path":"a","edits":[{"old_text":"one","new_text":"two"}]}"#,
            "edit a",
        );
        assert!(edit.contains("\"old_text\": \"one\""), "{edit}");
        assert!(edit.contains("\"new_text\": \"two\""), "{edit}");
    }
}
