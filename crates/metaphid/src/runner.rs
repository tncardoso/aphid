use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::harness::{Event, Harness, MemoryServer, Outcome, Step, TurnInput};
use crate::log::MessageKind;
use crate::registry::ProcessId;
use crate::store::Store;
use crate::turn::{self, Ending, Lease, Started, Usage};
use crate::{prompt, view};

const POLL: Duration = Duration::from_millis(50);

/// Runs the turns that this process queued, one after the other.
pub struct Runner {
    pub owner: ProcessId,
    pub harness: Arc<dyn Harness>,
    pub memory: MemoryServer,
    pub scratch: PathBuf,
    pub quit: Arc<AtomicBool>,
}

impl Runner {
    pub fn run(&self, store: &mut Store) -> Result<()> {
        // A turn that an error left open: nothing runs it any more.
        let left = Ending::Failed("metaphid lost track of the turn".to_owned());
        store.write(|tx| turn::end_running(tx, self.owner, &left))?;
        while !self.quit.load(Ordering::Relaxed) {
            let started = if store.read(|tx| turn::can_start(tx, self.owner))? {
                store.write(|tx| turn::start_next(tx, self.owner))?
            } else {
                None
            };
            match started {
                Some(started) => self.turn(store, &started)?,
                None => std::thread::sleep(POLL),
            }
        }
        Ok(())
    }

    fn turn(&self, store: &mut Store, started: &Started) -> Result<()> {
        let (ending, usage) = self
            .drive(store, started)
            .unwrap_or_else(|error| (Ending::Failed(format!("{error:#}")), None));
        store.write(|tx| turn::end(tx, &started.lease, &ending, usage))
    }

    fn drive(&self, store: &mut Store, started: &Started) -> Result<(Ending, Option<Usage>)> {
        let lease = &started.lease;
        if let Some(ending) = self.wait_for_summaries(store, started)? {
            return Ok((ending, None));
        }
        let prompt = store.read(|tx| prompt::build(tx, started.message, &started.text))?;
        let mut session = self.harness.start(TurnInput {
            system: prompt.system,
            message: prompt.message,
            cwd: PathBuf::from(&started.cwd),
            memory: self.memory.clone(),
            scratch: self.scratch.clone(),
        })?;
        let mut live = LiveText::default();
        loop {
            if let Some(ending) = self.stopped(store, lease)? {
                live.flush(store, lease)?;
                session.stop();
                return Ok((ending, None));
            }
            // Many events may come between two looks at the stop flag.
            let until = Instant::now() + POLL;
            while let Some(left) = until.checked_duration_since(Instant::now()) {
                match session.step(left)? {
                    Step::Event(event) => self.record(store, lease, &mut live, event)?,
                    Step::Idle => {}
                    Step::Ended(Outcome { usage, error }) => {
                        live.flush(store, lease)?;
                        return Ok((error.map_or(Ending::Done, Ending::Failed), usage));
                    }
                }
            }
            live.flush(store, lease)?;
        }
    }

    fn record(
        &self,
        store: &mut Store,
        lease: &Lease,
        live: &mut LiveText,
        event: Event,
    ) -> Result<()> {
        let (kind, text) = match event {
            Event::TextDelta(text) => {
                live.push(&text);
                return Ok(());
            }
            Event::ToolStarted(name) => {
                live.replace(MessageKind::Tool, name);
                return Ok(());
            }
            Event::Text(text) => (MessageKind::Assistant, text),
            Event::ToolCall { name, input } => (MessageKind::Tool, format!("{name} {input}")),
            Event::ToolResult(text) => (MessageKind::ToolResult, text),
        };
        *live = LiveText::default();
        store.write(|tx| turn::log(tx, lease, kind, &text))
    }

    /// The ending that the user or the closing window asks for, if any.
    fn stopped(&self, store: &mut Store, lease: &Lease) -> Result<Option<Ending>> {
        if self.quit.load(Ordering::Relaxed) {
            return Ok(Some(Ending::WindowClosed));
        }
        let requested = store.read(|tx| turn::stop_requested(tx, lease))?;
        Ok(requested.then_some(Ending::StoppedByUser))
    }

    /// Waits while the messages without a summary are too many to send in full.
    fn wait_for_summaries(&self, store: &mut Store, started: &Started) -> Result<Option<Ending>> {
        let mut waiting = false;
        loop {
            let too_many =
                store.read(|tx| Ok(prompt::pending_bytes(tx, started.message)? > view::BUDGET))?;
            if too_many != waiting {
                waiting = too_many;
                store.write(|tx| turn::set_waiting(tx, &started.lease, waiting))?;
            }
            let ending = self.stopped(store, &started.lease)?;
            if !waiting || ending.is_some() {
                return Ok(ending);
            }
            std::thread::sleep(POLL);
        }
    }
}

/// The message that is being written now.
struct LiveText {
    kind: MessageKind,
    text: String,
    changed: bool,
}

impl Default for LiveText {
    fn default() -> Self {
        Self {
            kind: MessageKind::Assistant,
            text: String::new(),
            changed: false,
        }
    }
}

impl LiveText {
    fn push(&mut self, delta: &str) {
        if self.kind != MessageKind::Assistant {
            self.replace(MessageKind::Assistant, String::new());
        }
        self.text.push_str(delta);
        self.changed = true;
    }

    fn replace(&mut self, kind: MessageKind, text: String) {
        *self = Self {
            kind,
            text,
            changed: true,
        };
    }

    fn flush(&mut self, store: &mut Store, lease: &Lease) -> Result<()> {
        if std::mem::take(&mut self.changed) {
            store.write(|tx| turn::set_live(tx, lease, self.kind, &self.text))?;
        }
        Ok(())
    }
}
