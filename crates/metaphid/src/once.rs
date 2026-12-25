use std::io::Write;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;

use crate::compactor;
use crate::engine::Engine;
use crate::harness::claude::Claude;
use crate::log::{self, MessageKind};
use crate::namespace::Location;
use crate::signals;
use crate::store::Store;
use crate::turn::{self, Live, TurnState};
use crate::ui::text::sanitize;

const POLL: Duration = Duration::from_millis(50);
const INTERRUPTED: u8 = 130;

/// Runs one turn without the terminal UI: the reply goes to stdout, the rest to
/// stderr.
pub fn run(location: Location, text: &str, cwd: &str) -> Result<ExitCode> {
    let mut store = Store::open(&location)?;
    let mut engine = Engine::start(location, Claude::from_env())?;
    let id = engine.enqueue(text, cwd)?;
    let mut reply = Reply::default();
    let mut status = String::new();
    let mut next = 0;
    loop {
        if signals::quit_requested() {
            drop(engine);
            eprintln!("Stopped.");
            return Ok(ExitCode::from(INTERRUPTED));
        }
        let (turn, behind, messages, live, rest) = store.read(|tx| {
            Ok((
                turn::get(tx, id)?,
                turn::has_turns_before(tx, id)?,
                log::of_turn(tx, id, next)?,
                turn::live(tx)?.filter(|live| live.turn == id),
                compactor::backoff(tx)?,
            ))
        })?;
        for message in &messages {
            next = message.id.0 + 1;
            match message.kind {
                MessageKind::Assistant => reply.finish(&message.text)?,
                MessageKind::Tool => eprintln!("{}", first_line(&message.text)),
                MessageKind::Note => eprintln!("{}", sanitize(&message.text)),
                MessageKind::User | MessageKind::ToolResult => {}
            }
        }
        if let Some(Live {
            kind: MessageKind::Assistant,
            text,
            ..
        }) = live
        {
            reply.grow(&text)?;
        }
        let now = match turn.state {
            TurnState::Queued if behind => "Waiting for the turns before this one.".to_owned(),
            TurnState::Running { waiting: true, .. } => match rest {
                Some(rest) => format!(
                    "Waiting for summaries. The compactor failed: {}",
                    rest.error
                ),
                None => "Waiting for summaries.".to_owned(),
            },
            TurnState::Queued | TurnState::Running { waiting: false, .. } => String::new(),
            TurnState::Done => return Ok(ExitCode::SUCCESS),
            TurnState::Stopped | TurnState::Failed { .. } | TurnState::Cancelled => {
                return Ok(ExitCode::FAILURE);
            }
        };
        if now != status && !now.is_empty() {
            eprintln!("{now}");
        }
        status = now;
        if let Some(fault) = engine.take_fault() {
            eprintln!("{fault}");
        }
        std::thread::sleep(POLL);
    }
}

fn first_line(text: &str) -> String {
    let text = sanitize(text);
    let line = text.lines().next().unwrap_or_default();
    line.chars().take(200).collect()
}

/// Writes a reply to stdout as it grows, each part once.
#[derive(Default)]
struct Reply {
    written: String,
}

impl Reply {
    fn grow(&mut self, text: &str) -> Result<()> {
        let text = sanitize(text);
        if let Some(more) = text.strip_prefix(&self.written) {
            print!("{more}");
            std::io::stdout().flush()?;
            self.written = text;
        }
        Ok(())
    }

    fn finish(&mut self, text: &str) -> Result<()> {
        self.grow(text)?;
        println!();
        self.written.clear();
        Ok(())
    }
}
