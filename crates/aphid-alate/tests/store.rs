//! The events and the runs, without a daemon: what one call changes, and that
//! the same call again changes nothing.

mod common;

use std::time::Duration;

use aphid_alate::cron::Entry;
use aphid_alate::gateway::Origin;
use aphid_alate::gateway::wire::{Answer, Risk};
use aphid_alate::sessions::Kind;
use aphid_alate::store::{
    ATTEMPTS, Accepted, Answered, Asked, Body, Claimed, Destination, Ending, Error, EventKey,
    EventState, JobName, MessageKey, MessageState, NewEvent, NewMessage, NewQuestion, Question,
    QuestionId, QuestionState, Reply, RunState, SessionId, Source, Start, Store, Target, resend,
};
use chrono::{DateTime, Utc};
use common::Temp;

const NONE: Duration = Duration::ZERO;

fn key(said: &str) -> EventKey {
    EventKey::parse(said).expect("a key")
}

fn event(named: &str, target: &Target) -> NewEvent {
    NewEvent {
        key: key(named),
        source: Source::client(None),
        target: target.clone(),
        body: Body::Text(format!("text of {named}")),
        not_before: Utc::now(),
    }
}

fn chat(channel: &str) -> Kind {
    Kind::Attached {
        channel: Some(channel.to_owned()),
        attachments: false,
        durable: true,
    }
}

fn terminal() -> Kind {
    Kind::Attached {
        channel: None,
        attachments: false,
        durable: false,
    }
}

fn job(name: &str) -> Kind {
    Kind::Cron {
        name: name.to_owned(),
        origin: None,
    }
}

/// Open a session, and give back how to speak of it.
fn open(store: &Store, id: &str, kind: &Kind) -> (SessionId, Target) {
    let session = SessionId::new(id);
    store.open_session(&session, kind).expect("open");
    let target = Target::Session(session.clone());
    (session, target)
}

fn claim(store: &Store, session: &SessionId, target: &Target) -> Option<Claimed> {
    store
        .claim(session, target, None, Utc::now(), NONE)
        .expect("claim")
}

/// A follow-up that is due in an hour.
fn follow_up(named: &str, target: &Target) -> NewEvent {
    NewEvent {
        source: Source::FollowUp {
            name: JobName::new(named.split(' ').next().expect("a name")),
            origin: None,
        },
        not_before: Utc::now() + chrono::Duration::hours(1),
        ..event(named, target)
    }
}

fn state(store: &Store, named: &str) -> EventState {
    store
        .event(&key(named))
        .expect("read")
        .expect("the event")
        .state
}

#[test]
fn the_same_key_twice_is_one_event() {
    let store = Store::open_in_memory().expect("store");
    let (session, target) = open(&store, "s-1", &chat("telegram: 42"));
    assert_eq!(
        store.accept(&event("telegram:1", &target)).expect("accept"),
        Accepted::Stored
    );
    assert_eq!(
        store.accept(&event("telegram:1", &target)).expect("accept"),
        Accepted::Duplicate
    );
    assert_eq!(store.events().expect("events").len(), 1);

    // Whatever has become of it since.
    let run = claim(&store, &session, &target).expect("a run").run;
    store
        .end(run.id, &Ending::Finished, None, &[])
        .expect("end");
    store.close(&session).expect("close");
    assert_eq!(
        store.accept(&event("telegram:1", &target)).expect("accept"),
        Accepted::Duplicate
    );
    assert_eq!(
        state(&store, "telegram:1"),
        EventState::Done { run: run.id }
    );
}

#[test]
fn everything_that_waits_goes_into_one_run() {
    let store = Store::open_in_memory().expect("store");
    let (session, target) = open(&store, "s-1", &chat("telegram: 42"));
    store.accept(&event("one", &target)).expect("accept");
    let first = claim(&store, &session, &target).expect("a run");
    assert_eq!(first.prompt(), "text of one");

    // What arrives while it runs waits, and there is no second run.
    store.accept(&event("two", &target)).expect("accept");
    store.accept(&event("three", &target)).expect("accept");
    assert_eq!(claim(&store, &session, &target), None);
    assert!(store.due(Utc::now()).expect("due").targets.is_empty());

    store
        .end(first.run.id, &Ending::Finished, None, &[])
        .expect("end");
    let second = claim(&store, &session, &target).expect("a run");
    assert_eq!(second.prompt(), "text of two\n\ntext of three");
    assert_eq!(claim(&store, &session, &target), None);
}

#[test]
fn a_cancelled_run_leaves_what_waits_behind_it() {
    let store = Store::open_in_memory().expect("store");
    let (session, target) = open(&store, "s-1", &chat("telegram: 42"));
    store.accept(&event("one", &target)).expect("accept");
    let first = claim(&store, &session, &target).expect("a run");
    store.accept(&event("two", &target)).expect("accept");

    assert!(store.cancel(&session).expect("cancel"));
    assert!(!store.cancel(&session).expect("cancel"), "only one run");
    // The run reports back when it stops, and that changes nothing.
    assert!(
        !store
            .end(first.run.id, &Ending::Finished, None, &[])
            .expect("end")
    );
    assert_eq!(
        store.run(first.run.id).expect("run").expect("run").state,
        RunState::Cancelled
    );
    assert_eq!(state(&store, "two"), EventState::Pending);
    assert_eq!(
        claim(&store, &session, &target).expect("a run").prompt(),
        "text of two"
    );
}

