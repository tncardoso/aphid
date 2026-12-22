//! The attaching side of the socket.
//!
//! Thin on purpose. A client sends [`Request`]s and receives [`Envelope`]s; it
//! holds no agent, no memory and no opinion about what the frames mean. The
//! terminal in [`crate::tui`] is one client, and anything that can write a line
//! of JSON to a socket is another.

use std::path::Path;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use super::wire::{Envelope, Request};

/// A connection to a running daemon.
pub struct Client {
    lines: Lines<BufReader<OwnedReadHalf>>,
    writer: OwnedWriteHalf,
}

impl Client {
    /// Attach to the instance listening on `socket`.
    ///
    /// # Errors
    ///
    /// Fails when nothing is listening, which is the ordinary case of an
    /// instance that is not running.
    pub async fn connect(socket: &Path) -> std::io::Result<Self> {
        Self::connect_as(socket, None).await
    }

    /// Attach, and say what this client is.
    ///
    /// The name is shown against the session in a listing, so that somebody
    /// reading it can tell a conversation in a terminal from one somewhere
    /// else. A terminal passes `None` and is listed as attached.
    ///
    /// # Errors
    ///
    /// Fails when nothing is listening.
    pub async fn connect_as(socket: &Path, channel: Option<&str>) -> std::io::Result<Self> {
        Self::announce(
            socket,
            &Request::Attach {
                channel: channel.map(ToOwned::to_owned),
                attachments: false,
                durable: false,
            },
        )
        .await
    }

    /// Attach as a bridge: a client that comes back as `channel` after a
    /// restart, and expects to find what it asked for. `attachments` says
    /// whether it can receive files.
    ///
    /// # Errors
    ///
    /// Fails when nothing is listening.
    pub async fn connect_durable(
        socket: &Path,
        channel: &str,
        attachments: bool,
    ) -> std::io::Result<Self> {
        Self::announce(
            socket,
            &Request::Attach {
                channel: Some(channel.to_owned()),
                attachments,
                durable: true,
            },
        )
        .await
    }

    /// Connect and say so, because connecting alone does not: `is_listening`
    /// connects too, and an alate must not open a conversation for every check
    /// that it is awake.
    async fn announce(socket: &Path, attach: &Request) -> std::io::Result<Self> {
        let stream = UnixStream::connect(socket).await?;
        let (reader, writer) = stream.into_split();
        let mut client = Self {
            lines: BufReader::new(reader).lines(),
            writer,
        };
        client.send(attach).await?;
        Ok(client)
    }

    /// Ask the daemon for something.
    ///
    /// # Errors
    ///
    /// Fails when the daemon has gone.
    pub async fn send(&mut self, request: &Request) -> std::io::Result<()> {
        let mut line = serde_json::to_string(request)?;
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await
    }

    /// Take the two halves apart.
    ///
    /// The reading half becomes a task that turns envelopes into messages, and
    /// the writing half becomes what an effect sends on. One `&mut Client` for
    /// both would mean holding it across a `recv` that waits for ever.
    #[must_use]
    pub fn split(self) -> (Reader, Writer) {
        (
            Reader { lines: self.lines },
            Writer {
                writer: self.writer,
            },
        )
    }

    /// The next envelope, or `None` when the daemon closed the connection.
    ///
    /// A line that does not parse is skipped rather than fatal: a daemon one
    /// version ahead may send a frame this build has no name for, and dropping
    /// the connection over it would be the worst of the available answers.
    ///
    /// # Errors
    ///
    /// Fails when the connection cannot be read.
    pub async fn recv(&mut self) -> std::io::Result<Option<Envelope>> {
        loop {
            let Some(line) = self.lines.next_line().await? else {
                return Ok(None);
            };
            if let Ok(envelope) = serde_json::from_str::<Envelope>(&line) {
                return Ok(Some(envelope));
            }
        }
    }
}

/// The reading half of a connection.
pub struct Reader {
    lines: Lines<BufReader<OwnedReadHalf>>,
}

impl Reader {
    /// The next envelope, or `None` when the daemon closed the connection.
    ///
    /// # Errors
    ///
    /// Fails when the connection cannot be read.
    pub async fn recv(&mut self) -> std::io::Result<Option<Envelope>> {
        loop {
            let Some(line) = self.lines.next_line().await? else {
                return Ok(None);
            };
            if let Ok(envelope) = serde_json::from_str::<Envelope>(&line) {
                return Ok(Some(envelope));
            }
        }
    }
}

/// The writing half of a connection.
pub struct Writer {
    writer: OwnedWriteHalf,
}

impl Writer {
    /// Ask the daemon for something.
    ///
    /// # Errors
    ///
    /// Fails when the daemon has gone.
    pub async fn send(&mut self, request: &Request) -> std::io::Result<()> {
        let mut line = serde_json::to_string(request)?;
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await
    }
}

/// Whether an instance is listening on this socket.
///
/// Connecting and hanging up is the only honest test: a socket file exists
/// whether or not a daemon is behind it.
#[must_use]
pub fn is_listening(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}
