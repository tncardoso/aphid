//! The per-session tool that lets a scheduled job speak in the conversation
//! that scheduled it.
//!
//! A job runs in a session of its own, which nobody is watching: what it says
//! goes to its transcript and to `alate.log`, and to no person. This is how it
//! reaches one — deliberately, one message at a time, and only into the
//! conversation recorded on the job.
//!
//! A message for a conversation that has a name is kept in the outbox, so a chat
//! that is away reads it when it comes back.
//!
//! **No permission gate**, unlike its sibling [`super::attachment`]. The
//! destination is not the model's to choose: it is the conversation the person
//! created the job in, so the consent is in the scheduling. And under
//! `permissions: ask` the question would go to that same conversation, and ask
//! at three in the morning whether it may say something there — which is exactly
//! the case this tool exists for. That is the reversible part
//! of the design; a gate belongs here the day a job can name its own
//! destination.

use std::sync::Arc;
use std::time::Duration;

use aphid_agent::Toolbox;
use aphid_agent::rt::{Component, Composition, Context};
use aphid_agent::{ToolCx, ToolOutcome, tool_fn};
use aphid_code::session::SessionComponent;
use serde::Deserialize;

use super::origin::Origin;
use super::{Outbox, Publisher};
use crate::store::{Destination, MessageKey, MessageState, NewMessage, SessionId, Store};

pub const NAME: &str = "send_message";

/// How long a tool waits to hear that a message was delivered, before it says
/// that the message is kept.
const SHORT: Duration = Duration::from_secs(5);

/// How a message gets to the conversation a job came from.
#[derive(Clone)]
pub enum Route {
    /// Kept for the client of that name until it is there.
    Kept {
        outbox: Outbox,
        channel: String,
        /// The job's session and its transcript, which tell one call from the
        /// next.
        session: SessionId,
        transcript: Arc<SessionComponent>,
    },
    /// To a group of a colony, as `colony_send` does. The name is the one its
    /// conversation has: `#general` or `@somebody`.
    #[cfg(feature = "colony")]
    Colony {
        colony: crate::colony::Shared,
        group: String,
    },
    /// To whoever watches now. A conversation without a name cannot be found
    /// again, so there is nothing to keep a message for.
    Now(Publisher),
}

/// Installs the message tool for one job's session only.
pub struct MessageComponent {
    /// The session this tool is offered to — a job's, never a person's.
    session: String,
    /// What the message says it is from, as `/sessions` would name it.
    from: String,
    origin: Origin,
    route: Route,
    tools: Arc<Toolbox>,
}

impl MessageComponent {
    #[must_use]
    pub fn new(
        session: String,
        from: String,
        origin: Origin,
        route: Route,
        composition: &Composition,
    ) -> Self {
        Self {
            session,
            from,
            origin,
            route,
            tools: Arc::clone(&composition.tools),
        }
    }
}

impl Component for MessageComponent {
    fn name(&self) -> &str {
        "gateway-message"
    }

    fn apply(&self, ctx: &Context) -> Result<(), String> {
        self.tools.contribute_scoped(
            ctx,
            self.session.clone(),
            Arc::new(tool(
                self.from.clone(),
                self.origin.clone(),
                self.route.clone(),
            )),
        );
        Ok(())
    }
}

#[derive(Deserialize)]
struct Params {
    text: String,
}

/// Build the tool that speaks into one conversation.
#[must_use]
pub fn tool(from: String, origin: Origin, route: Route) -> impl aphid_agent::ToolHandler {
    let description = format!(
        "Say something in {}, the conversation that scheduled this job. This session is not \
         being watched by anybody, so this is the only way what you found reaches a person. Send \
         one message, when you have something worth saying; a job that found nothing to report \
         should say nothing.",
        origin.label
    );
    tool_fn(
        NAME,
        description,
        serde_json::json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "What to say. Write it for somebody who has not seen this session." }
            },
            "required": ["text"],
            "additionalProperties": false
        }),
        move |params: Params, cx: ToolCx| {
            let from = from.clone();
            let origin = origin.clone();
            let route = route.clone();
            async move {
                if cx.cancelled() {
                    return ToolOutcome::error("the message was cancelled before it was sent");
                }
                let text = params.text.trim();
                if text.is_empty() {
                    return ToolOutcome::error("a message needs something to say");
                }
                match &route {
                    Route::Kept {
                        outbox,
                        channel,
                        session,
                        transcript,
                    } => {
                        let tip = transcript
                            .with_store(|store| store.tip().map(ToOwned::to_owned))
                            .ok()
                            .flatten();
                        let message = NewMessage {
                            key: MessageKey::call(session, tip.as_deref(), cx.call_id()),
                            to: Destination::Channel(channel.clone()),
                            from: Some(from),
                            body: text.to_owned(),
                        };
                        match outbox.post(&message) {
                            Ok(()) => told(outbox.store(), &message.key, channel).await,
                            Err(error) => ToolOutcome::error(format!("nothing was said: {error}")),
                        }
                    }
                    #[cfg(feature = "colony")]
                    Route::Colony { colony, group } => {
                        crate::colony::tools::answer(colony, group, text).await
                    }
                    Route::Now(publisher) => match publisher.deliver(&origin, &from, text) {
                        Ok(_) => ToolOutcome::text(format!("said in {}", origin.label)),
                        Err(error) => ToolOutcome::error(error),
                    },
                }
            }
        },
    )
    .sequential()
}

/// What to tell the model about a message it just stored for `place`.
pub(crate) async fn told(store: &Store, key: &MessageKey, place: &str) -> ToolOutcome {
    match store.settled(key, SHORT).await {
        Ok(MessageState::Sent) => ToolOutcome::text(format!("said in {place}")),
        Ok(MessageState::Pending { .. }) => kept(place),
        Ok(MessageState::Failed { reason }) => {
            ToolOutcome::error(format!("not said in {place}: {reason}"))
        }
        // It is stored, whatever became of the question.
        Err(error) => {
            tracing::error!(%error, "could not see whether a message was delivered");
            kept(place)
        }
    }
}

fn kept(place: &str) -> ToolOutcome {
    ToolOutcome::text(format!(
        "{place} cannot be reached now. The message is kept, and will be delivered when it can \
         be. Do not send it again."
    ))
}