#[test]
fn a_closed_session_keeps_nothing_and_takes_nothing() {
    let store = Store::open_in_memory().expect("store");
    let (session, target) = open(&store, "s-1", &terminal());
    store.accept(&event("one", &target)).expect("accept");
    let run = claim(&store, &session, &target).expect("a run").run;
    store.accept(&event("two", &target)).expect("accept");

    assert_eq!(store.close(&session).expect("close"), 1);
    assert_eq!(
        store.run(run.id).expect("run").expect("run").state,
        RunState::Cancelled
    );
    assert_eq!(state(&store, "two"), EventState::Cancelled);
    assert_eq!(
        store.accept(&event("three", &target)).expect("accept"),
        Accepted::NoSession
    );
}

#[test]
fn a_follow_up_outlives_its_session() {
    let store = Store::open_in_memory().expect("store");
    let (closed, one) = open(&store, "s-1", &terminal());
    let (lost, two) = open(&store, "s-2", &chat("telegram: 42"));
    store.accept(&follow_up("closed", &one)).expect("accept");
    store.accept(&event("said", &one)).expect("accept");
    store.accept(&follow_up("lost", &two)).expect("accept");
    store.accept(&event("asked", &two)).expect("accept");

    assert_eq!(store.close(&closed).expect("close"), 1);
    store.abandon(&lost, "its file is gone").expect("abandon");
    assert_eq!(state(&store, "said"), EventState::Cancelled);
    assert!(matches!(state(&store, "asked"), EventState::Dead { .. }));
    for named in ["closed", "lost"] {
        let event = store.event(&key(named)).expect("read").expect("it");
        assert_eq!(event.state, EventState::Pending);
        assert_eq!(event.target, Target::FollowUp(JobName::new(named)));
    }
    // A job of that name waits beside it, and takes only its own with it.
    let same = Target::Job(JobName::new("lost"));
    let accepted = store.accept(&event("job", &same)).expect("accept");
    assert_eq!(accepted, Accepted::Stored);
    store.cancel_job(&JobName::new("lost")).expect("cancel");
    assert_eq!(state(&store, "job"), EventState::Cancelled);
    assert_eq!(state(&store, "lost"), EventState::Pending);
}

#[test]
fn a_follow_up_for_later_leaves_its_session_free_and_not_finished() {
    let store = Store::open_in_memory().expect("store");
    let (resident, _) = open(&store, "resident", &Kind::Resident);
    store
        .accept(&follow_up("check", &Target::Resident))
        .expect("accept");
    let busy = |now| store.busy(&resident, &Kind::Resident, now).expect("busy");
    let now = Utc::now();
    let then = now + chrono::Duration::hours(2);
    assert!(
        store
            .unfinished(&resident, &Kind::Resident)
            .expect("unfinished")
    );
    assert!(!busy(now));
    assert!(busy(then));
    assert_eq!(claim(&store, &resident, &Target::Resident), None);
    assert!(store.due(now).expect("due").targets.is_empty());
    assert_eq!(store.due(then).expect("due").targets, [Target::Resident]);
    let next = store.next(now).expect("next").expect("a time");
    assert!(next > now && next < then);

    // A claim before that takes what is due, and leaves the rest.
    store
        .accept(&event("now", &Target::Resident))
        .expect("accept");
    let run = claim(&store, &resident, &Target::Resident).expect("a run");
    assert_eq!(run.prompt(), "text of now");
    assert_eq!(state(&store, "check"), EventState::Pending);
}

#[test]
fn one_follow_up_waits_under_a_name() {
    let store = Store::open_in_memory().expect("store");
    let (_, target) = open(&store, "s-1", &chat("telegram: 42"));
    let (_, other) = open(&store, "s-2", &chat("telegram: 43"));
    store.accept(&follow_up("check", &target)).expect("accept");
    store.accept(&follow_up("water", &target)).expect("accept");
    store.accept(&follow_up("check 2", &other)).expect("accept");
    assert_eq!(state(&store, "check"), EventState::Cancelled);
    assert_eq!(state(&store, "check 2"), EventState::Pending);
    assert_eq!(store.follow_ups().expect("read").len(), 2);

    // One that is refused takes the place of nothing.
    let gone = Target::Session(SessionId::new("gone"));
    assert_eq!(
        store.accept(&follow_up("check 3", &gone)).expect("accept"),
        Accepted::NoSession
    );
    assert_eq!(state(&store, "check 2"), EventState::Pending);

    assert!(store.forget(&JobName::new("check")).expect("forget"));
    assert!(!store.forget(&JobName::new("check")).expect("forget"));
    assert_eq!(state(&store, "check 2"), EventState::Cancelled);
    assert_eq!(state(&store, "water"), EventState::Pending);
}

