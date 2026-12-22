//! The daemon's side of the socket.
//!
//! One listener, any number of connections, and any number of conversations
//! behind them. A connection watches one session at a time and is shown that
//! session's frames plus the daemon's own; [`Request::Watch`] moves it, and the
//! daemon replays whatever it moved to. A connection is therefore not a
//! session, and a session is not a connection: a job's conversation runs with
//! nobody watching, and a terminal can look at one that finished last week.
//!
//! There is no backlog kept in memory. History is the transcript, and the
//! daemon replays it on request — which is the same answer for a session that
//! is running and one that ended yesterday, and cannot go stale.
//!
//! Everything published is also appended to `alate.log`, so the hours when
//! nobody was attached are still readable afterwards.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use aphid_code::plugins::permissions::{Confirmer, Decision, Risk};
use aphid_code::tui::runtime::Answers;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};

use super::origin::{self, Origin};
use super::question::{Desk, GatewayConfirmer, Patience};
use super::wire::{Envelope, Frame, Question, Request};
use crate::store::COLONY;

/// How many envelopes the fan-out holds for a connection that is behind.
const CHANNEL: usize = 1024;

/// How long a client has to say what became of a file.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(300);

/// The longest a socket path may be.
///
/// A Unix socket path goes into a fixed-size field — 108 bytes on Linux, 104 on
/// macOS — and this is under both with room for the file name. It is checked
/// here because the error the kernel gives back names neither the limit nor the
/// path, and a long `$APHID_HOME` is otherwise reported as a mystery.
const MAX_SOCKET_PATH: usize = 90;

/// What the daemon hears from the socket.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A terminal arrived. The daemon opens a session for it and greets it.
    Opened { connection: u64 },
    /// A terminal left. Whatever it owned goes with it.
    Closed { connection: u64 },
    /// A terminal asked for something, while watching `session`.
    Asked {
        connection: u64,
        session: Option<String>,
        request: Request,
    },
    /// A plugin called `prompt`. It has no connection and watches nothing, so
    /// the daemon decides where the words go.
    Said { plugin: String, text: String },
    /// There is a message in the outbox, or an answer in the inbox, that was
    /// not there before.
    Posted,
    /// A follow-up was made, or removed.
    Scheduled,
}

/// The listening gateway.
pub struct Server {
    socket: PathBuf,
    shared: Arc<Shared>,
    events: mpsc::UnboundedSender<Event>,
}

/// Sends one file to the gateway connection that owns a session.
#[derive(Clone)]
pub struct AttachmentSender {
    shared: Arc<Shared>,
    connection: u64,
}

/// One attached client.
struct Connection {
    /// Whether it said that it is a client. A probe never does.
    announced: AtomicBool,
    /// What it is watching. Frames for anything else are not sent to it.
    current: Mutex<Option<String>>,
    /// What it said it was when it attached. `None` for a terminal.
    channel: Mutex<Option<String>>,
    attachments: Mutex<bool>,
    /// Whether it comes back for what it asked. See [`Request::Attach`].
    durable: Mutex<bool>,
    /// Envelopes meant for this one alone: its greeting, a session list, a
    /// replay it asked for.
    direct: mpsc::UnboundedSender<Direct>,
}

/// An envelope for one connection.
struct Direct {
    envelope: Envelope,
    /// A message the client does not know to answer for. Once it is written to
    /// the socket, that is taken for the answer.
    written: Option<String>,
}

impl From<Envelope> for Direct {
    fn from(envelope: Envelope) -> Self {
        Self {
            envelope,
            written: None,
        }
    }
}

