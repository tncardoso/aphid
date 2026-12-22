//! What this agent says in a colony, until the relay has it.
//!
//! A message is signed, stored, and then sent, in that order. It is over when
//! the relay answers for it with an `OK`, and until then it is sent again:
//! after a while, and each time the bridge connects. It is always the event
//! that was signed the first time, so a relay that has it already sees the same
//! id and says so.
//!
//! This outlives a connection, which is why it is not part of the session the
//! bridge holds with one.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use aphid_nostr::nostr::event::{Event, EventBuilder, EventId, FinalizeEvent};
use aphid_nostr::nostr::key::{Keys, PublicKey};
use aphid_nostr::wire::Reason;
use aphid_nostr::{GroupId, chat as nostr_chat};
use chrono::{DateTime, Utc};

use super::relay::RelayFn;
use crate::gateway::Publisher;
use crate::gateway::wire::Frame;
use crate::store::{Destination, Message, MessageKey, MessageState, NewMessage, Store, resend};

/// How long the relay has to answer for an event, and how long a send may
/// take before the connection counts as gone.
const ANSWER: Duration = Duration::from_secs(10);
const SEND: Duration = Duration::from_secs(5);

/// Before an event is sent a second time on one connection. It doubles from
/// there.
const RESEND: Duration = Duration::from_secs(5);

pub(super) struct Outgoing {
    store: Arc<Store>,
    keys: Keys,
    relay: String,
    notices: Publisher,
    /// Sent, and not answered for. One for each group, so that they arrive in
    /// the order they were said.
    flights: HashMap<String, Flight>,
}

struct Flight {
    event: EventId,
    /// How often it had failed before this.
    attempts: u32,
    until: DateTime<Utc>,
}

impl Outgoing {
    pub(super) fn new(store: Arc<Store>, keys: Keys, relay: String, notices: Publisher) -> Self {
        Self {
            store,
            keys,
            relay,
            notices,
            flights: HashMap::new(),
        }
    }

    /// Sign something and keep it. `seen` is what this agent last read there.
    pub(super) fn keep(
        &self,
        group: &GroupId,
        text: &str,
        mentions: &[PublicKey],
        seen: &[EventId],
    ) -> Result<MessageKey, String> {
        let event = self.sign(nostr_chat::message(group, text, mentions, seen))?;
        let message = NewMessage {
            key: MessageKey::colony(&event.id.to_hex()),
            to: Destination::Colony {
                relay: self.relay.clone(),
                group: group.to_string(),
            },
            from: None,
            body: serde_json::to_string(&event).map_err(|error| error.to_string())?,
        };
        self.store
            .post(&message)
            .map_err(|error| error.to_string())?;
        Ok(message.key)
    }

    pub(super) fn sign(&self, builder: EventBuilder) -> Result<Event, String> {
        builder
            .finalize(&self.keys)
            .map_err(|why| format!("this agent could not sign for the colony: {why}"))
    }

    /// Send everything that can go. Fails when the connection has gone.
    pub(super) async fn send(&mut self, relay: &RelayFn) -> Result<(), String> {
        let now = Utc::now();
        let late: Vec<Flight> = self
            .flights
            .extract_if(|_, flight| flight.until <= now)
            .map(|(_, flight)| flight)
            .collect();
        for flight in late {
            self.later(&flight, "the relay did not answer")?;
        }

        let outgoing = self.store.outgoing(now).map_err(|why| why.to_string())?;
        for message in outgoing {
            let Message {
                key,
                to: Destination::Colony { relay: at, group },
                body,
                state: MessageState::Pending { attempts, .. },
                ..
            } = message
            else {
                continue;
            };
            if at != self.relay || self.flights.contains_key(&group) {
                continue;
            }
            let event: Event = match serde_json::from_str(&body) {
                Ok(event) => event,
                Err(why) => {
                    self.give_up(&key, &group, &format!("it cannot be read: {why}"))?;
                    continue;
                }
            };
            self.flights.insert(
                group,
                Flight {
                    event: event.id,
                    attempts,
                    until: now + chrono::Duration::from_std(ANSWER).unwrap_or_default(),
                },
            );
            match tokio::time::timeout(SEND, relay.publish(event)).await {
                Ok(sent) => sent?,
                Err(_) => return Err("the colony takes nothing more".to_owned()),
            }
        }
        Ok(())
    }

    /// The relay answered for an event. `false` when it is not one of these.
    pub(super) fn answered(
        &mut self,
        event: &EventId,
        taken: bool,
        said: &str,
    ) -> Result<bool, String> {
        let Some((group, flight)) = self
            .flights
            .extract_if(|_, flight| flight.event == *event)
            .next()
        else {
            return Ok(false);
        };
        let key = MessageKey::colony(&event.to_hex());
        if taken || is(said, Reason::Duplicate) {
            self.store.sent(&key).map_err(|why| why.to_string())?;
        } else if passing(said) {
            self.later(&flight, said)?;
        } else {
            self.give_up(&key, &group, said)?;
        }
        Ok(true)
    }

    /// The connection went, and whatever was on its way with it. It is due at
    /// once: dialling again waits long enough.
    pub(super) fn lost(&mut self) {
        let now = Utc::now();
        for (_, flight) in self.flights.drain() {
            let key = MessageKey::colony(&flight.event.to_hex());
            if let Err(error) = self.store.later(&key, now, "the connection went") {
                tracing::error!(%error, "colony: attempt not written down");
            }
        }
    }

    /// How long until something is to be sent again, or is late.
    pub(super) fn alarm(&self) -> Option<Duration> {
        let now = Utc::now();
        let next = self.store.next(now).ok().flatten();
        let late = self.flights.values().map(|flight| flight.until).min();
        let until = next.into_iter().chain(late).min()?;
        // As in the daemon: the store keeps milliseconds.
        Some((until - now).to_std().unwrap_or_default() + Duration::from_millis(1))
    }

    fn later(&self, flight: &Flight, why: &str) -> Result<(), String> {
        let next = Utc::now()
            + chrono::Duration::from_std(resend(RESEND, flight.attempts)).unwrap_or_default();
        self.store
            .later(&MessageKey::colony(&flight.event.to_hex()), next, why)
            .map_err(|why| why.to_string())
    }

    fn give_up(&self, key: &MessageKey, group: &str, why: &str) -> Result<(), String> {
        let refused = self
            .store
            .refused(key, why)
            .map_err(|why| why.to_string())?;
        if refused {
            tracing::error!(key = %key.as_str(), %why, "colony: gave up on a message");
            self.notices.send(Frame::Notice {
                text: format!("colony: gave up on a message for {group}: {why}"),
            });
        }
        Ok(())
    }
}

/// Whether a refusal is about this moment and not about the event.
fn passing(said: &str) -> bool {
    is(said, Reason::Error) || is(said, Reason::RateLimited)
}

/// Whether this is the word that NIP-01 puts before the colon for a machine to
/// read. A relay can say `duplicate` with a `false`, and still has the event.
fn is(said: &str, reason: Reason) -> bool {
    said.split(':').next() == Some(reason.prefix())
}
