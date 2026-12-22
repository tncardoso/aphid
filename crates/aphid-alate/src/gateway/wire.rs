//! What crosses the socket.
//!
//! One JSON object for each line, in both directions. A line is a frame, which
//! makes the protocol readable with `nc` and makes `alate.log` — the same
//! frames, appended — readable with `jq`.
//!
//! The daemon's frames are the owned parts of [`UiEvent`], plus the two things
//! a resident agent has and a terminal session does not: a heartbeat, and a
//! status a client that attached late needs before it can draw anything.
//!
//! [`UiEvent`]: aphid_code::tui::UiEvent

use aphid_code::plugins::permissions::{Decision, Risk as PermissionRisk};
use aphid_core::{Json, StopReason, Usage};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// What a client asks of the daemon.
///
/// A request needs no session on it: a connection has a session it is watching,
/// and everything it asks for is about that one. `Watch` is what changes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Request {
    /// I am a client, not a probe. Sent by [`Client::connect`] before anything
    /// else; the daemon opens a session and greets it on this.
    ///
    /// Connecting is not enough, because `is_listening` connects too, and a
    /// check that an alate is awake must not leave a conversation behind it.
    ///
    /// `channel` is what the client says it is — `telegram: 42`, and a terminal
    /// says nothing. It becomes the name of the session in a listing, so that a
    /// list of conversations says where each one is being had. It is absent on
    /// the wire when there is none, which keeps `{"kind":"attach"}` the whole
    /// handshake for anything written by hand.
    ///
    /// [`Client::connect`]: super::Client::connect
    Attach {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
        /// This client can receive files the agent sends. Absent stays false so
        /// clients written before attachments remain compatible.
        #[serde(default, skip_serializing_if = "is_false")]
        attachments: bool,
        /// This client comes back under the same `channel` after a restart, so
        /// what it asked for must not end with its connection. A session with
        /// work left in it is kept, and given to the next durable client of
        /// that name. It means nothing without a `channel`.
        ///
        /// It is also a promise to answer each [`Frame::Deliver`]. What the
        /// agent says to such a client is kept until the client has it.
        #[serde(default, skip_serializing_if = "is_false")]
        durable: bool,
    },
    /// Say this to the agent, as though it had been typed.
    Prompt {
        text: String,
        /// What makes this prompt itself and no other. The daemon answers with
        /// [`Frame::Accepted`] once the prompt is on the disk, and a second
        /// prompt with the same key does nothing but get the same answer. So a
        /// client that saw no answer can say it again.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        /// More like this is on its way. The daemon waits a moment before it
        /// starts, so that what comes next joins the same run.
        #[serde(default, skip_serializing_if = "is_false")]
        gather: bool,
    },
    /// Somebody sent a recording, which this client can turn into words when
    /// the daemon asks it to with [`Frame::Recording`]. `file` is whatever the
    /// client needs to find the recording again. Answered with
    /// [`Frame::Accepted`].
    Recording { key: String, file: String },
    /// The answer to a [`Frame::Recording`].
    RecordingResult {
        key: String,
        #[serde(flatten)]
        heard: Heard,
    },
    /// Stop the run in flight.
    Cancel,
    /// The answer to a [`Frame::Confirm`], or to a [`Frame::Deliver`] that holds
    /// a question. The first answer for an id wins. Whoever gives a later one is
    /// told so in a [`Frame::Notice`]. One from a colony is not heard.
    Answer { id: u64, decision: Answer },
    /// The result of one [`Frame::Attachment`] the daemon sent to this client.
    AttachmentResult {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// What became of a [`Frame::Deliver`].
    ///
    /// Without an `error`, whoever this client speaks to has the message. With
    /// one, the daemon tries again later, unless `permanent` says that there is
    /// no use in it.
    Delivered {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        permanent: bool,
        /// How many seconds to wait at least, when the service said so.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after: Option<u64>,
    },
    /// Watch this session instead. It is replayed from the beginning, whether
    /// it is running or long finished on disk, and then followed live.
    ///
    /// `<session>:<message>` watches one branch of a stored session: the
    /// newest one under that message.
    Watch { id: String },
    /// What sessions are there. Answered to this connection alone.
    Sessions,
    /// The sessions and the branches of each, for a tree. Answered with
    /// [`Frame::Tree`], to this connection alone.
    Tree,
    /// Start a branch at `<session>:<message>`, in a new session that this
    /// connection then watches. At a prompt, the branch starts before it and
    /// the prompt comes back in [`Frame::Prefill`] to be edited; at an answer
    /// that ends its turn, the branch starts after it.
    Fork { id: String },
    /// Name the branch that holds `<session>:<message>`.
    Rename { id: String, text: String },
    /// Open another session on this connection.
    New,
}