/// What the accept loop, the confirmer and the daemon all reach.
pub(super) struct Shared {
    connections: Mutex<HashMap<u64, Arc<Connection>>>,
    next_connection: AtomicU64,
    /// The questions, from when there is a store to keep them in.
    desk: OnceLock<Desk>,
    /// Files waiting on an answer. These are asked live only: what is asked is
    /// about a file as it is now, and about the client that is there now.
    attachment_confirms: Answers<Decision>,
    attachment_confirm_connections: Mutex<HashMap<u64, (u64, u64)>>,
    attachment_answers: Answers<Result<(), String>>,
    attachment_answer_connections: Mutex<HashMap<u64, u64>>,
    log: Mutex<Option<File>>,
    envelopes: broadcast::Sender<Envelope>,
    /// The conversations that are open, by id and by the name each carries.
    ///
    /// The daemon owns the sessions and keeps this in step; the gateway holds
    /// it because the gateway is what has to turn an address into a session to
    /// publish into. See [`Server::directory`].
    directory: origin::Shared,
}

impl Server {
    /// Bind the socket and start accepting.
    ///
    /// The returned receiver carries what the terminals do; the daemon drains
    /// it. A socket file left by a daemon that was killed is removed first — it
    /// cannot be connected to, so nothing is lost with it.
    ///
    /// # Errors
    ///
    /// Fails when the path is too long to be a socket, or when the socket
    /// cannot be bound — usually because another daemon already serves this
    /// instance, which arrives as [`ErrorKind::AddrInUse`].
    ///
    /// [`ErrorKind::AddrInUse`]: std::io::ErrorKind::AddrInUse
    pub fn bind(
        socket: &Path,
        log: Option<&Path>,
    ) -> std::io::Result<(Self, mpsc::UnboundedReceiver<Event>)> {
        let length = socket.as_os_str().len();
        if length > MAX_SOCKET_PATH {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "{} is {length} characters, and a socket path cannot be longer than \
                     {MAX_SOCKET_PATH} — point `gateway.socket` at a shorter path",
                    socket.display()
                ),
            ));
        }

        if stale(socket) {
            let _ = std::fs::remove_file(socket);
        }

        let listener = UnixListener::bind(socket)?;
        restrict(socket)?;

        let (envelopes, _) = broadcast::channel(CHANNEL);
        let (events, incoming) = mpsc::unbounded_channel();

        let shared = Arc::new(Shared {
            connections: Mutex::new(HashMap::new()),
            next_connection: AtomicU64::new(1),
            desk: OnceLock::new(),
            attachment_confirms: Answers::default(),
            attachment_confirm_connections: Mutex::new(HashMap::new()),
            attachment_answers: Answers::default(),
            attachment_answer_connections: Mutex::new(HashMap::new()),
            log: Mutex::new(log.and_then(open_log)),
            envelopes,
            directory: origin::Shared::default(),
        });

        tokio::spawn(accept(listener, shared.clone(), events.clone()));

        tracing::info!(socket = %socket.display(), "gateway socket bound");

        Ok((
            Self {
                socket: socket.to_path_buf(),
                shared,
                events,
            },
            incoming,
        ))
    }

    /// The directory of open conversations, for the daemon to keep in step.
    ///
    /// It calls `opened` and `closed` at the two points that already announce a
    /// session starting and ending, so what this holds is what the clients were
    /// told.
    #[must_use]
    pub fn directory(&self) -> origin::Shared {
        Arc::clone(&self.shared.directory)
    }

    /// A handle for the plugin and the sink, which publish from hooks.
    #[must_use]
    pub fn publisher(&self) -> Publisher {
        Publisher {
            shared: self.shared.clone(),
            session: Mutex::new(None),
        }
    }

    /// Where the plugins' `notify` and `prompt` go.
    #[must_use]
    pub fn sink(&self) -> super::GatewaySink {
        super::GatewaySink::new(self.publisher(), self.events.clone())
    }

    /// The confirmer that asks whoever is attached, and keeps in `store` what
    /// nobody has answered.
    ///
    /// Until this is called every question is refused.
    #[must_use]
    pub fn confirmer(
        &self,
        store: Arc<crate::store::Store>,
        patience: Patience,
    ) -> Arc<dyn Confirmer> {
        // The first one stays. There is one store for a daemon.
        let _ = self
            .shared
            .desk
            .set(Desk::new(store, patience, self.events.clone()));
        Arc::new(GatewayConfirmer {
            shared: self.shared.clone(),
        })
    }

    /// Show a client that was just greeted the questions it can answer.
    ///
    /// # Errors
    ///
    /// Fails when the store cannot be read.
    pub fn show(&self, connection: u64) -> Result<(), crate::store::Error> {
        self.shared.show(connection, self.durable(connection))
    }

    /// Take back the questions that are no longer open.
    ///
    /// # Errors
    ///
    /// Fails when the store cannot be read.
    pub fn tidy(&self) -> Result<(), crate::store::Error> {
        self.shared.tidy()
    }

    /// Send one envelope to every connection watching it, and to the log.
    pub fn send(&self, envelope: Envelope) {
        self.shared.publish(envelope);
    }

    /// Send one envelope to one connection.
    ///
    /// For everything whose audience is a single terminal: its greeting, a
    /// session list it asked for, a replay it asked for.
    pub fn reply(&self, connection: u64, envelope: Envelope) {
        let held = self.shared.connections.lock().ok().and_then(|connections| {
            connections
                .get(&connection)
                .map(|connection| connection.direct.clone())
        });
        if let Some(direct) = held {
            let _ = direct.send(envelope.into());
        }
    }

    /// Hand a message to the client that calls itself `channel`. Returns its
    /// connection, or `None` when no such client is attached.
    ///
    /// The newest one, when there are more: a bridge that dialled again can
    /// still have its old connection beside the new one.
    ///
    /// What another conversation says is also shown to everybody who watches
    /// that client's session, and goes to `alate.log`. A reply is not, because
    /// they saw it as it was said.
    pub fn hand(&self, channel: &str, key: &str, from: Option<&str>, text: &str) -> Option<u64> {
        self.pass(channel, key, from, text, None)
    }

    /// [`hand`](Self::hand) over a message that asks something.
    ///
    /// Nobody else is shown it. A terminal has the question itself, and a chat
    /// that is no bridge was shown it as one when it attached.
    pub fn hand_question(
        &self,
        channel: &str,
        key: &str,
        from: Option<&str>,
        text: &str,
        question: Question,
    ) -> Option<u64> {
        self.pass(channel, key, from, text, Some(question))
    }

    fn pass(
        &self,
        channel: &str,
        key: &str,
        from: Option<&str>,
        text: &str,
        question: Option<Question>,
    ) -> Option<u64> {
        let asks = question.is_some();
        let connections = self.shared.connections.lock().ok()?;
        let (id, client, session) = connections
            .iter()
            .filter(|(_, held)| {
                held.channel
                    .lock()
                    .is_ok_and(|named| named.as_deref() == Some(channel))
            })
            // One without a session was not greeted yet.
            .filter_map(|(id, held)| Some((*id, held, watching(held)?)))
            .max_by_key(|(id, ..)| *id)?;

        let shown = Envelope::from(
            &session,
            Frame::Message {
                from: from.unwrap_or(channel).to_owned(),
                text: text.to_owned(),
            },
        );
        let durable = client.durable.lock().is_ok_and(|durable| *durable);
        let direct = if durable {
            Direct::from(Envelope::from(
                &session,
                Frame::Deliver {
                    key: key.to_owned(),
                    from: from.map(ToOwned::to_owned),
                    text: text.to_owned(),
                    question,
                },
            ))
        } else {
            Direct {
                envelope: shown.clone(),
                written: Some(key.to_owned()),
            }
        };
        client.direct.send(direct).ok()?;

        if from.is_some() && !asks {
            self.shared.record(&shown);
            for (_, other) in connections.iter().filter(|(other, _)| **other != id) {
                if watching(other).as_deref() == Some(session.as_str()) {
                    let _ = other.direct.send(shown.clone().into());
                }
            }
        }
        Some(id)
    }

    /// Where the sessions of this alate put what somebody must get.
    #[must_use]
    pub fn outbox(&self, store: Arc<crate::store::Store>) -> super::Outbox {
        super::Outbox::new(store, self.events.clone())
    }

    /// Where the sessions of this alate put what they want to come back to.
    #[must_use]
    pub fn inbox(&self, store: Arc<crate::store::Store>) -> super::Inbox {
        super::Inbox::new(store, self.events.clone())
    }

    /// Point a connection at a session. From here on it sees that one's frames.
    pub fn watch(&self, connection: u64, session: &str) {
        if let Ok(connections) = self.shared.connections.lock()
            && let Some(held) = connections.get(&connection)
            && let Ok(mut current) = held.current.lock()
        {
            *current = Some(session.to_owned());
        }
    }

    /// Whether any client is attached.
    #[must_use]
    pub fn attached(&self) -> bool {
        self.shared
            .connections
            .lock()
            .is_ok_and(|connections| !connections.is_empty())
    }

    /// What a connection said it was when it attached.
    ///
    /// `None` for a terminal, which says nothing. The daemon reads it to name
    /// the session it opens, so that a listing says where a conversation is
    /// being had and not only that somebody is having it.
    #[must_use]
    pub fn channel(&self, connection: u64) -> Option<String> {
        self.shared.channel(connection)
    }

    /// Whether a connection comes back under its name for what it asked.
    ///
    /// Never without a name: there would be nothing to find it again by.
    #[must_use]
    pub fn durable(&self, connection: u64) -> bool {
        self.channel(connection).is_some()
            && self
                .shared
                .connections
                .lock()
                .ok()
                .and_then(|connections| {
                    let held = connections.get(&connection)?;
                    held.durable.lock().ok().map(|durable| *durable)
                })
                .unwrap_or(false)
    }

    /// A sender for an attachment-capable connection.
    #[must_use]
    pub fn attachment_sender(&self, connection: u64) -> Option<AttachmentSender> {
        let connections = self.shared.connections.lock().ok()?;
        let held = connections.get(&connection)?;
        if !held
            .attachments
            .lock()
            .ok()
            .map(|value| *value)
            .unwrap_or(false)
        {
            return None;
        }
        Some(AttachmentSender {
            shared: self.shared.clone(),
            connection,
        })
    }
}

