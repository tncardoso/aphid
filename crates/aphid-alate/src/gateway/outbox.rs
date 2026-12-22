//! Where a session puts what somebody must get.
//!
//! The [`store`](crate::store) keeps it and the daemon loop delivers it. This
//! is the two of them in one hand: whoever stores a message from inside a run
//! also has to tell the loop that there is one.

use std::sync::Arc;

use tokio::sync::mpsc::UnboundedSender;

use super::server::Event;
use crate::store::{Error, NewMessage, Reply, SessionId, Store};

#[derive(Clone, Debug)]
pub struct Outbox {
    store: Arc<Store>,
    events: UnboundedSender<Event>,
}

impl Outbox {
    #[must_use]
    pub(super) fn new(store: Arc<Store>, events: UnboundedSender<Event>) -> Self {
        Self { store, events }
    }

    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Keep a message until it is delivered.
    ///
    /// # Errors
    ///
    /// Fails when it could not be written, and then nothing was kept.
    pub fn post(&self, message: &NewMessage) -> Result<(), Error> {
        self.store.post(message)?;
        self.ring();
        Ok(())
    }

    /// Keep what the agent just said in a session, when its client must get it.
    ///
    /// # Errors
    ///
    /// Fails when it could not be written.
    pub fn reply(&self, session: &SessionId, reply: &Reply) -> Result<(), Error> {
        if self.store.reply(session, reply)? {
            self.ring();
        }
        Ok(())
    }

    fn ring(&self) {
        // With the loop gone, the next process finds it in the store.
        let _ = self.events.send(Event::Posted);
    }
}
