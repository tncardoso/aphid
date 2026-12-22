//! The connect loop, and what it does with what arrives.
//!
//! Structurally [`crate::telegram`]'s `run`: dial, announce, listen, and on
//! failure back off and dial again — with every failure reported as a
//! [`Frame::Notice`] and none of them fatal. A colony with no relay is a reason
//! to have no colony, not a reason for the alate not to wake up.
//!
//! # What is not lost
//!
//! The bridge remembers how far it has read, and asks for everything since, so
//! a mention from a time when nobody listened wakes the agent when somebody
//! does. It reads a little further back than that: two events of the same
//! second are not told apart by their time, and a clock can be wrong. The key
//! of a message is its event's own id, so what comes twice does nothing.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use aphid_nostr::nostr::event::{Event, EventBuilder, EventId, FinalizeEvent, Kind};
use aphid_nostr::nostr::filter::{Filter, SingleLetterTag};
use aphid_nostr::nostr::key::Keys;
use aphid_nostr::nostr::message::RelayMessage;
use aphid_nostr::nostr::types::Timestamp;
use aphid_nostr::{GroupId, chat as nostr_chat, group};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

use super::chat;
use super::outgoing::Outgoing;
use super::relay::RelayFn;
use super::tools::{Outbound, Shared};
use crate::config::Colony as Config;
use crate::gateway::wire::{Frame, Request};
use crate::gateway::{Ask, Publisher, deliver};
use crate::store::Store;

/// How long to wait after the first failed dial, and the longest to wait after
/// any of them. The ladder [`crate::telegram`] uses, for the same reason: a
/// bridge with no colony must not dial as fast as it can fail.
const BACKOFF: Duration = Duration::from_secs(5);
const LONGEST: Duration = Duration::from_secs(60);

/// The subscription the bridge holds open.
const WATCHING: &str = "colony";

/// How many ids to keep for the `previous` tag on what is said next.
const RECENT: usize = 8;

/// How far behind the last message handled to start reading, in seconds.
const OVERLAP: u64 = 60;

/// How long the daemon has to say a message is on its disk.
const PATIENCE: Duration = Duration::from_secs(5);

/// What to start a bridge with.
pub struct Bridge {
    /// The gateway each group attaches to.
    pub socket: PathBuf,
    pub config: Config,
    /// This agent's key.
    pub keys: Keys,
    /// What to publish as a name.
    pub name: String,
    /// How to reach the colony. A function so a test can hand over something
    /// that is not a socket.
    pub connect: Connect,
    /// Where a problem with the colony is reported: the terminals, and
    /// `alate.log`. A channel cannot be told that the colony is unreachable.
    pub notices: Publisher,
    /// The handle the tools put their requests on.
    pub colony: Shared,
    /// The other end of it.
    pub outbound: UnboundedReceiver<Outbound>,
    /// Where it is written how far this bridge has read.
    pub store: Arc<Store>,
}

/// How to open a connection. The seam a test replaces.
pub type Connect = Arc<dyn Fn() -> ConnectFuture + Send + Sync>;
pub type ConnectFuture =
    std::pin::Pin<Box<dyn Future<Output = Result<RelayFn, String>> + Send + 'static>>;

/// Start the bridge. It runs until the task is dropped or aborted.
#[must_use]
pub fn spawn(bridge: Bridge) -> JoinHandle<()> {
    tokio::spawn(run(bridge))
}

