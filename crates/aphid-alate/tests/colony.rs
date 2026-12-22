//! The colony bridge: what a mention becomes, and what does not.
//!
//! The daemon is not needed for any of this. The bridge is a gateway client, so
//! a bare [`Server`] and two lines playing the daemon's part — open a session
//! for a connection and greet it — is the whole of the far side. The colony is
//! a [`Relay`] the test drives by hand.

#![cfg(feature = "colony")]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aphid_agent::{ToolCall, ToolCx, ToolHandler, ToolOutcome};
use aphid_alate::colony::{self, Bridge, Colony, Outbound, Relay, RelayFn, send_tool};
use aphid_alate::config::Colony as Config;
use aphid_alate::gateway::message::{self, Route};
use aphid_alate::gateway::origin::Origin;
use aphid_alate::gateway::wire::{Envelope, Frame, Request};
use aphid_alate::gateway::{Event, Server};
use aphid_alate::store::{MessageKey, MessageState, Store};
use aphid_nostr::nostr::event::{Event as Note, EventBuilder, FinalizeEvent, Kind, Tag};
use aphid_nostr::nostr::filter::Filter;
use aphid_nostr::nostr::key::Keys;
use aphid_nostr::nostr::message::{RelayMessage, SubscriptionId};
use aphid_nostr::nostr::types::Timestamp;
use aphid_nostr::{GroupId, chat, direct_id};
use common::Temp;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const SESSION: &str = "s-1";

fn id(name: &str) -> GroupId {
    GroupId::parse(name).expect("a group id")
}

/// A colony that says what a test feeds it, and remembers what it was told.
///
/// The messages arrive through a channel rather than a script, so a test says
/// **when** each one is delivered — which is what lets it assert that one thing
/// woke the agent and another did not, without ever asserting an absence.
struct Fake {
    incoming: tokio::sync::Mutex<UnboundedReceiver<RelayMessage<'static>>>,
    published: Mutex<Vec<Note>>,
    subscribed: Mutex<Vec<(String, Vec<Filter>)>>,
}

impl Fake {
    fn new() -> (Arc<Self>, UnboundedSender<RelayMessage<'static>>) {
        let (feed, incoming) = unbounded_channel();
        (
            Arc::new(Self {
                incoming: tokio::sync::Mutex::new(incoming),
                published: Mutex::new(Vec::new()),
                subscribed: Mutex::new(Vec::new()),
            }),
            feed,
        )
    }

    fn published(&self) -> Vec<Note> {
        self.published.lock().expect("lock").clone()
    }

    /// Wait for the nth event of a kind, rather than for a fixed time.
    async fn nth(&self, kind: Kind, index: usize) -> Note {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let found: Vec<Note> = self
                .published()
                .into_iter()
                .filter(|event| event.kind == kind)
                .collect();
            if let Some(event) = found.get(index) {
                return event.clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no kind {kind} number {index} within five seconds; published: {:?}",
                self.published()
                    .iter()
                    .map(|event| event.kind)
                    .collect::<Vec<_>>()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn subscription(&self, id: &str) -> Vec<Filter> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some((_, filters)) = self
                .subscribed
                .lock()
                .expect("lock")
                .iter()
                .find(|(named, _)| named == id)
            {
                return filters.clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no subscription {id} within five seconds"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Relay for Fake {
    fn publish<'a>(&'a self, event: Note) -> colony::Ask<'a> {
        self.published.lock().expect("lock").push(event);
        Box::pin(async { Ok(()) })
    }

    fn subscribe<'a>(&'a self, id: &'a str, filters: Vec<Filter>) -> colony::Ask<'a> {
        self.subscribed
            .lock()
            .expect("lock")
            .push((id.to_owned(), filters));
        Box::pin(async { Ok(()) })
    }

    fn unsubscribe<'a>(&'a self, _id: &'a str) -> colony::Ask<'a> {
        Box::pin(async { Ok(()) })
    }

    fn recv(&self) -> colony::Next<'_> {
        // Nothing until the test says so, which is what a quiet colony does.
        Box::pin(async move { self.incoming.lock().await.recv().await })
    }
}

