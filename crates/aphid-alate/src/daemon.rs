//! The loop that keeps an alate awake.
//!
//! It is the coding agent's loop with the terminal taken out, a clock put in,
//! and one conversation grown into several. Every session runs on its own task
//! and hands its agent back when the run ends; the loop meanwhile serves
//! terminals, ticks the plugins and watches the time.
//!
//! It does not run on [`aphid_code::tui::runtime`], as the three terminals do.
//! That loop waits on a channel and up to three clocks; this one also waits on
//! a [`JoinSet`](tokio::task::JoinSet) of running sessions, and the same set is
//! read by the code that would be its update.
//!
//! Five things put words to an alate, and each says which conversation it means:
//!
//! - a terminal, into the session it is watching;
//! - a rhai plugin calling `prompt`, into the resident session;
//! - the heartbeat, into the resident session;
//! - a cron job, into a session opened for it, which is why a job never lands
//!   in the middle of what somebody was saying;
//! - a follow-up, into the session that made it, or as a job when that one has
//!   closed.
//!
//! None of them starts a run. Each puts an event in the [`store`](crate::store),
//! and [`inbox`] starts runs from there, which is what lets the next process go
//! on from where this one stopped. What somebody must get goes the other way
//! through the same file, and [`outbox`] brings it to them.

mod inbox;
mod outbox;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aphid_agent::StreamFn;
use aphid_code::model::Catalog;
use aphid_code::plugins::scripts;
use aphid_code::scripting::{PluginHost, ScriptHost};
use aphid_code::tools::Workspace;
use chrono::{DateTime, Local};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::config::Config;
use crate::cron::{self, Crontab};
use crate::gateway::origin;
use crate::gateway::wire::{Envelope, Frame, Request};
use crate::gateway::{Event, Server};
use crate::heartbeat::Schedule;
use crate::home::Home;
use crate::memory::Memory;
use crate::sandbox::Policy as SandboxPolicy;
use crate::sessions::{Blueprint, Kind, Sessions, stored};
use crate::store::{Body, SessionId, Store};

pub use inbox::Timing;

/// How often the rhai plugins get their `on_tick`. The terminal UI's cadence,
/// for the same reason: often enough to feel live, rare enough to cost nothing.
const TICK: Duration = Duration::from_millis(250);

/// What to start an alate with.
pub struct Options {
    pub home: Home,
    pub config: Config,
    /// The model to run, when the caller already resolved one. `None` resolves
    /// it from the catalog, as the CLI does. Tests pass a dummy — the scripted
    /// backend never contacts it — so a run does not depend on the machine's
    /// `~/.aphid/models.json`.
    pub model: Option<aphid_core::Model>,
    /// Replace the provider backend. `None` talks to the real provider; tests
    /// pass a scripted one, exactly as [`HarnessOptions::stream_fn`] does.
    ///
    /// [`HarnessOptions::stream_fn`]: aphid_code::harness::HarnessOptions::stream_fn
    pub stream_fn: Option<StreamFn>,
    /// The shared, global sessions directory. Computed once at the true edge
    /// (`aphid-cli`, next to `Home::open`) rather than here, so a test that
    /// builds `Options` directly keeps its whole world in a temporary
    /// directory without ever touching `$HOME`/`$APHID_HOME`.
    pub sessions_dir: PathBuf,
}

/// Everything the loop holds between passes.
struct Alate {
    home: Home,
    server: Server,
    store: Arc<Store>,
    timing: Timing,
    /// When the finished records were last looked over.
    pruned: DateTime<Local>,
    /// What was handed to a client and is not answered for.
    flights: outbox::Flights,
    /// What the store last could not do, until it can again.
    trouble: Option<String>,
    host: Arc<PluginHost>,
    blueprint: Blueprint,
    sessions: Sessions,
    schedule: Schedule,
    crontab: cron::Shared,
    /// The open conversations, so a job can find the one that scheduled it.
    /// The gateway holds it, because the gateway is what routes into it; this
    /// is what keeps it in step.
    directory: origin::Shared,
    workspace: Workspace,
    sessions_dir: PathBuf,
    model: String,
    context_window: u32,
    thinking: Option<String>,
}

/// Run one instance until it is asked to stop.
///
/// # Errors
///
/// Fails when the model cannot be resolved, the API key is missing, the socket
/// cannot be bound — which usually means this instance is already running —
/// `alate.db` is damaged or was written by a newer aphid, or the resident
/// session cannot be opened.
pub async fn run(options: Options) -> Result<(), String> {
    run_with(options, Timing::default()).await
}