#[test]
fn a_job_has_one_run_and_one_event_waiting() {
    let store = Store::open_in_memory().expect("store");
    let target = Target::Job(JobName::new("sweep"));
    let (session, _) = open(&store, "s-1", &job("sweep"));
    let (other, _) = open(&store, "s-2", &job("sweep"));
    let accept = |named| store.accept(&event(named, &target)).expect("accept");

    assert_eq!(accept("first"), Accepted::Stored);
    let run = claim(&store, &session, &target).expect("a run").run;
    assert_eq!(accept("second"), Accepted::Stored);
    assert_eq!(accept("third"), Accepted::Skipped);
    assert_eq!(accept("second"), Accepted::Duplicate);

    // Not even in another session, which is where a job's next run would be.
    assert!(store.due(Utc::now()).expect("due").targets.is_empty());
    assert_eq!(claim(&store, &other, &target), None);

    // Nor while the first waits to be tried again.
    store.wait(run.id, Utc::now()).expect("wait");
    assert_eq!(claim(&store, &other, &target), None);

    store
        .end(run.id, &Ending::Finished, None, &[])
        .expect("end");
    assert_eq!(
        claim(&store, &other, &target).expect("a run").prompt(),
        "text of second"
    );
}

#[test]
fn what_came_in_together_is_claimed_together() {
    let store = Store::open_in_memory().expect("store");
    let (session, target) = open(&store, "s-1", &chat("colony: #general"));
    let now = Utc::now();
    let gather = Duration::from_secs(2);
    for (named, wait) in [("one", 2_000), ("two", 2_100), ("a timer", 3_600_000)] {
        store
            .accept(&NewEvent {
                not_before: now + chrono::Duration::milliseconds(wait),
                ..event(named, &target)
            })
            .expect("accept");
    }
    assert!(store.due(now).expect("due").targets.is_empty());
    assert_eq!(
        store
            .claim(&session, &target, None, now, gather)
            .expect("claim"),
        None
    );

    // The first one's moment has come, and the second joins it.
    let first = store.next(now).expect("next").expect("a time");
    assert!((1_990..=2_000).contains(&(first - now).num_milliseconds()));
    let claimed = store
        .claim(&session, &target, None, first, gather)
        .expect("claim")
        .expect("a run");
    assert_eq!(claimed.prompt(), "text of one\n\ntext of two");
    assert_eq!(state(&store, "a timer"), EventState::Pending);
}

#[test]
fn a_recording_waits_for_its_words() {
    let store = Store::open_in_memory().expect("store");
    let (session, target) = open(&store, "s-1", &chat("telegram: 42"));
    let (next, moved) = open(&store, "s-2", &chat("telegram: 42"));
    let recording = |named: &str| NewEvent {
        source: Source::client(Some("telegram: 42".to_owned())),
        body: Body::Recording {
            file: format!("file of {named}"),
        },
        ..event(named, &target)
    };
    store.accept(&recording("one")).expect("accept");
    store.accept(&recording("two")).expect("accept");
    assert_eq!(claim(&store, &session, &target), None);
    assert!(
        store
            .unfinished(&session, &chat("telegram: 42"))
            .expect("unfinished")
    );
    assert_eq!(store.recordings("telegram: 42").expect("list").len(), 2);
    assert!(store.recordings("telegram: 7").expect("list").is_empty());

    // Into the conversation the chat is in by then.
    assert!(
        store
            .heard(&key("one"), "hello", &moved)
            .expect("heard")
            .is_some()
    );
    assert!(
        store
            .heard(&key("one"), "again", &moved)
            .expect("heard")
            .is_none()
    );
    assert_eq!(
        claim(&store, &next, &moved).expect("a run").prompt(),
        "hello"
    );

    assert!(
        store
            .unheard(&key("two"), "no words")
            .expect("unheard")
            .is_some()
    );
    assert_eq!(
        state(&store, "two"),
        EventState::Dead {
            reason: "no words".to_owned()
        }
    );
    assert!(
        !store
            .unfinished(&session, &chat("telegram: 42"))
            .expect("unfinished")
    );
}

/// Everything recovery can change, as one value to compare.
fn everything(store: &Store) -> String {
    let events = store.events().expect("events");
    let runs: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.state {
            EventState::Claimed { run } | EventState::Done { run } => {
                Some(store.run(*run).expect("run"))
            }
            EventState::Pending | EventState::Cancelled | EventState::Dead { .. } => None,
        })
        .collect();
    format!("{events:#?}\n{runs:#?}")
}