impl AttachmentSender {
    /// Ask only this gateway connection for permission.
    ///
    /// Refused when nobody answers. The file can be another one by the time
    /// somebody would.
    pub fn confirm(&self, tool: &str, summary: &str, risk: Risk) -> Decision {
        // From the same row of ids as every other question, so that a button
        // that is pressed late cannot be taken for one of those.
        let Some((desk, id)) = self.shared.desk().and_then(|desk| {
            let id = desk.store.mint(chrono::Utc::now()).ok()?;
            Some((desk, id.get()))
        }) else {
            return Decision::Deny;
        };
        let (raw_id, answer) = self.shared.attachment_confirms.open();
        if let Ok(mut waiting) = self.shared.attachment_confirm_connections.lock() {
            waiting.insert(id, (self.connection, raw_id));
        }
        let direct = self.shared.connections.lock().ok().and_then(|connections| {
            connections
                .get(&self.connection)
                .map(|connection| connection.direct.clone())
        });
        let Some(direct) = direct else {
            self.shared.attachment_confirms.abandon(raw_id);
            if let Ok(mut waiting) = self.shared.attachment_confirm_connections.lock() {
                waiting.remove(&id);
            }
            return Decision::Deny;
        };
        if direct
            .send(
                Envelope::daemon(Frame::Confirm {
                    id,
                    tool: tool.to_owned(),
                    summary: summary.to_owned(),
                    risk: risk.into(),
                    to: self.shared.channel(self.connection),
                    until: None,
                })
                .into(),
            )
            .is_err()
        {
            self.shared.attachment_confirms.abandon(raw_id);
            if let Ok(mut waiting) = self.shared.attachment_confirm_connections.lock() {
                waiting.remove(&id);
            }
            return Decision::Deny;
        }
        let decision = answer
            .recv_timeout(desk.patience.live)
            .unwrap_or(Decision::Deny);
        if let Ok(mut waiting) = self.shared.attachment_confirm_connections.lock() {
            waiting.remove(&id);
        }
        decision
    }