/// [`run`], with other waits. For tests, which have less time.
///
/// # Errors
///
/// As [`run`].
pub async fn run_with(options: Options, timing: Timing) -> Result<(), String> {
    // Ignored: a test that runs more than one alate in the same process calls
    // this more than once, and a second `set_global_default` must not panic.
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .try_init();

    let Options {
        home,
        config,
        model: given,
        stream_fn,
        sessions_dir,
    } = options;

    // A caller that already resolved a model — the tests — needs no catalog
    // and no `~/.aphid/models.json`.
    let catalog = Catalog::new();
    let model = match given {
        Some(model) => model,
        None => match &config.model {
            Some(name) => catalog.resolve(name).map_err(|error| error.to_string())?,
            None => catalog.default_model().ok_or_else(|| {
                "no models configured. Add one with `aphid models add <provider/model>`.".to_owned()
            })?,
        },
    };

    // A scripted backend reaches no provider, so it needs no key. Demanding one
    // would mean a test had to put a fake in the environment of the whole
    // process, which is both a lie and a race between tests.
    let api_key = match stream_fn {
        Some(_) => None,
        None => Some(api_key(&model)?),
    };

    // The workspace is the home unless the configuration points elsewhere, so a
    // fresh alate can only write inside the directory it was given.
    let sandbox = SandboxPolicy::load(&home.sandbox_file())?;
    let workspace = Workspace::with_grants(
        config
            .workspace
            .clone()
            .unwrap_or_else(|| home.root().to_path_buf()),
        sandbox.read_only.clone(),
        sandbox.read_write.clone(),
    )?;

    let launcher = crate::sandbox::prepare(&sandbox, &workspace, &config.environment)?;

    let memory = Arc::new(Mutex::new(
        Memory::open(&home.memory_dir()).map_err(|error| error.to_string())?,
    ));
    let (crontab, crontab_problems) = Crontab::open(&home.cron_file());
    let crontab = Arc::new(Mutex::new(crontab));
    let schedule = Schedule::open(
        &home.state_file(),
        &config.heartbeat,
        std::fs::read_to_string(home.heartbeat_file()).ok(),
    );

    let socket = config
        .gateway
        .socket
        .clone()
        .unwrap_or_else(|| home.socket());
    let (server, events) =
        Server::bind(&socket, Some(&home.log_file())).map_err(|error| match error.kind() {
            // The one failure with an obvious cause and an obvious fix, so it
            // gets its own sentence rather than being guessed at for every
            // other kind of failure too.
            std::io::ErrorKind::AddrInUse => format!(
                "{} is already in use — this alate is probably already running",
                socket.display()
            ),
            _ => format!("could not listen on {}: {error}", socket.display()),
        })?;
    let directory = server.directory();

    // After the bind, which only one process at a time can do. That is what
    // makes a run marked as running one that nobody is running.
    let store = Arc::new(Store::open(&home.database()).map_err(|error| error.to_string())?);

    // Once for the whole daemon, not once per session: loading the scripts
    // twice would double every hook, and the host's own session is the
    // daemon's lifetime.
    let processes = Arc::new(match launcher {
        Some(launcher) => aphid_agent::exec::Registry::with_launcher(launcher),
        None => aphid_agent::exec::Registry::new(),
    });
    let (files, discovery) = scripts::discover(&workspace, None);
    let (host, mut problems) = scripts::load_with_capabilities(
        &files,
        aphid_code::scripting::Capabilities::sandboxed(
            workspace.root(),
            sandbox.network == crate::sandbox::Network::Host,
        ),
        Arc::new(server.sink()),
        &processes,
    );
    problems.extend(discovery);

    // The tools' half of the colony, made here because the composition mounts
    // it below. The bridge's half is started after the socket is bound, later.
    #[cfg(feature = "colony")]
    let (colony, colony_outbound) = colony_handle(&config, &store);

    // One composition for the whole alate: the plugin host is shared, and a
    // tick belongs to the daemon rather than to whichever conversation is open.
    let composition = aphid_agent::rt::Composition::new();

    // Mounted once for the whole daemon, not once per session: the scripts and
    // the colony tools belong to the alate, and mounting them N times made
    // every hook and every plugin instruction repeat once per conversation.
    // They go in before `SessionStart`, so a script's
    // `session_start` hook hears the start it was written for.
    if !host.is_empty() {
        composition
            .mount(
                Arc::new(ScriptHost::new(host.clone(), &composition)),
                serde_json::Value::Null,
            )
            .map_err(|error| format!("could not mount the scripts: {error}"))?;
    }
    #[cfg(feature = "colony")]
    if let Some(colony) = &colony {
        composition
            .mount(
                Arc::new(crate::colony::ColonyComponent::new(
                    colony.clone(),
                    &composition,
                )),
                serde_json::Value::Null,
            )
            .map_err(|error| format!("could not mount the colony: {error}"))?;
    }

    composition.bus.emit(&mut aphid_code::events::SessionStart(
        aphid_code::events::Session {
            id: None,
            path: None,
            reason: "new".to_owned(),
            restored: 0,
        },
    ));

    let blueprint = Blueprint {
        composition: composition.clone(),
        home: home.clone(),
        config: config.clone(),
        model: model.clone(),
        api_key,
        workspace: workspace.clone(),
        sessions_dir: sessions_dir.clone(),
        publisher: server.publisher(),
        outbox: server.outbox(store.clone()),
        inbox: server.inbox(store.clone()),
        memory,
        crontab: crontab.clone(),
        stream_fn,
        processes,
        permissions: Blueprint::permissions(
            &config,
            server.confirmer(store.clone(), timing.question),
        ),
        #[cfg(feature = "colony")]
        colony: colony.clone(),
    };

    let mut alate = Alate {
        model: model.id.to_string(),
        context_window: model.context_window,
        thinking: config
            .thinking
            .map(|level| format!("{level:?}").to_lowercase()),
        home,
        server,
        store,
        timing,
        pruned: Local::now(),
        flights: outbox::Flights::default(),
        trouble: None,
        host: host.clone(),
        blueprint,
        sessions: Sessions::new(),
        schedule,
        crontab,
        directory,
        workspace,
        sessions_dir,
    };

    // Before any client is served: a chat that attaches finds the session it
    // left, and does not get a new one beside it. The resident session is there
    // afterwards, which the heartbeat wakes into and which outlives every
    // terminal.
    alate.recover()?;

    for problem in problems
        .iter()
        .map(ToString::to_string)
        .chain(crontab_problems)
    {
        tracing::warn!(problem = %problem, "startup problem");
        alate
            .server
            .send(Envelope::daemon(Frame::Notice { text: problem }));
    }

    // Said here and not by the caller, because here is where it becomes true:
    // the socket is bound and the resident session exists.
    let name = alate.home.name();
    eprintln!(
        "aphid: {name} is awake in {}\naphid: attach with `aphid alate attach --name {name}`",
        alate.home.root().display()
    );
    tracing::info!(name = %name, home = %alate.home.root().display(), "daemon awake");

    // A second client on the same socket, when one is asked for. It is started
    // here because here is where the socket is bound; the loop below neither
    // knows about it nor waits on it.
    // The transcriber first: the bridge is only its first caller, and the
    // model behind it is fetched whether a bot is configured or not.
    #[cfg(feature = "voice")]
    let (voice, voice_tasks) = transcriber(&config, &alate.server);
    // Nothing asks it anything in a build with no client that carries audio.
    // The model is still fetched and held, so turning the bridge on is the
    // only step left.
    #[cfg(all(feature = "voice", not(feature = "telegram")))]
    let _ = &voice;
    #[cfg(feature = "telegram")]
    let telegram = telegram_bridge(
        &config,
        &socket,
        &alate.server,
        #[cfg(feature = "voice")]
        voice,
    );
    #[cfg(feature = "colony")]
    let colony_bridge = colony_bridge(
        &config,
        &socket,
        &alate.server,
        alate.home.name(),
        colony,
        colony_outbound,
        alate.store.clone(),
    );
    #[cfg(not(feature = "colony"))]
    if config.gateway.colony.is_some() {
        tracing::warn!("colony configured but this build has no colony feature");
        alate.server.send(Envelope::daemon(Frame::Notice {
            text: "gateway.colony is set, but this build has no colony in it; \
                   build with `--features colony`"
                .to_owned(),
        }));
    }

    #[cfg(not(feature = "voice"))]
    if config.voice.is_some() {
        tracing::warn!("voice configured but this build has no voice feature");
        alate.server.send(Envelope::daemon(Frame::Notice {
            text: "voice is set, but this build does not listen; \
                   build with `--features voice`"
                .to_owned(),
        }));
    }

    #[cfg(not(feature = "telegram"))]
    if config.gateway.telegram.is_some() {
        tracing::warn!("telegram configured but this build has no telegram feature");
        alate.server.send(Envelope::daemon(Frame::Notice {
            text: "gateway.telegram is set, but this build has no Telegram in it; \
                   build with `--features telegram`"
                .to_owned(),
        }));
    }

    drive(&mut alate, events).await;

    #[cfg(feature = "telegram")]
    if let Some(telegram) = telegram {
        telegram.abort();
    }
    #[cfg(feature = "colony")]
    if let Some(colony) = colony_bridge {
        colony.abort();
    }
    #[cfg(feature = "voice")]
    for task in voice_tasks {
        task.abort();
    }
    alate.sessions.shutdown();
    alate
        .blueprint
        .composition
        .bus
        .emit(&mut aphid_code::events::SessionEnd(
            aphid_code::events::Session {
                id: None,
                path: None,
                reason: "end".to_owned(),
                restored: 0,
            },
        ));
    alate.host.flush();
    Ok(())
}

