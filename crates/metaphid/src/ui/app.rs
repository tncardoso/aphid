use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::Result;
use iocraft::prelude::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, TerminalEvent};

use super::browser::Browser;
use super::editor::Editor;
use super::row::{self, Row, Style, span};
use super::text::{fit, sanitize, wrap};
use crate::compactor::{self, Backoff};
use crate::engine::Engine;
use crate::harness::claude::Claude;
use crate::log::{self, MessageKind};
use crate::namespace::{Location, Namespace};
use crate::signals;
use crate::store::{Store, now_ms};
use crate::tree;
use crate::turn::{self, Live, Turn, TurnState};
use crate::view::{self, Extent};

/// How many messages are read at a time.
const PAGE: i64 = 100;
/// How many stay loaded while the chat shows its end.
const KEPT: usize = 300;

/// The chat of one namespace, as last read from its store.
struct Chat {
    location: Location,
    store: Store,
    engine: Engine,
    version: i64,
    messages: VecDeque<Shown>,
    live: Option<Live>,
    turns: Vec<Turn>,
    due: i64,
    extent: Extent,
    backoff: Option<Backoff>,
}

struct Shown {
    id: i64,
    kind: MessageKind,
    text: String,
    rows: Vec<Row>,
}

impl Shown {
    fn new(message: log::Message, width: usize) -> Self {
        Self {
            id: message.id.0,
            kind: message.kind,
            rows: row::message(message.kind, &message.text, width),
            text: message.text,
        }
    }
}

impl Chat {
    fn open(location: Location, claude: Claude, width: usize) -> Result<Self> {
        let engine = Engine::start(location.clone(), claude)?;
        let mut store = Store::open(&location)?;
        let extent = store.read(|tx| view::extent(tx))?;
        let mut chat = Self {
            location,
            store,
            engine,
            version: -1,
            messages: VecDeque::new(),
            live: None,
            turns: Vec::new(),
            due: 0,
            extent,
            backoff: None,
        };
        chat.refresh(width)?;
        Ok(chat)
    }

    /// Reads what changed. False if nothing did.
    fn refresh(&mut self, width: usize) -> Result<bool> {
        let version = self.store.data_version()?;
        if version == self.version {
            return Ok(false);
        }
        let next = self.messages.back().map(|last| last.id + 1);
        let (messages, live, turns, due, extent, backoff) = self.store.read(|tx| {
            let count = log::count(tx)?;
            Ok((
                log::range(tx, next.unwrap_or((count - PAGE).max(0)), count)?,
                turn::live(tx)?,
                turn::open_turns(tx)?,
                tree::due_count(tx)?,
                view::extent(tx)?,
                compactor::backoff(tx)?,
            ))
        })?;
        self.messages.extend(
            messages
                .into_iter()
                .map(|message| Shown::new(message, width)),
        );
        self.live = live;
        self.turns = turns;
        self.due = due;
        self.extent = extent;
        self.backoff = backoff;
        self.version = version;
        Ok(true)
    }

    /// Loads the page of messages before those loaded. False if there is none.
    fn load_older(&mut self, width: usize) -> Result<bool> {
        let first = self.messages.front().map_or(0, |first| first.id);
        if first == 0 {
            return Ok(false);
        }
        let older = self
            .store
            .read(|tx| log::range(tx, (first - PAGE).max(0), first))?;
        for message in older.into_iter().rev() {
            self.messages.push_front(Shown::new(message, width));
        }
        Ok(true)
    }

    fn running(&self) -> Option<&Turn> {
        self.turns
            .iter()
            .find(|turn| matches!(turn.state, TurnState::Running { .. }))
    }
}

/// A row of the chat that stays at the top of the screen while the chat grows.
#[derive(Clone, Copy)]
struct Anchor {
    /// The message, or the id that the next ones will get.
    id: i64,
    row: usize,
}

/// A message on the screen: whole, being written, or queued.
struct Block<'a> {
    id: i64,
    rows: std::borrow::Cow<'a, [Row]>,
}

pub struct App {
    chat: Chat,
    claude: Claude,
    cwd: String,
    editor: Editor,
    browser: Option<Browser>,
    /// None while the chat follows its end.
    anchor: Option<Anchor>,
    notice: Option<String>,
    width: usize,
    height: usize,
    drawn: Instant,
    pub exit: bool,
}

