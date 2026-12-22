//! What the agent says, on its way to a client that must get it.
//!
//! Everybody who watches a session is sent the words as they stream, and
//! whoever is not there then misses them. That is right for a terminal. A chat
//! is not a screen: an answer that did not arrive there was never given. So
//! each message the agent completes in such a session goes to the
//! [outbox](crate::store) as well, and the daemon delivers it from there.
//!
//! It goes there when the message is complete and before its tools run, so a
//! chat reads what the agent is about to do before it does it.

use std::sync::Arc;

use aphid_agent::Moment;
use aphid_agent::rt::{Component, Composition, Context, Disposer};
use aphid_code::session::SessionComponent;
use aphid_core::{ContentRef, MessageRef, Role, Transcript};

use super::outbox::Outbox;
use crate::store::{Reply, SessionId};

/// Stores each message of the agent for the client of one session.
pub struct ReplyComponent {
    session: SessionId,
    transcript: Arc<SessionComponent>,
    outbox: Outbox,
    composition: Composition,
}

impl ReplyComponent {
    #[must_use]
    pub fn new(
        session: SessionId,
        transcript: Arc<SessionComponent>,
        outbox: Outbox,
        composition: &Composition,
    ) -> Self {
        Self {
            session,
            transcript,
            outbox,
            composition: composition.clone(),
        }
    }
}

impl Component for ReplyComponent {
    fn name(&self) -> &str {
        "gateway-reply"
    }

    fn apply(&self, ctx: &Context) -> Result<(), String> {
        let owner = ctx.uid();
        let listeners = Arc::clone(&self.composition.transcript);
        let session = self.session.clone();
        let written = Arc::clone(&self.transcript);
        let outbox = self.outbox.clone();
        listeners.subscribe_scoped(
            Some(self.session.as_str().into()),
            owner,
            move |moment, transcript, _run| {
                if moment != Moment::Message {
                    return;
                }
                // Told once and passed over: the end of the run stores
                // whatever is missing.
                if let Some(reply) = newest(&written, transcript)
                    && let Err(error) = outbox.reply(&session, &reply)
                {
                    tracing::error!(session = %session.as_str(), %error, "reply not stored yet");
                }
            },
        );

        let listeners = Arc::clone(&self.composition.transcript);
        ctx.effect(move || Disposer::sync(move || listeners.unsubscribe(owner)));
        Ok(())
    }
}

/// The message the agent just completed, when it says something.
fn newest(session: &SessionComponent, transcript: &Transcript) -> Option<Reply> {
    let last = (0..transcript.len()).rev().find(|index| {
        transcript
            .get(*index)
            .is_some_and(|message| message.role() == Role::Assistant)
    })?;
    session
        .with_store(|store| {
            // It names the message, and the listener that writes the file can
            // come after this one. Writing twice writes once.
            store.flush(transcript).ok()?;
            Some(Reply {
                message: store.line().get(last)?.clone()?,
                text: words(&transcript.get(last)?)?,
            })
        })
        .ok()
        .flatten()
}

/// Everything the agent said after the message `start`, or in the whole
/// transcript for `None`.
pub fn since(
    session: &SessionComponent,
    transcript: &Transcript,
    start: Option<&str>,
) -> Vec<Reply> {
    session
        .with_store(|store| {
            let from = match start {
                None => 0,
                Some(start) => store.position(start).map_or_else(
                    // A note that was not restored. A run begins at a prompt,
                    // and repeating what came before it would be worse than
                    // to miss a part of it.
                    || {
                        (0..transcript.len())
                            .rev()
                            .find(|index| {
                                transcript
                                    .get(*index)
                                    .is_some_and(|message| message.role() == Role::User)
                            })
                            .unwrap_or(transcript.len())
                    },
                    |at| at + 1,
                ),
            };
            (from..transcript.len())
                .filter_map(|index| {
                    let message = transcript.get(index)?;
                    if message.role() != Role::Assistant {
                        return None;
                    }
                    Some(Reply {
                        message: store.line().get(index)?.clone()?,
                        text: words(&message)?,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What a message says, without its thinking and its calls. `None` for
/// nothing.
fn words(message: &MessageRef<'_>) -> Option<String> {
    let text: String = message
        .content()
        .filter_map(|content| match content {
            ContentRef::Text(text) => Some(text.text()),
            ContentRef::Thinking(_) | ContentRef::ToolCall(_) | ContentRef::Image(_) => None,
        })
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}