    /// Deliver a file and wait for the gateway's acknowledgement.
    pub fn send(
        &self,
        session: &str,
        name: String,
        data: String,
        caption: Option<String>,
    ) -> Result<(), String> {
        let (id, answer) = self.shared.attachment_answers.open();
        if let Ok(mut waiting) = self.shared.attachment_answer_connections.lock() {
            waiting.insert(id, self.connection);
        }
        let direct = self.shared.connections.lock().ok().and_then(|connections| {
            connections
                .get(&self.connection)
                .map(|connection| connection.direct.clone())
        });
        let Some(direct) = direct else {
            self.shared.attachment_answers.abandon(id);
            if let Ok(mut waiting) = self.shared.attachment_answer_connections.lock() {
                waiting.remove(&id);
            }
            return Err("the gateway disconnected before the attachment could be sent".to_owned());
        };
        if direct
            .send(
                Envelope::from(
                    session,
                    Frame::Attachment {
                        id,
                        name,
                        data,
                        caption,
                    },
                )
                .into(),
            )
            .is_err()
        {
            self.shared.attachment_answers.abandon(id);
            if let Ok(mut waiting) = self.shared.attachment_answer_connections.lock() {
                waiting.remove(&id);
            }
            return Err("the gateway disconnected before the attachment could be sent".to_owned());
        }
        let result = answer
            .recv_timeout(ANSWER_TIMEOUT)
            .unwrap_or_else(|_| Err("the gateway did not confirm the attachment".to_owned()));
        if let Ok(mut waiting) = self.shared.attachment_answer_connections.lock() {
            waiting.remove(&id);
        }
        result
    }
}

