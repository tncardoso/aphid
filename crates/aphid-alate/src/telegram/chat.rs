//! One Telegram chat, and the gateway connection behind it.
//!
//! A chat is a client, in the plain sense of [`crate::gateway::client`]: it
//! attaches, the daemon opens a session for it, and it sees that session's
//! frames and nothing else. So two chats are two conversations without the
//! bridge keeping any map of who is talking to what — the gateway already
//! does that, and it is the same thing it does for two terminals.
//!
//! The task here is therefore only translation: frames in, messages out. It is
//! the Telegram counterpart of [`crate::tui::App::update`], and it drops far more
//! than it shows. A phone is not a terminal: thinking and tool results belong in
//! `aphid alate attach`, not in a chat. A tool call gets one short announcement
//! per turn, edited as further calls of the same turn arrive.

use std::collections::{HashMap, VecDeque};
use std::sync::PoisonError;

use base64::Engine;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender, WeakUnboundedSender};

use super::{LIMIT, Part, Shared, chunks, voice};
use crate::gateway::question::until;
use crate::gateway::wire::{Envelope, Frame, Request, Risk};
use crate::gateway::{Ask, Client, Unaccepted};

/// Attach a connection for `chat` and start serving it.
///
/// # Errors
///
/// Fails when the socket cannot be reached, which means the daemon has gone.
pub(super) async fn open(chat: i64, shared: Shared) -> std::io::Result<UnboundedSender<Ask>> {
    // Named, so `/sessions` says which chat a conversation belongs to rather
    // than showing several rows that all say the same word. Durable, so what
    // was said here before a restart is answered here after it.
    let client = Client::connect_durable(&shared.socket, &name(chat), true).await?;
    tracing::info!(chat, "telegram: chat connected");
    let (sender, requests) = mpsc::unbounded_channel();
    tokio::spawn(serve(
        Chat {
            id: chat,
            shared,
            session: None,
            waiting: VecDeque::new(),
            unaccepted: Unaccepted::default(),
            later: sender.downgrade(),
            tool: None,
            behind: VecDeque::new(),
            said: false,
            early: 0,
        },
        client,
        requests,
    ));
    Ok(sender)
}

/// What one chat holds between frames.
struct Chat {
    id: i64,
    shared: Shared,
    /// The conversation this chat is in, once the daemon has named it.
    session: Option<String>,
    /// What was said before the daemon named the conversation.
    ///
    /// Nothing can go down the socket until then. A request is stamped with
    /// whatever the connection watches **at the moment the line is read**, so a
    /// prompt sent in the same breath as the attach carries no session and is
    /// dropped by the daemon. Held here, it is asked once there is somewhere to
    /// ask it of.
    waiting: VecDeque<Ask>,
    /// What went down the socket and is not on the daemon's disk yet.
    unaccepted: Unaccepted,
    /// Where work that takes a while puts its answer. Weak, so that this chat
    /// still ends when the poll loop lets go of it.
    later: WeakUnboundedSender<Ask>,
    /// The tool-call announcement being edited, when one is open.
    tool: Option<ToolNote>,
    /// What was seen live and has to wait for a message. Empty when `tools` is
    /// off.
    ///
    /// The words of a turn come from the outbox and its tool calls come as
    /// they happen, so a call can be here before the words it follows. It
    /// waits for them, or the chat would read the two the wrong way round.
    behind: VecDeque<Behind>,
    /// Whether this turn was seen to say something.
    said: bool,
    /// Messages that came before the words were seen to stream. The two take
    /// different ways to this chat.
    early: u32,
}

/// Something in the line behind a message.
enum Behind {
    /// The agent said something in this turn, and it is not here yet.
    Reply,
    /// A turn began, and its calls get an announcement of their own.
    Turn,
    Call {
        name: String,
        arguments: String,
    },
}

/// The one announcement a turn's tool calls share.
///
/// The first call of a turn sends it; each call after that edits it in place,
/// so a turn of five calls reads as one message that ends with the fifth.
struct ToolNote {
    /// The message being edited, as Telegram numbered it.
    message_id: i64,
    /// How many calls this announcement has covered.
    total: u32,
    /// The last call's name and arguments, which are what the message shows.
    name: String,
    arguments: String,
}

