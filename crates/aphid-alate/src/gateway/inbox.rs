//! Where a session puts what it wants to come back to.
//!
//! The other way round from the [`outbox`](super::outbox), and the same two in
//! one hand: the [`store`](crate::store) keeps a follow-up, and the daemon loop
//! has to be told that what waits has changed.

use std::sync::Arc;

use tokio::sync::mpsc::UnboundedSender;

use super::server::Event;
use crate::store::{Accepted, Error, JobName, NewEvent, Store};

#[derive(Clone, Debug)]
pub struct Inbox {
    store: Arc<Store>,
    events: UnboundedSender<Event>,
}

impl Inbox {
    #[must_use]
    pub(super) fn new(store: Arc<Store>, events: UnboundedSender<Event>) -> Self {
        Self { store, events }
    }

    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Keep an event until its time.
    ///
    /// # Errors
    ///
    /// Fails when it could not be written, and then nothing was kept.
    pub fn accept(&self, event: &NewEvent) -> Result<Accepted, Error> {
        let accepted = self.store.accept(event)?;
        self.ring();
        Ok(accepted)
    }

    /// Cancel a follow-up. `false` when none waits under this name.
    ///
    /// # Errors
    ///
    /// Fails when the write fails.
    pub fn forget(&self, name: &JobName) -> Result<bool, Error> {
        let forgotten = self.store.forget(name)?;
        self.ring();
        Ok(forgotten)
    }

    fn ring(&self) {
        // With the loop gone, the next process finds it in the store.
        let _ = self.events.send(Event::Scheduled);
    }
}
