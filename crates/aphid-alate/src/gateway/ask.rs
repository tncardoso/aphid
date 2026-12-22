//! A request on its way to the daemon, and somebody waiting to hear that it is
//! safe.
//!
//! A bridge takes messages from a service that forgets a message once it is
//! told to. So it must not say so before the daemon has the message on its
//! disk, which the daemon says with [`Frame::Accepted`] — to the connection,
//! while the one that waits is the loop that reads the service.
//!
//! [`Frame::Accepted`]: super::Frame::Accepted

use std::collections::HashMap;
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

use super::Request;

/// A request for a connection to make.
#[derive(Debug)]
pub struct Ask {
    pub request: Request,
    /// Told when the daemon has accepted it. Dropped when it never will.
    accepted: Option<oneshot::Sender<()>>,
}

impl From<Request> for Ask {
    fn from(request: Request) -> Self {
        Self {
            request,
            accepted: None,
        }
    }
}

/// Give a request with a key to a connection, and wait until it is safe.
///
/// `false` when `patience` ran out or the connection went. The request can
/// still arrive after that, so ask again with the same key and nothing else.
pub async fn deliver(sender: &UnboundedSender<Ask>, request: Request, patience: Duration) -> bool {
    let (accepted, answer) = oneshot::channel();
    let ask = Ask {
        request,
        accepted: Some(accepted),
    };
    if sender.send(ask).is_err() {
        return false;
    }
    matches!(tokio::time::timeout(patience, answer).await, Ok(Ok(())))
}

/// The requests one connection has made and the daemon has not accepted yet.
#[derive(Debug, Default)]
pub struct Unaccepted(HashMap<String, oneshot::Sender<()>>);

impl Unaccepted {
    /// Remember who waits for `ask`, and give back what to send.
    pub fn sent(&mut self, ask: Ask) -> Request {
        if let Some(accepted) = ask.accepted
            && let Request::Prompt { key: Some(key), .. } | Request::Recording { key, .. } =
                &ask.request
        {
            self.0.insert(key.clone(), accepted);
        }
        ask.request
    }

    /// The daemon accepted this key.
    pub fn accepted(&mut self, key: &str) {
        if let Some(accepted) = self.0.remove(key) {
            let _ = accepted.send(());
        }
    }
}