/// One chat, until the daemon hangs up or the bridge stops.
async fn serve(mut chat: Chat, mut client: Client, mut requests: UnboundedReceiver<Ask>) {
    loop {
        tokio::select! {
            request = requests.recv() => match request {
                None => break,
                Some(request) => chat.hold(request),
            },
            envelope = client.recv() => match envelope {
                Ok(Some(Envelope { frame: Frame::Deliver { key, from, text, question }, .. })) => {
                    let answer = match question {
                        None => chat.deliver(key, &text, None).await,
                        Some(question) => {
                            let text = asks(
                                from.as_deref(),
                                &question.tool,
                                &question.summary,
                                question.risk,
                                Some(question.until),
                            );
                            chat.deliver(key, &text, Some(question.id)).await
                        }
                    };
                    // Straight down the socket and not behind what waits for a
                    // session: the message is for this chat, whichever
                    // conversation it is in.
                    if client.send(&answer).await.is_err() {
                        break;
                    }
                }
                Ok(Some(envelope)) => chat.apply(envelope).await,
                // The daemon closed, or the connection broke. Either way there
                // is nothing more to translate.
                Ok(None) | Err(_) => break,
            },
        }

        // Everything waiting, for as long as there is a conversation to put it
        // in. One `new` in the queue stops the rest here, which is the point:
        // it moves this connection somewhere the daemon has not named yet.
        if !chat.drain(&mut client).await {
            break;
        }
    }
}

impl Chat {
    /// Keep a request until there is a conversation to put it in.
    ///
    /// A daemon always greets, so this queue is short. The limit is there for
    /// the day one does not: a chat that is never greeted must not grow a queue
    /// for as long as the alate runs. Dropping a message tells the poll loop
    /// that it is not safe, and Telegram still has it.
    fn hold(&mut self, ask: Ask) {
        const WAITING: usize = 32;

        // The poll loop says a message again when it hears nothing.
        if let Some(held) = self
            .waiting
            .iter_mut()
            .find(|held| keyed(&held.request) && held.request == ask.request)
        {
            *held = ask;
        } else if self.waiting.len() < WAITING {
            self.waiting.push_back(ask);
        } else {
            tracing::warn!(chat = self.id, "telegram: too much waits for a session");
        }
    }

    /// Ask everything that was waiting. `false` when the daemon has gone.
    ///
    /// Every request goes out through here, so it makes no difference whether
    /// somebody typed before the greeting or after it.
    async fn drain(&mut self, client: &mut Client) -> bool {
        while self.session.is_some() {
            let Some(ask) = self.waiting.pop_front() else {
                return true;
            };
            let request = self.unaccepted.sent(ask);
            let moving = request == Request::New;
            if client.send(&request).await.is_err() {
                return false;
            }
            // The daemon is about to point this connection at another
            // conversation. What follows waits for it to be named.
            if moving {
                self.session = None;
            }
        }
        true
    }