/// Dial, serve, and dial again.
async fn run(bridge: Bridge) {
    let Bridge {
        socket,
        config,
        keys,
        name,
        connect,
        notices,
        colony,
        mut outbound,
        store,
    } = bridge;
    let cursor = format!("colony:{}", config.relay);

    let retry = match config.interval() {
        Ok(retry) => retry,
        Err(why) => {
            notices.send(Frame::Notice {
                text: format!("colony: {why}"),
            });
            return;
        }
    };

    let mut outgoing = Outgoing::new(
        store.clone(),
        keys.clone(),
        config.relay.clone(),
        notices.clone(),
    );
    let mut wait = BACKOFF.min(retry);
    // A streak of failures is reported once. A colony that is down for an hour
    // should not write seven hundred lines into `alate.log`.
    let mut complaining = true;

    loop {
        match away(connect(), &outgoing, &mut outbound).await {
            Err(why) => {
                if complaining {
                    notices.send(Frame::Notice {
                        text: format!("colony: {why}"),
                    });
                    complaining = false;
                }
                away(tokio::time::sleep(wait), &outgoing, &mut outbound).await;
                wait = (wait * 2).min(LONGEST);
                continue;
            }
            Ok(relay) => {
                complaining = true;
                wait = BACKOFF.min(retry);
                notices.send(Frame::Notice {
                    text: format!("colony: {} is here", config.relay),
                });

                let mut session = Session {
                    relay,
                    keys: keys.clone(),
                    socket: socket.clone(),
                    config: config.clone(),
                    name: name.clone(),
                    colony: colony.clone(),
                    groups: HashMap::new(),
                    mine: HashSet::new(),
                    recent: HashMap::new(),
                    reading: HashMap::new(),
                    notices: notices.clone(),
                    store: store.clone(),
                    cursor: cursor.clone(),
                    missed: Missed::default(),
                };
                session.serve(&mut outbound, &mut outgoing).await;
                outgoing.lost();

                notices.send(Frame::Notice {
                    text: "colony: the connection went; dialling again".to_owned(),
                });
                away(tokio::time::sleep(wait), &outgoing, &mut outbound).await;
            }
        }
    }
}

/// Do something that is not listening to a colony, and serve the tools
/// meanwhile.
///
/// What they say is kept, and goes when there is a connection. What they want
/// to read is not here, and they are told so at once.
async fn away<T>(
    until: impl Future<Output = T>,
    outgoing: &Outgoing,
    outbound: &mut UnboundedReceiver<Outbound>,
) -> T {
    let mut until = std::pin::pin!(until);
    loop {
        tokio::select! {
            done = &mut until => return done,
            Some(request) = outbound.recv() => match request {
                Outbound::Say { group, text, mentions, done } => {
                    let _ = done.send(outgoing.keep(&group, &text, &mentions, &[]));
                }
                Outbound::Read { done, .. } => {
                    let _ = done.send(Err("the colony cannot be reached now".to_owned()));
                }
            },
        }
    }
}

/// One connection's worth of state.
struct Session {
    relay: RelayFn,
    keys: Keys,
    socket: PathBuf,
    config: Config,
    name: String,
    colony: Shared,
    /// One gateway connection for each group the agent has been woken for.
    ///
    /// Opened lazily on the first waking message, the same "a chat connects
    /// when it first says something" rule Telegram follows — which is what
    /// keeps an unattended alate from having a session open in every channel.
    groups: HashMap<GroupId, UnboundedSender<Ask>>,
    /// The groups this agent is in, as the relay's 39002 events said.
    mine: HashSet<GroupId>,
    /// The newest ids in each group, for the `previous` tag.
    recent: HashMap<GroupId, Vec<EventId>>,
    /// A `colony_read` in flight: what it has collected, and who is waiting.
    reading: HashMap<String, Reading>,
    notices: Publisher,
    store: Arc<Store>,
    /// The name of this colony's cursor in the store.
    cursor: String,
    missed: Missed,
}

/// What was said while nobody listened, until the relay has sent all of it.
///
/// A relay sends the newest first, so nothing here can be acted on as it
/// comes: the cursor would pass over what is still on its way.
#[derive(Default)]
struct Missed {
    /// When this subscription began. What is older was missed.
    began: Timestamp,
    /// `None` once the relay has said that this was all.
    held: Option<Vec<Event>>,
    /// The newest message handled, which the cursor moves to.
    newest: u64,
}

/// One short-lived `REQ` a tool is waiting on.
struct Reading {
    filter: Filter,
    found: Vec<Event>,
    done: tokio::sync::oneshot::Sender<Result<Vec<Event>, String>>,
}

