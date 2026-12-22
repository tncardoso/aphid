//! Running a call that was approved after its turn was over.
//!
//! The answer to a deferred question is an event, and this is how a run begins
//! that has one. The saved call goes first, with the tools of the session that
//! asked and past the same plugins as any other call. What it gave is then the
//! prompt.
//!
//! The [`store`](crate::store) is told before the call starts and after it
//! ends. A process that stops in between has started it, and never starts it
//! again.

use std::sync::Arc;

use aphid_agent::{Agent, RunOutcome};
use aphid_code::session::SessionComponent;
use aphid_core::{StopReason, Usage};

use crate::gateway::question::approved;
use crate::store::{self, Body, Claimed, Question, Source, Start, Store};

/// What it takes to do what was approved.
pub struct Approval {
    pub store: Arc<Store>,
    /// `permissions` is `deny` now, whatever it was when somebody was asked.
    pub denied: bool,
}

impl Approval {
    /// Do what was approved, and then run on what came of it.
    pub(crate) async fn run(
        &self,
        agent: &mut Agent,
        transcript: &SessionComponent,
        claimed: &Claimed,
    ) -> RunOutcome {
        // Before the store is asked whether this run goes on. A cancellation is
        // then in the one or in the other, and is never missed.
        agent.handle().rearm();
        let mut said = Vec::new();
        for event in &claimed.events {
            let (Source::Answer { question }, Body::Text(text)) = (&event.source, &event.body)
            else {
                said.extend(event.prompt());
                continue;
            };
            match self.store.start(*question, claimed.run.id) {
                Ok(Start::Go(question)) => {
                    let result = self.call(agent, &question).await;
                    if let Err(error) = self.store.ran(question.id, &result) {
                        // It stays marked as running, so it still does not run
                        // a second time.
                        tracing::error!(%error, "the result of an approved call was not kept");
                    }
                    said.push(store::answered(text, Some(&result)));
                }
                Ok(Start::Told(result)) => said.push(store::answered(text, Some(&result))),
                Ok(Start::Nothing) => said.push(store::answered(text, None)),
                Ok(Start::Cancelled) => return stopped(StopReason::Aborted, None),
                Err(error) => return stopped(StopReason::Error, Some(error.to_string())),
            }
            if agent.handle().is_cancelled() {
                // The next run must know that this ran, even though nobody
                // wants to hear about it now.
                agent.transcript_mut().push_user(&said.join("\n\n"));
                let written = transcript.with_store(|store| store.flush(agent.transcript()));
                if !matches!(written, Ok(Ok(()))) {
                    tracing::error!("the result of a cancelled call was not written down");
                }
                return stopped(StopReason::Aborted, None);
            }
        }
        agent.prompt(&said.join("\n\n")).await
    }

    /// Run the saved call, and say what it gave.
    async fn call(&self, agent: &mut Agent, question: &Question) -> String {
        if self.denied {
            return "It did not run after all: `permissions` is `deny` now.".to_owned();
        }
        tracing::info!(question = question.id.get(), tool = %question.tool, "approved call");
        let id = approved(question.id);
        match agent.call(&id, &question.tool, &question.arguments).await {
            Ok(outcome) => {
                let how = if outcome.is_error {
                    "It ran now, and it failed:"
                } else {
                    "It ran now, and this is its result:"
                };
                format!("{how}\n\n{}", outcome.text_content())
            }
            Err(blocked) => format!("It did not run after all: {}", blocked.reason),
        }
    }
}

/// A run that ended before the model was asked anything.
fn stopped(stop: StopReason, error: Option<String>) -> RunOutcome {
    RunOutcome {
        stop,
        turns: 0,
        usage: Usage::default(),
        last: None,
        error,
    }
}