impl App {
    pub fn new(location: Location, claude: Claude, cwd: String) -> Result<Self> {
        Ok(Self {
            chat: Chat::open(location, claude.clone(), 80)?,
            claude,
            cwd,
            editor: Editor::default(),
            browser: None,
            anchor: None,
            notice: None,
            width: 80,
            height: 24,
            drawn: Instant::now(),
            exit: false,
        })
    }

    /// Takes in what happened since the last call. True if the screen is out of date.
    pub fn poll(&mut self) -> bool {
        self.exit |= signals::quit_requested();
        let mut changed = self.exit;
        if let Some(fault) = self.chat.engine.take_fault() {
            self.notice = Some(fault);
            changed = true;
        }
        let before = self.chat.extent;
        let due = self.chat.due;
        let result = self.chat.refresh(self.width);
        changed |= self.report(result).unwrap_or(true);
        if (before, due) != (self.chat.extent, self.chat.due)
            && let Some(browser) = &mut self.browser
        {
            let result = self.chat.store.read(|tx| browser.refresh(tx));
            self.report(result);
        }
        if self.anchor.is_none() && self.chat.messages.len() > KEPT {
            let extra = self.chat.messages.len() - KEPT;
            self.chat.messages.drain(..extra);
        }
        let counts_time = self.chat.running().is_some() || self.chat.backoff.is_some();
        if counts_time && self.drawn.elapsed() >= Duration::from_secs(1) {
            changed = true;
        }
        changed
    }

    fn report<T>(&mut self, result: Result<T>) -> Option<T> {
        result
            .map_err(|error| self.notice = Some(format!("{error:#}")))
            .ok()
    }

    pub fn event(&mut self, event: TerminalEvent) {
        match event {
            TerminalEvent::Key(key) if key.kind != KeyEventKind::Release => {
                self.notice = None;
                let result = self.key(&key);
                self.report(result);
            }
            TerminalEvent::BracketedPaste(text) if self.browser.is_none() => {
                self.editor.insert(&text);
            }
            _ => {}
        }
    }