    /// Turn one frame into what the chat should see, if anything.
    async fn apply(&mut self, envelope: Envelope) {
        // The daemon's own frames carry no session. A conversation's frames
        // carry one, and only this chat's own are its business.
        let mine = envelope.session.is_some() && envelope.session == self.session;

        match envelope.frame {
            // The greeting names the session opened for this connection, and
            // is therefore when anything held back can be asked.
            Frame::Hello { .. } => self.session = envelope.session,

            // A replay is starting, so this connection has been pointed at
            // another conversation. What was seen live belongs to the last one.
            Frame::HistoryStart { .. } => {
                self.session = None;
                self.tool = None;
                self.behind.clear();
                self.said = false;
                self.early = 0;
            }
            // The replay itself is dropped — a chat has the old messages
            // already — and its end is where the new session gets its name.
            Frame::HistoryEnd { id } => {
                self.session = Some(id);
                self.say("a new conversation").await;
            }

            Frame::Accepted { key } => self.unaccepted.accepted(&key),

            // Off this task, as an upload is: both take seconds, and what the
            // chat says meanwhile has to reach the daemon.
            Frame::Recording { key, file } => {
                let (shared, chat, later) = (self.shared.clone(), self.id, self.later.clone());
                tokio::spawn(async move {
                    let heard = voice::read(chat, &file, &shared).await;
                    if let Some(later) = later.upgrade() {
                        let _ = later.send(Request::RecordingResult { key, heard }.into());
                    }
                });
            }

            Frame::TurnStarted if mine => {
                self.said = false;
                if self.behind.is_empty() {
                    self.tool = None;
                } else {
                    self.behind.push_back(Behind::Turn);
                }
                self.typing().await;
            }
            // Only to know that a message is on its way. The words themselves
            // come with `Frame::Deliver`, whole, whether or not this chat was
            // there to see them stream.
            Frame::Text { text } if mine && self.shared.tools => {
                if !self.said && !text.trim().is_empty() {
                    self.said = true;
                    if self.early > 0 {
                        self.early -= 1;
                    } else {
                        self.behind.push_back(Behind::Reply);
                    }
                }
            }

            Frame::ToolCall {
                name, arguments, ..
            } if mine && self.shared.tools => {
                if self.behind.is_empty() {
                    self.tool_call(&name, &arguments).await;
                } else {
                    self.behind.push_back(Behind::Call { name, arguments });
                }
            }

            Frame::Attachment {
                id,
                name,
                data,
                caption,
            } if mine => {
                let (shared, chat, later) = (self.shared.clone(), self.id, self.later.clone());
                tokio::spawn(async move {
                    let result = base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .map_err(|error| format!("invalid attachment data: {error}"));
                    let result = match result {
                        Ok(data) => shared
                            .api
                            .document(chat, name, data, caption)
                            .await
                            .map(|_| ())
                            .map_err(|error| error.to_string()),
                        Err(error) => Err(error),
                    };
                    if let Some(later) = later.upgrade() {
                        let error = result.err();
                        let _ = later.send(Request::AttachmentResult { id, error }.into());
                    }
                });
            }

            // What the turn said and how the run failed are messages, and come
            // with `Frame::Deliver`.
            Frame::RunEnded { .. } if mine => {
                // All the words were seen by now, or were missed by a chat
                // that fell behind.
                self.early = 0;
            }

            // Only this session's. A notice from the daemon reaches every
            // client, and forwarding those would put every start-up problem in
            // every chat.
            Frame::Notice { text } if mine => self.say(&format!("note: {text}")).await,

            // A permission question goes to everybody, and says whose it is.
            // One that has stopped waiting comes with `Frame::Deliver`.
            Frame::Confirm {
                id,
                tool,
                summary,
                risk,
                to: Some(to),
                until: None,
            } if to == name(self.id) => {
                let text = asks(None, &tool, &summary, risk, None);
                self.ask(id, &text).await;
            }

            _ => {}
        }
    }

    /// Bring a message to the chat, in as many pieces as it takes, and say
    /// what came of it.
    ///
    /// One message for each turn, and not one for each delta. Telegram takes
    /// about one a second for a chat, and would throttle the rest within a
    /// sentence. It also reads better on a phone.
    ///
    /// With a `question`, the last piece has its buttons. Not before that:
    /// whoever presses one has then been sent all of it.
    async fn deliver(&mut self, key: String, text: &str, question: Option<u64>) -> Request {
        let known = self.parts().get(&self.id).cloned();
        let mut part = known.filter(|part| part.key == key).unwrap_or(Part {
            key: key.clone(),
            gone: 0,
        });
        let chunks = chunks(text, LIMIT);
        if part.gone >= chunks.len() {
            // Asked again before the answer to the last time was heard.
            return Request::delivered(key);
        }
        let last = chunks.len() - 1;
        for (index, chunk) in chunks.into_iter().enumerate().skip(part.gone) {
            let buttons = question.filter(|_| index == last);
            let sent = self
                .shared
                .api
                .call("sendMessage", self.piece(chunk, buttons))
                .await;
            if let Err(error) = sent {
                tracing::warn!(chat = self.id, %error, "telegram: message not sent");
                let permanent = error.permanent();
                if permanent {
                    self.caught_up(&key).await;
                }
                return Request::Delivered {
                    key,
                    permanent,
                    retry_after: error.retry_after(),
                    error: Some(error.to_string()),
                };
            }
            // After each one, and kept when the message is complete.
            part.gone += 1;
            self.parts().insert(self.id, part.clone());
        }
        self.caught_up(&key).await;
        Request::delivered(key)
    }