impl Confirmer for AttachmentSender {
    fn confirm(&self, tool: &str, summary: &str, risk: Risk) -> Decision {
        self.confirm(tool, summary, risk)
    }
}

impl Drop for Server {
    /// Take the socket file with us.
    ///
    /// A socket left behind is one that `attach` tries, fails on, and reports
    /// as though a daemon were misbehaving rather than absent.
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

impl Shared {
    pub(super) fn desk(&self) -> Option<&Desk> {
        self.desk.get()
    }

    /// Whether anybody is there who could answer a question for `to`: that
    /// client, or a terminal, which is shown them all. Another chat is not, and
    /// a colony never is.
    pub(super) fn attended(&self, to: Option<&str>) -> bool {
        self.connections.lock().is_ok_and(|connections| {
            connections.values().any(|held| {
                let channel = held.channel.lock().ok().and_then(|channel| channel.clone());
                let durable = held.durable.lock().is_ok_and(|durable| *durable);
                held.announced.load(Ordering::Relaxed)
                    && !in_colony(held)
                    && (!durable || (to.is_some() && channel.as_deref() == to))
            })
        })
    }

    /// What a connection said it was when it attached.
    fn channel(&self, connection: u64) -> Option<String> {
        let connections = self.connections.lock().ok()?;
        let held = connections.get(&connection)?;
        let channel = held.channel.lock().ok()?;
        channel.clone()
    }

    /// Whether a connection speaks for a colony.
    pub(super) fn colony(&self, connection: u64) -> bool {
        self.connections.lock().is_ok_and(|connections| {
            connections
                .get(&connection)
                .is_some_and(|held| in_colony(held))
        })
    }

    /// Say something to one connection, as part of what it watches.
    pub(super) fn tell(&self, connection: u64, frame: Frame) {
        if let Ok(connections) = self.connections.lock()
            && let Some(held) = connections.get(&connection)
        {
            let session = watching(held);
            let _ = held.direct.send(Envelope { session, frame }.into());
        }
    }

