//! What an alate owes after it stops: a daemon that is killed at each point of
//! a run, and the one that starts after it on the same home. The runs that it
//! still has to do come first, then the messages that it still has to deliver,
//! and then what waits for somebody to allow it.
//!
//! Killing is aborting the task. Nothing in it runs after that, which is all a
//! crash means to the next process: the files are as they were.

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use aphid_agent::StreamFn;
use aphid_agent::testing::{Responder, Script, Turn, responding, scripted};
use aphid_alate::config::{Config, Heartbeat, Permissions};
use aphid_alate::daemon::{self, Options, Timing};
use aphid_alate::gateway::wire::{Answer, Envelope, Frame, Heard, Request};
use aphid_alate::gateway::{Client, is_listening};
use aphid_alate::home::Home;
use aphid_alate::sessions::Info;
use aphid_alate::store::{
    ATTEMPTS, Accepted, Answered, Body, Event, EventKey, EventState, JobName, MessageState,
    NewEvent, Question, QuestionId, QuestionState, RunState, SessionId, Source, Start, Store,
    Target,
};
use aphid_core::Model;
use aphid_core::catalog::ModelEntry;
use chrono::Utc;
use common::Temp;
use tokio::task::JoinHandle;

/// Longer than any test waits, so a run that reaches it is killed in it.
const STUCK: &str = r#"{"command":"echo reached >> reached; sleep 300"}"#;

const CHAT: &str = "telegram: 42";

/// One home, and the daemons that run on it one after another.
struct Alate {
    temp: Temp,
    config: Config,
    timing: Timing,
    running: Option<JoinHandle<Result<(), String>>>,
}

impl Alate {
    fn new(label: &str) -> Self {
        let alate = Self {
            temp: Temp::new(label),
            config: Config {
                permissions: Permissions::Allow,
                heartbeat: Heartbeat {
                    every: "off".to_owned(),
                    prompt: None,
                },
                ..Config::default()
            },
            timing: Timing {
                retry: [Duration::from_millis(50); 2],
                gather: Duration::from_millis(200),
                adoption: Duration::from_secs(2),
                clock: Duration::from_millis(50),
                ..Timing::default()
            },
            running: None,
        };
        let sandbox = alate.home().sandbox_file();
        std::fs::create_dir_all(sandbox.parent().expect("parent")).expect("dirs");
        std::fs::write(&sandbox, r#"{"version":1,"enabled":false}"#).expect("write");
        alate
    }

    fn home(&self) -> Home {
        Home::open_in(&self.temp.root, "test").expect("open")
    }

    fn socket(&self) -> PathBuf {
        self.home().socket()
    }

    fn options(&self, stream_fn: StreamFn) -> Options {
        let entry: ModelEntry = serde_json::from_value(serde_json::json!({
            "id": "test-model",
            "base_url": "http://localhost:8080/v1",
            "context_window": 32768,
            "max_tokens": 4096,
        }))
        .expect("a valid entry");
        Options {
            home: self.home(),
            config: self.config.clone(),
            model: Some(Model::try_from(&entry).expect("a valid model")),
            stream_fn: Some(stream_fn),
            sessions_dir: self.temp.path("sessions"),
        }
    }

    /// Start a daemon whose model answers with these turns.
    async fn start(&mut self, turns: impl IntoIterator<Item = Turn>) -> Arc<Script> {
        let (stream_fn, script) = scripted(turns);
        self.start_on(stream_fn).await;
        script
    }

    async fn start_on(&mut self, stream_fn: StreamFn) {
        assert!(self.running.is_none(), "one at a time");
        self.running = Some(tokio::spawn(daemon::run_with(
            self.options(stream_fn),
            self.timing,
        )));
        eventually("the daemon listens", || is_listening(&self.socket())).await;
        // Greeted, it has opened its database. A test that opened the file
        // first would be in the way.
        Attached::terminal(self).await;
    }

    /// Stop it where it stands, and wait until it is gone: what it held is
    /// released when its task is dropped.
    async fn kill(&mut self) {
        let running = self.running.take().expect("a daemon");
        running.abort();
        assert!(running.await.expect_err("aborted").is_cancelled());
    }

    /// The database, beside the daemon that uses it.
    fn store(&self) -> Store {
        Store::open(&self.home().database()).expect("the store")
    }

    fn sql(&self, statement: &str) {
        let connection = rusqlite::Connection::open(self.home().database()).expect("open");
        connection.execute_batch(statement).expect("sql");
    }

    fn event(&self, key: &str) -> Event {
        self.store()
            .event(&EventKey::parse(key).expect("a key"))
            .expect("read")
            .expect("the event")
    }

    /// Wait until an event ended as part of a run, and give back that run. It
    /// may still have to arrive.
    async fn done(&self, key: &str) -> aphid_alate::store::Run {
        let wanted = EventKey::parse(key).expect("a key");
        eventually("the event is done", || {
            let event = self.store().event(&wanted).expect("read");
            event.is_some_and(|event| matches!(event.state, EventState::Done { .. }))
        })
        .await;
        let EventState::Done { run } = self.event(key).state else {
            unreachable!("waited for above")
        };
        self.store().run(run).expect("read").expect("the run")
    }

    fn write_job(&self, name: &str) {
        // Overdue, so it fires at the first look at the clock. Once a year, so
        // that it does not fire again while a test runs.
        std::fs::write(
            self.home().cron_file(),
            format!(
                r#"{{"version":1,"entries":[{{"name":"{name}","schedule":"0 0 1 1 *",
                    "prompt":"Sweep the yard.","last":"2020-01-01T00:00:00Z"}}]}}"#
            ),
        )
        .expect("write");
    }

    /// How the message that says `body` stands.
    fn message(&self, body: &str) -> Option<MessageState> {
        let messages = self.store().messages().expect("messages");
        messages
            .into_iter()
            .find(|message| message.body == body)
            .map(|message| message.state)
    }

    async fn sent(&self, body: &str) {
        eventually("the message is sent", || {
            self.message(body) == Some(MessageState::Sent)
        })
        .await;
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.home().log_file()).expect("the log")
    }

    /// A job that is due now, and that `label` scheduled.
    fn write_job_from(&self, label: &str) {
        std::fs::write(
            self.home().cron_file(),
            format!(
                r#"{{"version":1,"entries":[{{"name":"sweep","schedule":"0 0 1 1 *",
                    "prompt":"Sweep the yard.","last":"2020-01-01T00:00:00Z",
                    "origin":{{"session":"gone","label":"{label}"}}}}]}}"#
            ),
        )
        .expect("write");
    }

    /// The one follow-up there is.
    fn follow_up(&self) -> Event {
        let events = self.store().events().expect("events");
        let mut made = events
            .into_iter()
            .filter(|event| matches!(event.source, Source::FollowUp { .. }));
        let event = made.next().expect("a follow-up");
        assert_eq!(made.next(), None, "and no other");
        event
    }

    /// Make the time of what waits come now.
    fn bring_forward(&self) {
        self.sql("UPDATE events SET not_before = 1000 WHERE state = 'pending'");
    }

    /// Whether the tool that gets a run stuck has started.
    fn reached(&self) -> bool {
        self.home().root().join("reached").exists()
    }
}

impl Drop for Alate {
    fn drop(&mut self) {
        if let Some(running) = &self.running {
            running.abort();
        }
    }
}

async fn eventually(what: &str, mut is: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !is() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never: {what}"));
}

/// Somebody attached, and the session they were greeted with.
struct Attached {
    client: Client,
    session: String,
}

impl Attached {
    async fn chat(alate: &Alate, channel: &str) -> Self {
        let client = Client::connect_durable(&alate.socket(), channel, false)
            .await
            .expect("attach");
        Self::greeted(client).await
    }

    async fn terminal(alate: &Alate) -> Self {
        let client = Client::connect_as(&alate.socket(), None)
            .await
            .expect("attach");
        Self::greeted(client).await
    }

    async fn greeted(client: Client) -> Self {
        let mut attached = Self {
            client,
            session: String::new(),
        };
        let hello = attached
            .until(|envelope| matches!(envelope.frame, Frame::Hello { .. }))
            .await;
        attached.session = hello.session.expect("the greeting names the session");
        attached
    }

    async fn until(&mut self, mut matches: impl FnMut(&Envelope) -> bool) -> Envelope {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let envelope = self.client.recv().await.expect("read").expect("open");
                if matches(&envelope) {
                    return envelope;
                }
            }
        })
        .await
        .expect("the envelope never arrived")
    }

    async fn send(&mut self, request: Request) {
        self.client.send(&request).await.expect("send");
    }

    /// Say something with a key, and wait until the daemon has it.
    async fn say(&mut self, key: &str, text: &str) {
        self.send(Request::Prompt {
            text: text.to_owned(),
            key: Some(key.to_owned()),
            gather: false,
        })
        .await;
        self.accepted(key).await;
    }

    async fn accepted(&mut self, wanted: &str) {
        self.until(|envelope| matches!(&envelope.frame, Frame::Accepted { key } if key == wanted))
            .await;
    }

    /// The next message to bring to the chat, as its key and its text.
    async fn handed(&mut self) -> (String, String) {
        let envelope = self
            .until(|envelope| matches!(envelope.frame, Frame::Deliver { .. }))
            .await;
        let Frame::Deliver { key, text, .. } = envelope.frame else {
            unreachable!("matched above")
        };
        (key, text)
    }

    /// Take the next message, and say that it arrived.
    async fn takes(&mut self, wanted: &str) {
        let (key, text) = self.handed().await;
        assert_eq!(text, wanted);
        self.send(Request::delivered(key)).await;
    }

    /// Wait until a follow-up begins in this session, and give back its words.
    async fn follow_up(&mut self) -> String {
        let session = self.session.clone();
        let envelope = self
            .until(|envelope| {
                matches!(&envelope.frame, Frame::Prompt { text } if text.contains("<follow_up"))
            })
            .await;
        assert_eq!(envelope.session, Some(session));
        let Frame::Prompt { text } = envelope.frame else {
            unreachable!("matched above")
        };
        text
    }

    /// The sessions that are open.
    async fn open(&mut self) -> Vec<Info> {
        self.send(Request::Sessions).await;
        let listed = self
            .until(|envelope| matches!(envelope.frame, Frame::Sessions { .. }))
            .await;
        let Frame::Sessions { live, .. } = listed.frame else {
            unreachable!("matched above")
        };
        live
    }

    /// Start a new conversation, and give back the id of the one before it.
    async fn moves_on(&mut self) -> String {
        self.send(Request::New).await;
        let moved = self
            .until(|envelope| matches!(envelope.frame, Frame::HistoryEnd { .. }))
            .await;
        std::mem::replace(&mut self.session, moved.session.expect("a session"))
    }

    async fn closes(&mut self, session: &str) {
        self.until(
            |envelope| matches!(&envelope.frame, Frame::SessionClosed { id } if id == session),
        )
        .await;
    }

    async fn hears(&mut self, wanted: &str) {
        self.until(|envelope| matches!(&envelope.frame, Frame::Text { text } if text == wanted))
            .await;
    }
}