impl Alate {
    /// Tell everybody a session started, and enter it in the directory.
    ///
    /// The directory is what turns a job's recorded address back into a live
    /// conversation, so it is kept in step here rather than anywhere else: this
    /// is already the one place a session becomes public.
    fn opened(&self, id: &str) {
        if let Some(session) = self.sessions.get(id) {
            let label = session.kind.label();
            tracing::info!(session = %id, kind = %label, "session opened");
            origin::write(&self.directory).opened(id, &label);
            self.server.send(Envelope::daemon(Frame::SessionOpened {
                info: session.info(),
            }));
        }
    }

    /// Where the session `id` is written, and the message its replay ends at.
    ///
    /// An open session replays its own branch, which ends where it will write
    /// next: its file can hold branches that other sessions write. A stored
    /// one replays its head, or with `<session>:<message>`, the newest branch
    /// under that message. Says why to `connection` when there is no such
    /// session or message.
    fn locate(&self, connection: u64, id: &str) -> Option<(PathBuf, Option<String>)> {
        if let Some(session) = self.sessions.get(id) {
            return session.path().map(|path| (path, session.tip()));
        }
        let say = |text: String| {
            self.server
                .reply(connection, Envelope::daemon(Frame::Notice { text }));
        };
        // `<session>:<message>`, where the session is open or stored.
        let (source, node) = match aphid_code::session::split_address(id) {
            (source, Some(node)) if self.file_of(source).is_some() => (source, Some(node)),
            _ => (id, None),
        };
        let Some(path) = self.file_of(source) else {
            say(format!("there is no session {id}"));
            return None;
        };
        let at = match node {
            Some(node) => {
                let leaf = aphid_code::session::read(&path).ok().and_then(|contents| {
                    let node = contents.resolve(node)?;
                    contents.newest_leaf_under(&node)
                });
                if leaf.is_none() {
                    say(format!("there is no message {node} in {source}"));
                    return None;
                }
                leaf
            }
            None => None,
        };
        Some((path, at))
    }