    /// How many connections are watching a session.
    ///
    /// Publishing into a conversation nobody is looking at reaches the log and
    /// nothing else, so a delivery counts its audience before calling itself
    /// one.
    fn watchers(&self, session: &str) -> usize {
        self.connections
            .lock()
            .map(|connections| {
                connections
                    .values()
                    .filter(|connection| {
                        connection
                            .current
                            .lock()
                            .ok()
                            .is_some_and(|current| current.as_deref() == Some(session))
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    pub(super) fn publish(&self, envelope: Envelope) {
        self.record(&envelope);
        let _ = self.envelopes.send(envelope);
    }

    /// Append an envelope to `alate.log`.
    fn record(&self, envelope: &Envelope) {
        if let Ok(mut log) = self.log.lock()
            && let Some(file) = log.as_mut()
            && let Ok(line) = serde_json::to_string(envelope)
        {
            // A log that cannot be written is not worth ending a session over:
            // the terminal it would be reported to may not be attached. It
            // still goes to `tracing`, which is read by whoever runs the
            // daemon rather than whoever is attached to it.
            if let Err(error) = writeln!(file, "{line}") {
                tracing::error!(%error, "could not write to alate.log");
            }
        }
    }
}

/// Publishes frames from a synchronous hook, on behalf of one session.
///
/// The hooks that produce frames — a delta, a tool call — know nothing about
/// sessions, so each session's plugins get a publisher that already knows which
/// one they belong to.
pub struct Publisher {
    shared: Arc<Shared>,
    session: Mutex<Option<String>>,
}

impl Publisher {
    /// A publisher for one session's frames.
    #[must_use]
    pub fn for_session(&self, session: impl Into<String>) -> Self {
        Self {
            shared: self.shared.clone(),
            session: Mutex::new(Some(session.into())),
        }
    }

    /// Send a frame, tagged with whichever session this publisher speaks for.
    pub fn send(&self, frame: Frame) {
        let session = match self.session.lock() {
            Ok(session) => session.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        self.shared.publish(Envelope { session, frame });
    }

    /// Deliver a message into the conversation an origin names.
    ///
    /// Returns how many connections received it.
    ///
    /// The address is resolved **now** and not when the sender was built. That
    /// is the difference from [`AttachmentSender`], which binds a connection at
    /// mount time: between a job being scheduled and the job running, the
    /// conversation it answers to may have come back with a new session id, and
    /// only a fresh look finds it.
    ///
    /// This publishes rather than writing to one connection, so the message
    /// reaches everybody watching that conversation — a terminal and a window
    /// on the same session both see it — and goes through `alate.log` like
    /// everything else.
    ///
    /// # Errors
    ///
    /// Fails when the origin names no open conversation, and when it names one
    /// nobody is watching. A message published where nobody is looking is not a
    /// delivery, and reporting it as one is the very thing this exists to fix.
    pub fn deliver(&self, origin: &Origin, from: &str, text: &str) -> Result<usize, String> {
        let session = origin::read(&self.shared.directory)
            .resolve(origin)
            .ok_or_else(|| {
                format!(
                    "{} is not open, so there is nowhere to say this",
                    origin.label
                )
            })?;

        let watchers = self.shared.watchers(&session);
        if watchers == 0 {
            return Err(format!(
                "nobody is watching {}, so there is nobody to say this to",
                origin.label
            ));
        }

        self.shared.publish(Envelope {
            session: Some(session),
            frame: Frame::Message {
                from: from.to_owned(),
                text: text.to_owned(),
            },
        });
        Ok(watchers)
    }

    /// Get a file sender for one attachment-capable gateway connection.
    #[must_use]
    pub fn attachment_sender(&self, connection: u64) -> Option<AttachmentSender> {
        let connections = self.shared.connections.lock().ok()?;
        let held = connections.get(&connection)?;
        if !held
            .attachments
            .lock()
            .ok()
            .map(|value| *value)
            .unwrap_or(false)
        {
            return None;
        }
        Some(AttachmentSender {
            shared: self.shared.clone(),
            connection,
        })
    }
}

impl Clone for Publisher {
    fn clone(&self) -> Self {
        let session = match self.session.lock() {
            Ok(session) => session.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        Self {
            shared: self.shared.clone(),
            session: Mutex::new(session),
        }
    }
}

/// Take every terminal that arrives.
async fn accept(listener: UnixListener, shared: Arc<Shared>, events: mpsc::UnboundedSender<Event>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            // The listener is gone, which is the daemon shutting down.
            return;
        };
        let id = shared.next_connection.fetch_add(1, Ordering::Relaxed);
        tokio::spawn(serve(stream, id, shared.clone(), events.clone()));
    }
}

/// One terminal, until it hangs up.
async fn serve(
    stream: UnixStream,
    id: u64,
    shared: Arc<Shared>,
    events: mpsc::UnboundedSender<Event>,
) {
    // Subscribe before announcing, so a frame published while the daemon opens
    // this connection's session is received rather than lost in the gap.
    let mut envelopes = shared.envelopes.subscribe();
    let (direct, mut mine) = mpsc::unbounded_channel();

    let connection = Arc::new(Connection {
        announced: AtomicBool::new(false),
        current: Mutex::new(None),
        channel: Mutex::new(None),
        attachments: Mutex::new(false),
        durable: Mutex::new(false),
        direct,
    });
    if let Ok(mut connections) = shared.connections.lock() {
        connections.insert(id, connection.clone());
    }

    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    let mut announced = false;
    loop {
        tokio::select! {
            // In this order, because a greeting names the session, and the run
            // that goes on in it can begin in the same moment. A client that
            // heard of the run first would take it for somebody else's.
            biased;
            // Meant for this terminal alone, so no filtering.
            envelope = mine.recv() => match envelope {
                Some(Direct { envelope, written }) => {
                    if write(&mut writer, &envelope).await.is_err() {
                        break;
                    }
                    if let Some(key) = written {
                        let _ = events.send(Event::Asked {
                            connection: id,
                            session: watching(&connection),
                            request: Request::delivered(key),
                        });
                    }
                }
                None => break,
            },
            envelope = envelopes.recv() => match envelope {
                Ok(envelope) => {
                    let current = watching(&connection);
                    let asks = matches!(
                        envelope.frame,
                        Frame::Confirm { .. } | Frame::Settled { .. }
                    );
                    if envelope.is_for(current.as_deref())
                        && !(asks && in_colony(&connection))
                        && write(&mut writer, &envelope).await.is_err()
                    {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    let notice = Envelope::daemon(Frame::Notice {
                        text: format!("this terminal fell behind and missed {missed} frames"),
                    });
                    if write(&mut writer, &notice).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    let Ok(request) = serde_json::from_str::<Request>(&line) else {
                        continue;
                    };
                    // An answer belongs to the tool that is waiting on it, not
                    // to the daemon loop, so it never reaches the queue.
                    // A probe connects and hangs up without saying this, which
                    // is how `is_listening` checks that an alate is awake
                    // without leaving a conversation behind it.
                    if let Request::Attach { channel, attachments, durable } = request {
                        announced = true;
                        // Before the event, so the daemon can read it back the
                        // moment it hears that somebody arrived.
                        if let Ok(mut said) = connection.channel.lock() {
                            *said = stated(channel);
                        }
                        if let Ok(mut supported) = connection.attachments.lock() {
                            *supported = attachments;
                        }
                        if let Ok(mut held) = connection.durable.lock() {
                            *held = durable;
                        }
                        connection.announced.store(true, Ordering::Relaxed);
                        if events.send(Event::Opened { connection: id }).is_err() {
                            break;
                        }
                        continue;
                    }
                    if let Request::Answer { id: call, decision } = request {
                        // An agent must not be able to grant itself permission
                        // by asking in a group it is a member of.
                        if in_colony(&connection) {
                            tracing::warn!(connection = id, "an answer from a colony is not heard");
                            continue;
                        }
                        let belongs = shared
                            .attachment_confirm_connections
                            .lock()
                            .ok()
                            .and_then(|waiting| waiting.get(&call).copied());
                        if let Some((owner, raw)) = belongs
                            && owner == id
                        {
                            shared.attachment_confirms.answer(raw, decision.into());
                        } else {
                            shared.answer(id, call, decision);
                        }
                        continue;
                    }
                    if let Request::AttachmentResult {
                        id: attachment,
                        error,
                    } = request {
                        if shared
                            .attachment_answer_connections
                            .lock()
                            .ok()
                            .and_then(|waiting| waiting.get(&attachment).copied())
                            == Some(id)
                        {
                            shared
                                .attachment_answers
                                .answer(attachment, error.map_or(Ok(()), Err));
                        }
                        continue;
                    }
                    let asked = Event::Asked {
                        connection: id,
                        session: watching(&connection),
                        request,
                    };
                    if events.send(asked).is_err() {
                        break;
                    }
                }
                // End of stream, or a terminal that sent something unreadable.
                Ok(None) | Err(_) => break,
            },
        }
    }

    if announced {
        let _ = events.send(Event::Closed { connection: id });
    }
    finish(&shared, id);
}

fn watching(connection: &Connection) -> Option<String> {
    match connection.current.lock() {
        Ok(current) => current.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn in_colony(connection: &Connection) -> bool {
    connection.channel.lock().is_ok_and(|channel| {
        channel
            .as_ref()
            .is_some_and(|channel| channel.starts_with(COLONY))
    })
}

/// Forget a terminal that has gone.
fn finish(shared: &Arc<Shared>, id: u64) {
    if let Ok(mut connections) = shared.connections.lock() {
        connections.remove(&id);
    }
    abandon_confirms(
        &shared.attachment_confirm_connections,
        &shared.attachment_confirms,
        id,
    );
    abandon_for(
        &shared.attachment_answer_connections,
        &shared.attachment_answers,
        id,
    );
}

fn abandon_confirms(
    waiting: &Mutex<HashMap<u64, (u64, u64)>>,
    answers: &Answers<Decision>,
    connection: u64,
) {
    let ids = waiting
        .lock()
        .map(|mut waiting| {
            let ids: Vec<(u64, u64)> = waiting
                .iter()
                .filter_map(|(id, (owner, raw))| (*owner == connection).then_some((*id, *raw)))
                .collect();
            for (id, _) in &ids {
                waiting.remove(id);
            }
            ids
        })
        .unwrap_or_default();
    for (_, raw) in ids {
        answers.abandon(raw);
    }
}

fn abandon_for<A>(waiting: &Mutex<HashMap<u64, u64>>, answers: &Answers<A>, connection: u64) {
    let ids = waiting
        .lock()
        .map(|mut waiting| {
            let ids: Vec<u64> = waiting
                .iter()
                .filter_map(|(id, owner)| (*owner == connection).then_some(*id))
                .collect();
            for id in &ids {
                waiting.remove(id);
            }
            ids
        })
        .unwrap_or_default();
    for id in ids {
        answers.abandon(id);
    }
}

async fn write(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    envelope: &Envelope,
) -> std::io::Result<()> {
    let mut line = serde_json::to_string(envelope)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await
}

/// Whether a socket file is one nobody is listening on.
fn stale(socket: &Path) -> bool {
    if !socket.exists() {
        return false;
    }
    std::os::unix::net::UnixStream::connect(socket).is_err()
}

/// What a client says it is, made fit to print.
///
/// Not a trust boundary: anything that can open the socket can already make the
/// agent run commands, so there is nothing here to defend. It is a rendering
/// one. This string goes into a session list, and a newline would break it.
fn stated(channel: Option<String>) -> Option<String> {
    /// Long enough for `colony: #` and the longest id a group can have. The
    /// name is also an address: what is cut off is a message in another group.
    const LONGEST: usize = 200;

    let said = channel?;
    let clean: String = said
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .take(LONGEST)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

/// Keep the socket to the user who made it.
///
/// Anything that can connect can make this agent run commands, so the file
/// permissions are the whole of the access control and have to be right.
fn restrict(socket: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
}

fn open_log(path: &Path) -> Option<File> {
    OpenOptions::new().create(true).append(true).open(path).ok()
}