#[test]
fn recovery_keeps_what_is_unfinished_and_doing_it_twice_changes_nothing() {
    let store = Store::open_in_memory().expect("store");
    let (resident, _) = open(&store, "resident", &Kind::Resident);
    let (typed, at_terminal) = open(&store, "typed", &terminal());
    let (idle, _) = open(&store, "idle", &chat("telegram: 1"));
    let (stopped, in_chat) = open(&store, "stopped", &chat("telegram: 2"));
    let (_waiting, queued) = open(&store, "waiting", &chat("telegram: 3"));
    let (worn, in_worn) = open(&store, "worn", &chat("telegram: 4"));

    store
        .accept(&event("to the resident", &Target::Resident))
        .expect("accept");
    store.accept(&event("typed", &at_terminal)).expect("accept");
    claim(&store, &typed, &at_terminal).expect("a run");
    store
        .accept(&event("typed after", &at_terminal))
        .expect("accept");
    store.accept(&event("asked", &in_chat)).expect("accept");
    let run = claim(&store, &stopped, &in_chat).expect("a run").run;
    store
        .accept(&event("asked after", &in_chat))
        .expect("accept");
    store.accept(&event("queued", &queued)).expect("accept");
    store.accept(&event("worn out", &in_worn)).expect("accept");
    let tired = claim(&store, &worn, &in_worn).expect("a run").run;
    for _ in 1..ATTEMPTS {
        store.wait(tired.id, Utc::now()).expect("wait");
        store.retry(tired.id).expect("retry").expect("a run");
    }

    let now = Utc::now();
    let first = store.recover(now).expect("recover");
    let ids: Vec<&str> = first.sessions.iter().map(|left| left.id.as_str()).collect();
    assert_eq!(ids, ["resident", "stopped", "waiting"]);
    assert_eq!(first.dead.len(), 1, "{:?}", first.dead);

    // The terminal is gone, and nobody else has its words.
    assert_eq!(state(&store, "typed after"), EventState::Cancelled);
    // The chat's run starts again, as the same run.
    let left = store.run(run.id).expect("run").expect("run");
    assert!(matches!(left.state, RunState::Waiting { .. }), "{left:?}");
    assert_eq!(left.attempt, 1, "recovery is not an attempt");
    // And what stopped the process three times is not given a fourth.
    assert!(matches!(state(&store, "worn out"), EventState::Dead { .. }));

    let before = everything(&store);
    let again = store.recover(now).expect("recover");
    assert_eq!(everything(&store), before);
    assert_eq!(again.sessions, first.sessions);
    assert!(again.dead.is_empty(), "said once");

    for (session, kind) in [(&resident, Kind::Resident), (&idle, chat("telegram: 1"))] {
        let unfinished = store.unfinished(session, &kind).expect("unfinished");
        assert_eq!(unfinished, *session == resident);
    }
}

#[test]
fn a_retry_counts_and_a_run_that_ended_does_not_come_back() {
    let store = Store::open_in_memory().expect("store");
    let (session, target) = open(&store, "s-1", &chat("colony: #general"));
    store.accept(&event("one", &target)).expect("accept");
    let run = claim(&store, &session, &target).expect("a run").run;
    let later = Utc::now() + chrono::Duration::minutes(1);
    assert!(store.wait(run.id, later).expect("wait"));
    assert!(store.due(Utc::now()).expect("due").runs.is_empty());
    assert_eq!(store.due(later).expect("due").runs.len(), 1);
    let again = store.retry(run.id).expect("retry").expect("a run");
    assert_eq!(
        (again.run.attempt, again.prompt().as_str()),
        (2, "text of one")
    );

    store
        .end(run.id, &Ending::Finished, None, &[])
        .expect("end");
    assert_eq!(store.retry(run.id).expect("retry"), None);
    assert!(!store.wait(run.id, later).expect("wait"));
}

#[test]
fn old_records_go_and_what_somebody_should_see_stays() {
    let store = Store::open_in_memory().expect("store");
    let endings = [
        ("done", Ending::Finished),
        (
            "failed",
            Ending::Failed {
                error: "no".to_owned(),
            },
        ),
        (
            "dead",
            Ending::Dead {
                error: "no".to_owned(),
            },
        ),
    ];
    let mut runs = Vec::new();
    for (named, ending) in &endings {
        let (session, target) = open(&store, named, &chat(named));
        store.accept(&event(named, &target)).expect("accept");
        let run = claim(&store, &session, &target).expect("a run").run;
        store.end(run.id, ending, None, &[]).expect("end");
        store.close(&session).expect("close");
        runs.push(run.id);
    }
    let (_, target) = open(&store, "waiting", &chat("waiting"));
    store.accept(&event("waiting", &target)).expect("accept");

    let days = |days| Utc::now() + chrono::Duration::days(days);
    assert_eq!(store.prune(days(29)).expect("prune"), 0);
    store.prune(days(31)).expect("prune");
    assert_eq!(store.prune(days(31)).expect("prune"), 0);

    assert_eq!(store.event(&key("done")).expect("event"), None);
    assert_eq!(store.run(runs[0]).expect("run"), None);
    assert!(store.run(runs[1]).expect("run").is_some());
    assert!(store.run(runs[2]).expect("run").is_some());
    assert!(matches!(state(&store, "dead"), EventState::Dead { .. }));
    assert_eq!(state(&store, "waiting"), EventState::Pending);
}

#[test]
fn a_file_that_is_not_ours_to_open_is_left_alone() {
    let temp = Temp::new("store-refuse");

    let damaged = temp.write("damaged.db", &"not a database ".repeat(500));
    let said = Store::open(&damaged).expect_err("damaged").to_string();
    assert!(said.contains("damaged.db"), "{said}");
    assert!(said.contains("not a database"), "{said}");

    let newer = temp.path("newer.db");
    drop(Store::open(&newer).expect("open"));
    rusqlite::Connection::open(&newer)
        .and_then(|connection| connection.execute("UPDATE meta SET value = '99'", []))
        .expect("age it");
    let error = Store::open(&newer).expect_err("newer");
    assert!(matches!(error, Error::Version { found: 99, .. }), "{error}");
    let said = error.to_string();
    assert!(
        said.contains("newer.db") && said.contains("newer aphid"),
        "{said}"
    );

    let other = temp.path("other.db");
    rusqlite::Connection::open(&other)
        .and_then(|connection| connection.execute_batch("CREATE TABLE notes (text TEXT);"))
        .expect("another database");
    let said = Store::open(&other).expect_err("not ours").to_string();
    assert!(said.contains("not an alate database"), "{said}");
}