impl Request {
    /// A prompt somebody typed, with nobody waiting to hear that it is safe.
    #[must_use]
    pub fn prompt(text: impl Into<String>) -> Self {
        Self::Prompt {
            text: text.into(),
            key: None,
            gather: false,
        }
    }

    /// A message that arrived.
    #[must_use]
    pub fn delivered(key: impl Into<String>) -> Self {
        Self::Delivered {
            key: key.into(),
            error: None,
            permanent: false,
            retry_after: None,
        }
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

/// What came of reading a recording: the words in it, or why there are none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Heard {
    Text(String),
    Error(String),
}

/// What a client said about a tool that asked permission.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Allow,
    /// Allow this, and anything identical, until the daemon stops.
    AllowAlways,
    Deny,
}

impl From<Answer> for Decision {
    fn from(answer: Answer) -> Self {
        match answer {
            Answer::Allow => Decision::Allow,
            Answer::AllowAlways => Decision::AllowAlways,
            Answer::Deny => Decision::Deny,
        }
    }
}

/// How much damage a tool could do.
///
/// A copy of [`PermissionRisk`], which has no serde derives and should not grow
/// them for one caller's sake.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    Read,
    Mutate,
    Destructive,
}

impl From<PermissionRisk> for Risk {
    fn from(risk: PermissionRisk) -> Self {
        match risk {
            PermissionRisk::Read => Risk::Read,
            PermissionRisk::Mutate => Risk::Mutate,
            PermissionRisk::Destructive => Risk::Destructive,
        }
    }
}

impl From<Risk> for PermissionRisk {
    fn from(risk: Risk) -> Self {
        match risk {
            Risk::Read => PermissionRisk::Read,
            Risk::Mutate => PermissionRisk::Mutate,
            Risk::Destructive => PermissionRisk::Destructive,
        }
    }
}

/// One session, as a tree draws it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TreeInfo {
    /// What [`Request::Watch`] takes to show it.
    pub id: String,
    /// Open now, as opposed to read off the disk.
    #[serde(default)]
    pub live: bool,
    pub view: aphid_code::session::TreeView,
}

/// One frame, and which conversation it belongs to.
///
/// Every line the daemon writes is one of these. `session` is `None` when the
/// daemon is speaking for itself rather than for a conversation — the greeting,
/// a session list, a note about start-up.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(flatten)]
    pub frame: Frame,
}

impl Envelope {
    /// A frame from a conversation.
    #[must_use]
    pub fn from(session: impl Into<String>, frame: Frame) -> Self {
        Self {
            session: Some(session.into()),
            frame,
        }
    }

    /// A frame from the daemon itself.
    #[must_use]
    pub fn daemon(frame: Frame) -> Self {
        Self {
            session: None,
            frame,
        }
    }

    /// Whether a connection watching `current` should be shown this.
    ///
    /// The daemon's own frames go to everybody. A conversation's frames go only
    /// to the connections looking at it, which is what keeps two terminals on
    /// two sessions from drawing each other's replies.
    #[must_use]
    pub fn is_for(&self, current: Option<&str>) -> bool {
        match &self.session {
            None => true,
            Some(session) => current == Some(session.as_str()),
        }
    }
}

