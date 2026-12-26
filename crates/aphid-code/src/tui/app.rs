//! The app: state, the command set, and the loop that drives both.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::scripting::{
    Action as PluginAction, Job as PluginJob, Placement, PluginHub, Report as PluginReport, Side,
    SurfaceAction, SurfaceEvent,
};
use aphid_agent::{Agent, AgentHandle, exec};
use aphid_core::{Model, ThinkingLevel, Transcript};
use compact_str::CompactString;
use ratatui::Frame;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;

use aphid_core::InputModalities;

use crate::harness::{self, Harness, HarnessOptions};
use crate::model::{Catalog, ResolveError, clamp_thinking};
use crate::plugins::permissions::{Decision, PermissionGate, Permissions};
use crate::plugins::scripts;
use crate::session::{self, SessionComponent, sessions_dir};
use crate::skills::{self, Skill};
use crate::tools::Workspace;
use crate::tui::clipboard::{self, Copied};
use crate::tui::effect::Effect;
use crate::tui::event::{UiComponent, UiConfirmer, UiSink, spawn_input_thread};
use crate::tui::input::{Action, Input};
use crate::tui::modal::{Confirm, Modal};
use crate::tui::msg::Msg;
use crate::tui::picker::{Picker, Row};
use crate::tui::render;
use crate::tui::runtime::{
    self, Answers, Cmd, Draw, Effects, Hub, Program, Subs, Timer, restore, setup,
};
use crate::tui::scrollback::{Scrollback, one_line};
use crate::tui::select::{Selection, Spot};
use crate::tui::status::Status;
use crate::tui::surface::{Panes, SurfaceLayer};

/// How often the screen is repainted while something is happening.
const FRAME: Duration = Duration::from_millis(33);

/// How often a plugin's `on_tick` runs.
///
/// Fast enough that a plugin watching something outside the session feels
/// immediate, slow enough that a hook doing real work has finished before the
/// next one is due.
const TICK: Duration = Duration::from_millis(250);

/// How often the process list is redrawn while it is open. It counts in
/// seconds, so this is as often as it can possibly need.
const PS_REFRESH: Duration = Duration::from_millis(250);

/// How many transcript lines one mouse wheel step moves. Smaller than the
/// keyboard page step because a wheel sends many events in quick succession.
const MOUSE_SCROLL_LINES: usize = 3;

/// How many transcript lines PageUp and PageDown move.
const PAGE_LINES: usize = 10;

/// How many paths one search of the file index brings back.
///
/// The list shows twelve at a time, so this is four screens of scrolling. More
/// than anybody reads before typing another letter to narrow it.
const FILE_MATCHES: usize = 50;

/// Everything the UI holds.
pub struct App {
    pub scrollback: Scrollback,
    pub input: Input,
    pub status: Status,
    pub modal: Option<Modal>,
    /// The list of the workspace's files, while `@` has one open.
    ///
    /// Separate from `modal` because it is a different kind of thing: a modal
    /// is a fixed list the agent or a command put there, and this is an open
    /// one the typist is narrowing. Drawn under the modals, so a question that
    /// arrives mid-search still gets the front of the screen.
    pub files: Option<Picker>,
    /// The files this draft names, by path, as they were read.
    ///
    /// Filled when a file is attached, kept for as long as the draft is, and
    /// dropped when the message goes out or the box is cleared. What is sent is
    /// each marker still in the text, looked up here: the text says what, this
    /// says what the bytes are.
    attached: crate::attach::Store,
    /// The plugin surfaces, for focus, events and rendering.
    pub surfaces: SurfaceLayer,
    /// The loaded plugins, for the commands they registered and `/plugins`.
    pub(crate) host: Option<Arc<crate::scripting::PluginHost>>,
    /// The composition the plugins are mounted on, so `/plugins` can say what
    /// state each fiber is in without asking anybody.
    pub(crate) composition: Option<aphid_agent::rt::Composition>,
    /// What is on offer right now: the commands and panels loaded components
    /// registered. Not what the files declared — a component that never loaded
    /// has offered nothing.
    pub(crate) registries: Option<Arc<crate::registries::Registries>>,
    catalog: Catalog,
    /// The model the agent is pointed at. Held because clamping a thinking
    /// level is a question about the model, and the update must answer it
    /// without reaching for the agent.
    current: Model,
    thinking: Option<ThinkingLevel>,
    /// What the tools are called, for `/tools`. The set does not change during
    /// a session, so a copy is as good as the agent's own.
    tools: Vec<String>,
    /// What `/session` says. Settled when the session opens.
    pub(crate) session_label: String,
    /// The slash commands the plugins registered, so an unknown one can be
    /// told from one that is simply somebody else's.
    pub(crate) plugin_commands: Vec<String>,
    /// Whether any plugin asked to hear about notices.
    pub(crate) plugins_watch_notices: bool,
    /// Whether any plugin wants the background tick.
    pub(crate) plugins_tick: bool,
    /// Whether any plugin has a panel at all.
    pub(crate) plugins_draw: bool,
    pub(crate) session: Option<Arc<SessionComponent>>,
    /// `/tree` asked for the sessions, and the tree opens when they arrive.
    awaiting_sessions: bool,
    /// Waiting for the agent, in the order it arrived. A queue and not one slot
    /// because a plugin can send while the user types, and neither should lose.
    queued: VecDeque<crate::attach::Prompt>,
    /// Every command the runtime has started, for `/ps`.
    processes: Arc<exec::Registry>,
    /// Where `!` commands run.
    workspace: Workspace,
    /// The skills the model was told about, for `/skills`.
    skills: Vec<Skill>,
    /// Skill files that did not load, for the same list.
    skill_diagnostics: Vec<skills::Diagnostic>,
    /// The reply channels for questions on screen. Runtime state, held here
    /// until the executor exists to own it.
    pub(crate) answers: Answers<Decision>,
    /// What is selected in the transcript, if anything.
    pub selection: Option<Selection>,
    /// Where the transcript pane was at the last draw, so a mouse cell can be
    /// turned into a line and a column. Empty until the first frame, which is
    /// also the only time there is nothing to select.
    transcript: Rect,
    /// The cache generation the selection was made against.
    generation: u64,
    quit: bool,
}

impl App {
    #[must_use]
    pub(crate) fn new(
        harness: &Harness,
        thinking: Option<ThinkingLevel>,
        processes: &Arc<exec::Registry>,
    ) -> Self {
        let mut status = Status::from_model(harness.agent.model());
        status.thinking = thinking.map(|level| level.as_str().to_owned());

        Self {
            scrollback: Scrollback::default(),
            input: Input::default(),
            status,
            modal: None,
            files: None,
            attached: crate::attach::Store::new(),
            surfaces: SurfaceLayer::default(),
            catalog: Catalog::new(),
            current: harness.agent.model().clone(),
            thinking,
            tools: harness.agent.tools().names().into_iter().collect(),
            session_label: "not being saved".to_owned(),
            plugin_commands: Vec::new(),
            plugins_watch_notices: false,
            plugins_tick: false,
            plugins_draw: false,
            host: None,
            composition: None,
            registries: None,
            session: None,
            awaiting_sessions: false,
            queued: VecDeque::new(),
            processes: Arc::clone(processes),
            workspace: harness.workspace.clone(),
            skills: harness.skills.clone(),
            skill_diagnostics: harness.diagnostics.clone(),
            answers: Answers::default(),
            selection: None,
            transcript: Rect::default(),
            generation: 0,
            quit: false,
        }
    }

    #[cfg(test)]
    fn new_for_test(agent: &Agent) -> Self {
        Self {
            scrollback: Scrollback::default(),
            input: Input::default(),
            status: Status::from_model(agent.model()),
            modal: None,
            files: None,
            attached: crate::attach::Store::new(),
            surfaces: SurfaceLayer::default(),
            catalog: Catalog::new(),
            current: agent.model().clone(),
            thinking: None,
            tools: agent.tools().names(),
            session_label: "not being saved".to_owned(),
            plugin_commands: Vec::new(),
            plugins_watch_notices: false,
            plugins_tick: false,
            plugins_draw: false,
            host: None,
            composition: None,
            registries: None,
            session: None,
            awaiting_sessions: false,
            queued: VecDeque::new(),
            processes: Arc::new(exec::Registry::new()),
            workspace: Workspace::new(std::env::temp_dir()),
            skills: Vec::new(),
            skill_diagnostics: Vec::new(),
            answers: Answers::default(),
            selection: None,
            transcript: Rect::default(),
            generation: 0,
            quit: false,
        }
    }

    /// Replay a resumed transcript into the scrollback, so the pane shows the
    /// conversation you are continuing rather than starting blank.
    pub(crate) fn replay(&mut self, transcript: &Transcript) {
        self.scrollback
            .replay(&crate::tui::scrollback::replayed(transcript));
    }

    /// Apply one event. Returns true when the screen needs repainting.
    /// Apply one message.
    ///
    /// The only place the model changes, and it changes nothing else: no IO,
    /// no script, no task, no terminal. What it wants done comes back as a
    /// [`Cmd`], which the executor performs and reports on with more messages.
    pub fn update(&mut self, msg: Msg) -> Cmd<Effect> {
        let cmd = self.apply(msg);
        // The input box's border and its scroll window both follow from state
        // the model holds. Settling them here is what lets the drawing take
        // the model by shared reference.
        self.input.set_prompt(self.status.running);
        self.input
            .sync_scroll((self.input.line_count()).clamp(1, MAX_INPUT_ROWS as usize));
        cmd
    }

    fn apply(&mut self, msg: Msg) -> Cmd<Effect> {
        match msg {
            Msg::TurnStarted => {
                self.status.running = true;
                // Block indices restart with each turn's message buffer.
                self.scrollback.clear_tool_streams();
                Cmd::none()
            }
            Msg::Text(text) => {
                self.status.download.note(Instant::now(), text.len() as u64);
                self.scrollback.push_text(&text);
                Cmd::none()
            }
            Msg::Thinking(text) => {
                self.status.download.note(Instant::now(), text.len() as u64);
                self.scrollback.push_thinking(&text);
                Cmd::none()
            }
            Msg::ToolStreamStart { block, name } => {
                self.scrollback.begin_tool_stream(block, &name);
                Cmd::none()
            }
            Msg::ToolStreamDelta { block, bytes } => {
                self.status.download.note(Instant::now(), bytes as u64);
                self.scrollback.push_tool_stream(block, bytes);
                Cmd::none()
            }
            Msg::ToolCall {
                id,
                name,
                arguments,
            } => {
                self.scrollback.push_tool_call(&id, &name, &arguments);
                Cmd::none()
            }
            Msg::ToolProgress { id, chunk } => {
                self.scrollback.push_tool_progress(&id, &chunk);
                Cmd::none()
            }
            Msg::ToolResult {
                id,
                text,
                is_error,
                details,
                ..
            } => {
                self.scrollback.finish_tool(&id, &text, is_error, details);
                Cmd::none()
            }
            Msg::TurnEnded { usage, error, .. } => {
                // The stream is over; a stale reading must not sit on an idle
                // line while `working…` is gone.
                self.status.download.clear();
                // Runs after every call and result for the turn, so anything
                // still streaming is a call that never arrived.
                self.scrollback.settle_tool_streams();
                self.status.last = Some(usage);
                self.status.total += usage;
                match error {
                    Some(error) => self.notice(format!("error: {error}")),
                    None => Cmd::none(),
                }
            }
            Msg::RunEnded { .. } => {
                self.status.download.clear();
                self.status.running = false;
                let mut cmd = self.start_queued();
                // An open tree shows the turn the run just added.
                if let Some(Modal::Sessions(tree)) = &mut self.modal {
                    tree.running = false;
                    cmd.push(Effect::ListSessions);
                }
                cmd
            }
            Msg::Sessions(sessions) => {
                let current = self.session.as_ref().and_then(|session| session.path());
                match &mut self.modal {
                    Some(Modal::Sessions(tree)) => tree.update(sessions),
                    _ if self.awaiting_sessions => {
                        self.files = None;
                        let mut tree =
                            crate::tui::tree::SessionTree::new(sessions, current.as_deref());
                        tree.running = self.status.running;
                        self.modal = Some(Modal::Sessions(tree));
                    }
                    _ => {}
                }
                self.awaiting_sessions = false;
                Cmd::none()
            }
            Msg::CheckedOut {
                label,
                history,
                prefill,
                notice,
            } => {
                if matches!(self.modal, Some(Modal::Sessions(_))) {
                    self.modal = None;
                }
                self.selection = None;
                self.scrollback.clear();
                self.scrollback.replay(&history);
                self.status.last = None;
                self.session_label = label;
                if let Some(prefill) = prefill {
                    self.input.set_text(&prefill);
                }
                self.notice(notice)
            }
            Msg::RunFailed(reason) => {
                self.status.download.clear();
                self.status.running = false;
                let mut cmd = self.notice(format!("the run failed: {reason}"));
                cmd.extend(self.start_queued());
                cmd
            }
            Msg::Notice(text) => {
                // Straight into the pane: this came from a plugin, so telling
                // the plugins about it would be an echo.
                self.scrollback.push_notice(text);
                Cmd::none()
            }
            // The same rule as a typed `/new`.
            Msg::NewSession => {
                if self.status.running {
                    return self.notice(RUN_GOING);
                }
                Cmd::one(Effect::NewSession)
            }
            // A plugin's prompt takes the path a typed line takes, minus the
            // command set: a plugin has no business running `/quit`.
            Msg::Prompt(text) => {
                self.scrollback.push_user(text.clone());
                self.enqueue(crate::attach::Prompt::text(text))
            }
            Msg::Attached { path, body } => self.received(path, body),
            Msg::Confirm {
                id,
                tool,
                summary,
                risk,
            } => {
                // A question arriving over another modal replaces it: the agent
                // is blocked on this one, and a picker is not. The file list
                // goes for the same reason, and its `@` stays in the box.
                self.files = None;
                self.modal = Some(Modal::Confirm(Confirm {
                    id,
                    tool,
                    summary,
                    risk,
                }));
                Cmd::none()
            }
            Msg::Key(key) => self.keyed(key),
            Msg::Paste(text) => {
                if self.modal.is_some() {
                    return Cmd::none();
                }
                // A path pasted into an open file list is what is being looked
                // for, not what is being written.
                if let Some(files) = &mut self.files {
                    files.paste(&text);
                    return Cmd::one(Effect::SearchFiles {
                        query: files.query().to_owned(),
                    });
                }
                match self.surfaces.focus() {
                    Some((plugin, name)) => Cmd::one(Effect::Surface {
                        plugin,
                        name,
                        event: SurfaceEvent::Paste { text },
                    }),
                    None => {
                        self.input.paste(&text);
                        Cmd::none()
                    }
                }
            }
            Msg::Mouse(mouse) => self.moused(mouse),
            Msg::Resize => Cmd::none(),
            Msg::Frame => {
                self.status.download.prune(Instant::now());
                Cmd::none()
            }
            Msg::Poll => Cmd::one(Effect::SnapshotProcesses),
            Msg::Processes(rows) => {
                if let Some(Modal::Processes { rows: shown, .. }) = &mut self.modal {
                    *shown = rows;
                }
                Cmd::none()
            }
            Msg::FileMatches { query, paths } => {
                // An answer to a query that is no longer on screen is an answer
                // to a keystroke two keystrokes ago. Drop it: the one for what
                // is typed now is already on its way.
                if let Some(files) = &mut self.files
                    && files.query() == query
                {
                    files.set_rows(
                        paths
                            .into_iter()
                            .map(|path| Row::new(path.clone(), path))
                            .collect(),
                    );
                }
                Cmd::none()
            }
            Msg::BangOutput { command, output } => {
                self.scrollback.push_shell(command, output);
                Cmd::none()
            }
            Msg::LaidOut(laid) => {
                // Idempotent on purpose: it arrives after every frame, and
                // most frames lay out exactly what the last one did.
                self.scrollback.laid_out(laid.viewport);
                self.surfaces.laid_out(laid.hits);
                self.transcript = laid.main;
                self.settle_selection(laid.generation, laid.shifted_from);
                match laid.selected {
                    Some(text) => {
                        self.selection = None;
                        Cmd::one(Effect::Copy(text))
                    }
                    None => Cmd::none(),
                }
            }
            Msg::Copied { lines, outcome } => {
                self.status.hint = Some(match outcome {
                    Copied::Sent if lines == 1 => "copied 1 line".to_owned(),
                    Copied::Sent => format!("copied {lines} lines"),
                    Copied::TooLarge => "too much to copy".to_owned(),
                    Copied::Failed => "the terminal refused the copy".to_owned(),
                });
                Cmd::none()
            }
            Msg::Tick => Cmd::batch([Effect::PluginTick, Effect::RefreshSurfaces]),
            Msg::Panes(panes) => {
                self.surfaces.show(panes);
                Cmd::none()
            }
            Msg::SurfaceDone { plugin, actions } => {
                // Nothing to say means the surface is gone; the focus with it.
                if actions.is_empty() {
                    self.surfaces.release_focus();
                }
                let mut cmd = Cmd::none();
                for action in actions {
                    match action {
                        SurfaceAction::Consume => {}
                        SurfaceAction::ReleaseFocus => self.surfaces.release_focus(),
                        SurfaceAction::Notice(text) => {
                            cmd.extend(self.notice(format!("{plugin}: {text}")));
                        }
                        SurfaceAction::Prompt(text) => {
                            self.scrollback.push_user(text.clone());
                            cmd.extend(self.enqueue(crate::attach::Prompt::text(text)));
                        }
                        // A surface talking to itself. It goes back round the
                        // same way anything else reaches a surface, so there
                        // is no second path for a plugin to be reached by.
                        SurfaceAction::Send { name, payload } => {
                            if let Some((_, surface)) = self.surfaces.focus() {
                                cmd.push(Effect::Surface {
                                    plugin: plugin.clone(),
                                    name: surface,
                                    event: SurfaceEvent::Msg { name, payload },
                                });
                            }
                        }
                    }
                }
                cmd.push(Effect::RefreshSurfaces);
                cmd
            }
            // The graphical front end reads these trees before forwarding the
            // message here. They have no terminal representation.
            Msg::PluginSurfaces(_) => Cmd::none(),
        }
    }

    /// The timers this model wants right now.
    #[must_use]
    pub fn wanted_subs(&self) -> Subs {
        Subs {
            frame: self.status.running.then_some(FRAME),
            poll: matches!(self.modal, Some(Modal::Processes { .. })).then_some(PS_REFRESH),
            tick: self.plugins_tick.then_some(TICK),
        }
    }