    /// The file of the session `<session>` in an address, open or stored.
    fn file_of(&self, session: &str) -> Option<PathBuf> {
        self.sessions
            .get(session)
            .and_then(crate::sessions::Session::path)
            .or_else(|| {
                aphid_code::session::resolve(&self.sessions_dir, session).map(|found| found.path)
            })
    }

    /// Every open session and the newest stored ones, with their branches.
    fn tree(&self, connection: u64) {
        let mut sessions = Vec::new();
        for info in self.sessions.list() {
            let Some(session) = self.sessions.get(&info.id) else {
                continue;
            };
            let Some(mut tree) = session
                .path()
                .and_then(|path| aphid_code::session::Tree::read(&path).ok())
            else {
                continue;
            };
            // Its own branch, not the file's last writer's.
            tree.head = session.tip();
            let mut view = tree.view();
            if info.running
                && let Some(turn) = view.turns.iter_mut().find(|turn| turn.is_head)
            {
                turn.running = true;
            }
            sessions.push(crate::gateway::wire::TreeInfo {
                id: info.id,
                live: true,
                view,
            });
        }
        for summary in aphid_code::session::list_for(&self.sessions_dir, self.workspace.root())
            .into_iter()
            .filter(|summary| !self.sessions.contains(&summary.header.id))
            .take(crate::sessions::RECENT)
        {
            if let Ok(tree) = aphid_code::session::Tree::read(&summary.path) {
                sessions.push(crate::gateway::wire::TreeInfo {
                    id: summary.header.id,
                    live: false,
                    view: tree.view(),
                });
            }
        }
        self.server
            .reply(connection, Envelope::daemon(Frame::Tree { sessions }));
    }

    /// Start a branch at `<session>:<message>` in a new session, and point
    /// `connection` at it.
    fn fork(&mut self, connection: u64, address: &str) {
        let say = |alate: &Self, text: String| {
            alate
                .server
                .reply(connection, Envelope::daemon(Frame::Notice { text }));
        };
        let (source, Some(node)) = aphid_code::session::split_address(address) else {
            say(
                self,
                "name a message to fork at: <session>:<message>".to_owned(),
            );
            return;
        };
        if self
            .sessions
            .get(source)
            .is_some_and(|session| session.info().running)
        {
            say(
                self,
                format!("{source} is running: wait for it to end, or cancel it"),
            );
            return;
        }
        let Some(path) = self.file_of(source) else {
            say(self, format!("there is no session {source}"));
            return;
        };
        let Some((file, node)) = aphid_code::session::read(&path)
            .ok()
            .and_then(|contents| Some((contents.header.id.clone(), contents.resolve(node)?)))
        else {
            say(self, format!("there is no message {node} in {source}"));
            return;
        };

        // The id names where the branch came from; a second fork at the same
        // message gets a number.
        let mut id = format!("{file}:{node}");
        let mut count = 2;
        while self.sessions.contains(&id) {
            id = format!("{file}:{node}.{count}");
            count += 1;
        }
        let kind = self.attached(connection);
        let resume = aphid_code::session::Resume {
            path,
            at: Some(node.clone()),
        };
        let mut session = match self
            .blueprint
            .open_at(kind, Some(connection), Some((&resume, &id)))
        {
            Ok(session) => session,
            Err(error) => {
                say(self, error);
                return;
            }
        };
        let prefill = match session.checkout(&node, aphid_code::session::Move::Fork) {
            Ok(done) => done.prefill,
            Err(error) => {
                say(self, error);
                return;
            }
        };
        if let Err(error) = self.admit(session) {
            say(self, error);
            return;
        }
        self.watch(connection, &id);
        if let Some(text) = prefill {
            self.server
                .reply(connection, Envelope::from(&id, Frame::Prefill { text }));
        }
    }

