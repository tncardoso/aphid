use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::compactor::Compactor;
use crate::harness::claude::Claude;
use crate::harness::{Harness, MemoryServer};
use crate::namespace::Location;
use crate::registry::{self, ProcessId};
use crate::runner::Runner;
use crate::store::Store;
use crate::turn::{self, Ending, TurnId};

const HEARTBEAT: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(50);
const RETRY: Duration = Duration::from_secs(1);

/// The part of metaphid that writes: it runs the turns that this process
/// queues, and helps to summarize. The rest reads what it stores.
pub struct Engine {
    location: Location,
    store: Store,
    owner: ProcessId,
    quit: Arc<AtomicBool>,
    fault: Arc<Mutex<Option<String>>>,
    threads: Vec<JoinHandle<()>>,
}

impl Engine {
    pub fn start(location: Location, claude: Claude) -> Result<Self> {
        let mut store = Store::open(&location)?;
        let pid = std::process::id();
        let (owner, dead) = store.write(|tx| {
            let dead = registry::reap(tx)?;
            Ok((registry::join(tx, pid)?, dead))
        })?;
        remove_scratch(&location, &dead);
        let mut engine = Self {
            store,
            owner,
            quit: Arc::new(AtomicBool::new(false)),
            fault: Arc::default(),
            threads: Vec::new(),
            location,
        };

        let location = engine.location.clone();
        let quit = Arc::clone(&engine.quit);
        engine.spawn(move |store| heartbeat(store, &location, owner, &quit));
        let runner = Runner {
            owner,
            harness: Arc::new(claude.clone()) as Arc<dyn Harness>,
            memory: memory_server(&engine.location)?,
            scratch: scratch(&engine.location, owner),
            quit: Arc::clone(&engine.quit),
        };
        engine.spawn(move |store| runner.run(store));
        let compactor = Compactor {
            location: engine.location.clone(),
            owner,
            claude,
            quit: Arc::clone(&engine.quit),
        };
        engine.spawn(move |store| compactor.run(store));
        Ok(engine)
    }

    /// Runs `work` on a thread with its own connection. An error is shown to
    /// the user, and the work starts again: all its state is in the store.
    fn spawn(&mut self, work: impl Fn(&mut Store) -> Result<()> + Send + 'static) {
        let (location, quit) = (self.location.clone(), Arc::clone(&self.quit));
        let fault = Arc::clone(&self.fault);
        self.threads.push(std::thread::spawn(move || {
            while !quit.load(Ordering::Relaxed) {
                let result = Store::open(&location).and_then(|mut store| work(&mut store));
                if let Err(error) = result {
                    *fault.lock().unwrap() = Some(format!("{error:#}"));
                    std::thread::sleep(RETRY);
                }
            }
        }));
    }

    pub fn enqueue(&mut self, text: &str, cwd: &str) -> Result<TurnId> {
        let owner = self.owner;
        self.store.write(|tx| turn::enqueue(tx, owner, text, cwd))
    }

    /// Stops the running turn of the namespace, whichever window runs it.
    pub fn request_stop(&mut self) -> Result<bool> {
        self.store.write(|tx| turn::request_stop(tx))
    }

    pub fn is_busy(&mut self) -> Result<bool> {
        let owner = self.owner;
        self.store.read(|tx| turn::is_busy(tx, owner))
    }

    /// The last error of a background thread, once.
    pub fn take_fault(&self) -> Option<String> {
        self.fault.lock().unwrap().take()
    }

    fn close(&mut self) -> Result<()> {
        self.quit.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        let owner = self.owner;
        self.store
            .write(|tx| registry::retire(tx, owner, &Ending::WindowClosed))?;
        remove_scratch(&self.location, &[owner]);
        Ok(())
    }
}

/// Stops the turn that runs here and leaves the namespace in order.
impl Drop for Engine {
    fn drop(&mut self) {
        // If this fails, the next process to look finds this one dead.
        let _ = self.close();
    }
}

fn heartbeat(
    store: &mut Store,
    location: &Location,
    owner: ProcessId,
    quit: &AtomicBool,
) -> Result<()> {
    let pid = std::process::id();
    let mut last = Instant::now();
    // After the computer slept, every heartbeat is old. Give the others time
    // to beat again before judging them.
    let mut judge_from = Instant::now();
    while !quit.load(Ordering::Relaxed) {
        if last.elapsed() >= HEARTBEAT {
            let before = registry::last_beat(store, owner)?;
            last = Instant::now();
            store.write(|tx| registry::beat(tx, owner, pid))?;
            let silent = before.is_none_or(|beat| crate::store::now_ms() - beat > 5_000);
            if silent {
                judge_from = last + Duration::from_millis(registry::STALE_MS as u64);
            }
            if last >= judge_from {
                let dead = store.write(|tx| registry::reap(tx))?;
                remove_scratch(location, &dead);
            }
        }
        std::thread::sleep(POLL);
    }
    Ok(())
}

/// Named after its process, so that others can tell when it is a leftover.
fn scratch(location: &Location, owner: ProcessId) -> PathBuf {
    location
        .dir()
        .join(format!("{}.{owner}.prompt", location.namespace()))
}

fn remove_scratch(location: &Location, dead: &[ProcessId]) {
    for owner in dead {
        let _ = std::fs::remove_file(scratch(location, *owner));
    }
}

fn memory_server(location: &Location) -> Result<MemoryServer> {
    let dir = location.dir().to_str();
    let dir = dir.ok_or_else(|| anyhow::anyhow!("the data directory is not valid UTF-8"))?;
    let namespace = location.namespace().to_string();
    Ok(MemoryServer {
        command: std::env::current_exe()?,
        args: vec!["mcp".to_owned(), "--namespace".to_owned(), namespace],
        env: vec![("METAPHID_DIR".to_owned(), dir.to_owned())],
    })
}