    #[must_use]
    pub fn quitting(&self) -> bool {
        self.quit
    }

    /// Show a notice, and tell the plugins what was shown.
    fn notice(&mut self, text: impl Into<String>) -> Cmd<Effect> {
        let text = text.into();
        self.scrollback.push_notice(text.clone());
        if self.plugins_watch_notices {
            Cmd::one(Effect::PluginNotice(text))
        } else {
            Cmd::none()
        }
    }

    /// The next prompt waiting to be sent, if any.
    #[must_use]
    pub fn queued(&self) -> Option<&str> {
        self.queued.front().map(crate::attach::Prompt::line)
    }

    /// Put a prompt at the back of the queue, and start it when nothing else
    /// is running.
    fn enqueue(&mut self, prompt: crate::attach::Prompt) -> Cmd<Effect> {
        self.queued.push_back(prompt);
        self.start_queued()
    }

    /// Send the next queued prompt, if the agent is free to take it.
    ///
    /// The queue is serial: one run at a time, whether the line was typed or
    /// came from a plugin while the user was typing.
    fn start_queued(&mut self) -> Cmd<Effect> {
        if self.status.running {
            self.status.queued = !self.queued.is_empty();
            return Cmd::none();
        }
        let Some(prompt) = self.queued.pop_front() else {
            self.status.queued = false;
            return Cmd::none();
        };
        self.status.queued = !self.queued.is_empty();
        self.status.running = true;
        Cmd::one(Effect::StartRun(prompt))
    }

    /// Handle a mouse event, routing it to the focused surface or the pane.
    fn moused(&mut self, mouse: MouseEvent) -> Cmd<Effect> {
        if self.modal.is_some() {
            return Cmd::none();
        }

        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = mouse.kind == MouseEventKind::ScrollUp;
                if self.surfaces.focus().is_some() {
                    let button = if up { "up" } else { "down" };
                    return self.to_surface(button, mouse.column, mouse.row, None);
                }
                if up {
                    self.scrollback.scroll_up(MOUSE_SCROLL_LINES);
                } else {
                    self.scrollback.scroll_down(MOUSE_SCROLL_LINES);
                }
                Cmd::none()
            }
            MouseEventKind::Down(_) => match self.surfaces.click(mouse.column, mouse.row) {
                Some((_surface, target)) => {
                    self.to_surface(mouse_button(mouse.kind), mouse.column, mouse.row, target)
                }
                // Nothing on screen wanted the click, so the transcript takes
                // it and a selection starts. The left button only: the other
                // two belong to the terminal's own menus.
                None => {
                    if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                        self.status.hint = None;
                        self.selection = self.spot_at(mouse.column, mouse.row).map(Selection::at);
                    }
                    Cmd::none()
                }
            },
            MouseEventKind::Drag(_) if self.is_selecting() => self.drag_to(mouse.column, mouse.row),
            MouseEventKind::Up(_) if self.is_selecting() => {
                let selection = self.selection.as_mut().expect("a drag in progress");
                selection.dragging = false;
                // A click that never became a drag selects nothing, and asking
                // to copy nothing would only wipe the clipboard.
                if selection.is_empty() {
                    self.selection = None;
                } else {
                    selection.pending_copy = true;
                }
                Cmd::none()
            }
            MouseEventKind::Up(_) | MouseEventKind::Drag(_) => {
                let Some(focus) = self.surfaces.focus() else {
                    return Cmd::none();
                };
                let target = self
                    .surfaces
                    .hit(mouse.column, mouse.row)
                    .filter(|(key, _)| key == &focus)
                    .and_then(|(_, target)| target);
                self.to_surface(mouse_button(mouse.kind), mouse.column, mouse.row, target)
            }
            _ => Cmd::none(),
        }
    }

    /// Drop the selection when the text under it has moved.
    ///
    /// A selection holds line numbers. A rebuild renumbers every line, and a
    /// block that is re-wrapped renumbers the ones after it. Either way what
    /// the numbers named is no longer there, and holding on to them would
    /// highlight and copy text the reader never picked.
    fn settle_selection(&mut self, generation: u64, shifted_from: Option<usize>) {
        let moved = generation != self.generation;
        self.generation = generation;
        let Some(selection) = &self.selection else {
            return;
        };
        if moved || shifted_from.is_some_and(|first| first <= selection.last_line()) {
            self.selection = None;
        }
    }

    /// Whether a drag over the transcript is in progress.
    fn is_selecting(&self) -> bool {
        self.selection.as_ref().is_some_and(|it| it.dragging)
    }

    /// The transcript line and column under a terminal cell.
    ///
    /// `None` when the cell is not over the transcript at all, which includes
    /// every cell before the first frame has said where the transcript is.
    fn spot_at(&self, column: u16, row: u16) -> Option<Spot> {
        let area = self.transcript;
        if area.width == 0
            || column < area.x
            || column >= area.x.saturating_add(area.width)
            || row < area.y
            || row >= area.y.saturating_add(area.height)
        {
            return None;
        }
        Some(Spot {
            line: self.scrollback.viewport().top + usize::from(row - area.y),
            column: usize::from(column - area.x),
        })
    }

    /// Move the loose end of the selection to a cell.
    ///
    /// A drag that leaves the pane scrolls it, so a selection can be longer
    /// than the screen. The clamping to the edge is what keeps the end of the
    /// selection at the edge while the text underneath moves.
    fn drag_to(&mut self, column: u16, row: u16) -> Cmd<Effect> {
        let area = self.transcript;
        if row < area.y {
            self.scrollback.scroll_up(1);
        } else if row >= area.y.saturating_add(area.height) {
            self.scrollback.scroll_down(1);
        }
        let row = row.clamp(area.y, area.y.saturating_add(area.height).saturating_sub(1));
        if let (Some(spot), Some(selection)) = (self.spot_at(column, row), self.selection.as_mut())
        {
            selection.head = spot;
        }
        Cmd::none()
    }

    /// Send one mouse event to the focused surface.
    #[allow(clippy::wrong_self_convention, reason = "it sends to, not converts")]
    fn to_surface(
        &mut self,
        button: &str,
        column: u16,
        row: u16,
        target: Option<String>,
    ) -> Cmd<Effect> {
        let Some((plugin, name)) = self.surfaces.focus() else {
            return Cmd::none();
        };
        Cmd::one(Effect::Surface {
            plugin,
            name,
            event: SurfaceEvent::Mouse {
                button: button.to_owned(),
                row,
                column,
                target,
                host: crate::scripting::Host::Terminal,
            },
        })
    }

    /// Handle a key while a surface has focus.
    fn surface_key(&mut self, key: KeyEvent) -> Cmd<Effect> {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if control => {
                self.quit = true;
                Cmd::one(Effect::Quit)
            }
            KeyCode::F(6) => {
                self.surfaces.cycle_focus();
                Cmd::none()
            }
            KeyCode::Esc => {
                self.surfaces.release_focus();
                Cmd::none()
            }
            _ => {
                let Some((plugin, name)) = self.surfaces.focus() else {
                    return Cmd::none();
                };
                Cmd::one(Effect::Surface {
                    plugin,
                    name,
                    event: surface_key_event(key),
                })
            }
        }
    }

    /// Handle a keypress that a modal is claiming.
    fn key_in_modal(&mut self, key: KeyEvent) -> Cmd<Effect> {
        let Some(modal) = &mut self.modal else {
            return Cmd::none();
        };

        match modal {
            Modal::Models { .. } => match key.code {
                KeyCode::Up => modal.move_selection(-1),
                KeyCode::Down => modal.move_selection(1),
                KeyCode::Enter => {
                    let chosen = modal.selected_model().cloned();
                    self.modal = None;
                    if let Some(model) = chosen {
                        return self.switch_model(model);
                    }
                }
                KeyCode::Esc | KeyCode::Char('q') => self.modal = None,
                _ => {}
            },
            Modal::Processes { .. } => match key.code {
                KeyCode::Up => modal.move_selection(-1),
                KeyCode::Down => modal.move_selection(1),
                KeyCode::Char('k') => {
                    if let Some(process) = modal.selected_process() {
                        // Asking is all this does; the command's own task is
                        // watching for the answer and does the stopping.
                        return Cmd::one(Effect::Kill(process.id));
                    }
                }
                KeyCode::Esc | KeyCode::Char('q') => self.modal = None,
                _ => {}
            },
            Modal::Confirm(_) => {
                let decision = match key.code {
                    KeyCode::Char('y' | 'Y') | KeyCode::Enter => Some(Decision::Allow),
                    KeyCode::Char('a' | 'A') => Some(Decision::AllowAlways),
                    KeyCode::Char('n' | 'N') | KeyCode::Esc => Some(Decision::Deny),
                    _ => None,
                };
                if let Some(decision) = decision
                    && let Some(Modal::Confirm(confirm)) = self.modal.take()
                {
                    return Cmd::one(Effect::Answer {
                        id: confirm.id,
                        decision,
                    });
                }
            }
            // Claimed in `keyed` before this is reached, because answering it
            // writes into the box rather than answering the agent.
            Modal::FileAction { .. } => {}
            Modal::Sessions(tree) => {
                use crate::session::Move;
                use crate::tui::tree::TreeAction;
                return match tree.handle(key) {
                    TreeAction::None => Cmd::none(),
                    TreeAction::Close => {
                        self.modal = None;
                        Cmd::none()
                    }
                    TreeAction::Open { path } => self.checkout(path, None, Move::Jump),
                    TreeAction::Jump { path, node } => self.checkout(path, Some(node), Move::Jump),
                    TreeAction::Fork { path, node } => self.checkout(path, Some(node), Move::Fork),
                    TreeAction::Rename { path, .. } => {
                        let current = self.session.as_ref().and_then(|session| session.path());
                        if current.as_deref() != Some(path.as_path()) {
                            return self.notice("open that session first, then name its branch");
                        }
                        self.modal = None;
                        self.input.set_text("/rename ");
                        Cmd::none()
                    }
                };
            }
        }
        Cmd::none()
    }

    /// Ask for the sessions; the tree opens when they arrive.
    fn open_sessions(&mut self) -> Cmd<Effect> {
        self.awaiting_sessions = true;
        Cmd::one(Effect::ListSessions)
    }

    /// Move the session, unless a run is going: the agent is away with it.
    fn checkout(
        &mut self,
        path: PathBuf,
        node: Option<String>,
        how: crate::session::Move,
    ) -> Cmd<Effect> {
        if self.status.running {
            return self.notice(RUN_GOING);
        }
        Cmd::one(Effect::Checkout { path, node, how })
    }

    /// Point the session at another model.
    ///
    /// Everything a reader sees happens here; the agent is told by the effect,
    /// which also fetches the credentials the new provider needs.
    /// Point the agent at another model, and say so in the transcript.
    ///
    /// Reachable from the graphical front end, which chooses a model by naming
    /// it rather than by sending the key the terminal would have sent.
    pub(crate) fn switch_model(&mut self, model: Model) -> Cmd<Effect> {
        let (thinking, note) = clamp_thinking(&model, self.thinking);
        self.thinking = thinking;
        self.status.thinking = thinking.map(|level| level.as_str().to_owned());
        self.status.model = model.id.to_string();
        self.status.context_window = model.context_window;
        self.current = model.clone();

        let mut cmd = self.notice(format!("── switched to {} ──", model.id));
        if let Some(note) = note {
            cmd.extend(self.notice(note));
        }
        // A draft that names a picture the new model cannot see is a send that
        // is going to be refused. Saying so here is saying it while the choice
        // is still the user's; the send is refused later, and neither blocks.
        if !model.input.contains(InputModalities::IMAGE)
            && let Some(path) = self.draft_image()
        {
            cmd.extend(self.notice(format!(
                "{} cannot take images, and the draft names {path}",
                model.id
            )));
        }
        cmd.push(Effect::SetModel(Box::new(model)));
        cmd
    }

    /// Handle a keypress the file list is claiming.
    ///
    /// It claims every one of them, the way the session list does: a picker is
    /// a filter you type into, so a key that means nothing here means nothing
    /// at all rather than reaching the input box behind it.
    ///
    /// Three keys close it and leave the `@` where it was typed, because all
    /// three mean "never mind, I am writing prose": Esc, Ctrl-C, and a
    /// Backspace with nothing left to take back. A space closes it too — a
    /// path has no space in it, so a space is the end of the word.
    fn key_in_files(&mut self, key: KeyEvent) -> Cmd<Effect> {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(files) = &mut self.files else {
            return Cmd::none();
        };

        match key.code {
            KeyCode::Up => files.move_selection(-1),
            KeyCode::Down => files.move_selection(1),
            KeyCode::Char('p') if control => files.move_selection(-1),
            KeyCode::Char('n') if control => files.move_selection(1),
            KeyCode::Esc => self.files = None,
            KeyCode::Char('c') if control => self.files = None,
            KeyCode::Backspace => {
                if files.query().is_empty() {
                    self.files = None;
                } else {
                    files.backspace();
                    return self.search_files();
                }
            }
            KeyCode::Enter => {
                let chosen = files.chosen().map(|row| row.key.clone());
                self.files = None;
                if let Some(path) = chosen {
                    // The `@` stays in the box until the question is answered:
                    // both answers replace it, one with the path and one with
                    // the path and a marker.
                    self.modal = Some(Modal::FileAction { path, selected: 0 });
                }
            }
            KeyCode::Char(' ') => {
                self.files = None;
                self.input.replace_trigger(0, " ");
            }
            KeyCode::Char(c) if !control && !key.modifiers.contains(KeyModifiers::ALT) => {
                files.type_char(c);
                return self.search_files();
            }
            _ => {}
        }
        Cmd::none()
    }

    /// Ask the index for what the file list's query now says.
    fn search_files(&mut self) -> Cmd<Effect> {
        match &self.files {
            Some(files) => Cmd::one(Effect::SearchFiles {
                query: files.query().to_owned(),
            }),
            None => Cmd::none(),
        }
    }

    /// The two answers a chosen file offers.
    ///
    /// Nothing is written until one is given: Cite writes the path where the
    /// `@` was, and Attach writes `@` and the path and asks for the bytes,
    /// which arrive as a message of their own.
    fn key_in_file_action(&mut self, key: KeyEvent) -> Cmd<Effect> {
        let attaches = match key.code {
            KeyCode::Up => {
                if let Some(modal) = &mut self.modal {
                    modal.move_selection(-1);
                }
                return Cmd::none();
            }
            KeyCode::Down => {
                if let Some(modal) = &mut self.modal {
                    modal.move_selection(1);
                }
                return Cmd::none();
            }
            // The cursor opens on Cite, so the `Enter` that follows the `@`
            // and the file list is the `Enter` that cites, which is what a user
            // already types.
            KeyCode::Enter => match &self.modal {
                Some(modal) => modal.attaches(),
                None => return Cmd::none(),
            },
            KeyCode::Char('a' | 'A') => true,
            KeyCode::Char('c' | 'C') => false,
            KeyCode::Esc | KeyCode::Char('q') => {
                self.modal = None;
                return Cmd::none();
            }
            _ => return Cmd::none(),
        };

        let Some(Modal::FileAction { path, .. }) = self.modal.take() else {
            return Cmd::none();
        };
        // One character back: the `@` is all that went into the box, because
        // the query was typed into the list instead.
        if attaches {
            self.input.replace_trigger(1, &format!("@{path}"));
            return Cmd::one(Effect::AttachFile { path });
        }
        self.input.replace_trigger(1, &path);
        Cmd::none()
    }

    /// A Backspace or Delete that lands on a marker of the draft.
    ///
    /// `None` for anything else, and for a key that sits on ordinary text,
    /// which is then the editor's to take.
    fn keyed_at_marker(&mut self, key: KeyEvent) -> Option<Cmd<Effect>> {
        let back = match key.code {
            KeyCode::Backspace => true,
            KeyCode::Delete => false,
            _ => return None,
        };
        // The common case, and it costs nothing: no file is attached, so no
        // key can land on a marker.
        if self.attached.is_empty() {
            return None;
        }
        let (row, col) = self.input.cursor();
        let line = self.input.line(row).to_owned();
        let (from, to) = crate::attach::mention_at(&line, col, &self.attached, back)?;
        self.input.remove_range(row, from, to);
        Some(Cmd::none())
    }

    /// Handle one keypress.
    fn keyed(&mut self, key: KeyEvent) -> Cmd<Effect> {
        if matches!(self.modal, Some(Modal::FileAction { .. })) {
            return self.key_in_file_action(key);
        }
        if self.modal.is_some() {
            return self.key_in_modal(key);
        }
        if self.files.is_some() {
            return self.key_in_files(key);
        }

        // Anything typed puts the last word about a copy behind it.
        self.status.hint = None;

        if self.surfaces.focus().is_some() {
            return self.surface_key(key);
        }

        // Escape means "never mind" to the nearest thing that is going on, and
        // a selection on the screen is nearer than the run behind it.
        if key.code == KeyCode::Esc && self.selection.is_some() {
            self.selection = None;
            return Cmd::none();
        }

        if key.code == KeyCode::F(6) && self.surfaces.has_focusable() {
            self.surfaces.focus_first();
            return Cmd::none();
        }

        // A marker is text, and a key that would take one letter of it takes
        // the whole marker: what is left of half a marker would send nothing
        // while looking as though it sent something.
        if let Some(cmd) = self.keyed_at_marker(key) {
            return cmd;
        }

        match self.input.handle(key) {
            Action::None => Cmd::none(),
            Action::Quit => {
                self.quit = true;
                Cmd::one(Effect::Quit)
            }
            Action::Cancel => {
                if self.status.running {
                    let mut cmd = Cmd::one(Effect::Cancel);
                    cmd.extend(self.notice("── cancelled ──"));
                    cmd
                } else {
                    // The line and the files it named go together: the store
                    // is only ever the answer to the text.
                    self.input.clear();
                    self.attached.clear();
                    Cmd::none()
                }
            }
            Action::ScrollUp => {
                self.scrollback.scroll_up(PAGE_LINES);
                Cmd::none()
            }
            Action::ScrollDown => {
                self.scrollback.scroll_down(PAGE_LINES);
                Cmd::none()
            }
            Action::ToggleThinking => {
                self.scrollback.show_thinking = !self.scrollback.show_thinking;
                Cmd::none()
            }
            // No agent involved, so a `!` command works mid-run too, like
            // `/ps`. The registry tracks it, so `/ps` can stop it.
            Action::Bang(command) => Cmd::one(Effect::Bang(command)),
            Action::CycleModel => match self.catalog.next_after(&self.status.model.clone()) {
                Some(model) => self.switch_model(model),
                None => Cmd::none(),
            },
            Action::Submit(line) => self.submit(line),
            Action::OpenSessions => self.open_sessions(),
            // The list opens empty and is filled by the answer to this, so the
            // first thing on screen is the head of the index rather than a
            // blank box waiting for a letter.
            Action::OpenFiles => {
                self.files = Some(Picker::external("files"));
                Cmd::one(Effect::SearchFiles {
                    query: String::new(),
                })
            }
        }
    }

    /// A file that was read, on its way into the draft.
    ///
    /// An image the model cannot take is refused here and in `submit`. This is
    /// the moment the user chose the file, so this is where saying so is worth
    /// the most; the marker goes with it, because a marker that sends nothing
    /// looks exactly like one that does.
    fn received(&mut self, path: String, body: crate::attach::Body) -> Cmd<Effect> {
        if let Some(refusal) = self.refuses_body(&body) {
            self.input.remove_mention(&path);
            return self.notice(refusal);
        }
        self.attached.insert(path, body);
        Cmd::none()
    }

    /// Why the model cannot take this file, if it cannot.
    fn refuses_body(&self, body: &crate::attach::Body) -> Option<String> {
        let crate::attach::Body::Image { .. } = body else {
            return None;
        };
        if self.current.input.contains(InputModalities::IMAGE) {
            return None;
        }
        Some(format!(
            "{} cannot take images. Switch with /model, and attach it again.",
            self.current.id
        ))
    }

    /// A finished line: a command, or a prompt for the agent.
    pub(crate) fn submit(&mut self, line: String) -> Cmd<Effect> {
        if let Some((name, rest)) = split_command(&line) {
            let (name, rest) = (name.to_owned(), rest.to_owned());
            return self.command(&name, &rest);
        }

        let prompt = crate::attach::compose(&line, &self.attached);
        if let Some(refusal) = self.refuses_prompt(&prompt) {
            // Nothing is lost: the box was cleared before the line arrived
            // here, so the line goes back into it, and the draft's files stay
            // where they are until it is sent.
            self.input.set_text(&line);
            return self.notice(refusal);
        }

        self.attached.clear();
        self.scrollback.push_user(line);
        self.enqueue(prompt)
    }

    /// Why the model that is pointed at cannot take this prompt, if it cannot.
    fn refuses_prompt(&self, prompt: &crate::attach::Prompt) -> Option<String> {
        let images = prompt
            .parts()
            .iter()
            .filter(|part| matches!(part, crate::attach::Part::Image { .. }))
            .count();
        if images == 0 || self.current.input.contains(InputModalities::IMAGE) {
            return None;
        }
        Some(format!(
            "{} cannot take images. The draft has {images}; switch with /model, \
             or take the marker out.",
            self.current.id
        ))
    }

    /// The first file of the draft that the model cannot take, if there is one.
    fn draft_image(&self) -> Option<String> {
        let text = self.input.text();
        crate::attach::search(&text, &self.attached)
            .into_iter()
            .find(|mention| {
                matches!(
                    self.attached.get(&mention.path),
                    Some(crate::attach::Body::Image { .. })
                )
            })
            .map(|mention| mention.path)
    }

    /// Run a slash command.
    fn command(&mut self, name: &str, rest: &str) -> Cmd<Effect> {
        match name {
            "quit" | "q" | "exit" => {
                self.quit = true;
                Cmd::one(Effect::Quit)
            }
            "ps" => {
                self.modal = Some(Modal::Processes {
                    rows: Vec::new(),
                    selected: 0,
                });
                Cmd::one(Effect::SnapshotProcesses)
            }
            "clear" | "new" => {
                if self.status.running {
                    return self.notice(RUN_GOING);
                }
                Cmd::one(Effect::NewSession)
            }
            "tree" | "sessions" | "fork" => self.open_sessions(),
            "rename" if rest.trim().is_empty() => self.notice("usage: /rename <name>"),
            "rename" => {
                if self.status.running {
                    return self.notice(RUN_GOING);
                }
                Cmd::one(Effect::Rename {
                    at: None,
                    text: rest.trim().to_owned(),
                })
            }
            "model" if rest.is_empty() => {
                let models = self.catalog.models().to_vec();
                let selected = self.catalog.position(&self.status.model).unwrap_or(0);
                self.modal = Some(Modal::Models { models, selected });
                Cmd::none()
            }
            "model" => match self.catalog.resolve(rest) {
                Ok(model) => self.switch_model(model),
                Err(ResolveError::Unknown { candidates }) => self.notice(format!(
                    "no model `{rest}`. Available: {}",
                    candidates.join(", ")
                )),
                Err(ResolveError::Ambiguous { matches }) => {
                    self.notice(format!("`{rest}` is ambiguous: {}", matches.join(", ")))
                }
            },
            "think" => match parse_thinking(rest) {
                Ok(level) => {
                    let (level, note) = clamp_thinking(&self.current, level);
                    self.thinking = level;
                    self.status.thinking = level.map(|level| level.as_str().to_owned());
                    let said = note.unwrap_or_else(|| {
                        format!(
                            "thinking {}",
                            level.map_or("off", aphid_core::ThinkingLevel::as_str)
                        )
                    });
                    let mut cmd = Cmd::one(Effect::SetThinking(level));
                    cmd.extend(self.notice(said));
                    cmd
                }
                Err(message) => self.notice(message),
            },
            "tools" => {
                let names = self.tools.join(", ");
                self.notice(format!("tools: {names}"))
            }
            "session" => {
                let described = self.session_label.clone();
                self.notice(format!("session: {described}"))
            }
            "help" => self.notice(HELP),
            "plugins" => {
                let summary = self.plugin_summary();
                self.notice(summary)
            }
            "reload" => {
                let named = (!rest.trim().is_empty()).then(|| rest.trim().to_owned());
                Cmd::one(Effect::ReloadPlugins(named))
            }
            "skills" => {
                let summary = self.skills_summary();
                self.notice(summary)
            }
            // Built-ins win, so a plugin can never take `/quit` away.
            other if self.plugin_commands.iter().any(|known| known == other) => {
                Cmd::one(Effect::PluginCommand {
                    name: other.to_owned(),
                    args: rest.to_owned(),
                })
            }
            other => self.notice(format!("unknown command `/{other}` — try /help")),
        }
    }

    /// What `/plugins` prints.
    ///
    /// The fiber state comes first, and the key a waiting plugin is short of
    /// comes with it. A plugin that declared something nobody provides does
    /// nothing and says nothing, which is a legitimate state and therefore a
    /// silent one — this is where it stops being silent.
    ///
    /// What a plugin is offering is listed under it, indented, so the listing
    /// reads as the tree it is: who is loaded, and what each one put on the
    /// table.
    fn plugin_summary(&self) -> String {
        let Some(host) = &self.host else {
            return "no plugins are loaded".to_owned();
        };
        if host.is_empty() && host.diagnostics().is_empty() {
            return "no plugins are loaded".to_owned();
        }

        let roster = self
            .composition
            .as_ref()
            .map(|composition| composition.runtime.roster())
            .unwrap_or_default();

        // Read from what is on offer, not from what the files declared: a
        // plugin that is waiting contributes nothing, and saying "2 command(s)"
        // about one would be the listing lying about the state it just printed.
        // The counts and the rows under them come from the same reading.
        let commands = self
            .registries
            .as_ref()
            .map(|i| crate::scripting::registered_commands(i.commands()))
            .unwrap_or_default();
        let surfaces = self
            .registries
            .as_ref()
            .map(|i| crate::scripting::registered_surfaces(i.surfaces()))
            .unwrap_or_default();

        let component = |kind: &str, target: &str, detail: &str, plugin: &str| {
            format!("    {kind:<8} {target:<16} {detail} [{plugin}]")
        };

        let mut lines = Vec::new();
        for plugin in host.plugins() {
            // A blank line ahead of every plugin but the first, so the rows
            // under one read as belonging to it rather than running into the
            // next name.
            if !lines.is_empty() {
                lines.push(String::new());
            }

            let mine: Vec<_> = commands
                .iter()
                .filter(|command| command.plugin == plugin.name())
                .collect();
            let panels: Vec<_> = surfaces
                .iter()
                .filter(|surface| surface.plugin == plugin.name())
                .collect();

            let mut parts = Vec::new();
            if let Some(status) = roster.iter().find(|status| status.name == plugin.name()) {
                parts.push(status.state.to_string());
                if !status.missing.is_empty() {
                    parts.push(format!("waiting on {}", status.missing.join(", ")));
                }
                if let Some(error) = &status.error {
                    parts.push(error.clone());
                }
            }
            if !plugin.hooks().is_empty() {
                parts.push(plugin.hooks().join(", "));
            }
            let offered =
                |count: usize, what: &str| (count > 0).then(|| format!("{count} {what}(s)"));
            parts.extend(offered(mine.len(), "command"));
            parts.extend(offered(panels.len(), "surface"));

            lines.push(format!("{:<16} {}", plugin.name(), parts.join(" · ")));
            for command in mine {
                lines.push(component(
                    "command",
                    &format!("/{}", command.invocation),
                    &command.description,
                    &command.plugin,
                ));
            }
            for surface in panels {
                let side = match surface.placement {
                    Placement::Side(Side::Left) => "left",
                    Placement::Side(Side::Right) => "right",
                };
                lines.push(component(
                    "surface",
                    &format!("{}/{}", surface.plugin, surface.name),
                    &format!("{side} panel"),
                    &surface.plugin,
                ));
            }
        }

        for problem in host.diagnostics() {
            lines.push(format!("  ! {problem}"));
        }

        format!("── plugins ──\n{}", lines.join("\n"))
    }

    /// What `/skills` prints.
    fn skills_summary(&self) -> String {
        if self.skills.is_empty() && self.skill_diagnostics.is_empty() {
            return "no skills are loaded".to_owned();
        }

        let mut lines = Vec::new();
        for skill in &self.skills {
            let origin = if skill.project { "project" } else { "global" };
            lines.push(format!(
                "  {:<16} {} [{origin}]",
                skill.name,
                one_line(&skill.description, SKILL_DESCRIPTION)
            ));
        }

        for problem in &self.skill_diagnostics {
            lines.push(format!(
                "  ! {}: {}",
                problem.path.display(),
                problem.message
            ));
        }

        format!("── skills ──\n{}", lines.join("\n"))
    }
}