    fn parts(&self) -> std::sync::MutexGuard<'_, HashMap<i64, Part>> {
        self.shared
            .parts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Show the tool calls that waited for a message, up to the next one that
    /// something waits for.
    async fn caught_up(&mut self, key: &str) {
        // Only what this conversation said was seen streaming. A job, or the
        // conversation before this one, is nothing that a call waits for.
        let ours = self
            .session
            .as_ref()
            .is_some_and(|session| key.starts_with(&format!("reply:{session}:")));
        if !ours {
            return;
        }
        // The line always begins with a message, because nothing waits when
        // there is none.
        if self.behind.pop_front().is_none() {
            self.early += u32::from(self.shared.tools);
            return;
        }
        while let Some(behind) = self
            .behind
            .pop_front_if(|behind| !matches!(behind, Behind::Reply))
        {
            match behind {
                Behind::Turn => self.tool = None,
                Behind::Call { name, arguments } => self.tool_call(&name, &arguments).await,
                Behind::Reply => {}
            }
        }
    }

    /// Announce a tool call: send the first, edit the rest.
    ///
    /// One message a turn, whatever the count: the second call edits the first
    /// message to say `(x2)` and show the second call, and so on. A message
    /// full past [`LIMIT`] stops being edited and a fresh one takes over.
    async fn tool_call(&mut self, name: &str, arguments: &str) {
        let Some(note) = self.tool.take() else {
            self.open_tool(name, arguments).await;
            return;
        };

        // Another call: count it and put the new call in place of the old.
        let next = ToolNote {
            message_id: note.message_id,
            total: note.total + 1,
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        };
        let text = tool_block(&next.name, &next.arguments, next.total);
        if text.len() <= LIMIT {
            self.call(
                "editMessageText",
                json!({
                    "chat_id": self.id,
                    "message_id": next.message_id,
                    "text": text,
                }),
            )
            .await;
            self.tool = Some(next);
        } else {
            // Full: close it, and let a fresh message take over.
            self.open_tool(name, arguments).await;
        }
    }

    /// Open the turn's tool announcement with its first call.
    async fn open_tool(&mut self, name: &str, arguments: &str) {
        let text = tool_block(name, arguments, 1);
        let message_id = self.send_message(&text).await;
        if let Some(message_id) = message_id {
            self.tool = Some(ToolNote {
                message_id,
                total: 1,
                name: name.to_owned(),
                arguments: arguments.to_owned(),
            });
        }
    }

    /// One message, as plain text.
    async fn say(&self, text: &str) {
        self.send(json!({ "chat_id": self.id, "text": text })).await;
    }

    /// Send one message, and say what Telegram numbered it.
    async fn send_message(&self, text: &str) -> Option<i64> {
        let sent = self
            .shared
            .api
            .call("sendMessage", json!({ "chat_id": self.id, "text": text }))
            .await
            .ok()?;
        sent.get("message_id").and_then(Value::as_i64)
    }

    /// The `typing…` a chat shows while it waits.
    async fn typing(&self) {
        self.call(
            "sendChatAction",
            json!({ "chat_id": self.id, "action": "typing" }),
        )
        .await;
    }