impl Session {
    /// Announce, subscribe, and carry messages until the connection goes.
    async fn serve(&mut self, outbound: &mut UnboundedReceiver<Outbound>, outgoing: &mut Outgoing) {
        if let Err(why) = self.announce().await {
            self.notice(&why);
            return;
        }

        loop {
            // Also what was said before this connection.
            if let Err(why) = outgoing.send(&self.relay).await {
                self.notice(&why);
                break;
            }
            let alarm = outgoing.alarm();

            tokio::select! {
                message = self.relay.recv() => match message {
                    Some(message) => {
                        if let Err(why) = self.arrived(&message, outgoing).await {
                            // Dialling again reads from the cursor, which is
                            // still behind the message that failed.
                            self.notice(&why);
                            break;
                        }
                    }
                    None => break,
                },
                request = outbound.recv() => match request {
                    Some(request) => {
                        if let Err(why) = self.asked(request, outgoing).await {
                            self.notice(&why);
                            break;
                        }
                    }
                    // The tools' half has gone, which means the alate is
                    // stopping.
                    None => break,
                },
                () = tokio::time::sleep(alarm.unwrap_or_default()), if alarm.is_some() => {}
            }
        }
    }

    /// Say what this agent is called, ask to be let into its channels, and
    /// start listening.
    async fn announce(&mut self) -> Result<(), String> {
        let profile = serde_json::json!({ "name": self.name }).to_string();
        let named = self.sign(EventBuilder::new(Kind::Metadata, profile))?;
        self.relay.publish(named).await?;

        for channel in &self.config.channels.clone() {
            let Ok(id) = GroupId::parse(channel.trim_start_matches('#')) else {
                self.notice(&format!("{channel:?} is not a channel name"));
                continue;
            };
            // Creating is idempotent for a member and joining is idempotent
            // full stop, so asking for both is one `OK true` more than asking
            // for the right one, and needs no knowledge of what is there.
            for kind in [Kind::GroupCreateGroup, Kind::GroupJoinRequest] {
                let ask = self.sign(EventBuilder::new(kind, "").tags([nostr_chat::h(&id)]))?;
                self.relay.publish(ask).await?;
            }
        }

        let now = Timestamp::now();
        let read = self
            .store
            .cursor(&self.cursor, now.as_secs())
            .map_err(|error| error.to_string())?;
        // The first start of all has nothing behind it.
        let since = if read >= now.as_secs() {
            now
        } else {
            Timestamp::from_secs(read.saturating_sub(OVERLAP))
        };
        self.missed = Missed {
            began: now,
            held: Some(Vec::new()),
            newest: 0,
        };

        let me = self.keys.public_key();
        let letter = SingleLetterTag::from_char('p').map_err(|_| "p is not a letter".to_owned())?;
        self.relay
            .subscribe(
                WATCHING,
                vec![
                    // Which groups this agent is in, and what they are called.
                    Filter::new()
                        .kind(Kind::GroupMembers)
                        .custom_tags(letter, [me.to_hex()]),
                    Filter::new().kind(Kind::GroupMetadata),
                    // Who everybody is, so a mention can be written by name.
                    Filter::new().kind(Kind::Metadata),
                    // From where this bridge had read to. What was said before
                    // the agent was ever here is `colony_read`'s job.
                    Filter::new().kind(nostr_chat::CHAT).since(since),
                ],
            )
            .await
    }

    /// Something the colony said. Fails when the daemon did not take it.
    async fn arrived(
        &mut self,
        message: &RelayMessage<'_>,
        outgoing: &mut Outgoing,
    ) -> Result<(), String> {
        match message {
            RelayMessage::Event {
                subscription_id,
                event,
            } => {
                if let Some(reading) = self.reading.get_mut(subscription_id.as_str()) {
                    if aphid_nostr::filter::matches_live(&reading.filter, event) {
                        reading.found.push(event.clone().into_owned());
                    }
                    return Ok(());
                }
                self.watched(event).await?;
            }
            RelayMessage::EndOfStoredEvents(id) => {
                if id.as_str() == WATCHING {
                    return self.caught_up().await;
                }
                self.finished(id.as_str());
            }
            RelayMessage::Ok {
                event_id,
                status,
                message,
            } => {
                // The bridge's own requests are answered here too, and those
                // it only hears about when they fail.
                if !outgoing.answered(event_id, *status, message)? && !status {
                    self.notice(message);
                }
            }
            RelayMessage::Closed {
                subscription_id,
                message,
            } => {
                if self.finished(subscription_id.as_str()) {
                    return Ok(());
                }
                self.notice(&format!("a subscription closed: {message}"));
                // The one recovery NIP-01 leaves. The bridge knows what it
                // asked for, so it asks again.
                if let Err(why) = self.announce().await {
                    self.notice(&why);
                }
            }
            RelayMessage::Notice(text) => self.notice(text),
            _ => {}
        }
        Ok(())
    }