/// The widest description a `/skills` line carries. A skill may describe itself
/// in up to a kilobyte, which is worth having in the prompt and not on screen.
const SKILL_DESCRIPTION: usize = 60;

/// Why the session cannot move now.
const RUN_GOING: &str = "a run is going: wait for it to end, or press Esc to stop it";

const HELP: &str = "\
── commands ──────────────────────────────────────
  /model  [name]  switch model, or open the picker
  /think  <level>  off | minimal | low | medium | high | xhigh | max
  /clear  /new     start a new session
  /tree            the sessions and their branches: jump, fork, rename
  /fork            the same, to start a branch
  /rename <name>   name the branch this session is on
  /tools           list the registered tools
  /ps              what the runtime is running, and what it just ran
  /session         where this session is being written, and its head
  /plugins         list the loaded plugins, their state and their commands
  /reload [name]   reload the plugins from disk
  /skills          list the skills the model can open
  /help            this list
  /quit            exit
  !cmd             run a shell command; its output goes to the transcript

── keys ──────────────────────────────────────────
  @           lists the workspace's files, to write a path with
  Esc         clears a selection, cancels a run, or returns focus
  Ctrl-C      quits
  Ctrl-P      cycles model
  Ctrl-T      shows reasoning
  Ctrl-O      opens the session tree
  F6          focus a plugin panel
  PageUp/Dn   scroll transcript
  Mouse wheel scroll transcript
  Mouse drag  select transcript text; release copies it";

/// Map a crossterm mouse kind to the short name a surface callback sees.
fn mouse_button(kind: MouseEventKind) -> &'static str {
    match kind {
        MouseEventKind::Down(MouseButton::Left)
        | MouseEventKind::Up(MouseButton::Left)
        | MouseEventKind::Drag(MouseButton::Left) => "left",
        MouseEventKind::Down(MouseButton::Right)
        | MouseEventKind::Up(MouseButton::Right)
        | MouseEventKind::Drag(MouseButton::Right) => "right",
        MouseEventKind::Down(MouseButton::Middle)
        | MouseEventKind::Up(MouseButton::Middle)
        | MouseEventKind::Drag(MouseButton::Middle) => "middle",
        _ => "unknown",
    }
}

/// Map a crossterm key to the normalized event a surface callback sees.
fn surface_key_event(key: KeyEvent) -> SurfaceEvent {
    let mut modifiers = Vec::new();
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        modifiers.push("control".to_owned());
    }
    if key.modifiers.contains(KeyModifiers::SHIFT) {
        modifiers.push("shift".to_owned());
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        modifiers.push("alt".to_owned());
    }

    SurfaceEvent::Key {
        code: key_name(key.code),
        modifiers,
    }
}

fn key_name(code: KeyCode) -> String {
    match code {
        KeyCode::Char(ch) => ch.to_string(),
        KeyCode::Enter => "enter".to_owned(),
        KeyCode::Esc => "esc".to_owned(),
        KeyCode::Backspace => "backspace".to_owned(),
        KeyCode::Tab => "tab".to_owned(),
        KeyCode::Up => "up".to_owned(),
        KeyCode::Down => "down".to_owned(),
        KeyCode::Left => "left".to_owned(),
        KeyCode::Right => "right".to_owned(),
        KeyCode::PageUp => "pageup".to_owned(),
        KeyCode::PageDown => "pagedown".to_owned(),
        KeyCode::Home => "home".to_owned(),
        KeyCode::End => "end".to_owned(),
        KeyCode::Delete => "delete".to_owned(),
        KeyCode::Insert => "insert".to_owned(),
        KeyCode::F(n) => format!("f{n}"),
        other => format!("{other:?}").to_lowercase(),
    }
}

fn parse_thinking(raw: &str) -> Result<Option<ThinkingLevel>, String> {
    Ok(match raw {
        "" | "off" | "none" => None,
        "minimal" => Some(ThinkingLevel::Minimal),
        "low" => Some(ThinkingLevel::Low),
        "medium" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" => Some(ThinkingLevel::XHigh),
        "max" => Some(ThinkingLevel::Max),
        other => return Err(format!("`{other}` is not a thinking level — try /help")),
    })
}

/// Start the UI and run until the user quits.
///
/// # Errors
///
/// Fails when the terminal cannot be put into raw mode or drawn to.
pub async fn run(
    mut options: HarnessOptions,
    resume: Option<session::Resume>,
    confirm: bool,
) -> std::io::Result<()> {
    // Checked before anything is created, so a piped invocation gets advice
    // rather than a stray session file and an errno.
    if !std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "the terminal UI needs a terminal — use `aphid -p \"…\"` to run a prompt without one",
        ));
    }

    let (events, mut receiver) = runtime::channel();
    // One set of reply channels, shared by whoever asks and whoever answers.
    let answers = Answers::default();

    options
        .composition
        .mount(
            Arc::new(UiComponent::new(events.clone(), &options.composition)),
            serde_json::Value::Null,
        )
        .map_err(std::io::Error::other)?;
    if confirm {
        let permissions = Arc::new(Permissions::new(Arc::new(UiConfirmer::new(
            events.clone(),
            answers.clone(),
        ))));
        options
            .composition
            .mount(
                Arc::new(PermissionGate::new(None, permissions, &options.composition)),
                serde_json::Value::Null,
            )
            .map_err(std::io::Error::other)?;
    }

    let workspace = options.workspace.clone();
    let cwd = options.cwd.clone();
    let thinking = options.thinking;
    let model_id = options.model.id.to_string();

    // One record of what is running, shared by the tools, the scripts and `/ps`.
    let processes = Arc::clone(&options.processes);

    // Scripts print through the app loop, because the UI owns the screen.
    let plugin_files = std::mem::take(&mut options.plugin_files);
    let mut notes: Vec<String> = Vec::new();
    let (host, plugin_problems) = scripts::load(
        &workspace,
        &plugin_files,
        Arc::new(UiSink::new(events.clone())),
        &processes,
    );
    // Mounted before anything that offers a command or a panel: those declare
    // `commands` and `surfaces` in their `inject`, so they wait for this and
    // nothing has to arrange the order.
    let registries = crate::registries::Registries::for_composition(&options.composition);
    options
        .composition
        .add(
            Arc::clone(&registries) as Arc<dyn aphid_agent::rt::Component>,
            serde_json::Value::Null,
        )
        .await
        .map_err(std::io::Error::other)?;

    // Reconciled rather than mounted wholesale: the loader is what `/reload`
    // talks to, and starting from an empty composition means the first
    // reconciliation is the initial load with no second code path for it.
    let mut plugin_loader = aphid_agent::rt::Loader::new(
        &options.composition,
        Arc::new(crate::scripting::Scripts::new(
            host.clone(),
            &options.composition,
        )),
    );
    if !host.is_empty() {
        let rows = match crate::scripting::read(workspace.root()) {
            Ok(rows) => rows,
            Err(error) => {
                notes.push(error);
                Vec::new()
            }
        };
        let entries = crate::scripting::compose(&plugin_files, &rows);
        let report = plugin_loader.reconcile(entries).await;
        for (id, error) in &report.failed {
            notes.push(format!("plugin {id}: {error}"));
        }
        options.host = Some(host.clone());
    }

    let directory = sessions_dir();
    let (session, resumed) = session::attach(
        &directory,
        workspace.root(),
        &cwd,
        Some(&model_id),
        resume.as_ref(),
        Arc::clone(&options.composition.transcript),
    )?;
    // Mounted rather than pushed in a particular place: it subscribes when it
    // loads, and the loop announces to whatever is subscribed by then.
    options
        .composition
        .add(session.clone(), serde_json::Value::Null)
        .await
        .map_err(std::io::Error::other)?;

    let session_id = session.id();
    let session_path = session.path();

    // Kept before the options are consumed: the app reports fiber state from
    // it, and the loader reconciles against it.
    let composition = options.composition.clone();
    composition
        .bus
        .emit(&mut crate::events::SessionStart(crate::events::Session {
            id: session_id.clone(),
            path: session_path.clone(),
            reason: if resumed.is_some() { "resume" } else { "new" }.to_owned(),
            restored: 0,
        }));
    let mut harness = harness::build(options);
    let mut app = App::new(&harness, thinking, &processes);
    app.answers = answers;
    app.session_label = session_label(&session);
    app.session = Some(session);
    app.host = Some(host.clone());
    app.composition = Some(composition.clone());
    app.registries = Some(Arc::clone(&registries));
    // Asked once, at load: what the plugins registered does not change during
    // a session, and an update must be able to answer without the host.
    app.plugin_commands = crate::scripting::registered_commands(registries.commands())
        .into_iter()
        .map(|command| command.invocation)
        .collect();
    // Asked of the bus rather than of the source, so `/reload` moves them: a
    // plugin that starts listening for ticks starts the timer, and one that
    // stops stops it. The old version read this once from the files and could
    // not be right afterwards.
    app.plugins_watch_notices = composition.bus.has_listeners::<crate::events::Notice>();
    app.plugins_tick =
        composition.bus.has_listeners::<crate::events::Tick>() || !registries.surfaces().is_empty();
    app.plugins_draw = !registries.surfaces().is_empty();

    if resumed.is_none() {
        app.scrollback.push_logo();
    }

    for note in &harness.notes {
        app.scrollback.push_notice(note.clone());
    }
    for diagnostic in &harness.diagnostics {
        app.scrollback.push_notice(format!(
            "skipped skill {}: {}",
            diagnostic.path.display(),
            diagnostic.message
        ));
    }
    for problem in &plugin_problems {
        app.scrollback.push_notice(problem.to_string());
    }
    if let Some(transcript) = resumed {
        app.replay(&transcript);
        // Splice the loaded conversation in after the freshly built system
        // prompt, so resuming picks up today's project context.
        let restored = session::splice(&mut harness.agent, &transcript, app.session.as_deref());
        app.scrollback
            .push_notice(format!("── resumed {restored} messages ──"));
    }
    app.scrollback.push_notice(format!(
        "aphid · {} · {} — /help for commands",
        harness.agent.model().id,
        workspace.root().display()
    ));

    let mut executor = Executor::new(harness.agent, &app, events.clone());
    executor.cwd.clone_from(&cwd);
    executor.plugins = Some(spawn_plugin_hub(
        host.clone(),
        Arc::clone(&composition.bus),
        Arc::clone(&registries),
        events.clone(),
    ));
    if !host.is_empty() {
        executor.loader = Some(Arc::new(tokio::sync::Mutex::new(PluginLoader {
            loader: plugin_loader,
            root: workspace.root().to_path_buf(),
            home: crate::context::home_dir(),
        })));
    }

    let (mut terminal, kitty) = setup()?;
    spawn_input_thread(&events);
    let result = runtime::run(
        &mut app,
        &mut executor,
        &mut terminal,
        &events,
        &mut receiver,
    )
    .await;
    restore(&mut terminal, kitty)?;
    // Before the session hooks, so they are not racing the script thread on
    // the way out. Its queue is drained first.
    if let Some(plugins) = executor.plugins.take() {
        plugins.stop();
    }

    // After the terminal is back: a listener that writes to standard error then
    // lands on a screen that is its own again.
    composition
        .bus
        .emit(&mut crate::events::SessionEnd(crate::events::Session {
            id: session_id.clone(),
            path: session_path.clone(),
            reason: "end".to_owned(),
            restored: 0,
        }));
    // Written back whether or not anybody listened, and last, so a listener
    // that saved on the way out is included.
    host.flush();

    result
}