/// What the daemon tells its clients.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Frame {
    /// The first frame a connection is sent: what the alate is. The session
    /// opened for this terminal is the one the envelope names, so it is not
    /// repeated here — a second `session` field would collide with the
    /// envelope's own when the frame is flattened into it.
    Hello {
        instance: String,
        model: String,
        context_window: u32,
        thinking: Option<String>,
    },
    /// A session started. Sent to everybody, so a terminal can see a job wake
    /// up without being in it.
    SessionOpened {
        info: crate::sessions::Info,
    },
    /// A session ended and will send nothing more.
    SessionClosed {
        id: String,
    },
    /// The sessions there are. An answer to [`Request::Sessions`], and sent to
    /// the connection that asked and to nobody else.
    Sessions {
        /// Running now.
        live: Vec<crate::sessions::Info>,
        /// Finished, and on disk.
        stored: Vec<crate::sessions::Info>,
    },
    /// A replay of a session is starting. Whatever a client has drawn for this
    /// session is stale; clear it and take what follows.
    HistoryStart {
        id: String,
    },
    /// The replay is done. What comes next is live.
    HistoryEnd {
        id: String,
    },
    /// The sessions and their branches. An answer to [`Request::Tree`].
    Tree {
        sessions: Vec<TreeInfo>,
    },
    /// Text to put in the input box: the prompt a fork at a prompt gave back.
    Prefill {
        text: String,
    },
    TurnStarted,
    Text {
        text: String,
    },
    /// A tool call opened and its arguments are still arriving. Carried so a
    /// client can show that a slow call is moving; the call itself is announced
    /// once the whole turn is committed.
    ToolStreamStart {
        block: u32,
        name: String,
    },
    ToolStreamDelta {
        block: u32,
        bytes: usize,
    },
    Thinking {
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    ToolProgress {
        id: String,
        chunk: String,
    },
    ToolResult {
        id: String,
        name: String,
        text: String,
        is_error: bool,
        details: Option<Json>,
    },
    /// A file the agent asked this gateway to deliver. This is always sent
    /// directly to the gateway that owns the session, never published.
    Attachment {
        id: u64,
        name: String,
        data: String,
        caption: Option<String>,
    },
    TurnEnded {
        usage: Usage,
        stop: StopReason,
        error: Option<String>,
    },
    RunEnded {
        stop: StopReason,
        turns: u32,
        error: Option<String>,
    },
    /// Something a plugin wants seen.
    Notice {
        text: String,
    },
    /// A message from another conversation, delivered into this one.
    ///
    /// A scheduled job runs in a session nobody is watching. This is the only
    /// frame that crosses from one conversation into another, which is why it
    /// says where it came from: `from` is the label of the session that spoke,
    /// as `/sessions` would show it.
    Message {
        from: String,
        text: String,
    },
    /// Something this client must bring to whoever it speaks to, and answer
    /// with [`Request::Delivered`]. Sent to a durable client alone, one at a
    /// time and in order, and sent again until it is answered. `from` names
    /// the session that spoke, when it is not the client's own.
    ///
    /// The same text was in [`Frame::Text`] as it streamed. That one is to
    /// look at, and can be missed. This one is the message.
    Deliver {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        text: String,
        /// There is a question in it, to be put with its answers. The person
        /// must see all of it before they can give one. `text` says the same,
        /// for a client that does not know this field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        question: Option<Question>,
    },
    /// A prompt went to the agent, from a client or from a plugin. Echoed to
    /// everybody watching that session, so two terminals on one session agree.
    Prompt {
        text: String,
    },
    /// The prompt or the recording with this key is on the disk, and a crash
    /// does not lose it. Sent to the connection that said it.
    Accepted {
        key: String,
    },
    /// Turn this recording into words, and answer with
    /// [`Request::RecordingResult`]. Sent to the client that brought it, and
    /// again when that client comes back and nobody has read it.
    Recording {
        key: String,
        file: String,
    },
    /// The alate woke on its own, and the line it woke to.
    ///
    /// The daemon's, not the resident session's, so it reaches every terminal:
    /// somebody in a conversation of their own still wants to see that the
    /// alate is stirring. A job needs no frame like this, because
    /// [`Frame::SessionOpened`] already names it and the session it opened.
    Heartbeat {
        at: String,
        note: String,
    },
    /// A tool needs an answer. Sent to every client but a colony; the first
    /// [`Request::Answer`] decides. Sent again when the tool stops waiting, with
    /// `until`, and to a terminal that attaches while the question is open.
    Confirm {
        id: u64,
        tool: String,
        /// Everything the tool would do, and so it can be long.
        summary: String,
        risk: Risk,
        /// The client whose conversation asks. Absent when that is a terminal's,
        /// or nobody's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<String>,
        /// The call was told that it did not run. It runs after all when
        /// somebody allows it before this.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<DateTime<Utc>>,
    },
    /// The question with this id is over: answered, expired or withdrawn. A
    /// client that shows it stops.
    Settled {
        id: u64,
    },
}

/// A question that waits for its answer in a chat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub id: u64,
    pub tool: String,
    pub summary: String,
    pub risk: Risk,
    pub until: DateTime<Utc>,
}

impl Frame {
    /// Whether this frame is worth keeping for a client that attaches later.
    ///
    /// A confirmation is not: by the time anybody reads the backlog the tool
    /// has been answered or has timed out, and replaying it would open a modal
    /// over a question nobody can still answer. Neither is anything addressed
    /// to one connection — a greeting, a session list, or a replay somebody
    /// else asked for.
    #[must_use]
    pub fn is_history(&self) -> bool {
        !matches!(
            self,
            Frame::Confirm { .. }
                | Frame::Settled { .. }
                | Frame::Attachment { .. }
                | Frame::Deliver { .. }
                | Frame::Accepted { .. }
                | Frame::Recording { .. }
                | Frame::Hello { .. }
                | Frame::Sessions { .. }
                | Frame::HistoryStart { .. }
                | Frame::HistoryEnd { .. }
                | Frame::Tree { .. }
                | Frame::Prefill { .. }
        )
    }
}
