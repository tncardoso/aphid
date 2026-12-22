//! Sessions on disk.
//!
//! A session is one JSONL file per conversation, appended to as messages are
//! committed. Nothing is ever rewritten, so a crash costs at most the turn that
//! was in flight, and `--resume` is a replay of the file.
//!
//! The messages of a session form a tree: each one names its parent, so a
//! conversation can be forked at any message and continued on a new branch,
//! and the file keeps every branch. A `head` line records where the session
//! was left, and a resume comes back there.

pub mod format;
mod plugin;
mod store;
pub mod tree;

pub use format::{AssistantRecord, Block, Header, Line, Record, ToolResultRecord};
pub use plugin::SessionComponent;
pub use store::{
    Contents, SessionStore, Summary, append_label, list, list_for, newest_for, read, resolve,
    sessions_dir, split_address,
};
pub use tree::{Tree, TreeView, Turn};

use std::path::{Path, PathBuf};
use std::sync::Arc;

use aphid_agent::Agent;
use aphid_core::{ContentInput, ContentRef, Role, ToolResultMeta, Transcript};

/// A session to continue, and the message on it to continue from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resume {
    pub path: PathBuf,
    /// A message id, or a prefix of one. `None` is the session's head.
    pub at: Option<String>,
}

impl Resume {
    /// The session in `path`, at its head.
    #[must_use]
    pub fn head(path: PathBuf) -> Self {
        Self { path, at: None }
    }
}

/// Open a session — new, or continuing one — and produce the plugin that keeps
/// it up to date, plus whatever conversation needs splicing back in.
///
/// The plugin has to exist before the agent is built, because plugins are
/// registered on the builder. The restored transcript is therefore returned
/// rather than applied, and [`splice`] puts it in afterwards.
///
/// # Errors
///
/// Fails when the session directory or file cannot be opened, or when the
/// message to resume at is not in the file.
pub fn attach(
    dir: &Path,
    root: &Path,
    cwd: &Path,
    model: Option<&str>,
    resume: Option<&Resume>,
    listeners: Arc<aphid_agent::TranscriptListeners>,
) -> std::io::Result<(Arc<SessionComponent>, Option<Transcript>)> {
    let (store, restored) = match resume {
        Some(resume) => {
            let mut transcript = Transcript::new();
            let (store, _header) =
                SessionStore::resume(&resume.path, resume.at.as_deref(), &mut transcript)?;
            (store, Some(transcript))
        }
        None => (SessionStore::create(dir, root, cwd, model)?, None),
    };
    Ok((Arc::new(SessionComponent::new(store, listeners)), restored))
}

/// Read a session file at its head, without opening it to write.
///
/// [`SessionStore::resume`] is the other way to get a conversation back, and it
/// opens the file for appending, because resuming means continuing to write it.
/// Showing a session that has ended is the other case: a front end that lists
/// what an agent did must not become a second writer of it.
///
/// # Errors
///
/// Fails when the file cannot be opened or read. Lines that do not parse are
/// skipped, so a session truncated by a crash still opens.
pub fn load(path: &Path) -> std::io::Result<(format::Header, Transcript)> {
    load_at(path, None)
}

/// Read one branch of a session file: the path from the root to `at`, a
/// message id or a prefix of one. `None` is the head.
///
/// # Errors
///
/// Fails as [`load`] does, and when `at` names no message.
pub fn load_at(path: &Path, at: Option<&str>) -> std::io::Result<(format::Header, Transcript)> {
    let contents = store::read(path)?;
    let target = match at {
        Some(at) => Some(contents.resolve(at).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{} has no message {at}", path.display()),
            )
        })?),
        None => contents.head.clone(),
    };
    let mut transcript = Transcript::new();
    for index in contents.path_to(target.as_deref()) {
        format::replay(&mut transcript, &contents.records[index]);
    }
    Ok((contents.header, transcript))
}