#[test]
fn what_was_stored_is_there_for_the_next_process() {
    let temp = Temp::new("store-reopen");
    let path = temp.path("alate.db");
    let store = Store::open(&path).expect("open");
    let (_, target) = open(&store, "s-1", &chat("telegram: 42"));
    store.accept(&event("one", &target)).expect("accept");
    drop(store);

    let store = Store::open(&path).expect("open again");
    let found = store.event(&key("one")).expect("read").expect("the event");
    assert_eq!(found.body, Body::Text("text of one".to_owned()));
    assert_eq!(found.target, target);
}

#[test]
fn a_cursor_moves_one_way() {
    let store = Store::open_in_memory().expect("store");
    assert_eq!(store.cursor("colony:a", 100).expect("cursor"), 100);
    assert_eq!(store.cursor("colony:a", 900).expect("cursor"), 100);
    store.advance("colony:a", 200).expect("advance");
    store.advance("colony:a", 150).expect("advance");
    assert_eq!(store.cursor("colony:a", 0).expect("cursor"), 200);
    assert_eq!(store.cursor("colony:b", 7).expect("cursor"), 7);
}

#[test]
fn a_key_is_made_from_what_the_event_is_about() {
    assert_eq!(EventKey::parse(""), None);
    assert_eq!(EventKey::parse(&"a".repeat(300)), None);
    assert_ne!(EventKey::unique(), EventKey::unique());

    let at = |text: &str| text.parse::<DateTime<chrono::Local>>().expect("a time");
    let entry = |since: &str| Entry {
        since: Some(at(since)),
        ..serde_json::from_str(r#"{"name":"sweep","schedule":"* * * * *","prompt":"go"}"#)
            .expect("an entry")
    };
    let written = entry("2026-01-01T00:00:00Z");
    let noon = at("2026-01-02T12:00:00Z");
    assert_eq!(
        EventKey::cron(&written, noon),
        EventKey::cron(&written, noon)
    );
    assert_ne!(
        EventKey::cron(&written, noon),
        EventKey::cron(&written, noon + chrono::Duration::minutes(1))
    );
    // The same name, written again, is another job.
    assert_ne!(
        EventKey::cron(&written, noon),
        EventKey::cron(&entry("2026-01-02T00:00:00Z"), noon)
    );
}

// --- messages -------------------------------------------------------------

fn reply(message: &str) -> Reply {
    Reply {
        message: message.to_owned(),
        text: format!("text of {message}"),
    }
}

fn message(named: &str, to: &str) -> NewMessage {
    NewMessage {
        key: MessageKey::new(named),
        to: Destination::Channel(to.to_owned()),
        from: None,
        body: format!("text of {named}"),
    }
}

fn bodies(store: &Store) -> Vec<String> {
    let messages = store.messages().expect("messages");
    messages.into_iter().map(|message| message.body).collect()
}

fn outgoing(store: &Store) -> Vec<String> {
    store
        .outgoing(Utc::now())
        .expect("outgoing")
        .into_iter()
        .map(|message| message.key.as_str().to_owned())
        .collect()
}

fn became(store: &Store, named: &str) -> MessageState {
    store
        .message(&MessageKey::new(named))
        .expect("read")
        .expect("the message")
        .state
}

#[test]
fn a_run_ends_with_what_it_said_and_says_it_once() {
    let store = Store::open_in_memory().expect("store");
    let (session, target) = open(&store, "s-1", &chat("telegram: 42"));
    store.accept(&event("one", &target)).expect("accept");
    let run = claim(&store, &session, &target).expect("a run").run;

    // The first was stored as it was said, and the end finds the second.
    assert!(store.reply(&session, &reply("m-1")).expect("reply"));
    assert!(!store.reply(&session, &reply("m-1")).expect("reply"));
    let said = [reply("m-1"), reply("m-2")];
    let failed = Ending::Failed {
        error: "overloaded".to_owned(),
    };
    assert!(store.end(run.id, &failed, None, &said).expect("end"));
    assert!(!store.end(run.id, &failed, None, &said).expect("end"));
    assert_eq!(
        bodies(&store),
        ["text of m-1", "text of m-2", "error: overloaded"]
    );
    let first = &store.messages().expect("messages")[0];
    assert_eq!(first.to, Destination::Channel("telegram: 42".to_owned()));
    assert_eq!(first.key, MessageKey::reply(&session, "m-1"));
}

#[test]
fn a_run_does_not_end_when_what_it_said_cannot_be_kept() {
    let temp = Temp::new("store-atomic");
    let path = temp.path("alate.db");
    let store = Store::open(&path).expect("store");
    let (session, target) = open(&store, "s-1", &chat("telegram: 42"));
    store.accept(&event("one", &target)).expect("accept");
    let run = claim(&store, &session, &target).expect("a run").run;

    let other = rusqlite::Connection::open(&path).expect("open");
    other
        .execute_batch(
            "CREATE TRIGGER full BEFORE INSERT ON messages
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END",
        )
        .expect("trigger");
    store
        .end(run.id, &Ending::Finished, Some("m-1"), &[reply("m-1")])
        .expect_err("not kept");
    let still = store.run(run.id).expect("run").expect("the run");
    assert_eq!(still.state, RunState::Running);
    assert_eq!(state(&store, "one"), EventState::Claimed { run: run.id });

    other.execute_batch("DROP TRIGGER full").expect("trigger");
    assert!(
        store
            .end(run.id, &Ending::Finished, Some("m-1"), &[reply("m-1")])
            .expect("end")
    );
    assert_eq!(bodies(&store), ["text of m-1"]);
}

#[test]
fn only_a_client_that_must_get_it_is_written_to() {
    let store = Store::open_in_memory().expect("store");
    let kinds = [
        ("terminal", terminal()),
        ("group", chat("colony: #general")),
        ("job", job("sweep")),
        ("resident", Kind::Resident),
    ];
    for (id, kind) in &kinds {
        let (session, _) = open(&store, id, kind);
        assert!(
            !store.reply(&session, &reply("m-1")).expect("reply"),
            "{id}"
        );
    }
    assert!(bodies(&store).is_empty());
}

#[test]
fn a_run_that_is_given_up_on_at_the_start_is_told_to_its_chat() {
    let store = Store::open_in_memory().expect("store");
    let (session, target) = open(&store, "s-1", &chat("telegram: 42"));
    store.accept(&event("one", &target)).expect("accept");
    claim(&store, &session, &target).expect("a run");
    for _ in 1..ATTEMPTS {
        let found = store.recover(Utc::now()).expect("recover");
        let run = found.sessions[0].run.clone().expect("a run").run;
        store.retry(run.id).expect("retry").expect("again");
    }
    for _ in 0..2 {
        store.recover(Utc::now()).expect("recover");
        let said = bodies(&store);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].starts_with("error: alate stopped"), "{said:?}");
    }
}