fn stuck() -> Turn {
    Turn::call("c1", "bash", STUCK)
}

/// How often `part` is in `whole`.
fn count(whole: &str, part: &str) -> usize {
    whole.matches(part).count()
}

// --- killed, and started again --------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_killed_in_a_tool_goes_on_in_its_own_session_and_then_says_the_rest() {
    let mut alate = Alate::new("inbox-tool");
    alate.start([stuck()]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "build it").await;
    eventually("the tool runs", || alate.reached()).await;
    // Said while it runs, so it waits.
    chat.say("telegram:2", "and then test it").await;
    assert_eq!(alate.event("telegram:2").state, EventState::Pending);
    alate.kill().await;

    let script = alate
        .start([Turn::text("Built."), Turn::text("Tested.")])
        .await;
    let mut again = Attached::chat(&alate, CHAT).await;
    assert_eq!(again.session, chat.session, "the conversation it left");
    again.hears("Built.").await;
    again.hears("Tested.").await;

    let run = alate.done("telegram:1").await;
    assert_eq!((run.attempt, run.state), (2, RunState::Finished));
    assert_eq!(run.session.as_str(), chat.session);
    alate.done("telegram:2").await;

    // Gone on with, not said again; and the model knows what it cannot know.
    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(count(&requests[0], "build it"), 1, "{}", requests[0]);
    assert!(requests[0].contains("Interrupted: alate stopped"));
    assert!(!requests[0].contains("and then test it"));
    assert!(requests[1].contains("and then test it"));
    assert_eq!(
        std::fs::read_to_string(alate.home().root().join("reached")).expect("read"),
        "reached\n",
        "the tool ran one time"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_killed_in_a_tool_goes_on_and_does_not_start_twice() {
    let mut alate = Alate::new("inbox-job");
    alate.write_job("sweep");
    alate.start([stuck()]).await;
    eventually("the tool runs", || alate.reached()).await;
    alate.kill().await;
    let events = alate.store().events().expect("events");
    assert_eq!(events.len(), 1);
    let EventState::Claimed { run } = events[0].state else {
        panic!("claimed: {events:?}");
    };
    let session = alate.store().run(run).expect("run").expect("run").session;

    let script = alate.start([Turn::text("Swept.")]).await;
    let run = alate.done(events[0].key.as_str()).await;
    assert_eq!(run.session, session, "in the session it had");
    assert_eq!((run.attempt, run.state), (2, RunState::Finished));
    assert!(script.requests()[0].contains("Interrupted: alate stopped"));

    // Over with its run, and never a second time.
    let mut terminal = Attached::terminal(&alate).await;
    terminal.send(Request::Sessions).await;
    let listed = terminal
        .until(|envelope| matches!(envelope.frame, Frame::Sessions { .. }))
        .await;
    let Frame::Sessions { live, .. } = listed.frame else {
        unreachable!("matched above")
    };
    assert!(
        live.iter().all(|info| info.id != session.as_str()),
        "{live:?}"
    );
    assert_eq!(alate.store().events().expect("events").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_occurrence_that_was_stored_and_not_marked_runs_once() {
    let mut alate = Alate::new("inbox-occurrence");
    alate.write_job("sweep");
    let script = alate
        .start([Turn::text("Swept."), Turn::text("Swept again.")])
        .await;
    eventually("the job ran", || script.request_count() == 1).await;
    let key = alate.store().events().expect("events")[0].key.clone();
    alate.done(key.as_str()).await;
    alate.kill().await;

    // As a crash between the insert and the mark leaves the file.
    alate.write_job("sweep");
    let script = alate.start([Turn::text("Swept again.")]).await;
    eventually("the crontab is marked again", || {
        std::fs::read_to_string(alate.home().cron_file())
            .is_ok_and(|text| !text.contains("2020-01-01"))
    })
    .await;
    assert_eq!(alate.store().events().expect("events").len(), 1);
    assert_eq!(script.request_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_goes_to_the_client_that_came_back() {
    // The tool was made for the connection before this one, if for any.
    let mut alate = Alate::new("inbox-file");
    alate.start([stuck()]).await;
    let client = Client::connect_durable(&alate.socket(), CHAT, true).await;
    let mut chat = Attached::greeted(client.expect("attach")).await;
    chat.say("telegram:1", "send me the report").await;
    eventually("the tool runs", || alate.reached()).await;
    alate.kill().await;

    std::fs::write(alate.home().root().join("report.txt"), "hello").expect("write");
    let send = Turn::call("c2", "send_attachment", r#"{"path":"report.txt"}"#);
    alate.start([send, Turn::text("Sent.")]).await;
    let client = Client::connect_durable(&alate.socket(), CHAT, true).await;
    let mut again = Attached::greeted(client.expect("attach")).await;
    assert_eq!(again.session, chat.session);
    // A file always asks, and it asks the client that would get it.
    let question = again
        .until(|envelope| matches!(envelope.frame, Frame::Confirm { .. }))
        .await;
    let Frame::Confirm { id, .. } = question.frame else {
        unreachable!("matched above")
    };
    again
        .send(Request::Answer {
            id,
            decision: Answer::Allow,
        })
        .await;
    let asked = again
        .until(|envelope| matches!(envelope.frame, Frame::Attachment { .. }))
        .await;
    let Frame::Attachment { id, name, .. } = asked.frame else {
        unreachable!("matched above")
    };
    assert_eq!(name, "report.txt");
    again
        .send(Request::AttachmentResult { id, error: None })
        .await;
    again.hears("Sent.").await;
}

/// A chat that has had one exchange, killed while it was idle. Gives back its
/// session.
async fn idle_chat(alate: &mut Alate) -> String {
    alate.start([Turn::text("Hello.")]).await;
    let mut chat = Attached::chat(alate, CHAT).await;
    chat.say("telegram:1", "hi").await;
    chat.hears("Hello.").await;
    alate.done("telegram:1").await;
    alate.kill().await;
    chat.session
}

/// Put an event in the store of an alate that is not running.
fn leave(alate: &Alate, session: &str, key: &str, text: &str) {
    let accepted = alate.store().accept(&NewEvent {
        key: EventKey::parse(key).expect("a key"),
        source: Source::client(Some(CHAT.to_owned())),
        target: Target::Session(SessionId::new(session)),
        body: Body::Text(text.to_owned()),
        not_before: Utc::now(),
    });
    assert_eq!(accepted.expect("accept"), Accepted::Stored);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_after_the_insert_the_prompt_still_runs() {
    let mut alate = Alate::new("inbox-insert");
    let session = idle_chat(&mut alate).await;
    leave(&alate, &session, "telegram:2", "are you there");

    let script = alate.start([Turn::text("Yes.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    assert_eq!(chat.session, session);
    chat.hears("Yes.").await;
    let run = alate.done("telegram:2").await;
    assert_eq!(run.attempt, 1, "it never began before");
    let request = &script.requests()[0];
    assert!(request.contains("Hello."), "with what was said before");
    assert_eq!(count(request, "are you there"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_after_the_claim_the_prompt_is_said_once() {
    let mut alate = Alate::new("inbox-claim");
    let session = idle_chat(&mut alate).await;
    leave(&alate, &session, "telegram:2", "are you there");
    let head = aphid_code::session::resolve(&alate.temp.path("sessions"), &session)
        .and_then(|found| aphid_code::session::read(&found.path).ok())
        .and_then(|contents| contents.head);
    let id = SessionId::new(&session);
    alate
        .store()
        .claim(
            &id,
            &Target::Session(id.clone()),
            head.as_deref(),
            Utc::now(),
            Duration::ZERO,
        )
        .expect("claim")
        .expect("a run");

    let script = alate.start([Turn::text("Yes.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    assert_eq!(chat.session, session);
    chat.hears("Yes.").await;
    assert_eq!(alate.done("telegram:2").await.attempt, 2);
    assert_eq!(count(&script.requests()[0], "are you there"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_after_the_answer_the_run_is_only_finished() {
    let mut alate = Alate::new("inbox-answer");
    let session = idle_chat(&mut alate).await;
    // As a crash between the last message and the end of the run leaves it.
    alate.sql(
        "UPDATE runs SET state = 'running', ended_at = NULL;
         UPDATE events SET state = 'claimed', ended_at = NULL;",
    );

    let script = alate.start([Turn::text("Said twice.")]).await;
    let run = alate.done("telegram:1").await;
    assert_eq!((run.attempt, run.state), (1, RunState::Finished));
    assert_eq!(script.request_count(), 0, "it had its answer");

    // Nothing is left in it, so the chat starts afresh.
    let chat = Attached::chat(&alate, CHAT).await;
    assert_ne!(chat.session, session);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_with_nothing_left_to_do_starts_afresh() {
    let mut alate = Alate::new("inbox-fresh");
    let session = idle_chat(&mut alate).await;
    let resident = |alate: &Alate| {
        let connection = rusqlite::Connection::open(alate.home().database()).expect("open");
        connection
            .query_row(
                "SELECT id FROM sessions WHERE label = 'resident' AND open = 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .expect("one resident")
    };
    let before = resident(&alate);
    alate.start([]).await;
    assert_ne!(Attached::chat(&alate, CHAT).await.session, session);
    assert_ne!(resident(&alate), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_resident_session_goes_on_when_it_had_work_left() {
    let mut alate = Alate::new("inbox-resident");
    alate.config.heartbeat = Heartbeat {
        every: "1s".to_owned(),
        prompt: Some("Look around.".to_owned()),
    };
    alate.start([stuck()]).await;
    eventually("the tool runs", || alate.reached()).await;
    alate.kill().await;
    let events = alate.store().events().expect("events");
    assert_eq!(events.len(), 1, "one wake, however long it ran: {events:?}");
    assert_eq!(events[0].source, Source::Heartbeat);
    let EventState::Claimed { run } = events[0].state else {
        panic!("claimed: {events:?}");
    };
    let session = alate.store().run(run).expect("run").expect("run").session;

    alate.config.heartbeat.every = "off".to_owned();
    let script = alate.start([Turn::text("Nothing is due.")]).await;
    let run = alate.done(events[0].key.as_str()).await;
    assert_eq!((run.session, run.attempt), (session, 2));
    assert!(script.requests()[0].contains("Interrupted: alate stopped"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_that_stopped_alate_three_times_is_given_up_on() {
    let mut alate = Alate::new("inbox-worn");
    for attempt in 1..=ATTEMPTS {
        let _ = std::fs::remove_file(alate.home().root().join("reached"));
        alate.start([stuck()]).await;
        if attempt == 1 {
            let mut chat = Attached::chat(&alate, CHAT).await;
            chat.say("telegram:1", "build it").await;
        }
        eventually("the tool runs", || alate.reached()).await;
        alate.kill().await;
    }

    let script = alate.start([Turn::text("Never said.")]).await;
    eventually("the event is dead", || {
        matches!(alate.event("telegram:1").state, EventState::Dead { .. })
    })
    .await;
    let log = std::fs::read_to_string(alate.home().log_file()).expect("the log");
    assert!(log.contains("gave up on the run in telegram: 42"), "{log}");
    assert_eq!(script.request_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_terminal_that_was_there_at_the_crash_leaves_nothing() {
    let mut alate = Alate::new("inbox-terminal");
    alate.start([stuck()]).await;
    let mut terminal = Attached::terminal(&alate).await;
    terminal.say("typed:1", "build it").await;
    eventually("the tool runs", || alate.reached()).await;
    terminal.say("typed:2", "and then test it").await;
    alate.kill().await;

    let script = alate.start([Turn::text("Never said.")]).await;
    eventually("what waited is cancelled", || {
        alate.event("typed:2").state == EventState::Cancelled
    })
    .await;
    let run = alate.done("typed:1").await;
    assert_eq!(run.state, RunState::Cancelled);
    assert_eq!(script.request_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recording_nobody_read_is_asked_for_again() {
    let mut alate = Alate::new("inbox-recording");
    alate.start([]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    for (key, file) in [("telegram:1", "one.oga"), ("telegram:2", "two.oga")] {
        chat.send(Request::Recording {
            key: key.to_owned(),
            file: file.to_owned(),
        })
        .await;
        chat.accepted(key).await;
        chat.until(
            |envelope| matches!(&envelope.frame, Frame::Recording { file: asked, .. } if asked == file),
        )
        .await;
    }
    alate.kill().await;

    let script = alate.start([Turn::text("Good afternoon.")]).await;
    let mut again = Attached::chat(&alate, CHAT).await;
    assert_eq!(again.session, chat.session);
    for wanted in ["one.oga", "two.oga"] {
        again
            .until(
                |envelope| matches!(&envelope.frame, Frame::Recording { file, .. } if file == wanted),
            )
            .await;
    }
    again
        .send(Request::RecordingResult {
            key: "telegram:2".to_owned(),
            heard: Heard::Error("no words in it".to_owned()),
        })
        .await;
    again
        .send(Request::RecordingResult {
            key: "telegram:1".to_owned(),
            heard: Heard::Text("boa tarde".to_owned()),
        })
        .await;
    again.hears("Good afternoon.").await;
    alate.done("telegram:1").await;
    assert!(script.requests()[0].contains("boa tarde"));
    assert_eq!(
        alate.event("telegram:2").state,
        EventState::Dead {
            reason: "no words in it".to_owned()
        }
    );
}

// --- while it runs --------------------------------------------------------

/// A turn that holds a run until the test lets it go.
fn gated(file: &str) -> Turn {
    Turn::call(
        format!("wait-{file}"),
        "bash",
        format!(
            r#"{{"command":"echo reached >> reached; until [ -e {file} ]; do sleep 0.02; done"}}"#
        ),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_said_during_a_run_is_one_prompt_after_it() {
    let mut alate = Alate::new("inbox-merge");
    let script = alate
        .start([gated("go"), Turn::text("One."), Turn::text("Two.")])
        .await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "first").await;
    eventually("the tool runs", || alate.reached()).await;
    chat.say("telegram:2", "bravo").await;
    chat.say("telegram:3", "charlie").await;
    std::fs::write(alate.home().root().join("go"), "").expect("write");
    chat.hears("Two.").await;

    let run = alate.done("telegram:2").await;
    assert_eq!(alate.done("telegram:3").await.id, run.id);
    let requests = script.requests();
    assert_eq!(requests.len(), 3);
    assert!(!requests[1].contains("bravo"), "{}", requests[1]);
    assert!(
        requests[2].contains(r"bravo\n\ncharlie"),
        "one prompt: {}",
        requests[2]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_stops_the_run_and_not_what_waits() {
    let mut alate = Alate::new("inbox-cancel");
    alate.start([gated("go"), Turn::text("Next.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "first").await;
    eventually("the tool runs", || alate.reached()).await;
    chat.say("telegram:2", "second").await;
    chat.send(Request::Cancel).await;
    eventually("the run is cancelled", || {
        matches!(alate.event("telegram:1").state, EventState::Done { .. })
    })
    .await;
    chat.hears("Next.").await;
    assert_eq!(alate.done("telegram:1").await.state, RunState::Cancelled);
    assert_eq!(alate.done("telegram:2").await.state, RunState::Finished);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_sessions_run_at_the_same_time() {
    let mut alate = Alate::new("inbox-parallel");
    let (stream_fn, _) = responding(|body| {
        if body.contains("be slow") {
            stuck()
        } else {
            Turn::text("Quick.")
        }
    });
    alate.start_on(stream_fn).await;
    let mut slow = Attached::chat(&alate, "telegram: 1").await;
    slow.say("telegram:1", "be slow").await;
    eventually("the tool runs", || alate.reached()).await;
    let mut quick = Attached::chat(&alate, "telegram: 2").await;
    quick.say("telegram:2", "be quick").await;
    quick.hears("Quick.").await;
    assert!(matches!(
        alate.event("telegram:1").state,
        EventState::Claimed { .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_key_twice_is_accepted_twice_and_said_once() {
    let mut alate = Alate::new("inbox-twice");
    let script = alate
        .start([Turn::text("Hello."), Turn::text("Bye.")])
        .await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "hi").await;
    chat.say("telegram:1", "hi").await;
    alate.done("telegram:1").await;
    chat.say("telegram:1", "hi").await;
    chat.say("telegram:2", "goodbye").await;
    chat.hears("Bye.").await;
    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(count(&requests[1], r#""hi""#), 1, "{}", requests[1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backlog_is_one_run() {
    let mut alate = Alate::new("inbox-backlog");
    let script = alate.start([Turn::text("Read both.")]).await;
    let mut group = Attached::chat(&alate, "colony: #general").await;
    for (key, text) in [("colony:a", "red"), ("colony:b", "still red")] {
        group
            .send(Request::Prompt {
                text: text.to_owned(),
                key: Some(key.to_owned()),
                gather: true,
            })
            .await;
        group.accepted(key).await;
    }
    group.hears("Read both.").await;
    let run = alate.done("colony:a").await;
    assert_eq!(alate.done("colony:b").await.id, run.id);
    assert!(script.requests()[0].contains(r"red\n\nstill red"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_terminal_that_detaches_takes_its_work_with_it() {
    let mut alate = Alate::new("inbox-detach");
    let script = alate.start([stuck(), Turn::text("Never said.")]).await;
    let mut terminal = Attached::terminal(&alate).await;
    terminal.say("typed:1", "build it").await;
    eventually("the tool runs", || alate.reached()).await;
    terminal.say("typed:2", "and then test it").await;
    drop(terminal);
    eventually("what waited is cancelled", || {
        alate.event("typed:2").state == EventState::Cancelled
    })
    .await;
    assert_eq!(alate.done("typed:1").await.state, RunState::Cancelled);
    assert_eq!(script.request_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_that_detaches_leaves_its_work_going_and_finds_it_again() {
    let mut alate = Alate::new("inbox-return");
    alate.start([gated("go"), Turn::text("Built.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "build it").await;
    eventually("the tool runs", || alate.reached()).await;
    let session = chat.session.clone();
    drop(chat);
    // Until the daemon has seen it go, a second one is somebody else.
    let mut again = Attached::chat(&alate, CHAT).await;
    for _ in 0..200 {
        if again.session == session {
            break;
        }
        drop(again);
        tokio::time::sleep(Duration::from_millis(10)).await;
        again = Attached::chat(&alate, CHAT).await;
    }
    assert_eq!(again.session, session);
    std::fs::write(alate.home().root().join("go"), "").expect("write");
    again.hears("Built.").await;
    assert_eq!(alate.done("telegram:1").await.state, RunState::Finished);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_conversation_lets_the_old_one_finish() {
    let mut alate = Alate::new("inbox-new");
    alate.start([gated("go"), Turn::text("Built.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "build it").await;
    eventually("the tool runs", || alate.reached()).await;
    let old = chat.session.clone();
    chat.send(Request::New).await;
    let moved = chat
        .until(|envelope| matches!(envelope.frame, Frame::HistoryEnd { .. }))
        .await;
    assert_ne!(moved.session.as_deref(), Some(old.as_str()));

    std::fs::write(alate.home().root().join("go"), "").expect("write");
    chat.until(|envelope| matches!(&envelope.frame, Frame::SessionClosed { id } if *id == old))
        .await;
    assert_eq!(alate.done("telegram:1").await.state, RunState::Finished);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_that_comes_due_during_its_run_waits_and_runs_once_more() {
    let mut alate = Alate::new("inbox-overlap");
    alate.write_job("sweep");
    let script = alate
        .start([gated("go"), Turn::text("Swept."), Turn::text("Again.")])
        .await;
    eventually("the tool runs", || alate.reached()).await;

    // Due again, as the crontab stores it, two times over.
    let store = alate.store();
    let again = |key: &str| {
        store
            .accept(&NewEvent {
                key: EventKey::parse(key).expect("a key"),
                source: Source::Cron {
                    name: JobName::new("sweep"),
                    origin: None,
                },
                target: Target::Job(JobName::new("sweep")),
                body: Body::Text("Sweep the yard.".to_owned()),
                not_before: Utc::now(),
            })
            .expect("accept")
    };
    assert_eq!(again("cron:second"), Accepted::Stored);
    assert_eq!(again("cron:third"), Accepted::Skipped);
    // The loop starts what it can after each thing it hears, and it has heard
    // two by the time this is answered.
    let mut terminal = Attached::terminal(&alate).await;
    terminal.send(Request::Sessions).await;
    terminal
        .until(|envelope| matches!(envelope.frame, Frame::Sessions { .. }))
        .await;
    assert_eq!(alate.event("cron:second").state, EventState::Pending);

    std::fs::write(alate.home().root().join("go"), "").expect("write");
    let second = alate.done("cron:second").await;
    let first = alate.store().events().expect("events")[0].key.clone();
    let first = alate.done(first.as_str()).await;
    assert_ne!(
        first.session, second.session,
        "each in a session of its own"
    );
    assert_eq!(script.request_count(), 3);
}

// --- failures -------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_is_tried_again_when_the_provider_fails() {
    let mut alate = Alate::new("inbox-retry");
    alate.write_job("sweep");
    let script = alate
        .start([Turn::failed("overloaded"), Turn::text("Swept.")])
        .await;
    eventually("the job is stored", || {
        !alate.store().events().expect("events").is_empty()
    })
    .await;
    let key = alate.store().events().expect("events")[0].key.clone();
    let run = alate.done(key.as_str()).await;
    assert_eq!((run.attempt, run.state), (2, RunState::Finished));
    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1], "without what failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_is_given_up_on_after_three_failures() {
    let mut alate = Alate::new("inbox-give-up");
    alate.write_job("sweep");
    let script = alate
        .start((0..5).map(|_| Turn::failed("overloaded")))
        .await;
    eventually("the event is dead", || {
        alate
            .store()
            .events()
            .expect("events")
            .first()
            .is_some_and(|event| matches!(event.state, EventState::Dead { .. }))
    })
    .await;
    assert_eq!(script.request_count(), ATTEMPTS as usize);
    let log = std::fs::read_to_string(alate.home().log_file()).expect("the log");
    assert!(log.contains("gave up on the run in cron: sweep"), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_sees_the_failure_and_nothing_is_tried_again() {
    let mut alate = Alate::new("inbox-attended");
    let script = alate
        .start([Turn::failed("overloaded"), Turn::text("Hello.")])
        .await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "hi").await;
    chat.until(
        |envelope| matches!(&envelope.frame, Frame::RunEnded { error: Some(why), .. } if why.contains("overloaded")),
    )
    .await;
    assert!(matches!(
        alate.done("telegram:1").await.state,
        RunState::Failed { .. }
    ));
    // The next request is for the next thing said.
    chat.say("telegram:2", "again").await;
    chat.hears("Hello.").await;
    assert_eq!(script.request_count(), 2);
    assert!(script.requests()[1].contains("again"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_that_panics_is_not_tried_again_and_the_chat_goes_on() {
    let mut alate = Alate::new("inbox-panic");
    let (stream_fn, seen): (StreamFn, Arc<Responder>) = responding(|body| {
        assert!(!body.contains("zebra crossing"), "the test asked for this");
        Turn::text("Still here.")
    });
    alate.start_on(stream_fn).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    let broken = chat.session.clone();
    chat.say("telegram:1", "zebra crossing").await;
    let moved = chat
        .until(|envelope| matches!(envelope.frame, Frame::HistoryEnd { .. }))
        .await;
    assert_ne!(moved.session.as_deref(), Some(broken.as_str()));
    assert!(matches!(
        alate.event("telegram:1").state,
        EventState::Dead { .. }
    ));
    chat.send(Request::Sessions).await;
    let listed = chat
        .until(|envelope| matches!(envelope.frame, Frame::Sessions { .. }))
        .await;
    let Frame::Sessions { live, .. } = listed.frame else {
        unreachable!("matched above")
    };
    assert!(live.iter().all(|info| info.id != broken), "{live:?}");
    chat.say("telegram:2", "are you there").await;
    chat.hears("Still here.").await;
    assert!(
        !seen
            .requests()
            .iter()
            .any(|body| body.contains("zebra crossing") && body.contains("are you there"))
    );
}

// --- what somebody must get -----------------------------------------------

/// A run that answers "Built." while its chat is away.
async fn answered_alone(alate: &mut Alate) {
    alate.start([gated("go"), Turn::text("Built.")]).await;
    let mut chat = Attached::chat(alate, CHAT).await;
    chat.say("telegram:1", "build it").await;
    eventually("the tool runs", || alate.reached()).await;
    drop(chat);
    std::fs::write(alate.home().root().join("go"), "").expect("write");
    alate.done("telegram:1").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_to_a_chat_that_is_away_waits_for_it() {
    let mut alate = Alate::new("outbox-away");
    answered_alone(&mut alate).await;
    assert!(matches!(
        alate.message("Built."),
        Some(MessageState::Pending { attempts: 0, .. })
    ));

    let mut again = Attached::chat(&alate, CHAT).await;
    again.takes("Built.").await;
    alate.sent("Built.").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_before_the_send_the_answer_is_delivered_by_the_next() {
    let mut alate = Alate::new("outbox-insert");
    answered_alone(&mut alate).await;
    alate.kill().await;

    let script = alate.start([]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.takes("Built.").await;
    alate.sent("Built.").await;
    assert_eq!(script.request_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_between_the_send_and_the_record_it_is_delivered_once_more() {
    let mut alate = Alate::new("outbox-record");
    alate.start([Turn::text("Hello.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "hi").await;
    let first = chat.handed().await;
    alate.done("telegram:1").await;
    alate.kill().await;

    alate.start([]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    let second = chat.handed().await;
    assert_eq!(second, first, "the same message, by its key too");
    chat.send(Request::delivered(second.0)).await;
    alate.sent("Hello.").await;
    alate.kill().await;

    // And not a third time: the next thing it is handed is the next answer.
    alate.start([Turn::text("Bye.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:2", "goodbye").await;
    chat.takes("Bye.").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_between_the_answer_and_the_end_it_is_still_delivered() {
    let mut alate = Alate::new("outbox-end");
    idle_chat(&mut alate).await;
    // The answer is in the transcript, and nothing else knows about it.
    alate.sql(
        "UPDATE runs SET state = 'running', ended_at = NULL;
         UPDATE events SET state = 'claimed', ended_at = NULL;
         DELETE FROM messages;",
    );

    let script = alate.start([Turn::text("Said twice.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.takes("Hello.").await;
    alate.sent("Hello.").await;
    assert_eq!(alate.done("telegram:1").await.state, RunState::Finished);
    assert_eq!(script.request_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_turn_is_a_message_and_comes_before_its_tools_are_done() {
    let mut alate = Alate::new("outbox-turns");
    alate
        .start([
            gated("go").with_text("I will build it."),
            gated("on"),
            Turn::text("Built."),
        ])
        .await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "build it").await;
    chat.takes("I will build it.").await;
    assert!(!alate.home().root().join("go").exists());
    for file in ["go", "on"] {
        std::fs::write(alate.home().root().join(file), "").expect("write");
    }
    chat.takes("Built.").await;
    alate.sent("Built.").await;
    let messages = alate.store().messages().expect("messages");
    assert_eq!(messages.len(), 2, "none for the silent turn: {messages:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_that_failed_is_tried_again_before_the_next() {
    let mut alate = Alate::new("outbox-order");
    alate.timing.resend = Duration::from_millis(100);
    alate
        .start([gated("go").with_text("First."), Turn::text("Second.")])
        .await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "build it").await;
    std::fs::write(alate.home().root().join("go"), "").expect("write");
    let (key, _) = chat.handed().await;
    alate.done("telegram:1").await;
    assert!(alate.message("Second.").is_some());
    let asked = std::time::Instant::now();
    chat.send(Request::Delivered {
        key,
        error: Some("no network".to_owned()),
        permanent: false,
        retry_after: Some(1),
    })
    .await;
    chat.takes("First.").await;
    assert!(
        asked.elapsed() >= Duration::from_secs(1),
        "no sooner than the service allows"
    );
    chat.takes("Second.").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_that_does_not_answer_is_asked_again_and_holds_up_nobody() {
    let mut alate = Alate::new("outbox-dead");
    alate.timing.answer = Duration::from_millis(300);
    alate.timing.resend = Duration::from_millis(50);
    let (stream_fn, _) = responding(|body| {
        Turn::text(if body.contains("zebra") {
            "One."
        } else {
            "Two."
        })
    });
    alate.start_on(stream_fn).await;
    let mut dead = Attached::chat(&alate, "telegram: 1").await;
    dead.say("telegram:1", "zebra").await;
    let first = dead.handed().await;

    let mut live = Attached::chat(&alate, "telegram: 2").await;
    live.say("telegram:2", "two").await;
    live.takes("Two.").await;
    alate.sent("Two.").await;

    assert_eq!(dead.handed().await, first);
    // An answer that comes late counts all the same.
    dead.send(Request::delivered(first.0)).await;
    alate.sent("One.").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_that_is_refused_is_given_up_on_and_the_next_one_goes() {
    let mut alate = Alate::new("outbox-refused");
    alate.start([Turn::text("One."), Turn::text("Two.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    let mut terminal = Attached::terminal(&alate).await;
    chat.say("telegram:1", "one").await;
    let (key, _) = chat.handed().await;
    chat.send(Request::Delivered {
        key,
        error: Some("the bot was blocked by the user".to_owned()),
        permanent: true,
        retry_after: None,
    })
    .await;
    terminal
        .until(|envelope| {
            matches!(&envelope.frame, Frame::Notice { text }
                if text.contains("telegram: 42") && text.contains("blocked by the user"))
        })
        .await;
    assert!(matches!(
        alate.message("One."),
        Some(MessageState::Failed { .. })
    ));
    chat.say("telegram:2", "two").await;
    chat.takes("Two.").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_nobody_could_be_brought_is_given_up_on() {
    let mut alate = Alate::new("outbox-expired");
    alate.timing.patience = Duration::from_millis(500);
    answered_alone(&mut alate).await;
    eventually("it is given up on", || {
        matches!(alate.message("Built."), Some(MessageState::Failed { .. }))
    })
    .await;
    eventually("somebody is told", || {
        alate
            .log()
            .contains("gave up on a message for telegram: 42")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_is_told_why_its_run_failed() {
    let mut alate = Alate::new("outbox-error");
    alate.start([Turn::failed("overloaded")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "hi").await;
    chat.takes("error: overloaded").await;
    alate.sent("error: overloaded").await;
    assert_eq!(alate.store().messages().expect("messages").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_conversation_before_this_one_still_answers_in_the_chat() {
    let mut alate = Alate::new("outbox-new");
    alate.start([gated("go"), Turn::text("Built.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "build it").await;
    eventually("the tool runs", || alate.reached()).await;
    chat.send(Request::New).await;
    chat.until(|envelope| matches!(envelope.frame, Frame::HistoryEnd { .. }))
        .await;
    std::fs::write(alate.home().root().join("go"), "").expect("write");
    chat.takes("Built.").await;
}

fn send(text: &str) -> Turn {
    Turn::call(
        "c1",
        "send_message",
        serde_json::json!({ "text": text }).to_string(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_job_says_to_a_chat_that_is_away_is_kept() {
    let mut alate = Alate::new("outbox-job");
    alate.write_job_from(CHAT);
    // Two calls with one id, as some providers number them.
    let script = alate
        .start([
            send("The yard is clean."),
            send("And dry."),
            Turn::text("Told."),
        ])
        .await;
    eventually("the job ran", || script.request_count() == 3).await;
    let told = script.requests()[1].clone();
    assert!(told.contains("The message is kept"), "{told}");
    alate.kill().await;

    alate.start([]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    let first = chat
        .until(|envelope| matches!(envelope.frame, Frame::Deliver { .. }))
        .await;
    let Frame::Deliver {
        key, from, text, ..
    } = first.frame
    else {
        unreachable!("matched above")
    };
    assert_eq!(from.as_deref(), Some("cron: sweep"));
    assert_eq!(text, "The yard is clean.");
    chat.send(Request::delivered(key)).await;
    chat.takes("And dry.").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_hears_what_became_of_its_message() {
    let mut alate = Alate::new("outbox-told");
    alate.write_job_from(CHAT);
    let script = alate
        .start([send("Clean."), send("Dry."), Turn::text("Told.")])
        .await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.takes("Clean.").await;
    let (key, _) = chat.handed().await;
    chat.send(Request::Delivered {
        key,
        error: Some("chat not found".to_owned()),
        permanent: true,
        retry_after: None,
    })
    .await;
    eventually("the job ran", || script.request_count() == 3).await;
    let requests = script.requests();
    assert!(
        requests[1].contains("said in telegram: 42"),
        "{}",
        requests[1]
    );
    assert!(requests[2].contains("chat not found"), "{}", requests[2]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_named_terminal_gets_what_was_said_while_it_was_away() {
    let mut alate = Alate::new("outbox-desk");
    alate.write_job_from("desk");
    let script = alate.start([send("Clean."), Turn::text("Told.")]).await;
    eventually("the job ran", || script.request_count() == 2).await;

    // It knows nothing of deliveries, and does not have to.
    let client = Client::connect_as(&alate.socket(), Some("desk")).await;
    let mut desk = Attached::greeted(client.expect("attach")).await;
    let said = desk
        .until(|envelope| matches!(envelope.frame, Frame::Message { .. }))
        .await;
    assert_eq!(said.session, Some(desk.session));
    assert_eq!(
        said.frame,
        Frame::Message {
            from: "cron: sweep".to_owned(),
            text: "Clean.".to_owned()
        }
    );
    alate.sent("Clean.").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_terminal_without_a_name_that_is_gone_is_an_error() {
    let mut alate = Alate::new("outbox-unnamed");
    alate.write_job_from("attached");
    let script = alate.start([send("Clean."), Turn::text("Told.")]).await;
    eventually("the job ran", || script.request_count() == 2).await;
    let told = script.requests()[1].clone();
    assert!(told.contains("attached is not open"), "{told}");
    assert!(alate.store().messages().expect("messages").is_empty());
}

// --- what an agent comes back to ------------------------------------------

/// The call that makes a follow-up called `check`.
fn later(at: &str) -> Turn {
    Turn::call(
        "f1",
        "cron",
        serde_json::json!({ "name": "check", "at": at, "prompt": "Check the deploy." }).to_string(),
    )
}

/// A chat with a follow-up that is due in an hour. The model then says `turns`.
async fn chat_with_a_follow_up(
    alate: &mut Alate,
    turns: impl IntoIterator<Item = Turn>,
) -> (Attached, Arc<Script>) {
    let script = alate
        .start(
            [later("+1h"), Turn::text("I will.")]
                .into_iter()
                .chain(turns),
        )
        .await;
    let mut chat = Attached::chat(alate, CHAT).await;
    chat.say("telegram:1", "look at the deploy in an hour")
        .await;
    chat.takes("I will.").await;
    alate.done("telegram:1").await;
    assert_eq!(alate.follow_up().state, EventState::Pending);
    (chat, script)
}

/// Wait until the one follow-up ran, and give back its run.
async fn followed_up(alate: &Alate) -> aphid_alate::store::Run {
    alate.done(alate.follow_up().key.as_str()).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follow_up_runs_once_in_its_own_session_at_its_time() {
    let mut alate = Alate::new("follow-up");
    let script = alate
        .start([
            later("+1s"),
            Turn::text("I will."),
            Turn::text("It is up."),
            Turn::text("Never said."),
        ])
        .await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    let asked = std::time::Instant::now();
    chat.say("telegram:1", "look at the deploy").await;
    chat.takes("I will.").await;
    let text = chat.follow_up().await;
    assert!(asked.elapsed() >= Duration::from_secs(1), "not before");
    assert!(text.contains(r#"name="check""#), "{text}");
    assert!(text.contains("Nobody has just written it."), "{text}");
    assert!(text.contains("Check the deploy."), "{text}");
    chat.takes("It is up.").await;

    let run = followed_up(&alate).await;
    assert_eq!(run.session.as_str(), chat.session);
    let requests = script.requests();
    assert!(
        requests[1].contains("check runs once, in this session, at 20"),
        "{}",
        requests[1]
    );
    assert!(requests[2].contains("look at the deploy"), "it remembers");
    // Two looks at the clock later, it is still one run.
    let mut terminal = Attached::terminal(&alate).await;
    terminal.open().await;
    assert_eq!(script.request_count(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chat_finds_the_session_of_its_follow_up_after_a_restart() {
    let mut alate = Alate::new("follow-up-restart");
    let (chat, _) = chat_with_a_follow_up(&mut alate, []).await;
    alate.kill().await;

    // Not due yet, and unfinished all the same.
    let script = alate.start([Turn::text("It is up.")]).await;
    let mut again = Attached::chat(&alate, CHAT).await;
    assert_eq!(again.session, chat.session);
    assert_eq!(script.request_count(), 0);
    alate.bring_forward();
    again.follow_up().await;
    again.takes("It is up.").await;
    assert_eq!(followed_up(&alate).await.session.as_str(), chat.session);
    let request = &script.requests()[0];
    assert!(request.contains("look at the deploy in an hour"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follow_up_that_came_due_while_nobody_was_there_runs_at_the_start() {
    let mut alate = Alate::new("follow-up-late");
    let (chat, _) = chat_with_a_follow_up(&mut alate, []).await;
    alate.kill().await;
    alate.bring_forward();

    alate
        .start([Turn::text("It is up."), Turn::text("Never said.")])
        .await;
    let run = followed_up(&alate).await;
    assert_eq!(
        (run.session.as_str(), run.attempt),
        (&chat.session[..], 1),
        "without its chat"
    );
    let mut again = Attached::chat(&alate, CHAT).await;
    again.takes("It is up.").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follow_up_of_a_terminal_that_went_runs_as_a_job() {
    let mut alate = Alate::new("follow-up-detach");
    let script = alate
        .start([
            later("+1h"),
            Turn::text("I will."),
            send("It is up."),
            Turn::text("Told."),
        ])
        .await;
    let client = Client::connect_as(&alate.socket(), Some("desk")).await;
    let mut desk = Attached::greeted(client.expect("attach")).await;
    desk.say("typed:1", "look at the zebra").await;
    desk.hears("I will.").await;
    alate.done("typed:1").await;
    let gone = desk.session.clone();
    drop(desk);
    eventually("it is a job", || {
        alate.follow_up().target == Target::FollowUp(JobName::new("check"))
    })
    .await;
    assert_eq!(alate.follow_up().state, EventState::Pending);

    alate.bring_forward();
    let run = followed_up(&alate).await;
    assert_ne!(run.session.as_str(), gone);
    let request = script.requests()[2].clone();
    assert!(request.contains("this one starts empty"), "{request}");
    assert!(!request.contains("zebra"), "{request}");
    // It answers where it was made, as a job does.
    let client = Client::connect_as(&alate.socket(), Some("desk")).await;
    let mut desk = Attached::greeted(client.expect("attach")).await;
    desk.until(
        |envelope| matches!(&envelope.frame, Frame::Message { text, .. } if text == "It is up."),
    )
    .await;
    assert!(
        desk.open()
            .await
            .iter()
            .all(|info| info.id != run.session.as_str()),
        "over with its run"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follow_up_of_a_terminal_that_was_there_at_the_crash_runs_as_a_job() {
    let mut alate = Alate::new("follow-up-crash");
    alate.start([later("+1h"), Turn::text("I will.")]).await;
    let mut terminal = Attached::terminal(&alate).await;
    terminal.say("typed:1", "look at the deploy").await;
    alate.done("typed:1").await;
    alate.kill().await;

    let script = alate.start([Turn::text("It is up.")]).await;
    assert_eq!(
        alate.follow_up().target,
        Target::FollowUp(JobName::new("check"))
    );
    assert_eq!(script.request_count(), 0);
    alate.bring_forward();
    let run = followed_up(&alate).await;
    assert_ne!(run.session.as_str(), terminal.session);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conversation_that_was_left_stays_open_for_its_follow_up() {
    let mut alate = Alate::new("follow-up-new");
    let (mut chat, _) = chat_with_a_follow_up(&mut alate, []).await;
    let old = chat.moves_on().await;
    assert!(chat.open().await.iter().any(|info| info.id == old));
    alate.kill().await;

    // Also after a restart, and the chat does not go back to it.
    alate.start([Turn::text("It is up.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    assert_ne!(chat.session, old);
    assert!(chat.open().await.iter().any(|info| info.id == old));
    alate.bring_forward();
    chat.takes("It is up.").await;
    assert_eq!(followed_up(&alate).await.session.as_str(), old);
    eventually("it is closed", || {
        alate
            .log()
            .contains(&format!(r#""kind":"session_closed","id":"{old}""#))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follow_up_that_is_removed_does_not_run_and_lets_its_session_close() {
    let mut alate = Alate::new("follow-up-off");
    let off = Turn::call("f2", "cron", r#"{"name":"check","schedule":"off"}"#);
    let (mut chat, script) = chat_with_a_follow_up(&mut alate, [off, Turn::text("Gone.")]).await;
    let old = chat.moves_on().await;
    // From another conversation, which leaves nobody to close the first one.
    chat.say("telegram:2", "forget the deploy").await;
    chat.closes(&old).await;
    alate.done("telegram:2").await;
    assert_eq!(alate.follow_up().state, EventState::Cancelled);
    assert!(script.requests()[3].contains("check will not run again"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_leaves_a_follow_up_waiting() {
    let mut alate = Alate::new("follow-up-cancel");
    let turns = [stuck(), Turn::text("It is up.")];
    let (mut chat, _) = chat_with_a_follow_up(&mut alate, turns).await;
    chat.say("telegram:2", "build it").await;
    eventually("the tool runs", || alate.reached()).await;
    chat.send(Request::Cancel).await;
    assert_eq!(alate.done("telegram:2").await.state, RunState::Cancelled);
    assert_eq!(alate.follow_up().state, EventState::Pending);
    alate.bring_forward();
    chat.takes("It is up.").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follow_up_is_tried_again_when_the_provider_fails() {
    let mut alate = Alate::new("follow-up-retry");
    let turns = [Turn::failed("overloaded"), Turn::text("It is up.")];
    let (mut chat, _) = chat_with_a_follow_up(&mut alate, turns).await;
    alate.bring_forward();
    chat.takes("It is up.").await;
    let run = followed_up(&alate).await;
    assert_eq!((run.attempt, run.state), (2, RunState::Finished));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follow_up_goes_on_in_the_next_session_when_its_own_panics() {
    let mut alate = Alate::new("follow-up-panic");
    let (stream_fn, _) = responding(|body| {
        assert!(!body.contains("zebra crossing"), "the test asked for this");
        if body.contains("<follow_up name") {
            Turn::text("It is up.")
        } else if body.contains("check runs once") {
            Turn::text("I will.")
        } else {
            later("+1h")
        }
    });
    alate.start_on(stream_fn).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "look at the deploy").await;
    chat.takes("I will.").await;
    alate.done("telegram:1").await;
    chat.say("telegram:2", "zebra crossing").await;
    let moved = chat
        .until(|envelope| matches!(envelope.frame, Frame::HistoryEnd { .. }))
        .await;
    let next = moved.session.expect("a session");
    assert_ne!(next, chat.session);
    chat.takes("error: the run panicked").await;
    alate.bring_forward();
    chat.takes("It is up.").await;
    assert_eq!(followed_up(&alate).await.session.as_str(), next);
}

/// Put a follow-up for the resident session, due in an hour, in the store of
/// an alate that is not running.
fn leave_a_follow_up(alate: &Alate) {
    let accepted = alate.store().accept(&NewEvent {
        key: EventKey::parse("follow-up:check").expect("a key"),
        source: Source::FollowUp {
            name: JobName::new("check"),
            origin: None,
        },
        target: Target::Resident,
        body: Body::Text("Check the deploy.".to_owned()),
        not_before: Utc::now() + chrono::Duration::hours(1),
    });
    assert_eq!(accepted.expect("accept"), Accepted::Stored);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_heartbeat_still_wakes_a_resident_with_a_follow_up() {
    let mut alate = Alate::new("follow-up-heartbeat");
    alate.start([]).await;
    alate.kill().await;
    leave_a_follow_up(&alate);
    alate.config.heartbeat = Heartbeat {
        every: "1s".to_owned(),
        prompt: Some("Look around.".to_owned()),
    };
    let (stream_fn, seen) = responding(|_| Turn::text("Nothing is due."));
    alate.start_on(stream_fn).await;
    eventually("it wakes twice", || seen.requests().len() >= 2).await;
    let request = seen.requests()[0].clone();
    assert!(request.contains("Look around."), "{request}");
    // It knows what it said it would come back to.
    assert!(request.contains("<follow_ups>"), "{request}");
    assert!(request.contains("check — once at 20"), "{request}");
    assert_eq!(alate.follow_up().state, EventState::Pending);
    alate.bring_forward();
    followed_up(&alate).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follow_up_of_a_job_keeps_its_session_and_not_the_job() {
    let mut alate = Alate::new("follow-up-job");
    alate.write_job("sweep");
    let (stream_fn, _) = responding(|body| {
        if body.contains("echo reached") {
            Turn::text("It is up.")
        } else if body.contains("<follow_up name") {
            gated("go")
        } else if body.contains("check runs once") {
            Turn::text("Swept.")
        } else if body.contains("Sweep it again.") {
            Turn::text("Swept again.")
        } else {
            later("+1h")
        }
    });
    alate.start_on(stream_fn).await;
    eventually("the job ran", || {
        alate.store().events().expect("events").len() == 2
    })
    .await;
    let first = alate.store().events().expect("events")[0].key.clone();
    let first = alate.done(first.as_str()).await;

    let again = |key: &str| {
        let accepted = alate.store().accept(&NewEvent {
            key: EventKey::parse(key).expect("a key"),
            source: Source::Cron {
                name: JobName::new("sweep"),
                origin: None,
            },
            target: Target::Job(JobName::new("sweep")),
            body: Body::Text("Sweep it again.".to_owned()),
            not_before: Utc::now(),
        });
        assert_eq!(accepted.expect("accept"), Accepted::Stored);
    };
    // The job goes on while the follow-up waits, and while it runs.
    again("cron:second");
    assert_ne!(alate.done("cron:second").await.session, first.session);
    alate.bring_forward();
    eventually("the tool runs", || alate.reached()).await;
    again("cron:third");
    alate.done("cron:third").await;
    assert!(matches!(
        alate.follow_up().state,
        EventState::Claimed { .. }
    ));

    std::fs::write(alate.home().root().join("go"), "").expect("write");
    assert_eq!(followed_up(&alate).await.session, first.session);
    let mut terminal = Attached::terminal(&alate).await;
    let open = terminal.open().await;
    assert!(
        open.iter().all(|info| info.id != first.session.as_str()),
        "{open:?}"
    );
}

/// A person can write a job by hand under a name that a follow-up has. The
/// follow-up here has lost its session, so both get one of their own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_written_by_hand_and_a_follow_up_of_its_name_both_run() {
    let mut alate = Alate::new("follow-up-name");
    let (stream_fn, seen) = responding(|body| {
        if body.contains("<follow_up name") {
            Turn::text("It is up.")
        } else if body.contains("Sweep the yard.") {
            Turn::text("Swept.")
        } else if body.contains("check runs once") {
            Turn::text("I will.")
        } else {
            later("+1h")
        }
    });
    let stream_fn_again = stream_fn.clone();
    alate.start_on(stream_fn).await;
    let mut terminal = Attached::terminal(&alate).await;
    terminal.say("typed", "look at the deploy").await;
    alate.done("typed").await;
    drop(terminal);
    let orphan = Target::FollowUp(JobName::new("check"));
    eventually("the follow-up lost its session", || {
        alate.follow_up().target == orphan
    })
    .await;
    alate.kill().await;

    alate.write_job("check");
    alate.start_on(stream_fn_again).await;
    let job = |alate: &Alate| {
        let events = alate.store().events().expect("events");
        events
            .into_iter()
            .find(|event| matches!(event.source, Source::Cron { .. }))
    };
    eventually("the job runs", || {
        job(&alate).is_some_and(|event| matches!(event.state, EventState::Done { .. }))
    })
    .await;
    assert_eq!(alate.follow_up().state, EventState::Pending);
    alate.bring_forward();
    followed_up(&alate).await;
    assert!(
        seen.requests()
            .iter()
            .any(|body| body.contains("Sweep the yard."))
    );

    // And the job is still in the file.
    let file = std::fs::read_to_string(alate.home().cron_file()).expect("read");
    assert!(file.contains("\"check\""), "{file}");
}

/// The name of a session is also an address, so it is whole everywhere but in
/// a list.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_name_is_cut_in_a_list_only() {
    let mut alate = Alate::new("inbox-long");
    alate.start([later("+1h"), Turn::text("I will.")]).await;
    let name = format!("colony: #{}", "x".repeat(60));
    let mut group = Attached::chat(&alate, &name).await;
    let open = group.open().await;
    let info = open.iter().find(|info| info.id == group.session);
    let kind = &info.expect("it is open").kind;
    assert_eq!(kind.chars().count(), 32);
    assert!(kind.ends_with('…'), "{kind}");

    group.say("colony:a", "look at the deploy").await;
    alate.done("colony:a").await;
    let Source::FollowUp { origin, .. } = alate.follow_up().source else {
        unreachable!("it is one")
    };
    assert_eq!(origin.expect("an origin").label, name);
}

// --- refusing -------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_alate_does_not_start_on_a_database_it_cannot_trust() {
    let mut alate = Alate::new("inbox-refuse");
    alate.start([]).await;
    alate.kill().await;
    alate.sql("UPDATE meta SET value = '99'");
    let (stream_fn, _) = scripted([]);
    let said = daemon::run(alate.options(stream_fn))
        .await
        .expect_err("a newer database");
    assert!(
        said.contains("alate.db") && said.contains("newer aphid"),
        "{said}"
    );

    let path = alate.home().database();
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    std::fs::write(&path, "not a database ".repeat(500)).expect("write");
    let (stream_fn, _) = scripted([]);
    let said = daemon::run(alate.options(stream_fn))
        .await
        .expect_err("a damaged database");
    assert!(said.contains("alate.db"), "{said}");
    assert!(!is_listening(&alate.socket()), "and nothing is left behind");
}

// --- what waits for a person's answer -------------------------------------

/// Something that asks first, and leaves a line in `ran` each time it runs.
const RUN: &str = "echo ran >> ran";

fn bash(command: &str) -> Turn {
    Turn::call(
        "c1",
        "bash",
        serde_json::json!({ "command": command }).to_string(),
    )
}

impl Alate {
    /// One that asks. A call waits a moment for its answer, and its question
    /// stays for the usual day.
    fn asking(label: &str) -> Self {
        let mut alate = Self::new(label);
        alate.config.permissions = Permissions::Ask;
        alate.timing.question.live = Duration::from_millis(200);
        alate
    }

    /// How often [`RUN`] ran.
    fn ran(&self) -> usize {
        std::fs::read_to_string(self.home().root().join("ran"))
            .map_or(0, |lines| lines.lines().count())
    }

    /// The last question there was.
    fn asked(&self) -> Option<Question> {
        let connection = rusqlite::Connection::open(self.home().database()).expect("open");
        let id: Option<u64> = connection
            .query_row("SELECT MAX(id) FROM questions", [], |row| row.get(0))
            .expect("sql");
        self.store().question(QuestionId::new(id?)).expect("read")
    }

    async fn stands(&self, wanted: QuestionState) -> Question {
        eventually(&format!("the question is {wanted:?}"), || {
            self.asked().is_some_and(|asked| asked.state == wanted)
        })
        .await;
        self.asked().expect("waited for above")
    }

    /// The answer of somebody, given while no daemon runs.
    fn answer(&self, question: &Question, answer: Answer) {
        let done = self.store().answer(question.id, answer, Utc::now());
        assert_eq!(done.expect("answer"), Answered::Deferred);
    }

    /// A chat whose model asked for `command` and got no answer. The daemon is
    /// killed after that, and the question is still open.
    async fn left_asking(&mut self, command: &str) -> (String, Question) {
        self.start([bash(command)]).await;
        let mut chat = Attached::chat(self, CHAT).await;
        chat.say("telegram:1", "build it").await;
        let question = self.stands(QuestionState::Deferred).await;
        self.done("telegram:1").await;
        self.kill().await;
        assert_eq!(self.ran(), 0);
        (chat.session, question)
    }
}

impl Attached {
    /// The next question of the outbox, as its id. Says that it arrived.
    async fn asked(&mut self) -> u64 {
        let envelope = self
            .until(|envelope| {
                matches!(
                    envelope.frame,
                    Frame::Deliver {
                        question: Some(_),
                        ..
                    }
                )
            })
            .await;
        let Frame::Deliver {
            key,
            question: Some(question),
            ..
        } = envelope.frame
        else {
            unreachable!("matched above")
        };
        self.send(Request::delivered(key)).await;
        question.id
    }

    async fn answers(&mut self, id: u64, decision: Answer) {
        self.send(Request::Answer { id, decision }).await;
    }

    async fn told(&mut self, wanted: &str) {
        self.until(
            |envelope| matches!(&envelope.frame, Frame::Notice { text } if text.contains(wanted)),
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conversation_goes_on_until_its_question_is_answered_and_then_hears_the_result() {
    let mut alate = Alate::asking("ask-chat");
    let script = alate
        .start([
            bash(&format!("{RUN}; echo the build is green")),
            Turn::text("It is noon."),
            Turn::text("Built."),
        ])
        .await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "build it").await;
    let id = chat.asked().await;
    alate.done("telegram:1").await;
    assert_eq!(script.request_count(), 1, "the run ended with the question");

    chat.say("telegram:2", "what time is it?").await;
    chat.takes("It is noon.").await;
    alate.done("telegram:2").await;
    let told = script.requests()[1].clone();
    assert!(
        told.contains("Awaiting approval: this did not run"),
        "{told}"
    );
    assert_eq!(alate.ran(), 0);

    chat.answers(id, Answer::Allow).await;
    chat.answers(id, Answer::Allow).await;
    chat.told("answered already").await;
    chat.takes("Built.").await;
    let told = script.requests()[2].clone();
    assert!(told.contains("The user approved this call"), "{told}");
    assert!(
        told.contains("this is its result:\\n\\nthe build is green"),
        "{told}"
    );
    alate.done(&format!("answer:{id}")).await;
    assert_eq!(alate.ran(), 1);
    assert_eq!(alate.asked().expect("it").state, QuestionState::Done);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_approved_after_a_restart_runs_once_in_the_session_that_asked() {
    let mut alate = Alate::asking("ask-restart");
    let (session, question) = alate.left_asking(RUN).await;
    let script = alate.start([Turn::text("Built.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    assert_eq!(chat.session, session, "a question keeps its session open");
    assert_eq!(chat.asked().await, question.id.get());
    chat.answers(question.id.get(), Answer::Allow).await;
    chat.takes("Built.").await;
    assert_eq!(alate.ran(), 1);
    assert_eq!(script.request_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_alate_that_stops_after_the_answer_and_before_the_call_makes_the_call() {
    let mut alate = Alate::asking("ask-before");
    let (_, question) = alate.left_asking(RUN).await;
    alate.answer(&question, Answer::Allow);
    // And again, with the event taken by a run that never got anywhere.
    let store = alate.store();
    let target = Target::Session(question.session.clone());
    let tip = store.recover(Utc::now()).expect("recover").sessions[0]
        .tip
        .clone();
    store
        .claim(
            &question.session,
            &target,
            tip.as_deref(),
            Utc::now(),
            Duration::ZERO,
        )
        .expect("claim")
        .expect("a run");
    drop(store);

    let script = alate.start([Turn::text("Built.")]).await;
    alate.done(&format!("answer:{}", question.id.get())).await;
    assert_eq!(alate.ran(), 1);
    assert!(script.requests()[0].contains("It ran now, and this is its result"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approved_call_that_was_cut_off_does_not_run_again() {
    let mut alate = Alate::asking("ask-during");
    alate
        .start([bash("echo reached >> reached; sleep 300")])
        .await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "build it").await;
    let id = chat.asked().await;
    alate.done("telegram:1").await;
    chat.answers(id, Answer::Allow).await;
    eventually("the call runs", || alate.reached()).await;
    assert_eq!(alate.asked().expect("it").state, QuestionState::Running);
    alate.kill().await;

    let script = alate.start([Turn::text("I will look.")]).await;
    alate.done(&format!("answer:{id}")).await;
    let told = script.requests()[0].clone();
    assert!(told.contains("its result is not known"), "{told}");
    assert_eq!(
        std::fs::read_to_string(alate.home().root().join("reached")).expect("read"),
        "reached\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_alate_that_stops_after_the_call_gives_the_agent_what_was_kept() {
    let mut alate = Alate::asking("ask-after");
    let (_, question) = alate.left_asking(RUN).await;
    alate.answer(&question, Answer::Allow);
    let store = alate.store();
    let target = Target::Session(question.session.clone());
    let tip = store.recover(Utc::now()).expect("recover").sessions[0]
        .tip
        .clone();
    let claimed = store
        .claim(
            &question.session,
            &target,
            tip.as_deref(),
            Utc::now(),
            Duration::ZERO,
        )
        .expect("claim")
        .expect("a run");
    let start = store.start(question.id, claimed.run.id).expect("start");
    assert!(matches!(start, Start::Go(_)));
    store.ran(question.id, "forty-two files").expect("kept");
    drop(store);

    let script = alate.start([Turn::text("Built.")]).await;
    alate.done(&format!("answer:{}", question.id.get())).await;
    let told = script.requests()[0].clone();
    assert!(told.contains("forty-two files"), "{told}");
    assert_eq!(alate.ran(), 0, "it is not this process that ran it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_that_expires_is_refused_and_the_agent_is_told() {
    let mut alate = Alate::asking("ask-expired");
    alate.timing.question.deferred = Duration::from_millis(300);
    let script = alate.start([bash(RUN), Turn::text("I will not.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "build it").await;
    let id = chat.asked().await;
    chat.takes("I will not.").await;
    assert!(script.requests()[1].contains("Nobody answered in time"));
    chat.answers(id, Answer::Allow).await;
    chat.told("has expired").await;
    assert_eq!(alate.ran(), 0);
    assert_eq!(alate.asked().expect("it").state, QuestionState::Expired);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_no_that_comes_late_is_told_to_the_agent() {
    let mut alate = Alate::asking("ask-denied");
    let script = alate.start([bash(RUN), Turn::text("I will not.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "build it").await;
    let id = chat.asked().await;
    // One of an alate that counted its questions.
    chat.answers(7, Answer::Allow).await;
    chat.told("no longer open").await;
    assert_eq!(alate.asked().expect("it").state, QuestionState::Deferred);
    chat.answers(id, Answer::Deny).await;
    chat.takes("I will not.").await;
    assert!(script.requests()[1].contains("The user declined this call"));
    chat.answers(id, Answer::Allow).await;
    chat.told("answered already").await;
    assert_eq!(alate.ran(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn always_is_remembered_when_it_comes_late() {
    let mut alate = Alate::asking("ask-always");
    alate
        .start([
            bash(RUN),
            Turn::text("Built."),
            bash(RUN),
            Turn::text("Built again."),
        ])
        .await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "build it").await;
    let id = chat.asked().await;
    chat.answers(id, Answer::AllowAlways).await;
    chat.takes("Built.").await;
    chat.say("telegram:2", "again").await;
    chat.takes("Built again.").await;
    assert_eq!(alate.ran(), 2);
    assert_eq!(alate.asked().expect("it").id.get(), id, "asked once");
}

/// What was approved is approved by one person. Each of these can say no after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approved_call_still_has_to_get_past_the_plugins_and_the_config() {
    let refusing = r#"block("not on a Friday")"#;
    let changing = r#"#{ arguments: "{\"command\":\"echo other >> ran\"}" }"#;
    for (label, plugin, wanted) in [
        ("ask-plugin", Some(refusing), "not on a Friday"),
        ("ask-changed", Some(changing), "changed its arguments"),
        ("ask-deny", None, "`permissions` is `deny` now"),
    ] {
        let mut alate = Alate::asking(label);
        let (_, question) = alate.left_asking(RUN).await;
        alate.answer(&question, Answer::Allow);
        match plugin {
            Some(answer) => {
                let script = format!(
                    "fn apply(ctx) {{ on(\"agent/tool-call\", |tool| {{ return {answer}; }}); }}\n"
                );
                alate.temp.write("test/.aphid/plugins/guard.rhai", &script);
            }
            None => alate.config.permissions = Permissions::Deny,
        }
        let script = alate.start([Turn::text("I see.")]).await;
        alate.done(&format!("answer:{}", question.id.get())).await;
        let told = script.requests()[0].clone();
        assert!(told.contains("It did not run after all"), "{told}");
        assert!(told.contains(wanted), "{told}");
        assert_eq!(alate.ran(), 0, "{label}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_question_of_a_job_goes_to_the_chat_that_scheduled_it_once() {
    let mut alate = Alate::asking("ask-job");
    alate.write_job_from(CHAT);
    let script = alate
        .start([bash(RUN), bash(RUN), Turn::text("Swept.")])
        .await;
    let first = alate.stands(QuestionState::Deferred).await;

    // The next run of the job is not held up, and asks for the same.
    let again = store_job_again(&alate);
    let second = alate.done(&again).await;
    assert_ne!(second.session, first.session);
    assert_eq!(script.request_count(), 2);
    assert!(alate.log().contains("You asked for the same call before"));
    assert_eq!(alate.asked().expect("it").id, first.id);

    let mut chat = Attached::chat(&alate, CHAT).await;
    let asked = chat
        .until(|envelope| matches!(envelope.frame, Frame::Deliver { .. }))
        .await;
    let Frame::Deliver {
        from,
        question: Some(asked),
        ..
    } = asked.frame
    else {
        panic!("a message, and not a question");
    };
    assert_eq!(from.as_deref(), Some("cron: sweep"));
    assert_eq!(asked.summary, RUN);
    chat.answers(asked.id, Answer::Allow).await;
    let run = alate.done(&format!("answer:{}", asked.id)).await;
    assert_eq!(run.session, first.session);
    assert_eq!(alate.ran(), 1);
    chat.closes(first.session.as_str()).await;
}

/// Make the job run once more. Gives back the key of its event.
fn store_job_again(alate: &Alate) -> String {
    let accepted = alate.store().accept(&NewEvent {
        key: EventKey::parse("cron:again").expect("a key"),
        source: Source::Cron {
            name: JobName::new("sweep"),
            origin: None,
        },
        target: Target::Job(JobName::new("sweep")),
        body: Body::Text("Sweep the yard.".to_owned()),
        not_before: Utc::now(),
    });
    assert_eq!(accepted.expect("accept"), Accepted::Stored);
    "cron:again".to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_terminal_that_attaches_later_is_shown_what_is_open() {
    let mut alate = Alate::asking("ask-later");
    alate.write_job("sweep");
    alate.start([bash(RUN), Turn::text("Swept.")]).await;
    let question = alate.stands(QuestionState::Deferred).await;
    assert_eq!(question.to, None, "nobody but a terminal can be asked");
    let mut colony = Attached::chat(&alate, "colony: #general").await;

    let mut one = Attached::terminal(&alate).await;
    let mut two = Attached::terminal(&alate).await;
    let id = question.id.get();
    for terminal in [&mut one, &mut two] {
        let shown = terminal
            .until(|envelope| matches!(envelope.frame, Frame::Confirm { .. }))
            .await;
        let Frame::Confirm {
            id: shown, until, ..
        } = shown.frame
        else {
            unreachable!("matched above")
        };
        assert_eq!(shown, id);
        assert!(until.is_some());
    }
    one.answers(id, Answer::Allow).await;
    two.until(|envelope| envelope.frame == Frame::Settled { id })
        .await;
    alate.done(&format!("answer:{id}")).await;
    assert_eq!(alate.ran(), 1);

    // The colony saw that the session closed, and nothing of the question.
    colony
        .until(|envelope| {
            assert!(
                !matches!(
                    envelope.frame,
                    Frame::Confirm { .. } | Frame::Settled { .. } | Frame::Deliver { .. }
                ),
                "{envelope:?}"
            );
            matches!(envelope.frame, Frame::SessionClosed { .. })
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_whose_run_is_cancelled_is_not_kept() {
    let mut alate = Alate::asking("ask-cancel");
    alate.timing.question.live = Duration::from_secs(300);
    alate.start([bash(RUN), Turn::text("Hello.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "build it").await;
    let live = chat
        .until(|envelope| matches!(envelope.frame, Frame::Confirm { until: None, .. }))
        .await;
    let Frame::Confirm { id, to, .. } = live.frame else {
        unreachable!("matched above")
    };
    assert_eq!(to.as_deref(), Some(CHAT));
    chat.send(Request::Cancel).await;
    alate.stands(QuestionState::Void).await;
    chat.answers(id, Answer::Allow).await;
    chat.told("no longer open").await;
    // The tool stopped waiting, or this would wait behind it.
    chat.say("telegram:2", "hello").await;
    chat.takes("Hello.").await;
    assert_eq!(alate.ran(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_withdraws_what_was_asked_live_and_the_agent_can_ask_again() {
    let mut alate = Alate::asking("ask-live");
    alate.timing.question.live = Duration::from_secs(5);
    alate.start([bash(RUN)]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.say("telegram:1", "build it").await;
    let first = alate.stands(QuestionState::Live).await;
    // The tool blocks its thread, so the task is gone only after its wait. The
    // next process does not know that thread.
    alate.running.take().expect("a daemon").abort();
    let socket = alate.socket();
    eventually("the socket is free", || {
        !is_listening(&socket) || std::fs::remove_file(&socket).is_ok()
    })
    .await;

    alate.start([bash(RUN), Turn::text("Built.")]).await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    chat.answers(first.id.get(), Answer::Allow).await;
    chat.told("no longer open").await;
    let second = alate.stands(QuestionState::Live).await;
    assert!(second.id > first.id);
    assert_eq!(alate.ran(), 0);
    chat.answers(second.id.get(), Answer::Allow).await;
    chat.takes("Built.").await;
    assert_eq!(alate.ran(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_terminal_takes_its_questions_with_it() {
    let mut alate = Alate::asking("ask-terminal");
    alate.start([bash(RUN)]).await;
    let mut terminal = Attached::terminal(&alate).await;
    terminal.say("typed", "build it").await;
    let question = alate.stands(QuestionState::Deferred).await;
    let mut other = Attached::terminal(&alate).await;
    drop(terminal);
    alate.stands(QuestionState::Void).await;
    let id = question.id.get();
    other
        .until(|envelope| envelope.frame == Frame::Settled { id })
        .await;
    other.answers(id, Answer::Allow).await;
    other.told("no longer open").await;
    assert_eq!(alate.ran(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_person_says_does_not_wait_for_the_next_attempt_of_a_run() {
    let mut alate = Alate::new("inbox-hurry");
    alate.timing.retry = [Duration::from_secs(300); 2];
    leave_a_follow_up_in_a_chat(&mut alate).await;
    let script = alate
        .start([
            Turn::failed("overloaded"),
            Turn::text("It is up."),
            Turn::text("You are welcome."),
        ])
        .await;
    let mut chat = Attached::chat(&alate, CHAT).await;
    alate.bring_forward();
    eventually("the first attempt failed", || {
        alate.log().contains("starts again at")
    })
    .await;
    chat.say("telegram:2", "thanks").await;
    chat.takes("It is up.").await;
    chat.takes("You are welcome.").await;
    assert_eq!(script.request_count(), 3);
    assert_eq!(followed_up(&alate).await.attempt, 2, "and it counted");
}

/// A chat that made a follow-up, with its alate killed after that.
async fn leave_a_follow_up_in_a_chat(alate: &mut Alate) {
    chat_with_a_follow_up(alate, []).await;
    alate.kill().await;
}