/// Everything the model must not own.
///
/// The agent above all: it is parked here between runs and moved into the
/// run's own task while one is in flight, which is why no update can reach for
/// it and why every use of it is an effect.
pub(crate) struct Executor {
    /// The runtime that owns async work, including work requested by a GUI
    /// callback that does not run inside Tokio's entered context.
    runtime: tokio::runtime::Handle,
    /// The agent, parked between runs.
    ///
    /// Behind a lock because the run's own task is what puts it back: nothing
    /// else can, and `perform` cannot wait for it.
    idle: Arc<Mutex<Option<Agent>>>,
    /// The task watching the run, kept so shutdown can stop watching.
    running: Option<tokio::task::JoinHandle<()>>,
    /// What was asked for while the agent was away, applied when it comes
    /// back. A `/model` chosen mid-run used to be dropped outright, and a
    /// `/clear` was sent to the model as the word `/clear`.
    pending: Vec<Effect>,
    handle: AgentHandle,
    processes: Arc<exec::Registry>,
    workspace: Workspace,
    answers: Answers<Decision>,
    /// The workspace's files, read once and followed by a watcher.
    ///
    /// Built the first time `@` asks for it and kept for the rest of the
    /// session. `Err` remembers that building it failed, so a tree that cannot
    /// be read is not walked again at every keystroke.
    files: Option<Result<Arc<crate::files::Index>, ()>>,
    /// The one thread that calls into a script. Nothing here waits on it: a
    /// job goes in and its answer comes back as a message.
    pub(crate) plugins: Option<PluginHub>,
    /// Keeps the plugin composition in step with the files on disk. `None`
    /// when no plugins were loaded, and there is nothing to reconcile.
    pub(crate) loader: Option<Arc<tokio::sync::Mutex<PluginLoader>>>,
    /// The file the conversation is written to, which a checkout moves.
    session: Option<Arc<SessionComponent>>,
    /// Where the plugins hear that the session changed.
    bus: Option<Arc<aphid_agent::rt::Bus>>,
    /// Where the agent works, recorded in a new session's header.
    pub(crate) cwd: PathBuf,
    /// Where a new session is written.
    pub(crate) sessions_dir: PathBuf,
    hub: Hub<Msg>,
}

/// What a reload amounted to, in one line.
fn describe(report: &aphid_agent::rt::Report, problems: &[crate::scripting::Diagnostic]) -> String {
    let mut parts = Vec::new();
    for (label, ids) in [
        ("loaded", &report.mounted),
        ("reloaded", &report.reloaded),
        ("unloaded", &report.unmounted),
    ] {
        if !ids.is_empty() {
            parts.push(format!("{label} {}", ids.join(", ")));
        }
    }
    for (id, error) in &report.failed {
        parts.push(format!("{id} failed: {error}"));
    }
    for problem in problems {
        parts.push(format!("{}: {}", problem.path.display(), problem.message));
    }
    if parts.is_empty() {
        return "nothing changed".to_owned();
    }
    parts.join(" · ")
}

/// The loader plus what it needs to build a fresh list of entries.
pub(crate) struct PluginLoader {
    pub(crate) loader: aphid_agent::rt::Loader,
    pub(crate) root: PathBuf,
    pub(crate) home: Option<PathBuf>,
}

impl Executor {
    /// Everything the loop will need that the model must not hold.
    pub(crate) fn new(agent: Agent, app: &App, hub: Hub<Msg>) -> Self {
        Self {
            runtime: tokio::runtime::Handle::current(),
            handle: agent.handle(),
            idle: Arc::new(Mutex::new(Some(agent))),
            running: None,
            pending: Vec::new(),
            processes: Arc::clone(&app.processes),
            workspace: app.workspace.clone(),
            answers: app.answers.clone(),
            files: None,
            plugins: None,
            loader: None,
            session: app.session.clone(),
            bus: app
                .composition
                .as_ref()
                .map(|composition| Arc::clone(&composition.bus)),
            cwd: app.workspace.root().to_path_buf(),
            sessions_dir: sessions_dir(),
            hub,
        }
    }

    /// Do one thing, and report back with messages.
    ///
    /// Reads nothing of the model and writes nothing to it. Everything it
    /// learns goes back on the hub.
    pub(crate) fn perform(&mut self, effect: Effect) {
        match effect {
            Effect::StartRun(prompt) => self.start_run(prompt),
            Effect::Cancel => self.handle.cancel(),
            // The three that need the agent itself. Each is held when it is
            // away and applied the moment it is back, so nothing is lost.
            held @ (Effect::SetModel(_) | Effect::SetThinking(_)) => {
                match self
                    .idle
                    .lock()
                    .ok()
                    .as_deref_mut()
                    .and_then(Option::as_mut)
                {
                    Some(agent) => apply_to_agent(agent, held, &self.hub),
                    None => self.pending.push(held),
                }
            }
            Effect::ListSessions => self.list_sessions(),
            Effect::Checkout { path, node, how } => {
                self.with_idle_agent(|this, agent| {
                    this.checkout(agent, &path, node.as_deref(), how)
                });
            }
            Effect::NewSession => self.with_idle_agent(Self::new_session),
            Effect::ForkAt { prompt, after } => {
                self.with_idle_agent(|this, agent| this.fork_at(agent, prompt, after));
            }
            Effect::Rename { at, text } => self.with_idle_agent(|this, _agent| {
                let Some(session) = &this.session else {
                    this.hub.send(Msg::Notice(NOT_SAVED.to_owned()));
                    return;
                };
                let said = match session::rename(session, at.as_deref(), &text) {
                    Ok(()) => format!("── this branch is now “{text}” ──"),
                    Err(error) => format!("cannot name the branch: {error}"),
                };
                this.hub.send(Msg::Notice(said));
            }),
            Effect::Bang(command) => {
                let processes = Arc::clone(&self.processes);
                let root = self.workspace.root().to_path_buf();
                let hub = self.hub.clone();
                self.runtime.spawn(async move {
                    let output = run_bang(&processes, &root, &command).await;
                    hub.send(Msg::BangOutput { command, output });
                });
            }
            Effect::SearchFiles { query } => self.search_files(query),
            Effect::AttachFile { path } => {
                let workspace = self.workspace.clone();
                let hub = self.hub.clone();
                // A whole file is read, so this is not work for the thread
                // that draws the prompt.
                self.runtime
                    .spawn_blocking(move || match crate::attach::read(&workspace, &path) {
                        Ok(body) => {
                            hub.send(Msg::Attached { path, body });
                        }
                        Err(error) => {
                            hub.send(Msg::Notice(error));
                        }
                    });
            }
            Effect::Copy(text) => {
                let lines = text.lines().count();
                let outcome = clipboard::copy(&text);
                self.hub.send(Msg::Copied { lines, outcome });
            }
            Effect::Kill(id) => self.processes.kill(id),
            Effect::SnapshotProcesses => {
                self.hub.send(Msg::Processes(self.processes.snapshot()));
            }
            Effect::Answer { id, decision } => self.answers.answer(id, decision),
            Effect::PluginCommand { name, args } => {
                self.to_plugins(PluginJob::Command { name, args });
            }
            Effect::PluginNotice(text) => self.to_plugins(PluginJob::Notice(text)),
            Effect::ReloadPlugins(named) => self.reload_plugins(named),
            Effect::Surface {
                plugin,
                name,
                event,
            } => self.to_plugins(PluginJob::Surface {
                plugin,
                name,
                event,
            }),
            Effect::RefreshSurfaces => self.to_plugins(PluginJob::Refresh),
            Effect::PluginTick => self.to_plugins(PluginJob::Tick),
            Effect::Quit => {
                // Releasing the questions first unwinds whoever is blocked on
                // one; cancelling alone would leave it waiting out its timeout.
                self.answers.abandon_all();
                self.handle.cancel();
            }
        }
    }

    /// Bring the plugin composition back in step with the files on disk.
    ///
    /// Runs on a task of its own and reports as a notice, because reconciling
    /// awaits every departing plugin's teardown and the loop that draws the
    /// prompt must not wait for that.
    fn reload_plugins(&self, named: Option<String>) {
        let Some(loader) = self.loader.clone() else {
            let _ = self
                .hub
                .send(Msg::Notice("no plugins are loaded".to_owned()));
            return;
        };
        let hub = self.hub.clone();

        self.runtime.spawn(async move {
            let mut guard = loader.lock().await;
            let PluginLoader { loader, root, home } = &mut *guard;

            let (files, problems) = crate::scripting::discover(root, home.as_deref());
            let rows = match crate::scripting::read(root) {
                Ok(rows) => rows,
                Err(error) => {
                    let _ = hub.send(Msg::Notice(error));
                    Vec::new()
                }
            };
            let entries = crate::scripting::compose(&files, &rows);

            // A named reload takes that one down whatever the file says, so an
            // edit that changed nothing the loader compares still gets picked
            // up. It is the case you are in while you are writing a plugin.
            if let Some(name) = &named {
                let Some(index) = entries.iter().position(|entry| entry.id == *name) else {
                    let _ = hub.send(Msg::Notice(format!("no plugin called `{name}`")));
                    return;
                };
                let mut down = entries.clone();
                down[index].disabled = true;
                loader.reconcile(down).await;
            }

            let report = loader.reconcile(entries).await;
            let _ = hub.send(Msg::Notice(describe(&report, &problems)));
        });
    }

    /// Queue a job for the script thread. Never waits.
    fn to_plugins(&self, job: PluginJob) {
        if let Some(plugins) = &self.plugins {
            plugins.send(job);
        }
    }

    /// Answer one query from the file index, off the loop.
    ///
    /// `spawn_blocking` and not `spawn`: the search is synchronous and takes
    /// the index's lock, which the background scan holds while it swaps in
    /// what it found. Waiting for that on the runtime's own threads would stop
    /// the screen with it.
    fn search_files(&mut self, query: String) {
        let index = self.files.get_or_insert_with(|| {
            crate::files::Index::open(self.workspace.root())
                .map(Arc::new)
                .map_err(|error| {
                    self.hub
                        .send(Msg::Notice(format!("cannot read the file list: {error}")));
                })
        });
        let Ok(index) = index else { return };

        let index = Arc::clone(index);
        let hub = self.hub.clone();
        self.runtime.spawn_blocking(move || {
            // `None` is an index that has not finished starting. Say nothing:
            // the next keystroke asks again, and the list keeps its `…`.
            if let Some(paths) = index.search(&query, FILE_MATCHES) {
                hub.send(Msg::FileMatches { query, paths });
            }
        });
    }

    /// Run `work` with the agent, if it is here. While a run has it, the
    /// session cannot move, and the model is told why.
    fn with_idle_agent(&mut self, work: impl FnOnce(&mut Self, &mut Agent)) {
        let idle = Arc::clone(&self.idle);
        let Ok(mut slot) = idle.lock() else { return };
        match slot.as_mut() {
            Some(agent) => work(self, agent),
            None => {
                self.hub.send(Msg::Notice(RUN_GOING.to_owned()));
            }
        }
    }

    /// Read every session of the workspace, off the loop.
    fn list_sessions(&self) {
        let dir = self.sessions_dir.clone();
        let root = self.workspace.root().to_path_buf();
        let hub = self.hub.clone();
        self.runtime.spawn_blocking(move || {
            hub.send(Msg::Sessions(tree_sessions(&dir, &root)));
        });
    }

    /// Tell the plugins the session changed.
    fn announce(&self, start: bool, reason: &str) {
        let (Some(bus), Some(session)) = (&self.bus, &self.session) else {
            return;
        };
        let about = crate::events::Session {
            id: session.id(),
            path: session.path(),
            reason: reason.to_owned(),
            restored: 0,
        };
        if start {
            bus.emit(&mut crate::events::SessionStart(about));
        } else {
            bus.emit(&mut crate::events::SessionEnd(about));
        }
    }

    /// Move the session to `path`, and there to `node`.
    fn checkout(
        &mut self,
        agent: &mut Agent,
        path: &std::path::Path,
        node: Option<&str>,
        how: session::Move,
    ) {
        let Some(session) = self.session.clone() else {
            self.hub.send(Msg::Notice(NOT_SAVED.to_owned()));
            return;
        };

        let mut notices = Vec::new();
        if session.path().as_deref() != Some(path) {
            self.announce(false, "switch");
            match session::open(&session, agent, &session::Resume::head(path.to_path_buf())) {
                Ok(restored) => {
                    notices.push(format!("── opened a session of {restored} messages ──"))
                }
                Err(error) => {
                    self.announce(true, "switch");
                    self.hub
                        .send(Msg::Notice(format!("cannot open the session: {error}")));
                    return;
                }
            }
            self.announce(true, "switch");
        }

        let mut prefill = None;
        if let Some(node) = node {
            match session::checkout(&session, agent, node, how) {
                Ok(done) => {
                    prefill = done.prefill;
                    notices.push(match how {
                        session::Move::Jump => "── jumped to a branch ──".to_owned(),
                        session::Move::Fork if prefill.is_some() => {
                            "── new branch: edit the prompt and send it ──".to_owned()
                        }
                        session::Move::Fork => {
                            "── new branch: the next prompt starts it ──".to_owned()
                        }
                    });
                }
                Err(error) => notices.push(format!("cannot move there: {error}")),
            }
        }

        self.hub.send(Msg::CheckedOut {
            label: session_label(&session),
            history: crate::tui::scrollback::replayed(agent.transcript()),
            prefill,
            notice: notices.join("\n"),
        });
    }

    /// Start a branch at the `prompt`-th prompt of the agent's conversation,
    /// or after the answer to it.
    fn fork_at(&mut self, agent: &mut Agent, prompt: usize, after: bool) {
        let Some(session) = self.session.clone() else {
            self.hub.send(Msg::Notice(NOT_SAVED.to_owned()));
            return;
        };
        let transcript = agent.transcript();
        let role = |index: usize| transcript.get(index).map(|message| message.role());
        let Some(asked) = (0..transcript.len())
            .filter(|index| role(*index) == Some(aphid_core::Role::User))
            .nth(prompt)
        else {
            self.hub.send(Msg::Notice(
                "that prompt is not in the conversation".to_owned(),
            ));
            return;
        };
        let index = if after {
            (asked + 1..transcript.len())
                .take_while(|index| role(*index) != Some(aphid_core::Role::User))
                .last()
                .unwrap_or(asked)
        } else {
            asked
        };
        let node = session
            .with_store(|store| store.line().get(index).cloned().flatten())
            .ok()
            .flatten();
        let (Some(node), Some(path)) = (node, session.path()) else {
            self.hub
                .send(Msg::Notice("that message is not saved yet".to_owned()));
            return;
        };
        self.checkout(agent, &path, Some(&node), session::Move::Fork);
    }