#[test]
fn nothing_overtakes_a_message_and_nobody_waits_for_another_chat() {
    let store = Store::open_in_memory().expect("store");
    for (named, to) in [("a1", "a"), ("a2", "a"), ("b1", "b")] {
        assert!(store.post(&message(named, to)).expect("post"));
    }
    assert!(!store.post(&message("a1", "a")).expect("post"), "once");
    assert_eq!(outgoing(&store), ["a1", "b1"]);

    // To be tried again later, so what is behind it waits as well.
    let next = Utc::now() + chrono::Duration::hours(1);
    let first = MessageKey::new("a1");
    store.later(&first, next, "no network").expect("later");
    assert_eq!(outgoing(&store), ["b1"]);
    assert!(matches!(
        became(&store, "a1"),
        MessageState::Pending { attempts: 1, .. }
    ));
    let alarm = store.next(Utc::now()).expect("next").expect("an alarm");
    assert_eq!(alarm.timestamp_millis(), next.timestamp_millis());

    assert!(store.sent(&first).expect("sent"));
    assert!(!store.sent(&first).expect("sent"), "once");
    assert_eq!(outgoing(&store), ["a2", "b1"]);

    // A refusal does not hold up what is behind it.
    let second = MessageKey::new("a2");
    store.post(&message("a3", "a")).expect("post");
    assert!(store.refused(&second, "blocked").expect("refused"));
    assert_eq!(outgoing(&store), ["b1", "a3"]);
    assert!(!store.sent(&second).expect("sent"), "it is over");
}

#[test]
fn a_message_that_waited_too_long_is_given_up_on() {
    let store = Store::open_in_memory().expect("store");
    store.post(&message("old", "a")).expect("post");
    let week = chrono::Duration::days(7);
    let now = Utc::now();
    assert!(store.expire(now - week).expect("expire").is_empty());
    let expired = store
        .expire(now + chrono::Duration::seconds(1))
        .expect("expire");
    assert_eq!(expired.len(), 1);
    let MessageState::Failed { reason } = &expired[0].state else {
        panic!("failed: {expired:?}");
    };
    assert!(reason.contains("waited too long"), "{reason}");
    assert!(outgoing(&store).is_empty());
}

#[test]
fn sent_messages_go_after_a_month_and_the_others_stay() {
    let store = Store::open_in_memory().expect("store");
    for named in ["sent", "failed", "waiting"] {
        store.post(&message(named, named)).expect("post");
    }
    store.sent(&MessageKey::new("sent")).expect("sent");
    let failed = MessageKey::new("failed");
    store.refused(&failed, "blocked").expect("refused");

    let days = |days| Utc::now() + chrono::Duration::days(days);
    assert_eq!(store.prune(days(29)).expect("prune"), 0);
    assert_eq!(store.prune(days(31)).expect("prune"), 1);
    assert_eq!(store.message(&MessageKey::new("sent")).expect("read"), None);
    assert!(matches!(
        became(&store, "failed"),
        MessageState::Failed { .. }
    ));
    assert!(matches!(
        became(&store, "waiting"),
        MessageState::Pending { .. }
    ));
}

#[test]
fn the_wait_between_attempts_grows_and_stops_growing() {
    let first = Duration::from_secs(5);
    assert_eq!(resend(first, 0), first);
    assert_eq!(resend(first, 1), first * 2);
    assert_eq!(resend(first, 3), first * 8);
    assert_eq!(resend(first, 2000), Duration::from_secs(600));
}

#[test]
fn a_call_is_told_from_the_next_one_with_the_same_id() {
    let session = SessionId::new("s-1");
    let first = MessageKey::call(&session, Some("m-1"), "call_0");
    assert_eq!(first, MessageKey::call(&session, Some("m-1"), "call_0"));
    assert_ne!(first, MessageKey::call(&session, Some("m-2"), "call_0"));
    assert_ne!(first, MessageKey::call(&session, Some("m-1"), "call_1"));
}