    fn key(&mut self, key: &KeyEvent) -> Result<()> {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') => {
                    self.exit = true;
                    return Ok(());
                }
                KeyCode::Char('b') => return self.toggle_browser(),
                _ => {}
            }
        }
        if let Some(browser) = &mut self.browser {
            if key.code == KeyCode::Esc {
                self.browser = None;
                return Ok(());
            }
            return self.chat.store.read(|tx| browser.key(tx, key.code));
        }
        match key.code {
            KeyCode::Enter if !key.modifiers.contains(KeyModifiers::ALT) => self.submit(),
            KeyCode::Esc => self.chat.engine.request_stop().map(|_| ()),
            KeyCode::PageUp => self.scroll(-(self.page() as isize)),
            KeyCode::PageDown => self.scroll(self.page() as isize),
            // Terminals send arrows for the mouse wheel on a full screen.
            KeyCode::Up if self.editor.is_empty() => self.scroll(-1),
            KeyCode::Down if self.editor.is_empty() => self.scroll(1),
            _ => {
                self.editor.key(key, self.editor_width());
                Ok(())
            }
        }
    }

    fn toggle_browser(&mut self) -> Result<()> {
        if self.browser.take().is_none() {
            self.browser = self.chat.store.read(|tx| Browser::load(tx))?;
            if self.browser.is_none() {
                self.notice = Some("The memory is still empty.".to_owned());
            }
        }
        Ok(())
    }

    fn submit(&mut self) -> Result<()> {
        let text = self.editor.take();
        let text = text.trim();
        let (command, argument) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let result = match command {
            "" => Ok(()),
            "/quit" if argument.is_empty() => {
                self.exit = true;
                Ok(())
            }
            "/namespace" => self.switch(argument.trim()),
            _ => {
                self.anchor = None;
                self.chat.engine.enqueue(text, &self.cwd).map(|_| ())
            }
        };
        if result.is_err() {
            self.editor.set(text.to_owned());
        }
        result
    }

    fn switch(&mut self, name: &str) -> Result<()> {
        if name.is_empty() {
            anyhow::bail!("Write the name after it, as in /namespace work");
        }
        let namespace: Namespace = name.parse()?;
        if namespace == *self.chat.location.namespace() {
            return Ok(());
        }
        if self.chat.engine.is_busy()? {
            anyhow::bail!("This window still has a turn to finish. Stop it with Esc, or wait.");
        }
        let location = self.chat.location.with_namespace(namespace);
        self.chat = Chat::open(location, self.claude.clone(), self.width)?;
        self.anchor = None;
        Ok(())
    }

    fn editor_width(&self) -> usize {
        self.width.saturating_sub(2)
    }

    /// The rows under the chat: what is wrong, a rule, the editor, the status.
    fn footer(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        let problem = |text: &str| -> Vec<Row> {
            let mut rows = wrap(&sanitize(text), self.width);
            rows.truncate(3);
            rows.into_iter()
                .map(|row| vec![span(row, Style::Problem)])
                .collect()
        };
        if let Some(backoff) = &self.chat.backoff {
            let wait = (backoff.retry_at - now_ms() + 999).max(0) / 1000;
            let next = if wait > 0 {
                format!("next try in {wait} s")
            } else {
                "trying again".to_owned()
            };
            rows.extend(problem(&format!(
                "Summaries are paused, {next}: {}",
                backoff.error
            )));
        }
        if let Some(notice) = &self.notice {
            rows.extend(problem(notice));
        }
        rows.push(vec![span("─".repeat(self.width), Style::Dim)]);
        if self.browser.is_none() {
            rows.extend(self.editor_rows());
        }
        rows.push(self.status());
        rows
    }

    fn editor_rows(&self) -> Vec<Row> {
        let layout = self.editor.layout(self.editor_width());
        let most = (self.height / 3).clamp(1, 8);
        let first = (layout.row + 1).saturating_sub(most);
        let rows = layout.rows.iter().enumerate().skip(first).take(most);
        rows.map(|(n, text)| {
            let mark = span(if n == 0 { "› " } else { "  " }, Style::Accent);
            if n != layout.row {
                return vec![mark, span(text, Style::Plain)];
            }
            let (before, rest) = text.split_at(layout.at);
            let under = unicode_segmentation::UnicodeSegmentation::graphemes(rest, true)
                .next()
                .unwrap_or("");
            vec![
                mark,
                span(before, Style::Plain),
                span(if under.is_empty() { " " } else { under }, Style::Cursor),
                span(&rest[under.len()..], Style::Plain),
            ]
        })
        .collect()
    }

    fn status(&self) -> Row {
        let mut parts = Vec::new();
        if let Some(Turn {
            state:
                TurnState::Running {
                    started_at,
                    waiting,
                },
            ..
        }) = self.chat.running()
        {
            let time = (now_ms() - started_at).max(0) / 1000;
            parts.push(if *waiting {
                format!("waiting for summaries {time} s, Esc stops")
            } else {
                format!("working {time} s, Esc stops")
            });
        }
        let queued = self
            .chat
            .turns
            .iter()
            .filter(|turn| turn.state == TurnState::Queued)
            .count();
        if queued > 0 {
            parts.push(format!("{queued} queued"));
        }
        if self.chat.due > 0 {
            parts.push(format!("{} to summarize", self.chat.due));
        }
        let rest: String = parts.iter().map(|part| format!(" · {part}")).collect();
        let kb = |bytes: i64| (bytes + 500) / 1000;
        row::ends(
            vec![
                span(self.chat.location.namespace().to_string(), Style::Accent),
                span(rest, Style::Dim),
            ],
            span(
                format!(
                    "memory {} of {} KB",
                    kb(self.chat.extent.bytes),
                    kb(view::BUDGET)
                ),
                Style::Dim,
            ),
            self.width,
        )
    }

    /// Everything in the chat, oldest first. Queued messages come last.
    fn blocks(&self) -> Vec<Block<'_>> {
        let mut blocks = Vec::new();
        let mut last = None;
        let mut add = |id: i64, kind: MessageKind, rows: std::borrow::Cow<'_, [Row]>| {
            let tools = |kind| matches!(kind, MessageKind::Tool | MessageKind::ToolResult);
            let together = last.is_none_or(|last| tools(last) && tools(kind));
            last = Some(kind);
            let mut all = if together {
                Vec::new()
            } else {
                vec![Vec::new()]
            };
            all.extend(rows.into_owned());
            Block {
                id,
                rows: all.into(),
            }
        };
        for message in &self.chat.messages {
            blocks.push(add(
                message.id,
                message.kind,
                message.rows.as_slice().into(),
            ));
        }
        let mut next = self.chat.messages.back().map_or(0, |last| last.id + 1);
        if let Some(live) = &self.chat.live
            && !live.text.trim().is_empty()
        {
            let rows = row::message(live.kind, &live.text, self.width);
            blocks.push(add(next, live.kind, rows.into()));
            next += 1;
        }
        for turn in &self.chat.turns {
            if turn.state == TurnState::Queued {
                let mut rows = row::message(MessageKind::User, &turn.text, self.width);
                for part in rows.iter_mut().flatten() {
                    part.style = Style::Dim;
                }
                blocks.push(add(next, MessageKind::User, rows.into()));
                next += 1;
            }
        }
        blocks
    }

    fn page(&self) -> usize {
        self.chat_height().saturating_sub(1).max(1)
    }

    fn chat_height(&self) -> usize {
        self.height.saturating_sub(self.footer().len())
    }

    /// The first row on the screen, and how many rows there are.
    fn position(&self, blocks: &[Block]) -> (usize, usize) {
        let total: usize = blocks.iter().map(|block| block.rows.len()).sum();
        let bottom = total.saturating_sub(self.chat_height());
        let Some(anchor) = self.anchor else {
            return (bottom, total);
        };
        let mut start = 0;
        let mut top = 0;
        for block in blocks.iter().take_while(|block| block.id <= anchor.id) {
            top = start + anchor.row.min(block.rows.len().saturating_sub(1));
            start += block.rows.len();
        }
        (top.min(bottom), total)
    }

    fn scroll(&mut self, by: isize) -> Result<()> {
        let mut top = self.position(&self.blocks()).0 as isize + by;
        while top < 0 {
            let before = self.position(&self.blocks()).1;
            if !self.chat.load_older(self.width)? {
                top = 0;
                break;
            }
            let blocks = self.blocks();
            top += blocks.iter().map(|block| block.rows.len()).sum::<usize>() as isize
                - before as isize;
        }
        let blocks = self.blocks();
        let total: usize = blocks.iter().map(|block| block.rows.len()).sum();
        let mut row = top as usize;
        let mut anchor = None;
        if row + self.chat_height() < total {
            for block in &blocks {
                if row < block.rows.len() {
                    anchor = Some(Anchor { id: block.id, row });
                    break;
                }
                row -= block.rows.len();
            }
        }
        drop(blocks);
        self.anchor = anchor;
        Ok(())
    }

    fn resize(&mut self, width: usize, height: usize) {
        if width != self.width {
            for message in &mut self.chat.messages {
                message.rows = row::message(message.kind, &message.text, width);
            }
        }
        (self.width, self.height) = (width, height);
    }

    /// The whole screen: `height` rows of at most `width` columns.
    pub fn render(&mut self, width: usize, height: usize) -> Vec<Row> {
        self.resize(width, height);
        self.drawn = Instant::now();
        let footer = self.footer();
        let room = height.saturating_sub(footer.len());
        let mut rows = if let Some(browser) = &mut self.browser {
            let mut rows = vec![row::ends(
                vec![
                    span("Memory", Style::Strong),
                    span(format!("  {} lines", browser.len()), Style::Dim),
                ],
                span("Enter opens · Left goes back · Esc closes", Style::Dim),
                width,
            )];
            rows.push(Vec::new());
            rows.extend(browser.render(width, room.saturating_sub(2)));
            rows
        } else {
            let blocks = self.blocks();
            if blocks.is_empty() {
                self.welcome()
            } else {
                let (top, _) = self.position(&blocks);
                let rows = blocks.iter().flat_map(|block| block.rows.iter());
                rows.skip(top).take(room).cloned().collect()
            }
        };
        rows.resize(room, Vec::new());
        rows.extend(footer);
        rows.truncate(height);
        rows
    }

    fn welcome(&self) -> Vec<Row> {
        let mut rows: Vec<Row> = vec![
            vec![span(
                format!(
                    "Nothing is in the memory {} yet.",
                    self.chat.location.namespace()
                ),
                Style::Plain,
            )],
            Vec::new(),
        ];
        for (key, what) in [
            ("Enter", "send"),
            ("Ctrl+J", "new line"),
            ("Ctrl+B", "look into the memory"),
            ("/namespace work", "change to the memory work"),
            ("Ctrl+C", "quit"),
        ] {
            rows.push(vec![
                span(format!("{key:<17}"), Style::Accent),
                span(fit(what, self.width.saturating_sub(17)), Style::Dim),
            ]);
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::super::row::plain;
    use super::*;
    use crate::log::MessageId;
    use crate::turn::TurnId;

    struct Window {
        app: App,
        _dir: tempfile::TempDir,
    }

    impl Window {
        fn open() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let location = Location::new(dir.path().join("data"), Namespace::default());
            let fake = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_claude.py");
            let app = App::new(location, Claude::new(fake.into()), "/".to_owned()).unwrap();
            Self { app, _dir: dir }
        }

        fn press(&mut self, code: KeyCode) {
            let key = KeyEvent::new(KeyEventKind::Press, code);
            self.app.event(TerminalEvent::Key(key));
        }

        fn send(&mut self, text: &str) {
            self.app
                .event(TerminalEvent::BracketedPaste(text.to_owned()));
            self.press(KeyCode::Enter);
        }

        fn screen(&mut self) -> String {
            self.app.poll();
            plain(&self.app.render(60, 16)).join("\n")
        }

        fn wait_for(&mut self, text: &str) -> String {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let screen = self.screen();
                if screen.contains(text) {
                    return screen;
                }
                assert!(Instant::now() < deadline, "no {text:?} in:\n{screen}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// Appends messages as another window would.
        fn log(&mut self, texts: impl Iterator<Item = String>) -> MessageId {
            let mut store = Store::open(&self.app.chat.location).unwrap();
            let mut last = MessageId(0);
            for text in texts {
                last = store
                    .write(|tx| log::append(tx, TurnId(1), MessageKind::Assistant, &text, "/"))
                    .unwrap();
            }
            last
        }
    }

    #[test]
    fn sends_queues_and_stops() {
        let mut window = Window::open();
        assert!(window.screen().contains("Nothing is in the memory default"));
        window.send("hang");
        window.wait_for("half a reply");
        window.send("later \u{1b}[31mred");
        let screen = window.wait_for("1 queued");
        assert!(screen.contains("working"), "{screen}");
        assert!(screen.contains("› later red"), "{screen}");
        window.send("/namespace other");
        assert!(window.screen().contains("still has a turn"));
        assert_eq!(window.app.editor.take(), "/namespace other");
        window.press(KeyCode::Esc);
        window.wait_for("The user stopped this turn.");
        window.wait_for("You said: later red");
        while window.screen().contains("working") {
            std::thread::sleep(Duration::from_millis(20));
        }
        window.send("/namespace other");
        assert!(window.screen().contains("Nothing is in the memory other"));
        window.send("/quit");
        assert!(window.app.exit);
    }

    #[test]
    fn a_scrolled_chat_stays_in_place_and_loads_older_messages() {
        let mut window = Window::open();
        window.send("hello");
        window.wait_for("You said: hello");
        window.log((0..350).map(|n| format!("message {n}.")));
        window.wait_for("message 349.");
        assert!(window.app.chat.messages.len() <= KEPT);
        window.press(KeyCode::PageUp);
        let before = window.screen();
        assert!(!before.contains("message 349."), "{before}");
        window.log(["one more.".to_owned()].into_iter());
        assert_eq!(window.screen().lines().next(), before.lines().next());
        for _ in 0..80 {
            window.press(KeyCode::PageUp);
        }
        assert!(
            window.screen().starts_with("› hello"),
            "{}",
            window.screen()
        );
        for _ in 0..80 {
            window.press(KeyCode::PageDown);
        }
        assert!(window.app.anchor.is_none());
        assert!(window.screen().contains("one more."));
    }

    #[test]
    fn the_browser_opens_lines_down_to_the_message() {
        let mut window = Window::open();
        window.send("hello");
        window.wait_for("You said: hello");
        window.app.toggle_browser().unwrap();
        let screen = window.screen();
        assert!(screen.contains("› 1+1 agent: You said: hello"), "{screen}");
        window.press(KeyCode::Up);
        window.press(KeyCode::Right);
        let screen = window.screen();
        assert!(screen.contains("› 0+1 user [in /]: hello"), "{screen}");
        assert!(screen.contains(", in /\n"), "{screen}");
        window.press(KeyCode::Left);
        assert!(!window.screen().contains(", in /\n"));
        window.press(KeyCode::Esc);
        assert!(window.app.browser.is_none());
    }
}