    /// Name the branch that holds `<session>:<message>`.
    fn rename(&self, connection: u64, address: &str, text: &str) {
        let say = |text: String| {
            self.server
                .reply(connection, Envelope::daemon(Frame::Notice { text }));
        };
        let (source, Some(node)) = aphid_code::session::split_address(address) else {
            say("name a message: <session>:<message>".to_owned());
            return;
        };
        let Some(path) = self.file_of(source) else {
            say(format!("there is no session {source}"));
            return;
        };
        let start = aphid_code::session::Tree::read(&path)
            .ok()
            .and_then(|tree| {
                let view = tree.view();
                view.branch_start_of(node).map(|turn| turn.id.clone())
            });
        let Some(start) = start else {
            say(format!("there is no prompt {node} in {source}"));
            return;
        };
        match aphid_code::session::append_label(&path, &start, text) {
            Ok(()) => say(format!("the branch is now “{text}”")),
            Err(error) => say(format!("could not name the branch: {error}")),
        }
    }

    /// The kind of session a connection gets.
    fn attached(&self, connection: u64) -> Kind {
        Kind::Attached {
            channel: self.server.channel(connection),
            attachments: self.server.attachment_sender(connection).is_some(),
            durable: self.server.durable(connection),
        }
    }

    /// Open a session, announce it, and give back its id.
    fn open(&mut self, kind: Kind, owner: Option<u64>) -> Option<String> {
        let opened = self.blueprint.open(kind, owner).and_then(|session| {
            let id = session.id.clone();
            self.admit(session).map(|()| id)
        });
        match opened {
            Ok(id) => Some(id),
            Err(error) => {
                self.server
                    .send(Envelope::daemon(Frame::Notice { text: error }));
                None
            }
        }
    }

    /// Close a session, with its run and with what waits for it.
    fn close(&mut self, id: &str) {
        let closed = self.store.close(&SessionId::new(id));
        if let Some(cancelled) = self.kept(closed)
            && cancelled > 0
        {
            tracing::info!(session = %id, cancelled, "waiting events cancelled");
        }
        if self.sessions.close(id).is_some() {
            tracing::info!(session = %id, "session closed");
            origin::write(&self.directory).closed(id);
            self.server
                .send(Envelope::daemon(Frame::SessionClosed { id: id.to_owned() }));
        }
    }

    /// The session a new connection starts in.
    ///
    /// A client gets a conversation of its own, so two people attached are not
    /// typing into one transcript. It is named after whatever the client said
    /// it was, so a listing tells a terminal from a chat. A durable client gets
    /// the one it left, when that still has work in it.
    fn enter(&mut self, connection: u64) -> Option<String> {
        let kind = self.attached(connection);
        if let Kind::Attached {
            channel: Some(channel),
            durable: true,
            ..
        } = &kind
            && let Some(id) = self.sessions.adoptable(channel)
        {
            let session = self.sessions.get_mut(&id)?;
            session.owner.set(Some(connection));
            session.held = None;
            tracing::info!(connection, session = %id, "session taken up again");
            return Some(id);
        }
        self.open(kind, Some(connection))
    }

    /// Replay a session to one terminal, live or stored, and point it there.
    ///
    /// The same path for both: a running session's transcript is the same shape
    /// as a finished one's, so there is one way to draw a conversation and no
    /// second one to keep in step.
    fn watch(&self, connection: u64, id: &str) {
        let Some((path, at)) = self.locate(connection, id) else {
            return;
        };

        self.server.watch(connection, id);
        self.server.reply(
            connection,
            Envelope::from(id, Frame::HistoryStart { id: id.to_owned() }),
        );

        match aphid_code::session::load_at(&path, at.as_deref()) {
            Ok((_header, transcript)) => {
                for frame in replay(&transcript) {
                    self.server.reply(connection, Envelope::from(id, frame));
                }
            }
            Err(error) => self.server.reply(
                connection,
                Envelope::from(
                    id,
                    Frame::Notice {
                        text: format!("could not read {}: {error}", path.display()),
                    },
                ),
            ),
        }

        self.server.reply(
            connection,
            Envelope::from(id, Frame::HistoryEnd { id: id.to_owned() }),
        );
    }
}

/// The loop.
async fn drive(alate: &mut Alate, mut events: UnboundedReceiver<Event>) {
    // Armed only when a plugin is waiting on it, so an instance with no scripts
    // pays for no timer. An `interval` and not a fresh `sleep`: a sleep built
    // inside `select!` restarts whenever another branch wins.
    // Armed only when something is listening. Unlike the version this replaces
    // that is not settled once: a plugin loaded by `/reload` starts the timer,
    // and one unloaded stops it.
    let bus = std::sync::Arc::clone(&alate.blueprint.composition.bus);
    let ticked = bus
        .has_listeners::<aphid_code::events::Tick>()
        .then_some(bus);
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut clock = tokio::time::interval(alate.timing.clock);
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        // Every session that can run, runs. This is what makes a job concurrent
        // with a conversation: a long turn in one session holds up nothing in
        // another.
        //
        // No start of a run is announced here. The gateway component reports
        // the turn from inside the run, and a frame sent here as well would be
        // the same news twice — on the wire and in `alate.log`.
        alate.questions();
        alate.pump();
        alate.deliver();
        let alarm = alate.alarm();

        tokio::select! {
            ended = alate.sessions.finished() => alate.finish(ended),
            event = events.recv() => match event {
                // The listener is gone, which is the daemon shutting down.
                None => break,
                Some(event) => handle(alate, event),
            },
            // Dispatched off the loop: a hook that reaches for `exec` blocks the
            // plugin worker, and the loop that serves terminals must not wait on
            // that. A plugin's `prompt` arrives through the sink, so nothing is
            // lost by not awaiting the tick.
            _ = ticker.tick(), if ticked.is_some() => {
                let bus = ticked.clone().expect("only polled while some");
                tokio::task::spawn_blocking(move || {
                    bus.emit(&mut aphid_code::events::Tick);
                });
            }
            _ = clock.tick() => alate.wake(),
            () = tokio::time::sleep(alarm.unwrap_or_default()), if alarm.is_some() => {}
            () = shutdown() => break,
        }
    }
}