/// Append a restored conversation to a freshly built agent.
///
/// The saved system prompt is dropped: resuming should pick up today's project
/// context, not replay yesterday's. So are system notes from the middle of the
/// conversation. Returns how many messages were restored.
///
/// `restored` must be what `session` replayed, message for message: the
/// session is told which message landed where, so what the agent adds next is
/// written after the right one.
pub fn splice(
    agent: &mut Agent,
    restored: &Transcript,
    session: Option<&SessionComponent>,
) -> usize {
    let base = agent.transcript().len();
    let keep: Vec<usize> = (0..restored.len())
        .filter(|index| {
            restored
                .get(*index)
                .is_some_and(|message| message.role() != Role::System)
        })
        .collect();
    let ids: Vec<_> = keep
        .iter()
        .filter_map(|index| restored.id_at(*index))
        .collect();
    restored.compact_into(&ids, agent.transcript_mut());

    if let Some(session) = session {
        let _ = session.with_store(|store| {
            let old = store.line();
            // Today's system prompt stands in for the saved one, so a branch
            // that starts right after the system prompt hangs from it.
            let saved_system = restored
                .get(0)
                .is_some_and(|message| message.role() == Role::System);
            let mut line: Vec<Option<String>> = (0..base)
                .map(|index| {
                    if index == 0 && saved_system {
                        old.first().cloned().flatten()
                    } else {
                        None
                    }
                })
                .collect();
            line.extend(keep.iter().map(|index| old.get(*index).cloned().flatten()));
            let tip = store.tip().map(ToOwned::to_owned);
            store.adopt(line, tip);
        });
    }
    keep.len()
}

/// How far a run got before it stopped, as its transcript tells it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    /// Its prompt is not in the file, so nothing it did can be lost or
    /// repeated.
    NotStarted,
    /// The prompt is there, and no answer that ends the work is.
    Unfinished,
    /// The model said the last thing it had to say.
    Answered,
}

/// How far the run that began after the message `start` got. `None` is a run
/// that began an empty session.
///
/// # Errors
///
/// Fails when the file cannot be read.
pub fn progress(session: &SessionComponent, start: Option<&str>) -> Result<Progress, String> {
    let (contents, tip) = session.with_store(|store| {
        store
            .contents()
            .map(|contents| (contents, store.tip().map(ToOwned::to_owned)))
            .map_err(|error| error.to_string())
    })??;
    let path = contents.path_to(tip.as_deref());
    let from = start
        .and_then(|start| {
            path.iter()
                .position(|index| contents.records[*index].id.as_deref() == Some(start))
        })
        .map_or(0, |at| at + 1);
    let said: Vec<&Record> = path[from..]
        .iter()
        .map(|index| &contents.records[*index])
        .filter(|record| record.role != Role::System)
        .collect();

    if !said.iter().any(|record| record.role == Role::User) {
        return Ok(Progress::NotStarted);
    }
    let answered = said.last().is_some_and(|last| {
        last.role == Role::Assistant
            && !last
                .assistant
                .as_ref()
                .is_some_and(|meta| meta.stop.is_failure())
            && !last
                .content
                .iter()
                .any(|block| matches!(block, Block::ToolCall { .. }))
    });
    Ok(if answered {
        Progress::Answered
    } else {
        Progress::Unfinished
    })
}