    /// The relay has sent everything that was missed.
    async fn caught_up(&mut self) -> Result<(), String> {
        let mut missed = self.missed.held.take().unwrap_or_default();
        missed.sort_by_key(|event| event.created_at);
        for event in &missed {
            self.said(event, true).await?;
        }
        self.read_to(self.missed.newest)
    }

    /// A message was handled, whether or not it woke anybody.
    fn handled(&mut self, event: &Event) -> Result<(), String> {
        // Never ahead of this clock: one message dated next year would pass
        // over everything until then.
        let at = event.created_at.min(Timestamp::now()).as_secs();
        if at <= self.missed.newest {
            return Ok(());
        }
        self.missed.newest = at;
        if self.missed.held.is_some() {
            return Ok(());
        }
        self.read_to(at)
    }

    fn read_to(&self, at: u64) -> Result<(), String> {
        self.store
            .advance(&self.cursor, at)
            .map_err(|error| error.to_string())
    }

    /// An event on the standing subscription.
    async fn watched(&mut self, event: &Event) -> Result<(), String> {
        match event.kind {
            Kind::Metadata => self.named(event),
            Kind::GroupMembers => self.membership(event),
            Kind::GroupMetadata => {
                if let Ok(metadata) = group::read_metadata(event) {
                    self.colony
                        .directory_mut()
                        .groups
                        .entry(metadata.id)
                        .or_default();
                }
            }
            kind if kind == nostr_chat::CHAT => match &mut self.missed.held {
                Some(held) if event.created_at < self.missed.began => held.push(event.clone()),
                _ => self.said(event, false).await?,
            },
            _ => {}
        }
        Ok(())
    }

    /// Somebody said what they are called.
    fn named(&mut self, event: &Event) {
        let Ok(profile) = serde_json::from_str::<serde_json::Value>(&event.content) else {
            return;
        };
        if let Some(name) = profile.get("name").and_then(serde_json::Value::as_str)
            && !name.trim().is_empty()
        {
            self.colony
                .directory_mut()
                .names
                .insert(event.pubkey, name.trim().to_owned());
        }
    }

    /// The relay said who is in a group.
    fn membership(&mut self, event: &Event) {
        let Ok((id, everybody)) = group::read_members(event) else {
            return;
        };
        let inside = everybody.contains(&self.keys.public_key());
        if inside {
            self.mine.insert(id.clone());
        } else {
            self.mine.remove(&id);
        }
        self.colony.directory_mut().groups.insert(id, inside);
    }

    /// Somebody said something. `missed` when nobody was listening then, and
    /// more like it is coming.
    async fn said(&mut self, event: &Event, missed: bool) -> Result<(), String> {
        let Some(id) = nostr_chat::group_of(event).and_then(|named| GroupId::parse(named).ok())
        else {
            return self.handled(event);
        };

        // Remembered whether or not it wakes anybody: the `previous` tag on
        // what this agent says next should point at what it actually saw.
        let recent = self.recent.entry(id.clone()).or_default();
        if !recent.contains(&event.id) {
            recent.insert(0, event.id);
            recent.truncate(RECENT);
        }

        if self.wakes(event, &id) {
            self.wake(event, &id, missed).await?;
        }
        self.handled(event)
    }

    /// Give a message to the conversation of its group, and wait until the
    /// daemon has it on its disk.
    async fn wake(&mut self, event: &Event, id: &GroupId, missed: bool) -> Result<(), String> {
        let who = self.colony.directory().name_of(&event.pubkey);
        let label = self.label(id);

        // The connection is opened on the first message that wakes the agent
        // for this group, and not before. One that ended is opened again,
        // rather than sent into nowhere.
        let sender = match self.groups.get(id) {
            Some(sender) if !sender.is_closed() => sender.clone(),
            _ => {
                let sender = chat::open(id, &label, self.socket.clone())
                    .await
                    .map_err(|why| format!("could not open a session for {label}: {why}"))?;
                self.groups.insert(id.clone(), sender.clone());
                sender
            }
        };
        let prompt = Request::Prompt {
            text: wrap(&label, &who, event),
            key: Some(format!("colony:{}", event.id.to_hex())),
            gather: missed,
        };
        if deliver(&sender, prompt, PATIENCE).await {
            Ok(())
        } else {
            Err(format!("a message in {label} was not taken"))
        }
    }