/// What a terminal asked for.
fn handle(alate: &mut Alate, event: Event) {
    match event {
        Event::Opened { connection } => {
            let channel = alate.server.channel(connection);
            tracing::info!(connection, channel = ?channel, "client connected");
            let Some(id) = alate.enter(connection) else {
                return;
            };
            alate.server.watch(connection, &id);
            // In an envelope naming the session, which is how the terminal
            // learns which conversation is its own.
            alate.server.reply(
                connection,
                Envelope::from(
                    &id,
                    Frame::Hello {
                        instance: alate.home.name().to_owned(),
                        model: alate.model.clone(),
                        context_window: alate.context_window,
                        thinking: alate.thinking.clone(),
                    },
                ),
            );
            if let Some(channel) = channel
                && alate.server.durable(connection)
            {
                alate.ask_again(connection, &id, &channel);
            }
            let shown = alate.server.show(connection);
            alate.kept(shown);
        }
        Event::Closed { connection } => {
            tracing::info!(connection, "client disconnected");
            alate.lost(connection);
            for id in alate.sessions.owned_by(connection) {
                alate.left(&id);
            }
        }
        Event::Said { plugin, text } => alate.plugin(plugin, text),
        // The loop looks at the outbox after everything it hears.
        Event::Posted => {}
        Event::Scheduled => alate.rescheduled(),
        Event::Asked {
            connection,
            session,
            request,
        } => match request {
            Request::Prompt { text, key, gather } => {
                alate.said(
                    connection,
                    session.as_deref(),
                    Body::Text(text),
                    key,
                    gather,
                );
            }
            Request::Recording { key, file } => {
                let body = Body::Recording { file };
                alate.said(connection, session.as_deref(), body, Some(key), false);
            }
            Request::RecordingResult { key, heard } => {
                alate.heard(connection, session.as_deref(), &key, heard);
            }
            Request::Delivered {
                key,
                error,
                permanent,
                retry_after,
            } => alate.answered(&key, outbox::Answer::new(error, permanent, retry_after)),
            Request::Cancel => {
                if let Some(id) = session {
                    alate.cancel(&id);
                }
            }
            Request::Watch { id } => alate.watch(connection, &id),
            Request::Tree => alate.tree(connection),
            Request::Fork { id } => alate.fork(connection, &id),
            Request::Rename { id, text } => alate.rename(connection, &id, &text),
            Request::Sessions => {
                let live = alate.sessions.list();
                let stored = stored(&alate.workspace, &alate.sessions_dir, &alate.sessions);
                alate.server.reply(
                    connection,
                    Envelope::daemon(Frame::Sessions { live, stored }),
                );
            }
            Request::New => {
                let kind = alate.attached(connection);
                let before = alate.sessions.owned_by(connection);
                let durable = matches!(kind, Kind::Attached { durable: true, .. });
                let Some(id) = alate.open(kind, Some(connection)) else {
                    return;
                };
                alate.watch(connection, &id);
                // A bridge stays attached for days, so what it leaves is over
                // as soon as nothing is going on there. A terminal can go back
                // to a session it had, until it detaches.
                if durable {
                    for old in before {
                        alate.release(&old);
                    }
                }
            }
            // Both answered inside the server: an answer belongs to the tool
            // waiting on it, and an attach has already been turned into
            // `Event::Opened`.
            Request::Answer { .. } | Request::AttachmentResult { .. } | Request::Attach { .. } => {}
        },
    }
}

