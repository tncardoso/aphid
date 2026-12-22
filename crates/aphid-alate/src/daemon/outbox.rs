//! From a message in the outbox to somebody who has it.
//!
//! A message leaves when the client it is for says so, and not when it was
//! sent to that client. So a process that stops in between sends it again, and
//! somebody can read a line twice. The other way round they would never read
//! it.
//!
//! What goes to a colony is stored here as well, and carried by the bridge,
//! which is what hears the relay answer. Refer to `crate::colony`.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};

use super::Alate;
use super::inbox::after;
use crate::gateway::wire::Question;
use crate::store::{Destination, Message, MessageKey, MessageState, resend};

/// The messages that were handed to a client and not answered for, by the name
/// of the client. One for each, which is what keeps them in order.
#[derive(Debug, Default)]
pub(super) struct Flights(HashMap<String, Flight>);

#[derive(Debug)]
struct Flight {
    key: MessageKey,
    /// How often it had failed before this.
    attempts: u32,
    connection: u64,
    until: DateTime<Utc>,
}

impl Flights {
    /// When the first of them has had its time.
    pub(super) fn next(&self) -> Option<DateTime<Utc>> {
        self.0.values().map(|flight| flight.until).min()
    }

    /// Take out the ones that are over.
    fn over(&mut self, over: impl Fn(&Flight) -> bool) -> Vec<Flight> {
        self.0
            .extract_if(|_, flight| over(flight))
            .map(|(_, flight)| flight)
            .collect()
    }
}

/// What a client said about a message.
pub(super) enum Answer {
    Arrived,
    /// Not now. `wait` is what the service asked for.
    Failed {
        why: String,
        wait: Option<Duration>,
    },
    /// Not ever.
    Refused {
        why: String,
    },
}

impl Answer {
    pub(super) fn new(error: Option<String>, permanent: bool, retry_after: Option<u64>) -> Self {
        match error {
            None => Self::Arrived,
            Some(why) if permanent => Self::Refused { why },
            Some(why) => Self::Failed {
                why,
                wait: retry_after.map(Duration::from_secs),
            },
        }
    }
}

impl Alate {
    /// Hand out everything that can be delivered.
    ///
    /// Asked after every pass of the loop, as [`pump`](Self::pump) is. A client
    /// that is not attached is not an attempt: its messages wait for it.
    pub(super) fn deliver(&mut self) {
        let now = Utc::now();
        for late in self.flights.over(|flight| flight.until <= now) {
            self.failed(&late, "the client did not answer", None);
        }
        let outgoing = self.store.outgoing(now);
        for message in self.kept(outgoing).unwrap_or_default() {
            let Message {
                key,
                to: Destination::Channel(channel),
                from,
                body,
                question,
                state: MessageState::Pending { attempts, .. },
            } = message
            else {
                continue;
            };
            if self.flights.0.contains_key(&channel) {
                continue;
            }
            let from = from.as_deref();
            let connection = match question {
                None => self.server.hand(&channel, key.as_str(), from, &body),
                Some(id) => {
                    let asked = self.store.question(id);
                    let Some(Some(asked)) = self.kept(asked) else {
                        continue;
                    };
                    let Some(until) = asked.expires else {
                        continue;
                    };
                    let asked = Question {
                        id: id.get(),
                        tool: asked.tool,
                        summary: asked.summary,
                        risk: asked.risk,
                        until,
                    };
                    self.server
                        .hand_question(&channel, key.as_str(), from, &body, asked)
                }
            };
            if let Some(connection) = connection {
                let until = after(now, self.timing.answer);
                self.flights.0.insert(
                    channel,
                    Flight {
                        key,
                        attempts,
                        connection,
                        until,
                    },
                );
            }
        }
    }

    /// A client answered for a message.
    pub(super) fn answered(&mut self, key: &str, answer: Answer) {
        let key = MessageKey::new(key);
        let flight = self.flights.over(|flight| flight.key == key).pop();
        match (answer, flight) {
            // Also when it answered too late, and is about to be asked again.
            (Answer::Arrived, _) => {
                let sent = self.store.sent(&key);
                self.kept(sent);
            }
            (Answer::Refused { why }, _) => {
                let refused = self.store.refused(&key, &why);
                if self.kept(refused) == Some(true) {
                    self.undelivered(&key);
                }
            }
            (Answer::Failed { why, wait }, Some(flight)) => self.failed(&flight, &why, wait),
            // Counted when its time ran out.
            (Answer::Failed { .. }, None) => {}
        }
    }

    /// A connection closed, with whatever it was handed.
    pub(super) fn lost(&mut self, connection: u64) {
        for flight in self.flights.over(|flight| flight.connection == connection) {
            self.failed(&flight, "the client went away", None);
        }
    }

    /// Give up on what nobody could be brought in time.
    pub(super) fn expire(&mut self, now: DateTime<Utc>) {
        let oldest = now - chrono::Duration::from_std(self.timing.patience).unwrap_or_default();
        let expired = self.store.expire(oldest);
        for message in self.kept(expired).unwrap_or_default() {
            self.undelivered(&message.key);
        }
    }

    fn failed(&mut self, flight: &Flight, why: &str, wait: Option<Duration>) {
        let wait = resend(self.timing.resend, flight.attempts).max(wait.unwrap_or_default());
        tracing::warn!(key = %flight.key.as_str(), %why, ?wait, "message not delivered yet");
        let later = self.store.later(&flight.key, after(Utc::now(), wait), why);
        self.kept(later);
    }

    /// Say that a message was given up on, where somebody can still see it.
    fn undelivered(&mut self, key: &MessageKey) {
        let message = self.store.message(key);
        if let Some(Some(Message {
            to,
            state: MessageState::Failed { reason },
            ..
        })) = self.kept(message)
        {
            tracing::error!(key = %key.as_str(), %to, %reason, "gave up on a message");
            self.announce(format!("gave up on a message for {to}: {reason}"));
        }
    }
}