    /// Whether this message is one to wake the agent for.
    ///
    /// Mentions and direct messages, and nothing else. Everything else is kept
    /// by the colony and readable with `colony_read` when the agent wants it.
    fn wakes(&self, event: &Event, group: &GroupId) -> bool {
        let me = self.keys.public_key();
        // Never on its own words: a `colony_send` that woke the sender is a
        // loop that never stops.
        if event.pubkey == me {
            return false;
        }
        if group.is_direct() && self.mine.contains(group) {
            return true;
        }
        self.config.mentions && nostr_chat::mentions_key(event, &me)
    }

    /// What to call a group in a session listing.
    fn label(&self, id: &GroupId) -> String {
        match id.direct_members() {
            None => format!("#{id}"),
            Some((one, two)) => {
                let me = self.keys.public_key();
                let other = if one == me { two } else { one };
                format!("@{}", self.colony.directory().name_of(&other))
            }
        }
    }

    /// A tool asked for something. Fails when the connection has gone.
    async fn asked(&mut self, request: Outbound, outgoing: &mut Outgoing) -> Result<(), String> {
        match request {
            Outbound::Say {
                group,
                text,
                mentions,
                done,
            } => {
                let seen = self.recent.get(&group).map_or(&[][..], Vec::as_slice);
                let kept = outgoing.keep(&group, &text, &mentions, seen);
                // Sent before the tool is told, so that it starts to wait for
                // the relay when there is something to wait for.
                let sent = outgoing.send(&self.relay).await;
                let _ = done.send(kept);
                sent?;
            }

            Outbound::Read { filter, done } => {
                // A subscription of its own, so its events are never confused
                // with the standing one's.
                let id = format!("read-{}", self.reading.len().wrapping_add(1));
                let asked = self
                    .relay
                    .subscribe(&id, vec![filter.as_ref().clone()])
                    .await;

                match asked {
                    Err(why) => {
                        let _ = done.send(Err(why));
                    }
                    Ok(()) => {
                        self.reading.insert(
                            id,
                            Reading {
                                filter: *filter,
                                found: Vec::new(),
                                done,
                            },
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// A short-lived subscription has said everything it is going to.
    ///
    /// Answers whether this was one, so a `CLOSED` for a read is not also
    /// reported as a problem with the standing subscription.
    fn finished(&mut self, id: &str) -> bool {
        let Some(reading) = self.reading.remove(id) else {
            return false;
        };
        let _ = reading.done.send(Ok(reading.found));

        let relay = Arc::clone(&self.relay);
        let id = id.to_owned();
        tokio::spawn(async move {
            let _ = relay.unsubscribe(&id).await;
        });
        true
    }

    fn sign(&self, builder: EventBuilder) -> Result<Event, String> {
        builder
            .finalize(&self.keys)
            .map_err(|why| format!("this agent could not sign for the colony: {why}"))
    }

    fn notice(&self, text: &str) {
        self.notices.send(Frame::Notice {
            text: format!("colony: {text}"),
        });
    }
}

/// What the agent is actually prompted with.
///
/// Wrapped the way the memory and the crontab wrap their sections, so the model
/// can tell what somebody said from what the harness said, and so the group has
/// an obvious address to answer at.
fn wrap(label: &str, who: &str, event: &Event) -> String {
    let when = chrono::DateTime::from_timestamp(
        i64::try_from(event.created_at.as_secs()).unwrap_or(i64::MAX),
        0,
    )
    .map(|utc| {
        chrono::DateTime::<chrono::Local>::from(utc)
            .format("%Y-%m-%d %H:%M")
            .to_string()
    })
    .unwrap_or_default();

    format!(
        "<colony group=\"{label}\" from=\"{who}\" at=\"{when}\">\n{}\n</colony>",
        event.content
    )
}