/// Everything one test needs, wired together.
struct Colonised {
    server: Server,
    events: UnboundedReceiver<Event>,
    api: Arc<Fake>,
    feed: UnboundedSender<RelayMessage<'static>>,
    colony: Arc<Colony>,
    running: tokio::task::JoinHandle<()>,
    me: Keys,
    relay: Keys,
    store: Arc<Store>,
}

impl Drop for Colonised {
    fn drop(&mut self) {
        self.running.abort();
    }
}

fn start(temp: &Temp, channels: &[&str]) -> Colonised {
    let store = Arc::new(Store::open_in_memory().expect("store"));
    start_from(temp, channels, store, Keys::generate())
}

/// The same, with what an alate before this one wrote down.
fn start_from(temp: &Temp, channels: &[&str], store: Arc<Store>, me: Keys) -> Colonised {
    let relay = Keys::generate();
    let (api, feed) = Fake::new();
    let socket = temp.path("gateway.sock");
    let (server, events) = Server::bind(&socket, None).expect("bind");

    let (outbound, receiver) = unbounded_channel();
    let colony = Arc::new(Colony::new(outbound, me.public_key(), store.clone()));

    let handed = api.clone();
    let connect: colony::Connect = Arc::new(move || {
        let api = handed.clone();
        Box::pin(async move { Ok(api as RelayFn) })
    });

    let running = colony::spawn(Bridge {
        socket,
        config: Config {
            channels: channels.iter().map(|name| (*name).to_owned()).collect(),
            ..Config::default()
        },
        keys: me.clone(),
        name: "scout".to_owned(),
        connect,
        notices: server.publisher(),
        colony: colony.clone(),
        outbound: receiver,
        store: store.clone(),
    });

    Colonised {
        server,
        events,
        api,
        feed,
        colony,
        running,
        me,
        relay,
        store,
    }
}

impl Colonised {
    async fn event(&mut self) -> Event {
        tokio::time::timeout(Duration::from_secs(5), self.events.recv())
            .await
            .expect("an event within five seconds")
            .expect("the server did not close")
    }

    /// What the daemon does when a client attaches: give it a session, say so.
    fn greet(&self, connection: u64) {
        self.server.watch(connection, SESSION);
        self.server.reply(
            connection,
            Envelope::from(
                SESSION,
                Frame::Hello {
                    instance: "test".to_owned(),
                    model: "some-model".to_owned(),
                    context_window: 128_000,
                    thinking: None,
                },
            ),
        );
    }

    /// Tell the bridge this agent is in a group.
    fn belongs(&self, group: &GroupId) {
        let mut tags = vec![Tag::identifier(group.as_str())];
        tags.push(Tag::public_key(self.me.public_key()));
        let members = EventBuilder::new(Kind::GroupMembers, "")
            .tags(tags)
            .finalize(&self.relay)
            .expect("signs");
        self.say(members);
    }

    fn say(&self, event: Note) {
        self.feed
            .send(RelayMessage::event(SubscriptionId::new("colony"), event))
            .expect("feed");
    }

    /// Somebody else says something in a group.
    fn spoken(&self, who: &Keys, group: &GroupId, text: &str, mentions: &[&Keys]) -> Note {
        let mentions: Vec<_> = mentions.iter().map(|keys| keys.public_key()).collect();
        let event = chat::message(group, text, &mentions, &[])
            .finalize(who)
            .expect("signs");
        self.say(event.clone());
        event
    }

    /// Wait for the session opened for a group, and greet it.
    async fn attached(&mut self) -> (u64, Option<String>) {
        let Event::Opened { connection } = self.event().await else {
            panic!("the next event is a group attaching");
        };
        self.greet(connection);
        (connection, None)
    }

    /// What the daemon does once a prompt is on its disk.
    fn accept(&self, connection: u64, key: Option<String>) {
        let key = key.expect("the bridge gives every prompt a key");
        self.server
            .reply(connection, Envelope::from(SESSION, Frame::Accepted { key }));
    }

    /// Something said `ago` seconds before now, as the relay stored it.
    fn stored(
        &self,
        who: &Keys,
        group: &GroupId,
        text: &str,
        mentions: &[&Keys],
        ago: u64,
    ) -> Note {
        let mentions: Vec<_> = mentions.iter().map(|keys| keys.public_key()).collect();
        let event = chat::message(group, text, &mentions, &[])
            .custom_created_at(Timestamp::from_secs(Timestamp::now().as_secs() - ago))
            .finalize(who)
            .expect("signs");
        self.say(event.clone());
        event
    }