/// A stored conversation, as the frames that would have drawn it.
///
/// System messages are left out: the prompt, the recalled facts and the map of
/// the memory are how the agent was set up, not what was said.
fn replay(transcript: &aphid_core::Transcript) -> Vec<Frame> {
    use aphid_core::{ContentRef, Role};

    let mut frames = Vec::new();
    for message in transcript.iter() {
        match message.role() {
            Role::System => {}
            Role::User => {
                let text: String = message
                    .content()
                    .filter_map(|content| match content {
                        ContentRef::Text(text) => Some(text.text().to_owned()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    frames.push(Frame::Prompt { text });
                }
            }
            Role::Assistant => {
                for content in message.content() {
                    match content {
                        ContentRef::Text(text) if !text.text().is_empty() => {
                            frames.push(Frame::Text {
                                text: text.text().to_owned(),
                            });
                        }
                        ContentRef::Thinking(thinking) if !thinking.text().is_empty() => {
                            frames.push(Frame::Thinking {
                                text: thinking.text().to_owned(),
                            });
                        }
                        ContentRef::ToolCall(call) => frames.push(Frame::ToolCall {
                            id: call.id().to_owned(),
                            name: call.name().to_owned(),
                            arguments: call.arguments_raw().to_owned(),
                        }),
                        _ => {}
                    }
                }
            }
            Role::ToolResult => {
                let text: String = message
                    .content()
                    .filter_map(|content| match content {
                        ContentRef::Text(text) => Some(text.text().to_owned()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let meta = message.tool_result();
                frames.push(Frame::ToolResult {
                    id: meta
                        .map(|meta| meta.tool_call_id.to_string())
                        .unwrap_or_default(),
                    name: meta
                        .map(|meta| meta.tool_name.to_string())
                        .unwrap_or_default(),
                    text,
                    is_error: meta.is_some_and(|meta| meta.is_error),
                    details: None,
                });
            }
        }
    }
    frames
}

/// Resolves when the process is asked to stop.
///
/// Both signals, because an alate is as likely to be stopped by a service
/// manager as by somebody at a keyboard.
async fn shutdown() {
    let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(term) => term,
        // With no way to listen, waiting for ever is right: the loop's other
        // branches still work, and the process can still be killed.
        Err(_) => return std::future::pending().await,
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

/// Start the Telegram bridge, when the configuration asks for one.
///
/// Every way this can fail is reported and shrugged off. A bot with no token is
/// a reason to have no bot, not a reason for the alate not to wake up: the
/// socket works, a terminal works, and the sentence saying why is on the wire
/// and in `alate.log`.
#[cfg(feature = "telegram")]
fn telegram_bridge(
    config: &Config,
    socket: &std::path::Path,
    server: &Server,
    #[cfg(feature = "voice")] voice: Option<crate::voice::TranscribeFn>,
) -> Option<tokio::task::JoinHandle<()>> {
    let wanted = config.gateway.telegram.as_ref()?;
    let notices = server.publisher();

    let poll = match wanted.interval() {
        Ok(poll) => poll,
        Err(why) => {
            tracing::error!(%why, "telegram: bad poll interval");
            notices.send(Frame::Notice {
                text: format!("telegram: {why}"),
            });
            return None;
        }
    };

    let token = match std::env::var(&wanted.token_env) {
        Ok(token) if !token.is_empty() => token,
        _ => {
            tracing::error!(env = %wanted.token_env, "telegram: bot token not set");
            notices.send(Frame::Notice {
                text: format!(
                    "telegram: {} is not set, and the bot needs it",
                    wanted.token_env
                ),
            });
            return None;
        }
    };

    let api = match crate::telegram::Live::new(
        wanted.api.as_deref().unwrap_or(crate::telegram::API),
        &token,
        poll,
    ) {
        Ok(api) => api,
        Err(why) => {
            tracing::error!(%why, "telegram: could not start api client");
            notices.send(Frame::Notice {
                text: format!("telegram: {why}"),
            });
            return None;
        }
    };

    // Said out loud, because a bot that answers every chat with a refusal looks
    // broken and is only unconfigured.
    if wanted.chats.is_empty() {
        tracing::warn!("telegram: chats allow-list is empty");
        notices.send(Frame::Notice {
            text: "telegram: gateway.telegram.chats is empty, so every chat is refused. \
                   A refused chat is told the id to add."
                .to_owned(),
        });
    }

    tracing::info!("telegram bridge started");
    Some(crate::telegram::spawn(crate::telegram::Bridge {
        socket: socket.to_path_buf(),
        config: wanted.clone(),
        api: Arc::new(api),
        notices: server.publisher(),
        #[cfg(feature = "voice")]
        voice,
    }))
}

/// Start the transcriber, when the configuration asks for one.
///
/// The model is looked for on the disk and fetched in the background when it
/// is not there. Never on the first recording: 670 MB is minutes, and a chat
/// that sends a voice message must not sit there watching an alate that looks
/// broken. Everything about it is reported and shrugged off, in the manner of
/// [`telegram_bridge`] — an alate with no transcriber is an alate that does
/// not listen, and not one that fails to wake up.
#[cfg(feature = "voice")]
fn transcriber(
    config: &Config,
    server: &Server,
) -> (
    Option<crate::voice::TranscribeFn>,
    Vec<tokio::task::JoinHandle<()>>,
) {
    let Some(wanted) = config.voice.as_ref() else {
        return (None, Vec::new());
    };
    let notices = server.publisher();

    let longest = match wanted.limit() {
        Ok(longest) => longest,
        Err(why) => {
            tracing::error!(%why, "voice: bad length");
            notices.send(Frame::Notice {
                text: format!("voice: {why}"),
            });
            return (None, Vec::new());
        }
    };
    let patience = match wanted.patience() {
        Ok(patience) => patience,
        Err(why) => {
            tracing::error!(%why, "voice: bad idle time");
            notices.send(Frame::Notice {
                text: format!("voice: {why}"),
            });
            return (None, Vec::new());
        }
    };

    let files = crate::voice::Files::new(wanted.directory());
    let mut tasks = Vec::new();

    match (files.state(), wanted.download) {
        (crate::voice::State::Ready, _) => {
            tracing::info!(directory = %files.directory().display(), "voice: model found");
        }
        (_, true) => {
            let megabytes = crate::voice::Files::size() / 1_000_000;
            let directory = files.directory().display().to_string();
            tracing::info!(directory, megabytes, "voice: fetching model");
            notices.send(Frame::Notice {
                text: format!(
                    "voice: fetching the transcription model, {megabytes} MB, into {directory}.                      This happens once, and the alate works as usual meanwhile."
                ),
            });
            let getting = files.clone();
            tasks.push(tokio::spawn(async move {
                match getting.fetch().await {
                    Ok(()) => {
                        tracing::info!("voice: model ready");
                        notices.send(Frame::Notice {
                            text: "voice: the transcription model is ready".to_owned(),
                        });
                    }
                    Err(why) => {
                        tracing::error!(%why, "voice: model not fetched");
                        notices.send(Frame::Notice {
                            text: format!("voice: {why}"),
                        });
                    }
                }
            }));
        }
        (_, false) => {
            tracing::warn!(directory = %files.directory().display(), "voice: no model, and download is off");
            notices.send(Frame::Notice {
                text: format!(
                    "voice: there is no model in {} and voice.download is false,                      so recordings cannot be read",
                    files.directory().display()
                ),
            });
        }
    }

    let voice = crate::voice::Voice::new(files, longest);
    tasks.push(voice.keep(patience));
    tracing::info!("voice started");
    (Some(Arc::new(voice) as crate::voice::TranscribeFn), tasks)
}

/// The API key for a model, from the variable it names.
fn api_key(model: &aphid_core::Model) -> Result<String, String> {
    let variable = model
        .api_key_env
        .as_deref()
        .unwrap_or(aphid_core::providers::deepseek::API_KEY_ENV);
    match std::env::var(variable) {
        Ok(key) if !key.is_empty() => Ok(key),
        _ => Err(format!("{variable} is not set, and {} needs it", model.id)),
    }
}

/// The tools' half of a colony.
///
/// Made whether or not a colony is configured, because the alternative is a
/// `None` threaded through every session for a feature that is off. With no
/// bridge on the other end the tools answer "the colony bridge has stopped",
/// which is true and is what a model needs to hear.
#[cfg(feature = "colony")]
fn colony_handle(
    config: &Config,
    store: &Arc<Store>,
) -> (
    Option<crate::colony::Shared>,
    tokio::sync::mpsc::UnboundedReceiver<crate::colony::Outbound>,
) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let wanted = config.gateway.colony.as_ref();

    let colony = wanted.and_then(|wanted| match crate::colony::keys(&wanted.key_env) {
        Ok(keys) => Some(Arc::new(crate::colony::Colony::new(
            sender,
            keys.public_key(),
            store.clone(),
        ))),
        Err(why) => {
            tracing::error!(%why, "colony: no key");
            None
        }
    });
    (colony, receiver)
}

/// The bridge's half.
///
/// Every failure here is a notice and a `None`, never a stop: a colony with no
/// relay is a reason to have no colony, not a reason for the alate not to wake
/// up. The same rule [`telegram_bridge`] follows.
#[cfg(feature = "colony")]
fn colony_bridge(
    config: &Config,
    socket: &std::path::Path,
    server: &Server,
    name: &str,
    colony: Option<crate::colony::Shared>,
    outbound: tokio::sync::mpsc::UnboundedReceiver<crate::colony::Outbound>,
    store: Arc<Store>,
) -> Option<tokio::task::JoinHandle<()>> {
    let wanted = config.gateway.colony.as_ref()?;
    let notices = server.publisher();

    let Some(colony) = colony else {
        notices.send(Frame::Notice {
            text: format!(
                "colony: {} is not set, and this agent needs a key to talk with",
                wanted.key_env
            ),
        });
        return None;
    };

    let keys = match crate::colony::keys(&wanted.key_env) {
        Ok(keys) => keys,
        Err(why) => {
            notices.send(Frame::Notice {
                text: format!("colony: {why}"),
            });
            return None;
        }
    };

    if let Err(why) = wanted.interval() {
        notices.send(Frame::Notice {
            text: format!("colony: {why}"),
        });
        return None;
    }

    let url = wanted.relay.clone();
    let connect: crate::colony::Connect = Arc::new(move || {
        let url = url.clone();
        Box::pin(async move {
            crate::colony::Live::connect(&url)
                .await
                .map(|live| Arc::new(live) as crate::colony::RelayFn)
        })
    });

    tracing::info!(relay = %wanted.relay, "colony bridge started");
    Some(crate::colony::spawn(crate::colony::Bridge {
        socket: socket.to_path_buf(),
        config: wanted.clone(),
        keys,
        name: wanted.name.clone().unwrap_or_else(|| name.to_owned()),
        connect,
        notices,
        colony,
        outbound,
        store,
    }))
}