// --- questions ------------------------------------------------------------

fn asked(session: &SessionId, command: &str) -> NewQuestion {
    NewQuestion {
        session: session.clone(),
        call: "c1".to_owned(),
        tool: "bash".to_owned(),
        arguments: serde_json::json!({ "command": command }).to_string(),
        summary: command.to_owned(),
        risk: Risk::Mutate,
    }
}

fn ask(store: &Store, session: &SessionId, command: &str) -> Question {
    match store
        .ask(&asked(session, command), Utc::now())
        .expect("ask")
    {
        Asked::New(question) => question,
        Asked::Already(question) => panic!("asked before: {question:?}"),
    }
}

fn day() -> DateTime<Utc> {
    Utc::now() + chrono::Duration::hours(24)
}

fn stands(store: &Store, id: QuestionId) -> QuestionState {
    store.question(id).expect("read").expect("it").state
}

/// One transaction decides between an answer and the end of the wait, so there
/// are two orders and nothing between them.
#[test]
fn an_answer_and_the_end_of_the_wait_come_one_after_the_other() {
    let store = Store::open_in_memory().expect("store");
    let (session, target) = open(&store, "s-1", &chat("telegram: 42"));

    let first = ask(&store, &session, "touch a").id;
    let answered = store.answer(first, Answer::AllowAlways, Utc::now());
    assert_eq!(answered.expect("answer"), Answered::Live);
    let question = store.defer(first, Utc::now(), day()).expect("defer");
    assert_eq!(question.state, QuestionState::Done);
    assert_eq!(question.answer, Some(Answer::AllowAlways));
    assert!(store.events().expect("events").is_empty());
    assert!(store.messages().expect("messages").is_empty());

    let second = ask(&store, &session, "touch b").id;
    let question = store.defer(second, Utc::now(), day()).expect("defer");
    assert_eq!(question.state, QuestionState::Deferred);
    let messages = store.messages().expect("messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].question, Some(second));
    let answer = |answer| store.answer(second, answer, Utc::now()).expect("answer");
    assert_eq!(answer(Answer::Allow), Answered::Deferred);
    assert_eq!(answer(Answer::Deny), Answered::Already);
    let events = store.events().expect("events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].key, EventKey::answer(second));
    assert_eq!(events[0].target, target);
    assert!(
        store.messages().expect("messages").is_empty(),
        "nobody is asked what was answered"
    );
}

#[test]
fn an_approved_call_starts_once_whatever_happens_to_the_process() {
    let store = Store::open_in_memory().expect("store");
    let (session, target) = open(&store, "s-1", &chat("telegram: 42"));
    let id = ask(&store, &session, "touch a").id;
    store.defer(id, Utc::now(), day()).expect("defer");
    store.answer(id, Answer::Allow, Utc::now()).expect("answer");
    assert_eq!(stands(&store, id), QuestionState::Allowed);

    let run = claim(&store, &session, &target).expect("a run").run.id;
    let Start::Go(question) = store.start(id, run).expect("start") else {
        panic!("nothing has started it");
    };
    assert_eq!(question.arguments, r#"{"command":"touch a"}"#);
    for _ in 0..2 {
        assert!(matches!(
            store.start(id, run).expect("start"),
            Start::Told(_)
        ));
    }

    // The process stopped in it, and then the next one did.
    for _ in 0..2 {
        store.recover(Utc::now()).expect("recover");
        store.retry(run).expect("retry").expect("a run");
        let Start::Told(told) = store.start(id, run).expect("start") else {
            panic!("it started before");
        };
        assert!(told.contains("its result is not known"), "{told}");
    }
    // What comes back late from the first one is not believed over that.
    store.ran(id, "it is fine").expect("ran");
    let result = store.question(id).expect("read").expect("it").result;
    assert!(result.expect("told").contains("not known"));
}

#[test]
fn a_run_that_was_cancelled_starts_nothing() {
    let store = Store::open_in_memory().expect("store");
    let (session, target) = open(&store, "s-1", &chat("telegram: 42"));
    let id = ask(&store, &session, "touch a").id;
    store.defer(id, Utc::now(), day()).expect("defer");
    store.answer(id, Answer::Allow, Utc::now()).expect("answer");
    let run = claim(&store, &session, &target).expect("a run").run.id;
    store.cancel(&session).expect("cancel");
    assert_eq!(store.start(id, run).expect("start"), Start::Cancelled);
    assert_eq!(stands(&store, id), QuestionState::Void);
    // So the same can be asked again.
    ask(&store, &session, "touch a");
}

#[test]
fn an_id_is_never_given_twice_even_by_a_clock_that_goes_back() {
    let store = Store::open_in_memory().expect("store");
    let (session, _) = open(&store, "s-1", &Kind::Resident);
    let now = Utc::now();
    let first = ask(&store, &session, "touch a").id;
    assert!(first.get() >= u64::try_from(now.timestamp_micros()).expect("after 1970"));
    assert!(first.get() < 1 << 53);
    let back = store.mint(now - chrono::Duration::days(1)).expect("mint");
    assert!(back > first);
    assert!(store.mint(now).expect("mint") > back);

    // The small ones of an older alate, and one that no alate gives.
    for id in [0, 7, u64::MAX] {
        let answered = store.answer(QuestionId::new(id), Answer::Allow, now);
        assert_eq!(answered.expect("answer"), Answered::Closed);
    }
    assert_eq!(stands(&store, first), QuestionState::Live);
}

#[test]
fn a_question_is_open_for_its_time_and_for_as_long_as_its_session() {
    let store = Store::open_in_memory().expect("store");
    let kind = chat("telegram: 42");
    let (session, target) = open(&store, "s-1", &kind);
    let id = ask(&store, &session, "touch a").id;
    let until = day();
    store.defer(id, Utc::now(), until).expect("defer");
    // It keeps its session open, and leaves it free.
    let now = Utc::now();
    assert!(store.unfinished(&session, &kind).expect("unfinished"));
    assert!(!store.busy(&session, &kind, now).expect("busy"));
    let next = store
        .next(until - chrono::Duration::minutes(1))
        .expect("next");
    assert_eq!(next.map(|at| at.timestamp()), Some(until.timestamp()));

    assert!(store.expire_questions(now).expect("expire").is_empty());
    // Too late, before anybody looked at the clock.
    let late = store.answer(id, Answer::Allow, until).expect("answer");
    assert_eq!(late, Answered::Expired);
    assert_eq!(stands(&store, id), QuestionState::Expired);
    assert!(store.expire_questions(until).expect("expire").is_empty());
    let run = store
        .claim(&session, &target, None, until, NONE)
        .expect("claim")
        .expect("the agent is told");
    assert!(run.prompt().contains("Nobody answered in time"));
    assert_eq!(store.start(id, run.run.id).expect("start"), Start::Nothing);

    let other = ask(&store, &session, "touch b").id;
    store.defer(other, now, until).expect("defer");
    store.close(&session).expect("close");
    assert_eq!(stands(&store, other), QuestionState::Void);
    assert!(store.expire_questions(until).expect("expire").is_empty());

    // Nothing is left of any of them after a month.
    let month = now + chrono::Duration::days(31);
    store.prune(month).expect("prune");
    assert_eq!(store.question(id).expect("read"), None);
    assert_eq!(store.question(other).expect("read"), None);
}

#[test]
fn a_job_asks_once_for_one_call_and_a_colony_is_not_asked() {
    let store = Store::open_in_memory().expect("store");
    let from = |label: &str| Kind::Cron {
        name: label.to_owned(),
        origin: Some(Origin::new("gone", label)),
    };
    let (first, _) = open(&store, "s-1", &from("telegram: 42"));
    let (again, _) = open(&store, "s-2", &from("telegram: 42"));
    let question = ask(&store, &first, "touch a");
    assert_eq!(question.to.as_deref(), Some("telegram: 42"));
    assert_eq!(question.from.as_deref(), Some("cron: telegram: 42"));
    let same = store.ask(&asked(&again, "touch a"), Utc::now());
    assert_eq!(same.expect("ask"), Asked::Already(question));
    ask(&store, &again, "touch b");

    for (id, kind) in [
        ("s-3", from("colony: #general")),
        ("s-4", chat("colony: #general")),
        ("s-5", Kind::Resident),
        ("s-6", terminal()),
    ] {
        let (session, _) = open(&store, id, &kind);
        let question = ask(&store, &session, "touch a");
        assert_eq!(question.to, None, "{kind:?}");
        store.defer(question.id, Utc::now(), day()).expect("defer");
    }
    assert!(store.messages().expect("messages").is_empty());
}

#[test]
fn a_session_that_is_given_up_on_takes_its_questions_with_it() {
    let store = Store::open_in_memory().expect("store");
    let (session, target) = open(&store, "s-1", &chat("telegram: 42"));
    let kept = ask(&store, &session, "touch a").id;
    store.defer(kept, Utc::now(), day()).expect("defer");
    store.accept(&event("typed:1", &target)).expect("accept");
    claim(&store, &session, &target).expect("a run");
    let live = ask(&store, &session, "touch b").id;
    store.abandon(&session, "it panicked").expect("abandon");
    for id in [kept, live] {
        assert_eq!(stands(&store, id), QuestionState::Void);
        let late = store.answer(id, Answer::Allow, Utc::now());
        assert_eq!(late.expect("answer"), Answered::Closed);
    }
}

#[test]
fn only_a_person_makes_a_run_try_again_before_its_time() {
    for kind in [chat("telegram: 42"), Kind::Resident] {
        let store = Store::open_in_memory().expect("store");
        let (session, mut target) = open(&store, "s-1", &kind);
        if kind == Kind::Resident {
            target = Target::Resident;
        }
        let due = || !store.due(Utc::now()).expect("due").runs.is_empty();
        store.accept(&event("typed:1", &target)).expect("accept");
        let run = claim(&store, &session, &target).expect("a run").run;
        let later = Utc::now() + chrono::Duration::minutes(5);
        assert!(store.wait(run.id, later).expect("wait"));

        store
            .accept(&NewEvent {
                source: Source::Heartbeat,
                ..event("beat:1", &target)
            })
            .expect("accept");
        assert!(!due(), "{kind:?}");
        store.accept(&event("typed:2", &target)).expect("accept");
        assert!(due(), "{kind:?}");
        let again = store.retry(run.id).expect("retry").expect("a run");
        assert_eq!(again.run.attempt, run.attempt + 1);
    }
}