/// Make a transcript that a run left behind one the model can continue, ready
/// for [`Agent::resume`].
///
/// An answer that failed is dropped from the end, with whatever was noted
/// after it: it holds half a sentence, or nothing. It stays in the file, on a
/// branch of its own. Then each tool call without a result is given `reason`
/// as an error, because a provider refuses a call nobody answered.
///
/// Doing it again changes nothing. Returns how many calls were answered.
///
/// # Errors
///
/// Fails when the file cannot be written.
pub fn repair(
    session: &SessionComponent,
    agent: &mut Agent,
    reason: &str,
) -> Result<usize, String> {
    let write = |agent: &Agent| {
        session
            .with_store(|store| store.flush(agent.transcript()))?
            .map_err(|error| error.to_string())
    };

    let transcript = agent.transcript();
    let failed = (0..transcript.len())
        .rev()
        .find(|index| role_at(transcript, *index) != Some(Role::System))
        .filter(|index| {
            transcript
                .get(*index)
                .and_then(|message| message.assistant().map(|meta| meta.stop_reason))
                .is_some_and(aphid_core::StopReason::is_failure)
        });
    if let Some(index) = failed {
        agent.transcript_mut().truncate(index);
        // Written before anything is added, or the file could not tell a
        // shorter transcript from the one it holds.
        write(agent)?;
    }

    let missing = unanswered(agent.transcript());
    for (id, name) in &missing {
        let mut meta = ToolResultMeta::new(id, name);
        meta.is_error = true;
        agent
            .transcript_mut()
            .push_tool_result(meta, &[ContentInput::Text(reason)]);
    }
    write(agent)?;
    Ok(missing.len())
}