    /// Start a new session file, and clear the conversation.
    fn new_session(&mut self, agent: &mut Agent) {
        let Some(session) = self.session.clone() else {
            // Nothing is written, so there is no file to change: only clear.
            let keep = usize::from(
                agent
                    .transcript()
                    .get(0)
                    .is_some_and(|m| m.role() == aphid_core::Role::System),
            );
            agent.transcript_mut().truncate(keep);
            self.hub.send(Msg::CheckedOut {
                label: NOT_SAVED.to_owned(),
                history: Vec::new(),
                prefill: None,
                notice: "── new session ──".to_owned(),
            });
            return;
        };
        self.announce(false, "switch");
        let started = session::start(
            &session,
            agent,
            &self.sessions_dir,
            self.workspace.root(),
            &self.cwd,
        );
        self.announce(true, "new");
        let notice = match started {
            Ok(()) => "── new session ──".to_owned(),
            Err(error) => format!("cannot start a new session: {error}"),
        };
        self.hub.send(Msg::CheckedOut {
            label: session_label(&session),
            history: Vec::new(),
            prefill: None,
            notice,
        });
    }

    fn start_run(&mut self, prompt: crate::attach::Prompt) {
        let Some(mut agent) = self.idle.lock().ok().and_then(|mut idle| idle.take()) else {
            // Still away with the last run. The queue is pumped again when it
            // reports back, so the prompt is not lost.
            return;
        };
        // Whatever arrived while the last run held it.
        for held in std::mem::take(&mut self.pending) {
            apply_to_agent(&mut agent, held, &self.hub);
        }

        let work = self.runtime.spawn(async move {
            // The parts borrow the prompt, which lives until the run ends.
            let inputs = prompt.inputs();
            let outcome = agent.prompt_parts(&inputs).await;
            (agent, outcome)
        });

        // A task of its own, because `perform` cannot wait and the agent has
        // to come back: without this it goes into the run and stays there, and
        // every later prompt is accepted and never sent.
        let slot = Arc::clone(&self.idle);
        let hub = self.hub.clone();
        self.running = Some(self.runtime.spawn(async move {
            match work.await {
                Ok((agent, outcome)) => {
                    // Back in the slot *before* the news goes out, so a
                    // `RunEnded` handled on the very next pass finds an idle
                    // agent to start the queue with.
                    if let Ok(mut slot) = slot.lock() {
                        *slot = Some(agent);
                    }
                    hub.send(Msg::RunEnded {
                        stop: outcome.stop,
                        turns: outcome.turns,
                        error: outcome.error,
                    });
                }
                Err(error) => {
                    hub.send(Msg::RunFailed(error.to_string()));
                }
            }
        }));
    }
}

/// Start the thread that calls into the scripts, and turn what it reports
/// into messages.
fn spawn_plugin_hub(
    host: Arc<crate::scripting::PluginHost>,
    bus: Arc<aphid_agent::rt::Bus>,
    registries: Arc<crate::registries::Registries>,
    hub: Hub<Msg>,
) -> PluginHub {
    PluginHub::spawn(host, bus, registries, move |report| {
        match report {
            PluginReport::Command(actions) => {
                for action in actions {
                    hub.send(match action {
                        PluginAction::Notice(text) => Msg::Notice(text),
                        PluginAction::NewSession => Msg::NewSession,
                    });
                }
            }
            PluginReport::Surface {
                plugin, actions, ..
            } => {
                hub.send(Msg::SurfaceDone {
                    plugin,
                    // No surface by that name any more: an empty answer, which
                    // the update reads as "it is gone, take the focus back".
                    actions: actions.unwrap_or_default(),
                });
            }
            PluginReport::Surfaces(open) => {
                hub.send(Msg::Panes(Panes::of(open)));
            }
        };
    })
}

/// What `/session` says: the id, the message the session continues from, and
/// the file.
pub(crate) fn session_label(session: &SessionComponent) -> String {
    let Some(path) = session.path() else {
        return NOT_SAVED.to_owned();
    };
    let id = session.id().unwrap_or_default();
    let tip = session
        .with_store(|store| store.tip().map(ToOwned::to_owned))
        .ok()
        .flatten();
    match tip {
        Some(tip) => format!("{id}:{tip} — {}", path.display()),
        None => format!("{id} — {}", path.display()),
    }
}

/// Said when there is no session file to move.
const NOT_SAVED: &str = "this session is not being saved";

/// The sessions of the workspace at `root`, newest first, for the tree.
pub(crate) fn tree_sessions(
    dir: &std::path::Path,
    root: &std::path::Path,
) -> Vec<crate::tui::tree::TreeSession> {
    session::list_for(dir, root)
        .into_iter()
        .filter_map(|summary| {
            let view = session::Tree::read(&summary.path).ok()?.view();
            Some(crate::tui::tree::TreeSession {
                path: summary.path,
                view,
                open: false,
            })
        })
        .collect()
}

/// Do one of the effects that only the agent itself can answer.
fn apply_to_agent(agent: &mut Agent, effect: Effect, hub: &Hub<Msg>) {
    match effect {
        Effect::SetModel(model) => {
            // The key belongs to the provider, not to the session: switching
            // to a model from somewhere else has to switch credentials with
            // it, or the next request goes out signed by the wrong provider.
            match api_key(&model) {
                Ok(key) => agent.set_api_key(Some(key)),
                Err(note) => {
                    agent.set_api_key(None);
                    hub.send(Msg::Notice(note));
                }
            }
            agent.set_model(*model);
        }
        Effect::SetThinking(level) => agent.set_thinking(level),
        other => debug_assert!(false, "not the agent's to do: {other:?}"),
    }
}

impl Program for App {
    type Msg = Msg;
    type Effect = Effect;

    fn update(&mut self, msg: Msg) -> Cmd<Effect> {
        App::update(self, msg)
    }

    fn timer(&self, timer: Timer) -> Option<Msg> {
        Some(match timer {
            Timer::Frame => Msg::Frame,
            Timer::Poll => Msg::Poll,
            Timer::Tick => Msg::Tick,
        })
    }

    fn subs(&self) -> Subs {
        self.wanted_subs()
    }

    fn done(&self) -> bool {
        self.quitting()
    }
}

impl Draw for App {
    type Cache = render::CodeCache;

    fn draw(&self, frame: &mut Frame<'_>, cache: &mut Self::Cache) {
        render::draw(self, frame, cache);
    }

    fn laid_out(cache: &Self::Cache) -> Option<Msg> {
        render::laid_out(cache)
    }
}

impl Effects for Executor {
    type Program = App;

    fn perform(&mut self, effect: Effect, _hub: &Hub<Msg>) {
        Executor::perform(self, effect);
    }

    fn start(&mut self, _hub: &Hub<Msg>) {
        // The panels want drawing before the first frame, not after it.
        self.perform(Effect::RefreshSurfaces);
    }

    fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            running.abort();
        }
    }
}

/// Split `/name rest` into its two halves. `None` when the line is a prompt.
fn split_command(line: &str) -> Option<(&str, &str)> {
    let line = line.strip_prefix('/')?;
    let (name, rest) = line.split_once(' ').unwrap_or((line, ""));
    Some((name, rest.trim()))
}

/// Run a `!` command to completion in the workspace root, and return its
/// output. The same engine and the same one-line status markers as the `bash`
/// tool; only the tool context is missing, because a `!` command belongs to
/// no tool call.
async fn run_bang(
    processes: &Arc<exec::Registry>,
    root: &std::path::Path,
    command: &str,
) -> String {
    // stdout and stderr are pumped concurrently and appended to one buffer, so
    // the output reads the way it would in a terminal, as in the `bash` tool.
    let collected = Arc::new(Mutex::new(String::new()));
    let sink = {
        let collected = Arc::clone(&collected);
        Arc::new(move |_stream: exec::Stream, line: &str| {
            if let Ok(mut buffer) = collected.lock() {
                buffer.push_str(line);
                buffer.push('\n');
            }
        })
    };

    let spec = exec::Spec::new("tui", command).cwd(Some(root.to_path_buf()));
    let status = exec::run(processes, spec, None, sink).await;

    let mut output = collected.lock().expect("output lock").clone();
    match status {
        exec::Status::Exited(0) => {}
        // A non-zero exit is not an error — plenty of commands report through
        // their status, and the user ran this one on purpose.
        exec::Status::Exited(code) => output.push_str(&format!("\n[exit code {code}]")),
        exec::Status::Signalled => output.push_str("\n[terminated by signal]"),
        exec::Status::TimedOut => output.push_str("\n[timed out]"),
        exec::Status::Cancelled => output.push_str("\n[cancelled]"),
        exec::Status::Killed | exec::Status::Killing => output.push_str("\n[killed]"),
        exec::Status::Failed(error) => output.push_str(&format!("\n[{error}]")),
        exec::Status::Running | exec::Status::Detached => {}
    }
    if output.is_empty() {
        output.push_str("[no output]");
    }
    output
}

/// The input box grows with content up to this many rows, then scrolls.
pub(crate) const MAX_INPUT_ROWS: u16 = 4;