    /// The relay has sent everything it had.
    fn that_is_all(&self) {
        self.feed
            .send(RelayMessage::eose(SubscriptionId::new("colony")))
            .expect("feed");
    }

    /// How far the bridge has read, once it has read to `at`.
    async fn read_to(&self, at: u64) {
        let name = format!("colony:{}", Config::default().relay);
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.store.cursor(&name, 0).expect("cursor") != at {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the cursor moves within five seconds");
    }

    /// The next prompt the daemon is asked for.
    async fn prompted(&mut self) -> String {
        loop {
            if let Event::Asked {
                connection,
                request: Request::Prompt { text, key, .. },
                ..
            } = self.event().await
            {
                self.accept(connection, key);
                return text;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn it_says_what_it_is_called_and_asks_for_its_channels() {
    let temp = Temp::new("colony-announce");
    let held = start(&temp, &["general", "build"]);

    let name = held.api.nth(Kind::Metadata, 0).await;
    assert!(name.content.contains("scout"), "{}", name.content);

    // Create and join for each channel: both are idempotent, so asking for the
    // wrong one costs an `OK true` and needs no knowledge of what is there.
    let made = held.api.nth(Kind::GroupCreateGroup, 1).await;
    assert!(chat::group_of(&made).is_some());
    let joined = held.api.nth(Kind::GroupJoinRequest, 1).await;
    assert!(chat::group_of(&joined).is_some());

    let filters = held.api.subscription("colony").await;
    assert_eq!(filters.len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mention_becomes_a_prompt() {
    let temp = Temp::new("colony-mention");
    let mut held = start(&temp, &["general"]);
    let general = id("general");
    let other = Keys::generate();

    held.api.subscription("colony").await;
    held.belongs(&general);
    held.spoken(&other, &general, "the build is red", &[&held.me.clone()]);

    let (_, _) = held.attached().await;
    let prompt = held.prompted().await;

    assert!(prompt.contains("<colony"), "{prompt}");
    assert!(prompt.contains("group=\"#general\""), "{prompt}");
    assert!(prompt.contains("the build is red"), "{prompt}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_direct_message_becomes_a_prompt_without_being_named() {
    let temp = Temp::new("colony-direct");
    let mut held = start(&temp, &[]);
    let other = Keys::generate();
    let group = direct_id(&held.me.public_key(), &other.public_key());

    held.api.subscription("colony").await;
    held.belongs(&group);
    // No mention: a message to you and to nobody else is not something to read
    // later.
    held.spoken(&other, &group, "are you there", &[]);

    held.attached().await;
    let prompt = held.prompted().await;
    assert!(prompt.contains("are you there"), "{prompt}");
    assert!(
        prompt.contains("group=\"@"),
        "a direct chat is named by who it is with: {prompt}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ordinary_channel_line_wakes_nobody() {
    // Asserted in the strong form. A plain line and then a mention: the next
    // thing the daemon is asked is the mention's, so the plain line woke
    // nothing. Asserting an absence with a sleep would be flaky.
    let temp = Temp::new("colony-quiet");
    let mut held = start(&temp, &["general"]);
    let general = id("general");
    let other = Keys::generate();

    held.api.subscription("colony").await;
    held.belongs(&general);
    held.spoken(&other, &general, "morning everyone", &[]);
    held.spoken(&other, &general, "scout, look at this", &[&held.me.clone()]);

    held.attached().await;
    let prompt = held.prompted().await;
    assert!(prompt.contains("look at this"), "{prompt}");
    assert!(!prompt.contains("morning everyone"), "{prompt}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_agent_does_not_wake_on_its_own_words() {
    // A `colony_send` that woke the sender is a loop that never stops.
    let temp = Temp::new("colony-self");
    let mut held = start(&temp, &["general"]);
    let general = id("general");
    let me = held.me.clone();
    let other = Keys::generate();

    held.api.subscription("colony").await;
    held.belongs(&general);
    // Its own words, naming itself, which is the worst case.
    held.spoken(&me, &general, "I said this", &[&me]);
    held.spoken(&other, &general, "and somebody answered", &[&me]);

    held.attached().await;
    let prompt = held.prompted().await;
    assert!(prompt.contains("somebody answered"), "{prompt}");
    assert!(!prompt.contains("I said this"), "{prompt}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_channels_are_two_sessions() {
    let temp = Temp::new("colony-sessions");
    let mut held = start(&temp, &["general", "build"]);
    let other = Keys::generate();
    let me = held.me.clone();

    held.api.subscription("colony").await;
    held.belongs(&id("general"));
    held.belongs(&id("build"));
    held.spoken(&other, &id("general"), "one", &[&me]);
    held.spoken(&other, &id("build"), "two", &[&me]);

    let mut opened = 0;
    let mut prompts = Vec::new();
    while prompts.len() < 2 {
        match held.event().await {
            Event::Opened { connection } => {
                opened += 1;
                held.greet(connection);
            }
            Event::Asked {
                connection,
                request: Request::Prompt { text, key, .. },
                ..
            } => {
                held.accept(connection, key);
                prompts.push(text);
            }
            _ => {}
        }
    }

    assert_eq!(opened, 2, "one gateway connection for each group");
    assert!(prompts.iter().any(|text| text.contains("#general")));
    assert!(prompts.iter().any(|text| text.contains("#build")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_is_posted_when_a_turn_ends() {
    // The decision, pinned. A turn that writes prose and never calls
    // `colony_send` says nothing in the colony.
    let temp = Temp::new("colony-silent");
    let mut held = start(&temp, &["general"]);
    let general = id("general");
    let other = Keys::generate();
    let me = held.me.clone();

    held.api.subscription("colony").await;
    held.belongs(&general);
    held.spoken(&other, &general, "anybody there", &[&me]);

    let (connection, _) = held.attached().await;
    held.prompted().await;

    let before = held.api.published().len();
    held.server.send(Envelope::from(
        SESSION,
        Frame::Text {
            text: "Yes, I am here.".to_owned(),
        },
    ));
    held.server.send(Envelope::from(
        SESSION,
        Frame::TurnEnded {
            usage: aphid_core::Usage::default(),
            stop: aphid_core::StopReason::Stop,
            error: None,
        },
    ));
    let _ = connection;

    // Ask the bridge for something that does publish, and assert it is the very
    // next thing published — so the prose above published nothing.
    let (done, answer) = tokio::sync::oneshot::channel();
    held.colony
        .directory_mut()
        .groups
        .insert(general.clone(), true);
    let outbound = Outbound::Say {
        group: general.clone(),
        text: "on purpose".to_owned(),
        mentions: Vec::new(),
        done,
    };
    held.colony.request(outbound).expect("the bridge is there");
    answer
        .await
        .expect("the bridge answers")
        .expect("published");

    let published = held.api.published();
    assert_eq!(published.len(), before + 1, "only the tool call published");
    assert_eq!(published[before].content, "on purpose");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn colony_send_publishes_a_kind_nine_with_its_mentions() {
    let temp = Temp::new("colony-send");
    let held = start(&temp, &["general"]);
    let general = id("general");
    let scout = Keys::generate();

    held.api.subscription("colony").await;
    {
        let mut directory = held.colony.directory_mut();
        directory.groups.insert(general.clone(), true);
        directory
            .names
            .insert(scout.public_key(), "aria".to_owned());
    }

    let (done, answer) = tokio::sync::oneshot::channel();
    held.colony
        .request(Outbound::Say {
            group: general.clone(),
            text: "the build is green".to_owned(),
            mentions: vec![scout.public_key()],
            done,
        })
        .expect("the bridge is there");
    answer
        .await
        .expect("the bridge answers")
        .expect("published");

    let said = held.api.nth(chat::CHAT, 0).await;
    assert_eq!(said.content, "the build is green");
    assert_eq!(chat::group_of(&said), Some("general"));
    assert!(chat::mentions_key(&said, &scout.public_key()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn colony_read_opens_a_subscription_and_answers_when_it_ends() {
    let temp = Temp::new("colony-read");
    let held = start(&temp, &["general"]);
    let general = id("general");
    let other = Keys::generate();

    held.api.subscription("colony").await;

    let (done, answer) = tokio::sync::oneshot::channel();
    held.colony
        .request(Outbound::Read {
            filter: Box::new(Filter::new().kind(chat::CHAT)),
            done,
        })
        .expect("the bridge is there");

    let filters = held.api.subscription("read-1").await;
    assert_eq!(filters.len(), 1);

    // Two events on that subscription, and then the end of it.
    for text in ["one", "two"] {
        let event = chat::message(&general, text, &[], &[])
            .finalize(&other)
            .expect("signs");
        held.feed
            .send(RelayMessage::event(SubscriptionId::new("read-1"), event))
            .expect("feed");
    }
    held.feed
        .send(RelayMessage::eose(SubscriptionId::new("read-1")))
        .expect("feed");

    let found = tokio::time::timeout(Duration::from_secs(5), answer)
        .await
        .expect("the read finishes")
        .expect("the bridge answers")
        .expect("a result");
    assert_eq!(found.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_colony_that_cannot_be_reached_is_a_notice_and_not_a_failure() {
    let temp = Temp::new("colony-down");
    let socket = temp.path("gateway.sock");
    let watched = socket.clone();
    let (server, mut events) = Server::bind(&socket, None).expect("bind");
    let (outbound, receiver) = unbounded_channel();
    let me = Keys::generate();
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let colony = Arc::new(Colony::new(outbound, me.public_key(), store.clone()));

    // A terminal is where a notice goes, so a terminal is what reads it — and
    // it attaches **before** the bridge starts, because a notice published to
    // nobody reaches nobody afterwards.
    let mut watching = aphid_alate::gateway::Client::connect(&watched)
        .await
        .expect("attach");
    // Connecting returns when the line is written, not when the server has
    // taken it — and a notice published before the server subscribes this
    // connection reaches nobody. Waiting for the server to say it opened is
    // what makes this a test and not a race.
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("the server takes the connection")
        .expect("the server did not close");

    // A colony that is never there.
    let connect: colony::Connect =
        Arc::new(|| Box::pin(async { Err("nothing is listening".to_owned()) }));

    let running = colony::spawn(Bridge {
        socket,
        config: Config::default(),
        keys: me,
        name: "scout".to_owned(),
        connect,
        notices: server.publisher(),
        colony,
        outbound: receiver,
        store,
    });

    let notice = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match watching.recv().await {
                Ok(Some(envelope)) => {
                    if let Frame::Notice { text } = &envelope.frame
                        && text.contains("nothing is listening")
                    {
                        return text.clone();
                    }
                }
                Ok(None) | Err(_) => panic!("the gateway went"),
            }
        }
    })
    .await
    .expect("a notice within five seconds");

    assert!(notice.starts_with("colony:"), "{notice}");
    // And the bridge is still going, waiting to dial again.
    assert!(!running.is_finished());
    running.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_start_of_all_asks_for_nothing_old() {
    let temp = Temp::new("colony-first");
    let before = Timestamp::now();
    let held = start(&temp, &["general"]);
    let filters = held.api.subscription("colony").await;
    assert!(filters[3].since.expect("a since") >= before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mention_from_while_nobody_listened_wakes_the_agent() {
    let temp = Temp::new("colony-missed");
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let name = format!("colony:{}", Config::default().relay);
    let asleep = Timestamp::now().as_secs() - 3600;
    store.advance(&name, asleep).expect("cursor");
    let mut held = start_from(&temp, &["general"], store, Keys::generate());
    let general = id("general");
    let other = Keys::generate();
    let me = held.me.clone();

    // From where the last alate had read to, and a little before it.
    let filters = held.api.subscription("colony").await;
    let since = filters[3].since.expect("a since").as_secs();
    assert!(since < asleep && since > asleep - 600, "{since} {asleep}");

    // The newest first, which is how a relay sends what it has stored.
    held.belongs(&general);
    let second = held.stored(&other, &general, "still red", &[&me], 60);
    let first = held.stored(&other, &general, "the build is red", &[&me], 120);
    held.that_is_all();

    let (connection, _) = held.attached().await;
    for (event, text) in [(&first, "the build is red"), (&second, "still red")] {
        // Not before it is accepted: an alate that stops here must find both.
        assert_eq!(held.store.cursor(&name, 0).expect("cursor"), asleep);
        let Event::Asked {
            request:
                Request::Prompt {
                    text: said,
                    key,
                    gather,
                },
            ..
        } = held.event().await
        else {
            panic!("a prompt");
        };
        assert!(said.contains(text), "the oldest comes first: {said}");
        assert_eq!(key, Some(format!("colony:{}", event.id.to_hex())));
        assert!(gather, "more is on its way, and it belongs in one run");
        held.accept(connection, key);
    }
    held.read_to(second.created_at.as_secs()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_that_was_not_taken_is_not_passed_over() {
    let temp = Temp::new("colony-refused");
    let store = Arc::new(Store::open_in_memory().expect("store"));
    let name = format!("colony:{}", Config::default().relay);
    let mut held = start_from(&temp, &["general"], store, Keys::generate());
    let general = id("general");
    let other = Keys::generate();
    let me = held.me.clone();

    held.api.subscription("colony").await;
    let read = held.store.cursor(&name, 0).expect("cursor");
    held.belongs(&general);
    held.that_is_all();
    held.spoken(&other, &general, "the build is red", &[&me]);
    let (_, _) = held.attached().await;
    let Event::Asked { .. } = held.event().await else {
        panic!("a prompt");
    };

    // Nobody answers. The bridge dials again, and asks from the same place.
    tokio::time::timeout(Duration::from_secs(20), async {
        while held
            .api
            .published()
            .iter()
            .filter(|event| event.kind == Kind::Metadata)
            .count()
            < 2
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the bridge dials again");
    assert_eq!(held.store.cursor(&name, 0).expect("cursor"), read);
}

// --- what the agent says ---------------------------------------------------

/// Run a tool the way the agent loop would.
async fn call(tool: &impl ToolHandler, arguments: &str) -> ToolOutcome {
    let call = ToolCall {
        id: "call_1",
        name: "test",
        arguments,
    };
    tokio::time::timeout(
        Duration::from_secs(10),
        tool.execute(call, &ToolCx::default()),
    )
    .await
    .expect("the tool answers")
}

impl Colonised {
    /// The relay's answer for an event.
    fn answer(&self, event: &Note, taken: bool, said: &str) {
        self.feed
            .send(RelayMessage::ok(event.id, taken, said.to_owned()))
            .expect("feed");
    }

    /// Ask the bridge to say something, and get the key it is kept under.
    async fn keep(&self, group: &str, text: &str) -> MessageKey {
        let (done, answer) = tokio::sync::oneshot::channel();
        self.colony
            .request(Outbound::Say {
                group: id(group),
                text: text.to_owned(),
                mentions: Vec::new(),
                done,
            })
            .expect("the bridge is there");
        tokio::time::timeout(Duration::from_secs(5), answer)
            .await
            .expect("an answer within five seconds")
            .expect("the bridge answers")
            .expect("kept")
    }

    async fn becomes(&self, key: &MessageKey, wanted: impl Fn(&MessageState) -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let message = self.store.message(key).expect("read").expect("kept");
                if wanted(&message.state) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("it changes within five seconds");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_tool_hears_what_the_relay_said() {
    let temp = Temp::new("colony-told");
    let held = start(&temp, &["general"]);
    held.api.subscription("colony").await;
    let tool = send_tool(held.colony.clone());

    let (said, ()) = tokio::join!(call(&tool, r#"{"to":"general","text":"green"}"#), async {
        let event = held.api.nth(chat::CHAT, 0).await;
        held.answer(&event, true, "");
    });
    assert!(!said.is_error, "{said:?}");
    assert!(format!("{said:?}").contains("said in general"), "{said:?}");

    let (said, ()) = tokio::join!(call(&tool, r#"{"to":"secret","text":"hi"}"#), async {
        let event = held.api.nth(chat::CHAT, 1).await;
        held.answer(&event, false, "restricted: not a member");
    });
    assert!(said.is_error, "{said:?}");
    assert!(format!("{said:?}").contains("not a member"), "{said:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_speaks_in_the_colony_it_was_scheduled_from() {
    let temp = Temp::new("colony-job");
    let held = start(&temp, &["general"]);
    held.api.subscription("colony").await;
    let route = Route::Colony {
        colony: held.colony.clone(),
        group: "#general".to_owned(),
    };
    let origin = Origin::new("s-9", "colony: #general");
    let tool = message::tool("cron: sweep".to_owned(), origin, route);
    let (said, ()) = tokio::join!(call(&tool, r#"{"text":"Clean."}"#), async {
        let event = held.api.nth(chat::CHAT, 0).await;
        assert_eq!(event.content, "Clean.");
        assert_eq!(chat::group_of(&event), Some("general"));
        held.answer(&event, true, "");
    });
    assert!(!said.is_error, "{said:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_relay_did_not_answer_for_goes_again_as_the_same_event() {
    let temp = Temp::new("colony-resend");
    let held = start(&temp, &["general"]);
    held.api.subscription("colony").await;
    let key = held.keep("general", "green").await;
    let first = held.api.nth(chat::CHAT, 0).await;
    assert_eq!(key, MessageKey::colony(&first.id.to_hex()));

    // The alate goes before the relay answers, and the next one finds it.
    let (store, me) = (held.store.clone(), held.me.clone());
    held.running.abort();
    drop(held);
    let held = start_from(&temp, &["general"], store, me);
    let second = held.api.nth(chat::CHAT, 0).await;
    assert_eq!(second, first);
    held.answer(&second, true, "duplicate: already have it");
    held.becomes(&key, |state| *state == MessageState::Sent)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_that_goes_takes_nothing_with_it() {
    let temp = Temp::new("colony-reconnect");
    let mut held = start(&temp, &["general"]);
    held.api.subscription("colony").await;
    let key = held.keep("general", "green").await;
    let first = held.api.nth(chat::CHAT, 0).await;

    // The relay hangs up, and does so each time it is dialled again.
    held.feed = unbounded_channel().0;
    held.becomes(&key, |state| {
        matches!(state, MessageState::Pending { attempts: 1, .. })
    })
    .await;
    // Said while there is no connection, which is kept and not refused.
    held.keep("general", "still green").await;
    tokio::time::timeout(Duration::from_secs(15), async {
        while held
            .api
            .published()
            .iter()
            .filter(|event| event.id == first.id)
            .count()
            < 2
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the bridge sends it again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_hears_things_in_order_and_does_not_wait_for_another() {
    let temp = Temp::new("colony-order");
    let held = start(&temp, &["general", "build"]);
    held.api.subscription("colony").await;
    held.keep("general", "one").await;
    held.keep("general", "two").await;
    held.keep("build", "elsewhere").await;

    let first = held.api.nth(chat::CHAT, 0).await;
    let second = held.api.nth(chat::CHAT, 1).await;
    assert_eq!(
        (first.content.as_str(), second.content.as_str()),
        ("one", "elsewhere")
    );
    held.answer(&first, true, "");
    assert_eq!(held.api.nth(chat::CHAT, 2).await.content, "two");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relay_in_trouble_is_asked_again_and_a_refusal_is_final() {
    let temp = Temp::new("colony-refusals");
    let held = start(&temp, &["general"]);
    held.api.subscription("colony").await;
    let key = held.keep("general", "one").await;
    let event = held.api.nth(chat::CHAT, 0).await;
    held.answer(&event, false, "rate-limited: slow down");
    held.becomes(&key, |state| {
        matches!(state, MessageState::Pending { attempts: 1, .. })
    })
    .await;

    let other = held.keep("build", "two").await;
    let event = held.api.nth(chat::CHAT, 1).await;
    held.answer(&event, false, "blocked: not here");
    held.becomes(
        &other,
        |state| matches!(state, MessageState::Failed { reason } if reason.contains("not here")),
    )
    .await;
}

/// NIP-01 answers `true` for an event the relay has already, and not every
/// relay does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relay_that_refuses_a_duplicate_has_the_message() {
    let temp = Temp::new("colony-duplicate");
    let held = start(&temp, &["general"]);
    held.api.subscription("colony").await;
    let key = held.keep("general", "one").await;
    let event = held.api.nth(chat::CHAT, 0).await;
    held.answer(&event, false, "duplicate: already have it");
    held.becomes(&key, |state| *state == MessageState::Sent)
        .await;
}

// --- where a job answers ---------------------------------------------------

impl Colonised {
    /// The tool of a job that was scheduled in the conversation `label`.
    fn job_of(&self, label: &str) -> impl ToolHandler + use<> {
        let route = Route::Colony {
            colony: self.colony.clone(),
            group: label.strip_prefix("colony: ").expect("a group").to_owned(),
        };
        message::tool("cron: sweep".to_owned(), Origin::new("s-9", label), route)
    }

    /// Somebody says what they are called.
    fn named(&self, who: &Keys, name: &str) {
        let profile = serde_json::json!({ "name": name }).to_string();
        let event = EventBuilder::new(Kind::Metadata, profile)
            .finalize(who)
            .expect("signs");
        self.say(event);
    }

    /// Wait until the tools know what the relay said last.
    async fn knows(&self, is: impl Fn(&colony::Directory) -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !is(&self.colony.directory()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the bridge hears it within five seconds");
    }

    /// Let a job speak, and have the relay take what it says.
    async fn told(&self, tool: &impl ToolHandler, index: usize) -> Note {
        let (said, event) = tokio::join!(call(tool, r#"{"text":"Clean."}"#), async {
            let event = self.api.nth(chat::CHAT, index).await;
            self.answer(&event, true, "");
            event
        });
        assert!(!said.is_error, "{said:?}");
        event
    }

    /// Let a job speak, and see that nothing leaves.
    async fn refuses(&self, tool: &impl ToolHandler, why: &str) {
        let before = self.store.messages().expect("messages").len();
        let said = call(tool, r#"{"text":"Clean."}"#).await;
        assert!(said.is_error, "{said:?}");
        assert!(format!("{said:?}").contains(why), "{said:?}");
        assert_eq!(self.store.messages().expect("messages").len(), before);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_from_a_group_with_a_long_name_answers_in_that_group() {
    let temp = Temp::new("colony-long");
    let long = "x".repeat(GroupId::MAX);
    let mut held = start(&temp, &[&long]);
    held.api.subscription("colony").await;
    held.spoken(&Keys::generate(), &id(&long), "hi", &[&held.me]);
    let (connection, _) = held.attached().await;
    held.prompted().await;
    // The name that the daemon writes on a job.
    let label = held.server.channel(connection).expect("a name");

    let event = held.told(&held.job_of(&label), 0).await;
    assert_eq!(chat::group_of(&event), Some(long.as_str()));
}

/// An older aphid cut the name on a job at 32 characters, so a name of that
/// length can be the beginning of another one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_name_that_can_be_a_cut_one_is_not_taken_for_a_group() {
    let temp = Temp::new("colony-cut");
    let held = start(&temp, &["general"]);
    held.api.subscription("colony").await;
    let short = "x".repeat(23);
    let tool = held.job_of(&format!("colony: #{short}"));
    held.refuses(&tool, "schedule the job again").await;

    // It is a group, and no other one begins like that.
    held.belongs(&id(&short));
    held.knows(|directory| directory.groups.contains_key(&id(&short)))
        .await;
    let event = held.told(&tool, 0).await;
    assert_eq!(chat::group_of(&event), Some(short.as_str()));

    let longer = id(&format!("{short}-and-more"));
    held.belongs(&longer);
    held.knows(|directory| directory.groups.contains_key(&longer))
        .await;
    held.refuses(&tool, "schedule the job again").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_name_two_people_have_is_not_taken_for_one_of_them() {
    let temp = Temp::new("colony-namesake");
    let held = start(&temp, &["general"]);
    held.api.subscription("colony").await;
    let (one, two) = (Keys::generate(), Keys::generate());
    let me = held.me.public_key();
    let direct = |who: &Keys| direct_id(&me, &who.public_key());
    held.belongs(&direct(&one));
    held.named(&one, "thiago");
    held.knows(|directory| directory.names.len() == 1).await;

    let tool = held.job_of("colony: @thiago");
    let event = held.told(&tool, 0).await;
    assert_eq!(chat::group_of(&event), Some(direct(&one).as_str()));

    held.belongs(&direct(&two));
    held.named(&two, "thiago");
    held.knows(|directory| directory.names.len() == 2).await;
    held.refuses(&tool, "more than one").await;
}