/// The calls of the last answer that have no result, as `(id, name)`.
fn unanswered(transcript: &Transcript) -> Vec<(String, String)> {
    let Some(last) = (0..transcript.len())
        .rev()
        .find(|index| role_at(transcript, *index) == Some(Role::Assistant))
    else {
        return Vec::new();
    };
    let answered: Vec<String> = (last + 1..transcript.len())
        .filter_map(|index| {
            let message = transcript.get(index)?;
            Some(message.tool_result()?.tool_call_id.to_string())
        })
        .collect();
    transcript
        .get(last)
        .into_iter()
        .flat_map(|message| {
            message
                .content()
                .filter_map(|content| match content {
                    ContentRef::ToolCall(call) => {
                        Some((call.id().to_owned(), call.name().to_owned()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .filter(|(id, _)| !answered.contains(id))
        .collect()
}

fn role_at(transcript: &Transcript, index: usize) -> Option<Role> {
    transcript.get(index).map(|message| message.role())
}

/// How a checkout picks where the session continues.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Move {
    /// Continue the newest branch under the message.
    Jump,
    /// Start a new branch at the message. At a prompt, the branch starts
    /// before it, and the prompt comes back to be edited and sent again. At
    /// an answer that ends its turn, the branch starts after it.
    Fork,
}

/// What a checkout did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkout {
    /// The message the session now continues from.
    pub head: Option<String>,
    /// A prompt to put back in the input, for a fork at a prompt.
    pub prefill: Option<String>,
}

/// Move the session to another message of its tree, and the agent's
/// transcript with it.
///
/// A message on the branch the agent holds is reached by cutting the
/// transcript back, which copies nothing. Any other message is reached by
/// replaying its branch from the file.
///
/// # Errors
///
/// Fails when the file cannot be read or written, when `node` is not in it,
/// or when a fork would start in the middle of a turn.
pub fn checkout(
    session: &SessionComponent,
    agent: &mut Agent,
    node: &str,
    how: Move,
) -> Result<Checkout, String> {
    let contents = session
        .with_store(|store| store.contents())?
        .map_err(|error| error.to_string())?;
    let node = contents
        .resolve(node)
        .ok_or_else(|| format!("there is no message {node} in this session"))?;
    let record = contents
        .get(&node)
        .ok_or_else(|| format!("there is no message {node} in this session"))?;

    let (base, prefill) = match how {
        Move::Jump => (contents.newest_leaf_under(&node), None),
        Move::Fork => match record.role {
            Role::User => (record.parent.clone(), Some(text_of(record))),
            Role::System => (Some(node), None),
            Role::Assistant
                if !record
                    .content
                    .iter()
                    .any(|block| matches!(block, Block::ToolCall { .. })) =>
            {
                (Some(node), None)
            }
            Role::Assistant | Role::ToolResult => {
                return Err(
                    "a branch cannot start in the middle of a turn: pick a prompt or a final answer"
                        .to_owned(),
                );
            }
        },
    };

    move_to(session, agent, &contents, base.as_deref())?;
    Ok(Checkout {
        head: base,
        prefill,
    })
}

fn move_to(
    session: &SessionComponent,
    agent: &mut Agent,
    contents: &Contents,
    base: Option<&str>,
) -> Result<(), String> {
    let position = base.and_then(|base| {
        session
            .with_store(|store| store.position(base))
            .ok()
            .flatten()
    });

    match position {
        Some(index) => {
            agent.transcript_mut().truncate(index + 1);
            session
                .with_store(|store| {
                    store.rewind(index + 1);
                    store.mark_head()
                })?
                .map_err(|error| error.to_string())
        }
        None => {
            let mut restored = Transcript::new();
            let mut line = Vec::new();
            for index in contents.path_to(base) {
                let record = &contents.records[index];
                format::replay(&mut restored, record);
                line.push(record.id.clone());
            }
            let keep = system_prompt(agent.transcript());
            agent.transcript_mut().truncate(keep);
            session.with_store(|store| store.adopt(line, base.map(ToOwned::to_owned)))?;
            splice(agent, &restored, Some(session));
            session
                .with_store(SessionStore::mark_head)?
                .map_err(|error| error.to_string())
        }
    }
}

/// Continue another session file, at `resume`, in place of the one being
/// written now. Returns the restored transcript's message count.
///
/// # Errors
///
/// Fails when the file cannot be opened or the message is not in it.
pub fn open(
    session: &SessionComponent,
    agent: &mut Agent,
    resume: &Resume,
) -> Result<usize, String> {
    let mut restored = Transcript::new();
    let (store, _header) = SessionStore::resume(&resume.path, resume.at.as_deref(), &mut restored)
        .map_err(|error| error.to_string())?;
    session.switch(store)?;
    let keep = system_prompt(agent.transcript());
    agent.transcript_mut().truncate(keep);
    Ok(splice(agent, &restored, Some(session)))
}

/// Start a new session file in place of the one being written now, and clear
/// the conversation. The system prompt stays.
///
/// # Errors
///
/// Fails when the file cannot be created.
pub fn start(
    session: &SessionComponent,
    agent: &mut Agent,
    dir: &Path,
    root: &Path,
    cwd: &Path,
) -> Result<(), String> {
    let model = agent.model().id.to_string();
    let store =
        SessionStore::create(dir, root, cwd, Some(&model)).map_err(|error| error.to_string())?;
    session.switch(store)?;
    let keep = system_prompt(agent.transcript());
    agent.transcript_mut().truncate(keep);
    Ok(())
}

/// Name a branch: the one that holds the turn `at`, or the one the session is
/// on. The label goes on the first turn of that branch. On the first branch,
/// it names the session.
///
/// # Errors
///
/// Fails when the file cannot be read or written, or holds no prompt yet.
pub fn rename(session: &SessionComponent, at: Option<&str>, text: &str) -> Result<(), String> {
    let path = session.path().ok_or("the session is not being saved")?;
    let view = Tree::read(&path).map_err(|error| error.to_string())?.view();
    let start = match at {
        Some(at) => view.branch_start_of(at),
        None => view.branch_start(),
    };
    let start = start
        .or_else(|| view.turns.last())
        .ok_or("there is nothing to name yet: send a prompt first")?;
    let node = start.id.clone();
    session
        .with_store(|store| store.label(&node, text))?
        .map_err(|error| error.to_string())
}

/// How many messages at the start of `transcript` are the system prompt.
fn system_prompt(transcript: &Transcript) -> usize {
    usize::from(
        transcript
            .get(0)
            .is_some_and(|message| message.role() == Role::System),
    )
}

/// The text of a message, for putting a prompt back in the input.
fn text_of(record: &Record) -> String {
    record
        .content
        .iter()
        .filter_map(|block| match block {
            Block::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