    /// Put a question to the chat while the tool waits for it.
    ///
    /// Given up on when a piece does not arrive. Buttons under half a command
    /// would ask for a yes to something nobody has read, and the question comes
    /// again as a message when the tool stops waiting.
    async fn ask(&self, id: u64, text: &str) {
        let chunks = chunks(text, LIMIT);
        let last = chunks.len().saturating_sub(1);
        for (index, chunk) in chunks.into_iter().enumerate() {
            let piece = self.piece(chunk, (index == last).then_some(id));
            if let Err(error) = self.shared.api.call("sendMessage", piece).await {
                tracing::warn!(chat = self.id, %error, "telegram: question not sent");
                return;
            }
        }
    }

    /// One message, with the answers to a question as buttons when it ends one.
    fn piece(&self, text: &str, question: Option<u64>) -> Value {
        let mut body = json!({ "chat_id": self.id, "text": text });
        if let Some(id) = question {
            body["reply_markup"] = json!({
                "inline_keyboard": [[
                    { "text": "Allow", "callback_data": format!("a:{id}") },
                    { "text": "Allow always", "callback_data": format!("A:{id}") },
                    { "text": "Deny", "callback_data": format!("d:{id}") },
                ]]
            });
        }
        body
    }

    /// `sendMessage`, without a `parse_mode`.
    ///
    /// Deliberately plain: model output is full of `*`, `_` and backticks that
    /// are not balanced markdown, and Telegram refuses the whole message over
    /// one of them. A reply that arrives unstyled beats a reply that does not
    /// arrive.
    async fn send(&self, body: Value) {
        self.call("sendMessage", body).await;
    }

    /// Make a call, and say nothing when it fails.
    ///
    /// There is nowhere to report to: the chat is what could not be reached.
    /// The poll loop notices the same outage on its own request and reports it
    /// once, which is the right number of times.
    async fn call(&self, method: &'static str, body: Value) {
        let _ = self.shared.api.call(method, body).await;
    }
}

/// What the client of a chat calls itself.
fn name(chat: i64) -> String {
    format!("telegram: {chat}")
}

/// A question, as the chat reads it.
fn asks(
    from: Option<&str>,
    tool: &str,
    summary: &str,
    risk: Risk,
    waits: Option<DateTime<Utc>>,
) -> String {
    let from = from.map_or_else(String::new, |from| format!("{from}\n"));
    let waits = waits.map_or_else(String::new, |at| {
        format!(
            "\n\nIt did not run, and runs only if you allow it. You can answer until {}.",
            until(at)
        )
    });
    format!(
        "{from}{tool} wants to run ({}):\n{summary}{waits}",
        word(risk)
    )
}

/// Whether saying a request again is the same request.
fn keyed(request: &Request) -> bool {
    matches!(
        request,
        Request::Prompt { key: Some(_), .. } | Request::Recording { .. }
    )
}

/// A word for how much damage a tool could do.
fn word(risk: Risk) -> &'static str {
    match risk {
        Risk::Read => "reads",
        Risk::Mutate => "changes things",
        Risk::Destructive => "destructive",
    }
}

/// The two lines a tool call gets when `tools` is on.
///
/// The count is only there from the second call on: the first reads as a plain
/// announcement, and each edit makes it say how many calls the turn has made
/// so far and show the latest one. The arguments are flattened onto one line
/// but never cut short — reading them is what `aphid alate attach` is for, but
/// the chat still gets to see them whole.
fn tool_block(name: &str, arguments: &str, total: u32) -> String {
    let count = if total > 1 {
        format!(" (x{total})")
    } else {
        String::new()
    };
    let flat = flatten(arguments);
    let second = if flat.is_empty() {
        name.to_owned()
    } else {
        format!("{name} {flat}")
    };
    format!("🛠️ Tool Call: {name}{count}\n{second}")
}

/// One line, whitespace run together, nothing cut.
fn flatten(text: &str) -> String {
    let mut flat = String::with_capacity(text.len());
    let mut spaced = false;
    for character in text.chars() {
        if character.is_whitespace() {
            spaced = true;
            continue;
        }
        if spaced && !flat.is_empty() {
            flat.push(' ');
        }
        spaced = false;
        flat.push(character);
    }
    flat
}