/// The key for a model, from the variable the model itself names.
///
/// The error is a notice rather than a failure: the user may be about to export
/// the variable, and a session that dies on a mistyped `/model` would be worse
/// than one that says what is missing.
fn api_key(model: &Model) -> Result<CompactString, String> {
    let Some(variable) = &model.api_key_env else {
        return Err(format!("{} names no API key variable", model.id));
    };
    match std::env::var(variable.as_str()) {
        Ok(key) if !key.is_empty() => Ok(key.into()),
        _ => Err(format!("{variable} is not set, and {} needs it", model.id)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::permissions::{Confirmer, Risk};
    use crate::tui::render::ScrollbackCache;
    use aphid_agent::testing::{Turn, scripted};
    use aphid_core::{Role, providers::deepseek};
    use ratatui::crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};

    fn agent_with(turns: Vec<Turn>) -> Agent {
        let (backend, _script) = scripted(turns);
        Agent::builder()
            .model(deepseek::flash())
            .system("terse")
            .stream_fn(backend)
            .build()
    }

    fn app_for(agent: &Agent) -> App {
        let mut app = App::new_for_test(agent);
        app.status = Status::from_model(agent.model());
        app
    }

    /// A prompt of text alone, which is what a typed line makes.
    fn prompt(line: &str) -> crate::attach::Prompt {
        crate::attach::Prompt::text(line)
    }

    /// Type a line and press Enter, collecting everything it asked for.
    fn type_line(app: &mut App, line: &str) -> Vec<Effect> {
        let mut effects = Vec::new();
        for c in line.chars() {
            effects.extend(press(app, KeyCode::Char(c)));
        }
        effects.extend(press(app, KeyCode::Enter));
        effects
    }

    /// Type a line without ending it, for a test that has more to do first.
    fn typed(app: &mut App, text: &str) -> Vec<Effect> {
        let mut effects = Vec::new();
        for c in text.chars() {
            effects.extend(press(app, KeyCode::Char(c)));
        }
        effects
    }

    fn press(app: &mut App, code: KeyCode) -> Vec<Effect> {
        app.update(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)))
            .into_effects()
    }

    fn mouse(kind: MouseEventKind) -> MouseEvent {
        MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// The agent, when it is not away with a run.
    fn parked(ex: &Executor) -> Option<std::sync::MutexGuard<'_, Option<Agent>>> {
        let slot = ex.idle.lock().expect("the slot");
        slot.is_some().then_some(slot)
    }

    /// Wait for the run to report back, and apply what it said.
    async fn settle(
        app: &mut App,
        ex: &mut Executor,
        inbox: &mut tokio::sync::mpsc::UnboundedReceiver<Msg>,
    ) -> Msg {
        let msg = tokio::time::timeout(Duration::from_secs(5), inbox.recv())
            .await
            .expect("the run should report back")
            .expect("a message");
        for effect in app.update(msg.clone()).into_effects() {
            ex.perform(effect);
        }
        msg
    }

    /// An executor with nothing but the agent in it, for the few tests that
    /// are about the hand-off rather than about the model.
    fn executor(agent: Agent, hub: Hub<Msg>) -> Executor {
        Executor {
            runtime: tokio::runtime::Handle::current(),
            handle: agent.handle(),
            idle: Arc::new(Mutex::new(Some(agent))),
            running: None,
            pending: Vec::new(),
            processes: Arc::new(exec::Registry::new()),
            workspace: Workspace::new(std::env::temp_dir()),
            answers: Answers::default(),
            files: None,
            plugins: None,
            loader: None,
            session: None,
            bus: None,
            cwd: std::env::temp_dir(),
            sessions_dir: std::env::temp_dir(),
            hub,
        }
    }

    // ---- the file list ----------------------------------------------------

    /// Open the list and fill it, the way the executor would.
    fn open_files(app: &mut App, paths: &[&str]) -> Vec<Effect> {
        let asked = press(app, KeyCode::Char('@'));
        assert_eq!(
            asked,
            [Effect::SearchFiles {
                query: String::new()
            }],
            "opening the list asks for the head of the index"
        );
        answer(app, "", paths);
        asked
    }

    /// Hand the list what the index found for `query`.
    fn answer(app: &mut App, query: &str, paths: &[&str]) {
        app.update(Msg::FileMatches {
            query: query.to_owned(),
            paths: paths.iter().map(|path| (*path).to_owned()).collect(),
        });
    }

    fn shown(app: &App) -> Vec<String> {
        app.files
            .as_ref()
            .expect("the list is open")
            .shown()
            .iter()
            .map(|row| row.label.clone())
            .collect()
    }

    #[test]
    fn an_at_sign_opens_the_file_list_and_enter_opens_the_question() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);

        open_files(&mut app, &["src/main.rs", "src/lib.rs"]);
        assert_eq!(app.input.text(), "@", "the trigger is in the box");
        assert_eq!(shown(&app), ["src/main.rs", "src/lib.rs"]);

        press(&mut app, KeyCode::Enter);
        assert!(app.files.is_none(), "choosing closes the list");
        assert!(
            matches!(app.modal, Some(Modal::FileAction { .. })),
            "and opens the question of what the file is for"
        );
        assert_eq!(
            app.input.text(),
            "@",
            "the trigger waits for the answer, so either one can replace it"
        );
    }

    #[test]
    fn enter_in_the_question_writes_the_path_and_asks_for_nothing() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);

        open_files(&mut app, &["src/main.rs"]);
        press(&mut app, KeyCode::Enter);
        let asked = press(&mut app, KeyCode::Enter);

        assert!(app.modal.is_none(), "answering closes the question");
        assert_eq!(app.input.text(), "src/main.rs");
        assert_eq!(asked, [], "a citation is only text");
        assert!(app.attached.is_empty(), "and nothing was read");
    }

    #[test]
    fn a_in_the_question_writes_the_marker_and_asks_for_the_file() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);

        open_files(&mut app, &["src/main.rs"]);
        press(&mut app, KeyCode::Enter);
        let asked = press(&mut app, KeyCode::Char('a'));

        assert_eq!(
            app.input.text(),
            "@src/main.rs",
            "the marker is the path with an at sign in front of it"
        );
        assert_eq!(
            asked,
            [Effect::AttachFile {
                path: "src/main.rs".to_owned()
            }]
        );
    }

    #[test]
    fn arrows_in_the_question_move_the_cursor_and_enter_takes_the_row() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);

        open_files(&mut app, &["src/main.rs"]);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Down);
        let asked = press(&mut app, KeyCode::Enter);

        assert_eq!(
            asked,
            [Effect::AttachFile {
                path: "src/main.rs".to_owned()
            }],
            "Attach is the second row"
        );
        assert_eq!(app.input.text(), "@src/main.rs");
    }

    #[test]
    fn escape_closes_the_question_and_leaves_the_trigger() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);

        open_files(&mut app, &["src/main.rs"]);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);

        assert!(app.modal.is_none());
        assert_eq!(
            app.input.text(),
            "@",
            "the character goes back to being one"
        );
    }

    #[test]
    fn an_at_sign_opens_the_file_list_and_a_citation_lands_where_it_stood() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);

        open_files(&mut app, &["src/main.rs", "src/lib.rs"]);
        assert_eq!(shown(&app), ["src/main.rs", "src/lib.rs"]);

        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.input.text(), "src/main.rs");
    }

    #[test]
    fn typing_in_the_file_list_asks_the_index_again() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);
        open_files(&mut app, &["src/main.rs"]);

        let asked = press(&mut app, KeyCode::Char('l'));
        assert_eq!(
            asked,
            [Effect::SearchFiles {
                query: "l".to_owned()
            }],
            "every keystroke is a fresh search"
        );
        assert_eq!(app.input.text(), "@", "the query is not typed into the box");

        answer(&mut app, "l", &["src/lib.rs"]);
        assert_eq!(shown(&app), ["src/lib.rs"]);
    }

    #[test]
    fn an_answer_to_an_old_query_is_dropped() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);
        open_files(&mut app, &["src/main.rs"]);

        press(&mut app, KeyCode::Char('l'));
        // The answer to the empty query, arriving after the `l` was typed.
        answer(&mut app, "", &["everything", "in", "the", "index"]);
        assert_eq!(
            shown(&app),
            ["src/main.rs"],
            "a late answer must not put back what was narrowed away"
        );

        answer(&mut app, "l", &["src/lib.rs"]);
        assert_eq!(shown(&app), ["src/lib.rs"]);
    }

    #[test]
    fn arrows_move_the_cursor_and_enter_takes_the_row_it_is_on() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);
        open_files(&mut app, &["a.rs", "b.rs", "c.rs"]);

        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.input.text(), "c.rs");
    }

    #[test]
    fn escape_closes_the_list_and_leaves_the_trigger() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);
        open_files(&mut app, &["src/main.rs"]);

        press(&mut app, KeyCode::Esc);
        assert!(app.files.is_none());
        assert_eq!(
            app.input.text(),
            "@",
            "the character the user typed is theirs to keep"
        );
    }

    #[test]
    fn backspace_widens_the_query_and_then_closes_the_list() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);
        open_files(&mut app, &["src/main.rs"]);

        press(&mut app, KeyCode::Char('m'));
        let asked = press(&mut app, KeyCode::Backspace);
        assert_eq!(
            asked,
            [Effect::SearchFiles {
                query: String::new()
            }],
            "the query widens and is asked again"
        );
        assert!(app.files.is_some(), "there was still a letter to take back");

        press(&mut app, KeyCode::Backspace);
        assert!(app.files.is_none(), "nothing left to narrow, so it closes");
        assert_eq!(app.input.text(), "@");
    }

    #[test]
    fn a_space_ends_the_word_and_closes_the_list() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);
        open_files(&mut app, &["src/main.rs"]);

        press(&mut app, KeyCode::Char(' '));
        assert!(app.files.is_none());
        assert_eq!(app.input.text(), "@ ", "the space is typed like any other");
    }

    #[test]
    fn a_path_lands_in_the_middle_of_a_sentence() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);
        for c in "read ".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        open_files(&mut app, &["src/main.rs"]);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);

        for c in " please".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert_eq!(app.input.text(), "read src/main.rs please");
        assert_eq!(
            type_line(&mut app, ""),
            [Effect::StartRun(prompt("read src/main.rs please"))],
            "and goes to the agent as an ordinary prompt"
        );
    }

    #[test]
    fn a_pasted_path_narrows_the_list_rather_than_the_box() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);
        open_files(&mut app, &["src/main.rs"]);

        let asked = app.update(Msg::Paste("src/lib".to_owned())).into_effects();
        assert_eq!(
            asked,
            [Effect::SearchFiles {
                query: "src/lib".to_owned()
            }]
        );
        assert_eq!(app.input.text(), "@", "nothing was pasted into the box");
    }

    #[test]
    fn a_question_from_the_agent_takes_the_screen_from_the_file_list() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);
        open_files(&mut app, &["src/main.rs"]);

        let (id, _waiting) = app.answers.open();
        app.update(Msg::Confirm {
            id,
            tool: "write".to_owned(),
            summary: "write src/main.rs".to_owned(),
            risk: Risk::Mutate,
        });
        assert!(app.files.is_none(), "the search can be started again");
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
    }

    // ---- attachments ------------------------------------------------------

    /// An agent whose model takes pictures.
    fn vision_agent(turns: Vec<Turn>) -> Agent {
        let mut model = deepseek::flash();
        model.input = InputModalities::TEXT | InputModalities::IMAGE;
        let (backend, _script) = scripted(turns);
        Agent::builder()
            .model(model)
            .system("terse")
            .stream_fn(backend)
            .build()
    }

    fn image() -> crate::attach::Body {
        crate::attach::Body::Image {
            data: std::sync::Arc::from(&[1u8, 2, 3][..]),
            mime: "image/png",
        }
    }

    fn file_text(content: &str) -> crate::attach::Body {
        crate::attach::Body::Text {
            content: content.to_owned(),
            truncated: false,
        }
    }

    /// Attach a file the way the interface does, and hand back what the
    /// question asked for.
    ///
    /// `Enter` on the list opens the question and `a` answers it; the bytes come
    /// back as a message of their own, which is the executor's half.
    fn attach(app: &mut App, path: &str, body: crate::attach::Body) -> Vec<Effect> {
        open_files(app, &[path]);
        press(app, KeyCode::Enter);
        let asked = press(app, KeyCode::Char('a'));
        app.update(Msg::Attached {
            path: path.to_owned(),
            body,
        });
        asked
    }

    /// The first run one of these effects would start.
    fn started(effects: &[Effect]) -> &crate::attach::Prompt {
        let [Effect::StartRun(prompt)] = effects else {
            panic!("one run, and nothing else: {effects:?}");
        };
        prompt
    }

    #[test]
    fn a_marker_and_its_file_go_out_with_the_message() {
        let agent = vision_agent(vec![]);
        let mut app = app_for(&agent);

        typed(&mut app, "look at ");
        let asked = attach(&mut app, "shots/old.png", image());
        assert_eq!(
            asked,
            [Effect::AttachFile {
                path: "shots/old.png".to_owned()
            }],
            "attaching asks the executor for the file"
        );
        assert_eq!(app.input.text(), "look at @shots/old.png");

        let effects = press(&mut app, KeyCode::Enter);
        let prompt = started(&effects);
        assert_eq!(prompt.line(), "look at @shots/old.png");
        assert_eq!(
            prompt.parts(),
            [
                crate::attach::Part::Text("look at @shots/old.png".to_owned()),
                crate::attach::Part::Image {
                    data: std::sync::Arc::from(&[1u8, 2, 3][..]),
                    mime: "image/png",
                },
            ],
            "the picture follows the words that name it"
        );
        assert!(app.attached.is_empty(), "the draft went with the message");
    }

    #[test]
    fn a_text_file_follows_its_marker_as_its_own_part() {
        let agent = vision_agent(vec![]);
        let mut app = app_for(&agent);

        attach(&mut app, "src/main.rs", file_text("<file/>"));
        let effects = press(&mut app, KeyCode::Enter);

        assert_eq!(
            started(&effects).parts(),
            [
                crate::attach::Part::Text("@src/main.rs".to_owned()),
                crate::attach::Part::Text("<file/>".to_owned()),
            ]
        );
    }

    #[test]
    fn a_marker_the_draft_does_not_hold_is_only_words() {
        let agent = vision_agent(vec![]);
        let mut app = app_for(&agent);

        // Typed by hand: the `@` opens the list, and Esc hands it back.
        typed(&mut app, "look at ");
        press(&mut app, KeyCode::Char('@'));
        press(&mut app, KeyCode::Esc);
        typed(&mut app, "shots/old.png");

        let effects = press(&mut app, KeyCode::Enter);
        assert!(
            matches!(started(&effects).parts(), [crate::attach::Part::Text(_)]),
            "nothing was read, so nothing rides along"
        );
    }

    #[test]
    fn backspace_at_a_marker_takes_the_whole_of_it() {
        let agent = vision_agent(vec![]);
        let mut app = app_for(&agent);

        typed(&mut app, "look at ");
        attach(&mut app, "shots/old.png", image());
        assert_eq!(app.input.text(), "look at @shots/old.png");

        press(&mut app, KeyCode::Backspace);
        assert_eq!(
            app.input.text(),
            "look at ",
            "one key, and the whole marker is gone"
        );

        // And from the middle of it, which is where a typist would be.
        attach(&mut app, "shots/old.png", image());
        for _ in 0..5 {
            press(&mut app, KeyCode::Left);
        }
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.input.text(), "look at ");
    }

    #[test]
    fn a_marker_broken_by_typing_is_not_sent() {
        let agent = vision_agent(vec![]);
        let mut app = app_for(&agent);

        attach(&mut app, "shots/old.png", image());
        for _ in 0..5 {
            press(&mut app, KeyCode::Left);
        }
        typed(&mut app, "x");

        let effects = press(&mut app, KeyCode::Enter);
        assert!(
            matches!(started(&effects).parts(), [crate::attach::Part::Text(_)]),
            "the text stopped naming the file, so the file stays home"
        );
    }

    #[test]
    fn a_marker_taken_back_and_typed_again_still_carries_its_file() {
        let agent = vision_agent(vec![]);
        let mut app = app_for(&agent);

        typed(&mut app, "look at ");
        attach(&mut app, "shots/old.png", image());
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.input.text(), "look at ");

        // Typed back by hand, and the store still holds the bytes.
        press(&mut app, KeyCode::Char('@'));
        press(&mut app, KeyCode::Esc);
        typed(&mut app, "shots/old.png");

        let effects = press(&mut app, KeyCode::Enter);
        assert_eq!(started(&effects).parts().len(), 2, "the picture came back");
    }

    #[test]
    fn esc_on_an_idle_box_drops_the_line_and_the_draft() {
        let agent = vision_agent(vec![]);
        let mut app = app_for(&agent);

        attach(&mut app, "shots/old.png", image());
        press(&mut app, KeyCode::Esc);

        assert_eq!(app.input.text(), "");
        assert!(app.attached.is_empty());
    }

    fn sessions_for_test() -> Vec<crate::tui::tree::TreeSession> {
        let turn = crate::session::Turn {
            id: "q1".to_owned(),
            parent: None,
            prompt: "first".to_owned(),
            reply: "answer".to_owned(),
            tool_calls: 0,
            end: Some("a1".to_owned()),
            label: None,
            ts: chrono::Utc::now(),
            on_head: true,
            is_head: true,
            running: false,
        };
        vec![crate::tui::tree::TreeSession {
            path: "s.jsonl".into(),
            view: crate::session::TreeView {
                session: "s".to_owned(),
                title: "first".to_owned(),
                started: chrono::Utc::now(),
                head: Some("a1".to_owned()),
                turns: vec![turn],
            },
            open: true,
        }]
    }

    #[test]
    fn the_tree_opens_when_the_sessions_arrive_and_asks_to_move() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);

        assert_eq!(type_line(&mut app, "/tree"), vec![Effect::ListSessions]);
        assert!(app.modal.is_none(), "nothing to show yet");
        app.update(Msg::Sessions(sessions_for_test()));
        assert!(matches!(app.modal, Some(Modal::Sessions(_))));

        press(&mut app, KeyCode::Down);
        assert_eq!(
            press(&mut app, KeyCode::Char('f')),
            vec![Effect::Checkout {
                path: "s.jsonl".into(),
                node: Some("a1".to_owned()),
                how: crate::session::Move::Fork,
            }]
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('e')),
            vec![Effect::Checkout {
                path: "s.jsonl".into(),
                node: Some("q1".to_owned()),
                how: crate::session::Move::Fork,
            }]
        );
    }

    #[test]
    fn the_session_does_not_move_while_a_run_goes() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);
        app.status.running = true;

        assert!(
            type_line(&mut app, "/clear")
                .iter()
                .all(|effect| !matches!(effect, Effect::NewSession))
        );
        app.input.clear();
        app.awaiting_sessions = true;
        app.update(Msg::Sessions(sessions_for_test()));
        press(&mut app, KeyCode::Down);
        let effects = press(&mut app, KeyCode::Enter);
        assert!(
            effects
                .iter()
                .all(|effect| !matches!(effect, Effect::Checkout { .. })),
            "{effects:?}"
        );
    }

    #[test]
    fn a_plugin_starts_a_new_session_only_when_no_run_is_going() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);

        assert_eq!(
            app.update(Msg::NewSession).into_effects(),
            vec![Effect::NewSession]
        );

        app.status.running = true;
        assert!(
            app.update(Msg::NewSession)
                .into_effects()
                .iter()
                .all(|effect| !matches!(effect, Effect::NewSession))
        );
    }

    #[test]
    fn clear_starts_a_new_session_and_the_pane_follows_the_checkout() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);
        app.scrollback.push_user("old");

        assert_eq!(type_line(&mut app, "/clear"), vec![Effect::NewSession]);
        app.update(Msg::CheckedOut {
            label: "s:abc — /x".to_owned(),
            history: vec![crate::tui::scrollback::Replayed::User("kept".to_owned())],
            prefill: Some("edit me".to_owned()),
            notice: "── new branch ──".to_owned(),
        });
        assert!(
            matches!(&app.scrollback.entries()[0], crate::tui::scrollback::Entry::User(text) if text == "kept")
        );
        assert_eq!(app.input.text(), "edit me");
        assert_eq!(app.session_label, "s:abc — /x");
    }

    #[test]
    fn rename_needs_a_name() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);
        assert!(
            type_line(&mut app, "/rename")
                .iter()
                .all(|effect| !matches!(effect, Effect::Rename { .. }))
        );
        app.input.clear();
        assert_eq!(
            type_line(&mut app, "/rename the plan"),
            vec![Effect::Rename {
                at: None,
                text: "the plan".to_owned()
            }]
        );
    }

    #[test]
    fn a_command_leaves_the_draft_alone() {
        let agent = vision_agent(vec![]);
        let mut app = app_for(&agent);

        attach(&mut app, "shots/old.png", image());
        // The marker goes, the bytes stay: this is the state a command can be
        // typed in with a file still waiting behind it.
        press(&mut app, KeyCode::Backspace);
        type_line(&mut app, "/tools");

        assert!(app.attached.contains_key("shots/old.png"));
        assert_eq!(app.queued(), None, "a command is not a prompt");
    }

    #[test]
    fn attaching_an_image_to_a_model_without_vision_is_refused() {
        let agent = agent_with(vec![]);
        let mut app = app_for(&agent);

        attach(&mut app, "shots/old.png", image());

        assert!(app.attached.is_empty(), "the file was not taken");
        assert_eq!(
            app.input.text(),
            "",
            "and the marker goes with it: a marker that sends nothing is a lie"
        );
        assert!(
            notice_lines(&app)
                .iter()
                .any(|line| line.contains("cannot take images")),
            "and it says why: {:?}",
            notice_lines(&app)
        );
    }

    #[test]
    fn switching_to_a_model_without_vision_warns_but_keeps_the_draft() {
        let agent = vision_agent(vec![]);
        let mut app = app_for(&agent);
        attach(&mut app, "shots/old.png", image());

        let cmd = app.switch_model(deepseek::flash());

        assert!(
            notice_lines(&app)
                .iter()
                .any(|line| line.contains("cannot take images")),
            "the warning comes when the choice is made"
        );
        assert!(
            cmd.effects()
                .iter()
                .any(|effect| matches!(effect, Effect::SetModel(_))),
            "and the switch still happens"
        );
        assert!(app.attached.contains_key("shots/old.png"));
    }

    #[test]
    fn sending_an_image_to_a_model_without_vision_keeps_the_line() {
        let agent = vision_agent(vec![]);
        let mut app = app_for(&agent);

        typed(&mut app, "look at ");
        attach(&mut app, "shots/old.png", image());
        app.switch_model(deepseek::flash());

        let asked = press(&mut app, KeyCode::Enter);

        assert_eq!(asked, [], "nothing was spent on a request that would fail");
        assert_eq!(
            app.input.text(),
            "look at @shots/old.png",
            "the line came back into the box"
        );
        assert!(
            app.attached.contains_key("shots/old.png"),
            "and so did the file"
        );
        assert!(
            notice_lines(&app)
                .iter()
                .any(|line| line.contains("cannot take images")),
            "and it says why: {:?}",
            notice_lines(&app)
        );
    }

    #[test]
    fn a_typed_line_asks_for_a_run_and_nothing_else() {
        let agent = agent_with(vec![Turn::text("hello back")]);
        let mut app = app_for(&agent);

        assert_eq!(
            type_line(&mut app, "hello"),
            [Effect::StartRun(prompt("hello"))]
        );
        assert!(app.status.running, "the status line says so at once");
        assert_eq!(app.queued(), None, "it went, so it is not still waiting");
    }

    #[tokio::test]
    async fn a_run_the_update_asked_for_actually_happens() {
        let agent = agent_with(vec![Turn::text("hello back")]);
        let mut app = app_for(&agent);
        let (hub, mut inbox) = crate::tui::runtime::channel();
        let mut ex = executor(agent, hub);

        for effect in type_line(&mut app, "hello") {
            ex.perform(effect);
        }
        settle(&mut app, &mut ex, &mut inbox).await;

        let parked = parked(&ex).expect("the agent came back");
        let agent = parked.as_ref().expect("the agent");
        // system, user, assistant
        assert_eq!(agent.transcript().len(), 3);
        assert_eq!(agent.transcript().get(1).unwrap().role(), Role::User);
    }

    #[tokio::test]
    async fn the_executor_forks_and_starts_sessions_on_the_file() {
        let dir = std::env::temp_dir().join(format!("aphid-tui-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store =
            crate::session::SessionStore::create(&dir, &dir, &dir, None).expect("a session file");
        let session = Arc::new(SessionComponent::new(
            store,
            Arc::new(aphid_agent::TranscriptListeners::default()),
        ));

        let agent = agent_with(vec![Turn::text("hello back")]);
        let mut app = app_for(&agent);
        let (hub, mut inbox) = crate::tui::runtime::channel();
        let mut ex = executor(agent, hub);
        ex.session = Some(Arc::clone(&session));
        ex.sessions_dir.clone_from(&dir);
        for effect in type_line(&mut app, "hello") {
            ex.perform(effect);
        }
        settle(&mut app, &mut ex, &mut inbox).await;
        {
            let parked = parked(&ex).expect("the agent came back");
            let agent = parked.as_ref().expect("the agent");
            session
                .with_store(|store| store.flush(agent.transcript()))
                .expect("lock")
                .expect("flush");
        }
        let path = session.path().expect("a path");
        let prompt = session
            .with_store(|store| store.line()[1].clone())
            .expect("lock")
            .expect("an id");

        let next = |inbox: &mut tokio::sync::mpsc::UnboundedReceiver<Msg>| {
            let msg = inbox.try_recv();
            msg.expect("an answer")
        };
        ex.perform(Effect::Checkout {
            path: path.clone(),
            node: Some(prompt.clone()),
            how: crate::session::Move::Fork,
        });
        let Msg::CheckedOut {
            prefill, history, ..
        } = next(&mut inbox)
        else {
            panic!("not a checkout");
        };
        assert_eq!(prefill.as_deref(), Some("hello"));
        assert!(history.is_empty(), "the branch starts before the prompt");

        // Back to the full branch, then fork after the first answer, as the
        // pane's button does.
        ex.perform(Effect::Checkout {
            path: path.clone(),
            node: Some(prompt.clone()),
            how: crate::session::Move::Jump,
        });
        let _ = next(&mut inbox);
        ex.perform(Effect::ForkAt {
            prompt: 0,
            after: true,
        });
        let Msg::CheckedOut {
            prefill, history, ..
        } = next(&mut inbox)
        else {
            panic!("not a checkout");
        };
        assert_eq!(prefill, None);
        assert_eq!(history.len(), 2, "the prompt and its answer: {history:?}");

        ex.perform(Effect::NewSession);
        assert!(matches!(next(&mut inbox), Msg::CheckedOut { .. }));
        assert_ne!(session.path(), Some(path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// GPUI owns its main thread, so callbacks there have no entered Tokio
    /// context even though the GUI keeps a Tokio runtime alive for the agent.
    #[test]
    fn a_run_can_start_outside_the_runtime_context() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let agent = agent_with(vec![Turn::text("hello back")]);
        let (hub, mut inbox) = crate::tui::runtime::channel();
        let mut ex = {
            let _entered = runtime.enter();
            executor(agent, hub)
        };

        // This is deliberately outside `runtime.enter()`. It is the context
        // in which the graphical interface submits a line.
        ex.perform(Effect::StartRun(prompt("hello")));

        let ended = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), inbox.recv())
                .await
                .expect("the run should report back")
                .expect("a message")
        });
        assert!(matches!(ended, Msg::RunEnded { .. }), "{ended:?}");
        assert!(parked(&ex).is_some(), "the agent came back");
    }

    /// The regression: the agent went into the run's task and nothing ever
    /// took it back out, so the second line typed in a session was accepted,
    /// marked as running, and never sent.
    #[tokio::test]
    async fn a_second_line_is_sent_without_anybody_handing_the_agent_back() {
        let agent = agent_with(vec![Turn::text("first"), Turn::text("second")]);
        let mut app = app_for(&agent);
        let (hub, mut inbox) = crate::tui::runtime::channel();
        let mut ex = executor(agent, hub);

        for effect in type_line(&mut app, "one") {
            ex.perform(effect);
        }

        // Nothing here puts the agent back: the executor has to, and has to
        // say so, or the queue is stuck for the rest of the session.
        let ended = settle(&mut app, &mut ex, &mut inbox).await;
        assert!(matches!(ended, Msg::RunEnded { .. }), "{ended:?}");

        let asked = type_line(&mut app, "two");
        assert_eq!(
            asked,
            [Effect::StartRun(prompt("two"))],
            "the second line asks for a run"
        );
        for effect in asked {
            ex.perform(effect);
        }
        settle(&mut app, &mut ex, &mut inbox).await;

        let parked = parked(&ex).expect("the agent came back a second time");
        let agent = parked.as_ref().expect("the agent");
        // system, user, assistant, user, assistant
        assert_eq!(agent.transcript().len(), 5, "both lines reached the model");
    }

    #[test]
    fn a_line_typed_mid_run_waits_for_the_one_in_flight() {
        let agent = agent_with(vec![Turn::text("first")]);
        let mut app = app_for(&agent);

        assert_eq!(
            type_line(&mut app, "one"),
            [Effect::StartRun(prompt("one"))]
        );

        // The agent is away, so this only queues.
        assert_eq!(type_line(&mut app, "two"), []);
        assert_eq!(app.queued(), Some("two"));
        assert!(app.status.queued, "the status line should say so");

        // And goes the moment the run reports back.
        let cmd = app.update(Msg::RunEnded {
            stop: aphid_core::StopReason::Stop,
            turns: 1,
            error: None,
        });
        assert_eq!(cmd.effects(), [Effect::StartRun(prompt("two"))]);
        assert!(!app.status.queued);
    }

    #[test]
    fn prompts_from_a_plugin_queue_in_order_behind_a_typed_line() {
        let agent = agent_with(vec![Turn::text("first")]);
        let mut app = app_for(&agent);

        type_line(&mut app, "typed");
        assert!(
            app.update(Msg::Prompt("from a plugin".to_owned()))
                .is_empty()
        );
        assert!(app.update(Msg::Prompt("and another".to_owned())).is_empty());

        // All three are in the pane already, as a typed line would be.
        let users: Vec<String> = app
            .scrollback
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                crate::tui::scrollback::Entry::User(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(users, vec!["typed", "from a plugin", "and another"]);

        // And they go one at a time, in the order they arrived.
        for expected in ["from a plugin", "and another"] {
            let cmd = app.update(Msg::RunEnded {
                stop: aphid_core::StopReason::Stop,
                turns: 1,
                error: None,
            });
            assert_eq!(cmd.effects(), [Effect::StartRun(prompt(expected))]);
        }
        assert_eq!(app.queued(), None, "the queue is drained in order");
    }

    /// A reply arrives as hundreds of small deltas, and each one is a message.
    /// Anything the update does at every message is done hundreds of times per
    /// reply, so what does not change must cost nothing.
    #[test]
    fn a_long_stream_does_not_rebuild_what_did_not_change() {
        let agent = agent_with(vec![Turn::text("reply")]);
        let mut app = app_for(&agent);

        app.update(Msg::TurnStarted);
        let built = app.input.borders_built();
        for _ in 0..500 {
            app.update(Msg::Text("a token ".to_owned()));
        }

        assert_eq!(
            app.input.borders_built(),
            built,
            "the input border is the same border for the whole reply"
        );
        assert_eq!(
            app.status.download.bytes(),
            500 * "a token ".len() as u64,
            "and the meter's carried total kept up with every one of them"
        );
    }

    #[test]
    fn streaming_events_feed_the_download_meter() {
        let agent = agent_with(vec![Turn::text("reply")]);
        let mut app = app_for(&agent);

        app.update(Msg::Text("hello".to_owned()));
        app.update(Msg::Thinking("weighing".to_owned()));
        app.update(Msg::ToolStreamDelta {
            block: 0,
            bytes: 40,
        });

        // The meter counts the chunk bytes: prose, reasoning and tool-call
        // argument deltas alike.
        assert_eq!(app.status.download.bytes(), 5 + 8 + 40);
        assert!(app.status.download.rate_kb_s().is_some());
    }

    #[test]
    fn the_download_meter_clears_when_the_turn_ends() {
        let agent = agent_with(vec![Turn::text("reply")]);
        let mut app = app_for(&agent);

        app.update(Msg::Text("hello".to_owned()));
        assert_eq!(app.status.download.bytes(), 5);

        app.update(Msg::TurnEnded {
            usage: aphid_core::Usage::default(),
            stop: aphid_core::StopReason::Stop,
            error: None,
        });
        assert_eq!(app.status.download.bytes(), 0);
        assert!(app.status.download.rate_kb_s().is_none());
    }

    /// The whole streaming path, from protocol events to the transcript: a
    /// tool-call block must produce a card while it streams, and the announced
    /// call must land in that same card rather than a second one.
    #[tokio::test]
    async fn a_streamed_tool_call_shows_up_before_it_is_announced() {
        use crate::tui::scrollback::{Entry, ToolState};

        let (backend, _script) = scripted(vec![
            Turn::call("c1", "bash", r#"{"command":"cargo test"}"#),
            Turn::text("all green"),
        ]);
        let (events, mut receiver) = crate::tui::runtime::channel::<crate::tui::msg::Msg>();
        let composition = aphid_agent::rt::Composition::new();
        composition
            .add(
                Arc::new(UiComponent::new(events, &composition)),
                serde_json::Value::Null,
            )
            .await
            .expect("the ui component mounts");
        let mut agent = Agent::builder()
            .model(deepseek::flash())
            .stream_fn(backend)
            .compose(&composition)
            .tool(aphid_agent::tool_fn(
                "bash",
                "Run a command.",
                serde_json::json!({ "type": "object" }),
                |_args: serde_json::Value, _cx: aphid_agent::ToolCx| async move {
                    aphid_agent::ToolOutcome::text("ok")
                },
            ))
            .build();
        agent.prompt("run the tests").await;

        let mut app = app_for(&agent);
        let mut streaming_seen = false;
        while let Ok(event) = receiver.try_recv() {
            app.update(event);
            // Between the block opening and the call being announced, the card
            // is on screen with a byte count.
            if let Some(Entry::Tool {
                state: ToolState::Streaming,
                name,
                streamed,
                ..
            }) = app.scrollback.entries().last()
            {
                assert_eq!(name, "bash");
                streaming_seen |= *streamed > 0;
            }
        }

        assert!(streaming_seen, "the card should have counted bytes");
        let tools: Vec<&Entry> = app
            .scrollback
            .entries()
            .iter()
            .filter(|entry| matches!(entry, Entry::Tool { .. }))
            .collect();
        assert_eq!(tools.len(), 1, "the placeholder became the call");
        assert!(
            matches!(
                tools[0],
                Entry::Tool {
                    state: ToolState::Done,
                    ..
                }
            ),
            "{:?}",
            tools[0]
        );
    }

    /// A transcript long enough to have somewhere to scroll to, already laid
    /// out once: a wheel step means nothing until the pane has a size.
    fn scrollable(app: &mut App, cache: &mut ScrollbackCache) -> usize {
        for number in 0..40 {
            app.scrollback.push_notice(format!("notice {number}"));
        }
        drawn(app, cache)
    }

    /// Where the transcript sits in these tests.
    const PANE: Rect = Rect {
        x: 0,
        y: 0,
        width: 40,
        height: 10,
    };

    /// One frame: lay the pane out and report it exactly as the real draw
    /// does, down to reading the selected text only when the model asked.
    fn frame(app: &mut App, cache: &mut ScrollbackCache) -> Vec<Effect> {
        let view = cache.layout(&app.scrollback, PANE.width as usize, PANE.height as usize);
        let selected = app
            .selection
            .as_ref()
            .filter(|selection| selection.pending_copy)
            .map(|selection| cache.selected_text(selection.span()));
        app.update(Msg::LaidOut(crate::tui::render::Laid {
            viewport: view,
            hits: Vec::new(),
            main: PANE,
            generation: cache.generation(),
            shifted_from: cache.shifted_from(),
            selected,
        }))
        .into_effects()
    }

    /// One frame, for the tests that only care where the pane ended up.
    fn drawn(app: &mut App, cache: &mut ScrollbackCache) -> usize {
        frame(app, cache);
        app.scrollback.viewport().top
    }

    /// A gated call is a question with a task blocked behind it. These say
    /// that the answer reaches that task, and that no answer ever leaves it
    /// blocked.
    #[test]
    fn answering_a_prompt_reaches_the_call_that_asked() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        let (id, waiting) = app.answers.open();

        app.update(Msg::Confirm {
            id,
            tool: "bash".to_owned(),
            summary: "rm -rf build".to_owned(),
            risk: Risk::Destructive,
        });
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));

        let asked = press(&mut app, KeyCode::Char('n'));
        assert_eq!(
            asked,
            [Effect::Answer {
                id,
                decision: Decision::Deny,
            }]
        );
        app.answers.answer(id, Decision::Deny);

        assert_eq!(waiting.try_recv(), Ok(Decision::Deny));
        assert!(app.modal.is_none(), "the question is answered and gone");
    }

    #[test]
    fn a_second_keypress_on_an_answered_prompt_does_nothing() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        let (id, waiting) = app.answers.open();

        app.update(Msg::Confirm {
            id,
            tool: "bash".to_owned(),
            summary: "rm -rf build".to_owned(),
            risk: Risk::Destructive,
        });
        for answer in [Decision::Allow, Decision::Deny] {
            let code = match answer {
                Decision::Allow => KeyCode::Char('y'),
                _ => KeyCode::Char('n'),
            };
            for effect in press(&mut app, code) {
                if let Effect::Answer { id, decision } = effect {
                    app.answers.answer(id, decision);
                }
            }
        }

        assert_eq!(waiting.try_recv(), Ok(Decision::Allow));
        assert!(waiting.try_recv().is_err(), "only the first answer counted");
    }

    #[tokio::test]
    async fn a_session_that_quits_refuses_what_it_was_asked() {
        let (events, mut receiver) = crate::tui::runtime::channel::<crate::tui::msg::Msg>();
        let answers = Answers::default();
        let confirmer = UiConfirmer::new(events, answers.clone());

        // Blocks exactly as the agent's task does, on a thread of its own.
        let asked: tokio::task::JoinHandle<Decision> = tokio::task::spawn_blocking(move || {
            confirmer.confirm("bash", "rm -rf /", Risk::Destructive)
        });

        let event = receiver.recv().await.expect("the question");
        assert!(matches!(event, Msg::Confirm { .. }));

        // What the loop does on the way out.
        answers.abandon_all();

        assert_eq!(
            asked.await.expect("the blocked call"),
            Decision::Deny,
            "a question nobody will answer is a refusal, not a wait"
        );
    }

    #[test]
    fn mouse_wheel_scrolls_the_transcript() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        let mut cache = ScrollbackCache::default();
        let bottom = scrollable(&mut app, &mut cache);

        app.update(Msg::Mouse(mouse(MouseEventKind::ScrollUp)));
        assert_eq!(drawn(&mut app, &mut cache), bottom - MOUSE_SCROLL_LINES);

        app.update(Msg::Mouse(mouse(MouseEventKind::ScrollDown)));
        assert_eq!(drawn(&mut app, &mut cache), bottom);
    }

    #[test]
    fn mouse_wheel_down_saturates_at_the_newest_message() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        let mut cache = ScrollbackCache::default();
        let bottom = scrollable(&mut app, &mut cache);

        app.update(Msg::Mouse(mouse(MouseEventKind::ScrollDown)));
        app.update(Msg::Mouse(mouse(MouseEventKind::ScrollDown)));
        assert_eq!(drawn(&mut app, &mut cache), bottom);
        assert!(!app.scrollback.scrolled());
    }

    #[test]
    fn non_wheel_mouse_events_do_not_scroll() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        scrollable(&mut app, &mut ScrollbackCache::default());

        app.update(Msg::Mouse(mouse(MouseEventKind::Moved)));
        assert!(!app.scrollback.scrolled());
    }

    #[test]
    fn mouse_wheel_does_not_change_the_input() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        app.input.paste("draft");

        app.update(Msg::Mouse(mouse(MouseEventKind::ScrollUp)));
        app.update(Msg::Mouse(mouse(MouseEventKind::ScrollDown)));

        assert_eq!(app.input.text(), "draft");
    }

    /// The selection tests. All of them drive the model with mouse messages
    /// and one stand-in frame, which is all a drag ever is.
    fn at(kind: MouseEventKind, column: u16, row: u16) -> Msg {
        Msg::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    /// A pane with one known line in it, laid out once so the model knows
    /// where the transcript is.
    fn selectable(app: &mut App, cache: &mut ScrollbackCache) {
        app.scrollback.push_notice("hello world");
        frame(app, cache);
    }

    const LEFT_DOWN: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
    const LEFT_DRAG: MouseEventKind = MouseEventKind::Drag(MouseButton::Left);
    const LEFT_UP: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

    #[test]
    fn dragging_the_mouse_selects_the_transcript() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        let mut cache = ScrollbackCache::default();
        selectable(&mut app, &mut cache);

        app.update(at(LEFT_DOWN, 0, 0));
        app.update(at(LEFT_DRAG, 5, 0));

        let selection = app.selection.as_ref().expect("a selection");
        assert_eq!(selection.anchor, Spot { line: 0, column: 0 });
        assert_eq!(selection.head, Spot { line: 0, column: 5 });
        assert!(selection.dragging);
    }

    #[test]
    fn releasing_the_mouse_asks_for_a_copy() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        let mut cache = ScrollbackCache::default();
        selectable(&mut app, &mut cache);

        app.update(at(LEFT_DOWN, 0, 0));
        app.update(at(LEFT_DRAG, 5, 0));
        assert!(
            app.update(at(LEFT_UP, 5, 0)).into_effects().is_empty(),
            "the text is not in the model, so the copy waits for a draw"
        );

        assert_eq!(
            frame(&mut app, &mut cache),
            [Effect::Copy("hello".to_owned())],
            "the draw is where the lines are, so the draw is what reports them"
        );
        assert!(app.selection.is_none(), "a copied selection is done with");
    }

    #[test]
    fn a_click_without_a_drag_clears_the_selection() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        let mut cache = ScrollbackCache::default();
        selectable(&mut app, &mut cache);

        app.update(at(LEFT_DOWN, 3, 0));
        app.update(at(LEFT_UP, 3, 0));

        assert!(app.selection.is_none());
        assert!(
            frame(&mut app, &mut cache).is_empty(),
            "nothing was selected, so nothing goes to the clipboard"
        );
    }

    #[test]
    fn a_click_below_the_transcript_selects_nothing() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        let mut cache = ScrollbackCache::default();
        selectable(&mut app, &mut cache);

        app.update(at(LEFT_DOWN, 3, PANE.height));

        assert!(app.selection.is_none(), "the input box is not the pane");
    }

    #[test]
    fn only_the_left_button_starts_a_selection() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        let mut cache = ScrollbackCache::default();
        selectable(&mut app, &mut cache);

        app.update(at(MouseEventKind::Down(MouseButton::Right), 0, 0));

        assert!(app.selection.is_none());
    }

    #[test]
    fn escape_clears_the_selection_before_cancelling_the_run() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        let mut cache = ScrollbackCache::default();
        selectable(&mut app, &mut cache);
        app.status.running = true;

        app.update(at(LEFT_DOWN, 0, 0));
        app.update(at(LEFT_DRAG, 5, 0));
        app.update(at(LEFT_UP, 5, 0));

        assert!(press(&mut app, KeyCode::Esc).is_empty(), "the run goes on");
        assert!(app.selection.is_none());
        assert_eq!(
            press(&mut app, KeyCode::Esc),
            [Effect::Cancel],
            "with nothing selected, escape means the run again"
        );
    }

    #[test]
    fn scrolling_keeps_the_selection() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        let mut cache = ScrollbackCache::default();
        scrollable(&mut app, &mut cache);

        app.update(at(LEFT_DOWN, 0, 0));
        app.update(at(LEFT_DRAG, 6, 0));
        let held = app.selection.clone().expect("a selection");

        app.update(Msg::Mouse(mouse(MouseEventKind::ScrollUp)));
        frame(&mut app, &mut cache);

        assert_eq!(
            app.selection,
            Some(held),
            "a selection holds text, and the text did not move"
        );
    }

    #[test]
    fn a_rewrapped_transcript_drops_the_selection() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        let mut cache = ScrollbackCache::default();
        selectable(&mut app, &mut cache);

        app.update(at(LEFT_DOWN, 0, 0));
        app.update(at(LEFT_DRAG, 5, 0));

        // A narrower pane re-wraps every line, so no line number survives.
        let view = cache.layout(&app.scrollback, 20, PANE.height as usize);
        app.update(Msg::LaidOut(crate::tui::render::Laid {
            viewport: view,
            hits: Vec::new(),
            main: PANE,
            generation: cache.generation(),
            shifted_from: cache.shifted_from(),
            selected: None,
        }));

        assert!(app.selection.is_none());
    }

    #[test]
    fn a_copy_says_so_in_the_status_line() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);

        app.update(Msg::Copied {
            lines: 1,
            outcome: Copied::Sent,
        });
        assert_eq!(app.status.hint.as_deref(), Some("copied 1 line"));

        app.update(Msg::Copied {
            lines: 4,
            outcome: Copied::Sent,
        });
        assert_eq!(app.status.hint.as_deref(), Some("copied 4 lines"));

        press(&mut app, KeyCode::Char('a'));
        assert!(app.status.hint.is_none(), "typing puts it behind you");
    }

    #[tokio::test]
    async fn a_slash_command_is_handled_rather_than_sent() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);

        type_line(&mut app, "/tools");

        assert!(app.queued().is_none(), "a command is not a prompt");
    }

    fn notice_lines(app: &App) -> Vec<String> {
        use crate::tui::scrollback::Entry;
        app.scrollback
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                Entry::Notice(text) => Some(text.clone()),
                _ => None,
            })
            .flat_map(|text| {
                text.lines()
                    .map(std::borrow::ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn skill(name: &str, description: &str, project: bool) -> Skill {
        Skill {
            name: name.to_owned(),
            description: description.to_owned(),
            path: PathBuf::from(format!("/w/.aphid/skills/{name}.md")),
            project,
        }
    }

    #[tokio::test]
    async fn skills_lists_what_loaded_and_what_did_not() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        app.skills = vec![
            skill("release", "How to cut a release.", true),
            skill("review", &"a very wordy description ".repeat(20), false),
        ];
        app.skill_diagnostics = vec![skills::Diagnostic {
            path: PathBuf::from("/w/.aphid/skills/broken.md"),
            message: "no `description` in the frontmatter".to_owned(),
        }];

        type_line(&mut app, "/skills");

        let lines = notice_lines(&app);
        assert!(
            lines.iter().any(|line| line.contains("release")
                && line.contains("How to cut a release.")
                && line.ends_with("[project]")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains('…') && line.ends_with("[global]")),
            "a long description is cut to one line: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("  !") && line.contains("broken.md")),
            "{lines:?}"
        );
        assert!(app.queued().is_none(), "a command is not a prompt");
    }

    #[tokio::test]
    async fn skills_says_so_when_there_are_none() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);

        type_line(&mut app, "/skills");

        assert!(notice_lines(&app).contains(&"no skills are loaded".to_owned()));
    }

    #[tokio::test]
    async fn ps_opens_the_process_list() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);

        type_line(&mut app, "/ps");

        assert!(matches!(app.modal, Some(Modal::Processes { .. })));
        assert!(app.queued().is_none(), "a command is not a prompt");
    }

    /// The one time a user most wants to know what is running is while
    /// something is running, which is exactly when the agent is away.
    #[tokio::test]
    async fn ps_works_while_a_run_holds_the_agent() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        app.status.running = true;

        type_line(&mut app, "/ps");

        assert!(matches!(app.modal, Some(Modal::Processes { .. })));
        assert_eq!(app.queued(), None, "it must not queue as a prompt");
    }

    /// A command mid-run used to be sent to the model as the literal text of
    /// the command, because the agent it wanted was away. The update answers
    /// out of the model now, so it simply runs.
    #[test]
    fn a_command_works_while_a_run_holds_the_agent() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        app.status.running = true;

        assert!(type_line(&mut app, "/tools").is_empty());

        assert_eq!(app.queued(), None, "it must not be sent as a prompt");
        assert!(
            notice_lines(&app)[0].starts_with("tools:"),
            "{:?}",
            notice_lines(&app)
        );
    }

    /// The commands that do need the agent are held for it rather than lost.
    #[tokio::test]
    async fn a_model_switch_mid_run_is_applied_when_the_agent_returns() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        let (hub, _inbox) = crate::tui::runtime::channel();
        let mut ex = executor(agent, hub);

        // Away with a run.
        let held = ex.idle.lock().expect("the slot").take().expect("the agent");
        app.status.running = true;

        let asked = type_line(&mut app, "/think high");
        assert!(
            matches!(asked.as_slice(), [Effect::SetThinking(_)]),
            "{asked:?}"
        );
        for effect in asked {
            ex.perform(effect);
        }
        assert_eq!(ex.pending.len(), 1, "held for the agent, not dropped");

        // It comes back, and what was waiting is applied before the next run.
        *ex.idle.lock().expect("the slot") = Some(held);
        app.status.running = false;
        for effect in type_line(&mut app, "hello") {
            ex.perform(effect);
        }
        assert!(ex.pending.is_empty(), "the wait is over");
    }

    #[tokio::test]
    async fn k_stops_the_selected_process() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);

        let processes = Arc::clone(&app.processes);
        let running = tokio::spawn({
            let processes = Arc::clone(&processes);
            async move {
                exec::run(
                    &processes,
                    exec::Spec::new("bash", "sleep 30"),
                    None,
                    Arc::new(|_, _| {}),
                )
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Opening the list asks for a snapshot; the test provides it, as the
        // executor would.
        assert_eq!(type_line(&mut app, "/ps"), [Effect::SnapshotProcesses]);
        app.update(Msg::Processes(processes.snapshot()));

        let asked = press(&mut app, KeyCode::Char('k'));
        let [Effect::Kill(id)] = asked.as_slice() else {
            panic!("k should ask for a kill: {asked:?}");
        };
        processes.kill(*id);

        let status = running.await.expect("the sleep");
        assert_eq!(status, exec::Status::Killed);
    }

    /// A throwaway workspace for `!` commands that must not touch the repo.
    fn temp_workspace() -> Workspace {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);

        let root = std::env::temp_dir().join(format!(
            "aphid-bang-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).expect("create");
        Workspace::new(root)
    }

    /// Type a `!` line, run what it asked for, and feed the output back.
    async fn run_bang_line(app: &mut App, line: &str) {
        let asked = type_line(app, line);
        assert_eq!(app.queued(), None, "a bang line is not a prompt");
        let [Effect::Bang(command)] = asked.as_slice() else {
            panic!("a bang line should ask for one command: {asked:?}");
        };

        let processes = Arc::new(exec::Registry::new());
        let output = run_bang(&processes, app.workspace.root(), command).await;
        app.update(Msg::BangOutput {
            command: command.clone(),
            output,
        });
    }

    /// The whole round trip for `@`, with the real index underneath.
    ///
    /// Everything above this is fed messages by hand; this is the one test
    /// that presses the key, lets the executor read a tree off the disk, and
    /// puts what came back into the list.
    #[tokio::test]
    async fn the_file_list_is_filled_by_the_index_on_disk() {
        let workspace = temp_workspace();
        std::fs::create_dir_all(workspace.root().join("src")).expect("create");
        std::fs::write(workspace.root().join("src").join("main.rs"), "fn main() {}")
            .expect("write");

        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        app.workspace = workspace.clone();

        let (hub, mut inbox) = crate::tui::runtime::channel();
        let mut ex = executor(agent, hub);
        ex.workspace = workspace;

        // The scan runs in the background, so the first answer can be empty.
        // Ask again, exactly as another keystroke would.
        let deadline = Instant::now() + Duration::from_secs(10);
        let found = loop {
            assert!(Instant::now() < deadline, "the index never answered");
            for effect in app
                .update(Msg::Key(KeyEvent::new(
                    KeyCode::Char('@'),
                    KeyModifiers::NONE,
                )))
                .into_effects()
            {
                ex.perform(effect);
            }
            let msg = tokio::time::timeout(Duration::from_secs(5), inbox.recv())
                .await
                .expect("the search should report back")
                .expect("a message");
            app.update(msg);
            let shown = shown(&app);
            if !shown.is_empty() {
                break shown;
            }
            app.files = None;
            app.input.clear();
        };

        assert_eq!(found, ["src/main.rs"], "the tree came back as paths");
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.input.text(),
            "src/main.rs",
            "and the citation was written over the trigger"
        );
    }

    fn shell_outputs(app: &App) -> Vec<String> {
        use crate::tui::scrollback::Entry;
        app.scrollback
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                Entry::Shell { output, .. } => Some(output.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_bang_line_runs_the_command_and_prints_its_output() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        app.workspace = temp_workspace();

        run_bang_line(&mut app, "!echo hi").await;

        assert_eq!(shell_outputs(&app), vec!["hi\n"]);
        assert!(!app.status.running, "no agent run was started");
    }

    #[tokio::test]
    async fn a_failing_bang_command_prints_its_exit_code() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        app.workspace = temp_workspace();

        run_bang_line(&mut app, "!exit 3").await;

        let shown = shell_outputs(&app).remove(0);
        assert!(shown.ends_with("[exit code 3]"), "{shown:?}");
    }

    #[tokio::test]
    async fn a_bang_line_works_while_a_run_holds_the_agent() {
        let agent = agent_with(vec![Turn::text("unused")]);
        let mut app = app_for(&agent);
        app.workspace = temp_workspace();
        app.status.running = true;

        assert_eq!(
            type_line(&mut app, "!echo hi"),
            [Effect::Bang("echo hi".to_owned())],
            "a bang line needs no agent, so a run in flight does not stop it"
        );
        assert_eq!(app.queued(), None, "it must not queue as a prompt");
    }
}

#[cfg(test)]
mod plugin_tests {
    use std::sync::Arc;

    use crate::tui::effect::Effect;
    use crate::tui::msg::Msg;

    use crate::scripting::{Capabilities, PluginHost, explicit};
    use aphid_agent::Silent;
    use aphid_agent::{Agent, exec};
    use aphid_core::providers::deepseek;

    use super::{App, Status};
    use crate::tui::event::UiSink;
    use crate::tui::scrollback::Entry;

    /// A workspace with one plugin, removed on drop.
    struct Fixture(std::path::PathBuf);

    impl Fixture {
        fn new(source: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);

            let root = std::env::temp_dir().join(format!(
                "aphid-app-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let dir = root.join(".aphid").join("plugins");
            std::fs::create_dir_all(&dir).expect("create");
            std::fs::write(dir.join("kit.rhai"), source).expect("write");
            Self(root)
        }

        fn host(&self) -> Arc<PluginHost> {
            self.host_with(Arc::new(Silent))
        }

        fn host_with(&self, sink: Arc<dyn aphid_agent::Sink>) -> Arc<PluginHost> {
            let file = explicit(&self.0.join(".aphid").join("plugins").join("kit.rhai"))
                .expect("readable");
            let processes = Arc::new(exec::Registry::new());
            let (host, problems) =
                PluginHost::load(&[file], &Capabilities::full(&self.0), sink, &processes);
            assert!(problems.is_empty(), "{problems:?}");
            Arc::new(host)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Mount the scripts and hand back what they are offering.
    ///
    /// The registry rather than the host, because what a component offers is a
    /// property of it being loaded, and the tests care about that distinction
    /// as much as anything else does.
    fn offered(host: &Arc<PluginHost>) -> Arc<crate::registries::Registries> {
        let composition = aphid_agent::rt::Composition::new();
        let registries = crate::registries::Registries::for_composition(&composition);
        composition
            .mount(
                Arc::clone(&registries) as Arc<dyn aphid_agent::rt::Component>,
                serde_json::Value::Null,
            )
            .expect("the registry mounts");
        for plugin in host.plugins() {
            composition
                .mount(
                    Arc::new(crate::scripting::ScriptComponent::new(
                        Arc::clone(plugin),
                        &composition,
                    )),
                    serde_json::Value::Null,
                )
                .expect("a plugin mounts");
        }
        block_on(composition.runtime.settle());
        registries
    }

    /// Drive a future to completion on the current thread.
    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        let mut future = std::pin::pin!(future);
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        loop {
            if let std::task::Poll::Ready(value) =
                std::future::Future::poll(future.as_mut(), &mut cx)
            {
                return value;
            }
        }
    }

    fn app_with(host: Arc<PluginHost>) -> (App, Agent) {
        let (backend, _script) = aphid_agent::testing::scripted([]);
        let agent = Agent::builder()
            .model(deepseek::flash())
            .stream_fn(backend)
            .build();
        let mut app = App::new_for_test(&agent);
        app.status = Status::from_model(agent.model());
        let registries = offered(&host);
        app.plugin_commands = crate::scripting::registered_commands(registries.commands())
            .into_iter()
            .map(|command| command.invocation)
            .collect();
        app.registries = Some(registries);
        app.host = Some(host);
        (app, agent)
    }

    /// Render the panels and hand them to the model, as the script thread
    /// does. Called straight rather than through the thread, so the test does
    /// not have to wait for one.
    fn refresh(app: &mut App, host: &Arc<PluginHost>) {
        let surfaces = app
            .registries
            .as_ref()
            .map(|i| crate::scripting::registered_surfaces(i.surfaces()))
            .unwrap_or_default();
        let open: Vec<crate::scripting::Open> = surfaces
            .into_iter()
            .filter_map(|surface| {
                let crate::scripting::Placement::Side(side) = surface.placement;
                let widget = match host.render_surface(&surface.spec, &surface.plugin)? {
                    crate::scripting::SurfaceRender::Widget(widget) => widget,
                    _ => return None,
                };
                Some(crate::scripting::Open {
                    plugin: surface.plugin,
                    name: surface.name,
                    side,
                    interactive: surface.interactive,
                    widget,
                })
            })
            .collect();
        app.update(Msg::Panes(crate::tui::surface::Panes::of(open)));
    }

    fn notices(app: &App) -> Vec<String> {
        app.scrollback
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                Entry::Notice(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_listing_nests_a_plugin_components_under_it() {
        let fixture = Fixture::new(
            r#"const inject = ["commands", "surfaces"];


fn apply(ctx) {
    command(#{
        name: "todo",
        description: "Run a prompt in todo mode.",
        run: |args| notice("todo")
    });
    surface(#{
        name: "todo",
        placement: #{ kind: "side", side: "right" },
        view: || #{ type: "text", text: "todo" },
    });
}
"#,
        );
        let host = fixture.host();
        let (app, _agent) = app_with(host);

        assert_eq!(
            app.plugin_summary(),
            "\u{2500}\u{2500} plugins \u{2500}\u{2500}\n\
             kit              apply · 1 command(s) · 1 surface(s)\n\
             \x20   command  /todo            Run a prompt in todo mode. [kit]\n\
             \x20   surface  kit/todo         right panel [kit]"
        );
    }

    #[test]
    fn a_plugin_command_prints_and_prompts() {
        let fixture = Fixture::new(
            r#"const inject = ["commands"];


fn apply(ctx) {
    command(#{
                    name: "greet",
                    description: "Say hello.",
                    run: |args| {
                        prompt("Say hello to " + args);
                        notice("greeting " + args)
                    }
                });
}
"#,
        );
        let (events, mut receiver) = crate::tui::runtime::channel::<crate::tui::msg::Msg>();
        let host = fixture.host_with(Arc::new(UiSink::new(events)));
        let (mut app, _agent) = app_with(Arc::clone(&host));

        // The update names the plugin's command rather than running it; the
        // executor is what reaches into the script.
        let asked = app.command("greet", "Ana").into_effects();
        assert_eq!(
            asked,
            [Effect::PluginCommand {
                name: "greet".to_owned(),
                args: "Ana".to_owned(),
            }]
        );
        let registries = offered(&host);
        for action in host
            .run_command(registries.commands(), "greet", "Ana")
            .expect("the command")
        {
            if let crate::scripting::Action::Notice(text) = action {
                app.update(Msg::Notice(text));
            }
        }
        assert_eq!(notices(&app), vec!["greeting Ana"]);

        // The prompt took the long way round, as a message the loop applies,
        // and goes to the agent like a typed line.
        let event = receiver.try_recv().expect("the prompt was sent");
        assert_eq!(
            app.update(event).into_effects(),
            [Effect::StartRun(crate::attach::Prompt::text(
                "Say hello to Ana"
            ))]
        );
    }

    #[test]
    fn a_focused_surface_gets_keys_and_can_release_focus() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let fixture = Fixture::new(
            r#"const inject = ["commands", "surfaces"];


fn apply(ctx) {
    command(#{
                    name: "panel",
                    description: "Open the panel.",
                    run: |args| {
                        let s = surface_state("panel");
                        s.open = true;
                        surface_state("panel", s);
                        notice("panel on")
                    }
                });

    surface(#{
                    name: "panel",
                    placement: #{ kind: "side", side: "right" },
                    init: || #{ open: false, count: 0 },
                    view: |s| {
                        if !s.open { return (); }
                        #{ type: "text", text: "panel" }
                    },
                    update: |s, msg| {
                        if msg.kind == "key" && msg.code == "down" {
                            s.count += 1;
                            return s;
                        }
                        if msg.kind == "key" && msg.code == "esc" {
                            return "release_focus";
                        }
                        s
                    }
                });
}
"#,
        );
        let host = fixture.host();
        let (mut app, _agent) = app_with(host.clone());
        refresh(&mut app, &host);
        assert!(!app.surfaces.any_open(), "the panel starts closed");

        let _ = host.run_command(offered(&host).commands(), "panel", "");
        refresh(&mut app, &host);
        assert!(app.surfaces.any_open(), "the panel is now open");

        app.surfaces.focus_first();
        assert!(app.surfaces.focus().is_some(), "the panel can take focus");

        let asked = app
            .surface_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .into_effects();
        let [
            Effect::Surface {
                plugin,
                name,
                event,
            },
        ] = asked.as_slice()
        else {
            panic!("a key on a focused panel goes to it: {asked:?}");
        };
        let surfaces = app
            .registries
            .as_ref()
            .map(|r| crate::scripting::registered_surfaces(r.surfaces()))
            .unwrap_or_default();
        let open = surfaces
            .iter()
            .find(|open| open.plugin == *plugin && open.name == *name)
            .expect("the panel is on offer");
        host.surface_event(&open.spec, plugin, event.clone())
            .expect("the surface took it");

        let count = host.plugins()[0]
            .surface_state("panel")
            .get("count")
            .and_then(|value| value.as_int().ok())
            .expect("the event ran");
        assert_eq!(count, 1);

        app.surface_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(
            app.surfaces.focus().is_none(),
            "Esc returned focus to the input"
        );
    }

    #[test]
    fn a_built_in_command_wins_over_a_plugin_of_the_same_name() {
        let fixture = Fixture::new(
            r#"const inject = ["commands"];


fn apply(ctx) {
    command(#{ name: "help", run: |args| { prompt("hijacked") } });
}
"#,
        );
        let (mut app, _agent) = app_with(fixture.host());

        assert!(
            app.command("help", "").effects().is_empty(),
            "the built-in ran, not the plugin"
        );
        assert!(
            notices(&app)
                .first()
                .is_some_and(|text| text.contains("commands")),
            "{:?}",
            notices(&app)
        );
    }

    #[test]
    fn an_unknown_command_is_still_reported() {
        let fixture = Fixture::new(r#"fn apply(ctx) {}"#);
        let (mut app, _agent) = app_with(fixture.host());

        assert!(app.command("nope", "").effects().is_empty());
        assert!(
            notices(&app)[0].contains("unknown command `/nope`"),
            "{:?}",
            notices(&app)
        );
    }

    #[test]
    fn plugins_lists_what_loaded() {
        let fixture = Fixture::new(
            r#"const inject = ["commands"];

            fn apply(ctx) {
                command(#{ name: "greet", description: "Say hello.", run: |a| { "hi" } });
            }
            "#,
        );
        let (mut app, _agent) = app_with(fixture.host());

        app.command("plugins", "");

        let summary = notices(&app).remove(0);
        assert!(summary.contains("kit"), "{summary}");
        assert!(summary.contains("apply"), "{summary}");
        assert!(summary.contains("/greet"), "{summary}");
        assert!(summary.contains("Say hello."), "{summary}");
    }
}
