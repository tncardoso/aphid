pub mod claude;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;

use crate::turn::Usage;

/// All that a harness gets for one turn.
#[derive(Debug, Clone)]
pub struct TurnInput {
    /// Instructions and the frozen part of the view: the part to cache.
    pub system: String,
    /// The rest of the memory, then the user's message.
    pub message: String,
    pub cwd: PathBuf,
    /// An MCP server over stdio with the memory tools.
    pub memory: MemoryServer,
    /// A path for one private file that the session may write. The session
    /// removes it; the engine does if this process dies first.
    pub scratch: PathBuf,
}

#[derive(Debug, Clone)]
pub struct MemoryServer {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// More text of the reply that is being written.
    TextDelta(String),
    /// The harness began to write a call of this tool.
    ToolStarted(String),
    /// A whole piece of the reply.
    Text(String),
    ToolCall {
        name: String,
        input: String,
    },
    ToolResult(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub usage: Option<Usage>,
    pub error: Option<String>,
}

#[derive(Debug)]
pub enum Step {
    Event(Event),
    /// Nothing came within the time given.
    Idle,
    Ended(Outcome),
}

pub trait Harness: Send + Sync {
    fn start(&self, input: TurnInput) -> Result<Box<dyn Session>>;
}

/// One run of a harness. Dropping it kills what still runs.
pub trait Session {
    fn step(&mut self, timeout: Duration) -> Result<Step>;
    fn stop(&mut self);
}
