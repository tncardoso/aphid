//! The socket: the envelopes, who sees what, and the log.

mod common;

use std::sync::Arc;
use std::time::Duration;

use aphid_agent::Blocked;
use aphid_alate::gateway::origin::{self, Directory};
use aphid_alate::gateway::wire::{Answer, Envelope, Frame, Heard, Question, Request, Risk};
use aphid_alate::gateway::{Client, Event, Origin, Patience, Server, is_listening};
use aphid_alate::sessions::{Info, Kind};
use aphid_alate::store::{QuestionId, QuestionState, SessionId, Store};
use aphid_code::plugins::permissions::{Call, Confirmer, Decision, Risk as PermissionRisk};
use aphid_core::{StopReason, Usage};
use chrono::{SubsecRound, Utc};
use common::Temp;
use tokio::task::JoinHandle;

/// Wait for an envelope, rather than for a fixed time.
///
/// A test that sleeps is flaky on a loaded machine and slow on an idle one.
async fn next(client: &mut Client) -> Envelope {
    tokio::time::timeout(Duration::from_secs(5), client.recv())
        .await
        .expect("an envelope within five seconds")
        .expect("read")
        .expect("the daemon did not hang up")
}

async fn event(events: &mut tokio::sync::mpsc::UnboundedReceiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("an event within five seconds")
        .expect("the server did not close")
}

fn info(id: &str) -> Info {
    Info {
        id: id.to_owned(),
        kind: "attached".to_owned(),
        started: "2026-08-11 09:00".to_owned(),
        running: false,
    }
}

#[test]
fn every_frame_round_trips() {
    let frames = vec![
        Frame::Hello {
            instance: "work".to_owned(),
            model: "some-model".to_owned(),
            context_window: 128_000,
            thinking: Some("medium".to_owned()),
        },
        Frame::SessionOpened { info: info("s-1") },
        Frame::SessionClosed {
            id: "s-1".to_owned(),
        },
        Frame::Sessions {
            live: vec![info("s-1")],
            stored: vec![info("s-0")],
        },
        Frame::HistoryStart {
            id: "s-1".to_owned(),
        },
        Frame::HistoryEnd {
            id: "s-1".to_owned(),
        },
        Frame::TurnStarted,
        Frame::Text {
            text: "hello".to_owned(),
        },
        Frame::Thinking {
            text: "hmm".to_owned(),
        },
        Frame::ToolStreamStart {
            block: 1,
            name: "bash".to_owned(),
        },
        Frame::ToolStreamDelta { block: 1, bytes: 9 },
        Frame::ToolCall {
            id: "call-1".to_owned(),
            name: "bash".to_owned(),
            arguments: r#"{"command":"ls"}"#.to_owned(),
        },
        Frame::ToolProgress {
            id: "call-1".to_owned(),
            chunk: "a.txt\n".to_owned(),
        },
        Frame::ToolResult {
            id: "call-1".to_owned(),
            name: "bash".to_owned(),
            text: "a.txt".to_owned(),
            is_error: false,
            details: Some(serde_json::json!({ "status": 0 })),
        },
        Frame::TurnEnded {
            usage: Usage::default(),
            stop: StopReason::Stop,
            error: None,
        },
        Frame::RunEnded {
            stop: StopReason::Stop,
            turns: 2,
            error: None,
        },
        Frame::Notice {
            text: "a note".to_owned(),
        },
        Frame::Message {
            from: "cron: morning-review".to_owned(),
            text: "the build passed".to_owned(),
        },
        Frame::Prompt {
            text: "do the thing".to_owned(),
        },
        Frame::Heartbeat {
            at: "2026-08-11 09:00 -03".to_owned(),
            note: "look at your memory".to_owned(),
        },
        Frame::Confirm {
            id: 7,
            tool: "bash".to_owned(),
            summary: "rm -rf /".to_owned(),
            risk: Risk::Destructive,
            to: Some("telegram: 42".to_owned()),
            until: Some(Utc::now().trunc_subsecs(3)),
        },
        Frame::Settled { id: 3 },
        Frame::Deliver {
            key: "question:3".to_owned(),
            from: None,
            text: "bash waits".to_owned(),
            question: Some(Question {
                id: 3,
                tool: "bash".to_owned(),
                summary: "rm -rf /".to_owned(),
                risk: Risk::Destructive,
                until: Utc::now().trunc_subsecs(3),
            }),
        },
    ];

    for frame in frames {
        for envelope in [
            Envelope::daemon(frame.clone()),
            Envelope::from("s-1", frame.clone()),
        ] {
            let line = serde_json::to_string(&envelope).expect("write");
            assert!(!line.contains('\n'), "an envelope is one line: {line}");
            assert_eq!(
                serde_json::from_str::<Envelope>(&line).expect("read"),
                envelope,
                "{line}"
            );
        }
    }
}

#[test]
fn every_request_round_trips() {
    for request in [
        Request::Attach {
            channel: None,
            attachments: false,
            durable: false,
        },
        Request::Attach {
            channel: Some("telegram: 42".to_owned()),
            attachments: false,
            durable: false,
        },
        Request::Prompt {
            text: "hello".to_owned(),
            key: None,
            gather: false,
        },
        Request::Cancel,
        Request::Answer {
            id: 3,
            decision: Answer::AllowAlways,
        },
        Request::Watch {
            id: "s-1".to_owned(),
        },
        Request::Attach {
            channel: Some("telegram: 42".to_owned()),
            attachments: true,
            durable: true,
        },
        Request::Prompt {
            text: "hello".to_owned(),
            key: Some("telegram:7".to_owned()),
            gather: true,
        },
        Request::Recording {
            key: "telegram:8".to_owned(),
            file: "a-file".to_owned(),
        },
        Request::RecordingResult {
            key: "telegram:8".to_owned(),
            heard: Heard::Text("hello".to_owned()),
        },
        Request::RecordingResult {
            key: "telegram:8".to_owned(),
            heard: Heard::Error("no words in it".to_owned()),
        },
        Request::Sessions,
        Request::New,
    ] {
        let line = serde_json::to_string(&request).expect("write");
        assert_eq!(
            serde_json::from_str::<Request>(&line).expect("read"),
            request
        );
    }
}

#[test]
fn a_prompt_with_no_key_is_what_it_always_was() {
    let line = r#"{"kind":"prompt","text":"hello"}"#;
    let prompt = Request::prompt("hello");
    assert_eq!(serde_json::from_str::<Request>(line).expect("read"), prompt);
    assert_eq!(serde_json::to_string(&prompt).expect("write"), line);
}

#[test]
fn an_attach_with_nothing_to_say_is_still_an_attach() {
    // What a client written by hand sends, and what every version before the
    // channel sent. It has to keep working, or the protocol is not one.
    assert_eq!(
        serde_json::from_str::<Request>(r#"{"kind":"attach"}"#).expect("read"),
        Request::Attach {
            channel: None,
            attachments: false,
            durable: false
        }
    );
    // And nothing is added to it on the way out.
    assert_eq!(
        serde_json::to_string(&Request::Attach {
            channel: None,
            attachments: false,
            durable: false
        })
        .expect("write"),
        r#"{"kind":"attach"}"#
    );
}

#[test]
fn an_envelope_goes_to_the_terminals_looking_at_it() {
    let daemon = Envelope::daemon(Frame::TurnStarted);
    let mine = Envelope::from("s-1", Frame::TurnStarted);

    // The daemon's own frames go to everybody, whatever they are watching.
    assert!(daemon.is_for(None));
    assert!(daemon.is_for(Some("s-1")));
    assert!(daemon.is_for(Some("s-2")));

    // A conversation's frames go only to the terminals in it.
    assert!(mine.is_for(Some("s-1")));
    assert!(!mine.is_for(Some("s-2")));
    assert!(!mine.is_for(None));
}

#[test]
fn risk_survives_the_trip_both_ways() {
    for risk in [
        PermissionRisk::Read,
        PermissionRisk::Mutate,
        PermissionRisk::Destructive,
    ] {
        assert_eq!(PermissionRisk::from(Risk::from(risk)), risk);
    }
    assert_eq!(Decision::from(Answer::Allow), Decision::Allow);
    assert_eq!(Decision::from(Answer::AllowAlways), Decision::AllowAlways);
    assert_eq!(Decision::from(Answer::Deny), Decision::Deny);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_is_announced_and_can_ask() {
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");
    let (server, mut events) = Server::bind(&socket, None).expect("bind");

    // A probe connects and says nothing, so it opens no conversation.
    assert!(is_listening(&socket));
    let mut client = Client::connect(&socket).await.expect("connect");

    // The daemon hears that a terminal arrived, and opens a session for it.
    let Event::Opened { connection } = event(&mut events).await else {
        panic!("expected an opened event");
    };
    server.watch(connection, "s-1");

    client
        .send(&Request::Prompt {
            text: "hello".to_owned(),
            key: None,
            gather: false,
        })
        .await
        .expect("send");

    // What it asked for arrives with the session it was looking at.
    assert_eq!(
        event(&mut events).await,
        Event::Asked {
            connection,
            session: Some("s-1".to_owned()),
            request: Request::Prompt {
                text: "hello".to_owned(),
                key: None,
                gather: false
            },
        }
    );

    server.send(Envelope::from(
        "s-1",
        Frame::Text {
            text: "hi".to_owned(),
        },
    ));
    assert_eq!(
        next(&mut client).await,
        Envelope::from(
            "s-1",
            Frame::Text {
                text: "hi".to_owned()
            }
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attachment_goes_only_to_the_gateway_that_declared_support() {
    let temp = Temp::new("gateway-attachment");
    let socket = temp.path("gateway.sock");
    let (server, mut events) = Server::bind(&socket, None).expect("bind");
    let mut client = Client::connect_durable(&socket, "telegram: 42", true)
        .await
        .expect("connect");
    let Event::Opened { connection } = event(&mut events).await else {
        panic!("expected an opened event");
    };
    let sender = server
        .attachment_sender(connection)
        .expect("attachment sender");
    let sending = tokio::task::spawn_blocking(move || {
        sender.send("s-1", "report.txt".to_owned(), "aGVsbG8=".to_owned(), None)
    });

    let envelope = next(&mut client).await;
    assert_eq!(envelope.session.as_deref(), Some("s-1"));
    let Frame::Attachment { id, name, data, .. } = envelope.frame else {
        panic!("expected an attachment")
    };
    assert_eq!(name, "report.txt");
    assert_eq!(data, "aGVsbG8=");
    client
        .send(&Request::AttachmentResult { id, error: None })
        .await
        .expect("result");
    assert_eq!(sending.await.expect("join"), Ok(()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_that_leaves_is_reported() {
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");
    let (_server, mut events) = Server::bind(&socket, None).expect("bind");

    let client = Client::connect(&socket).await.expect("connect");
    let Event::Opened { connection } = event(&mut events).await else {
        panic!("expected an opened event");
    };

    // Which is what ends the session that terminal owned.
    drop(client);
    assert_eq!(event(&mut events).await, Event::Closed { connection });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn two_terminals_on_two_sessions_do_not_see_each_other() {
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");
    let (server, mut events) = Server::bind(&socket, None).expect("bind");

    let mut one = Client::connect(&socket).await.expect("connect");
    let Event::Opened { connection: first } = event(&mut events).await else {
        panic!("expected an opened event");
    };
    let mut two = Client::connect(&socket).await.expect("connect");
    let Event::Opened { connection: second } = event(&mut events).await else {
        panic!("expected an opened event");
    };

    server.watch(first, "s-1");
    server.watch(second, "s-2");

    server.send(Envelope::from(
        "s-2",
        Frame::Text {
            text: "for the second".to_owned(),
        },
    ));
    // The daemon's own frames reach everybody, so this is what the first
    // terminal sees next — and not the line above it.
    server.send(Envelope::daemon(Frame::Notice {
        text: "for everybody".to_owned(),
    }));

    assert_eq!(
        next(&mut one).await,
        Envelope::daemon(Frame::Notice {
            text: "for everybody".to_owned()
        })
    );
    assert_eq!(
        next(&mut two).await,
        Envelope::from(
            "s-2",
            Frame::Text {
                text: "for the second".to_owned()
            }
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_reply_reaches_one_terminal_and_not_the_others() {
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");
    let (server, mut events) = Server::bind(&socket, None).expect("bind");

    let mut one = Client::connect(&socket).await.expect("connect");
    let Event::Opened { connection: first } = event(&mut events).await else {
        panic!("expected an opened event");
    };
    let mut two = Client::connect(&socket).await.expect("connect");
    let Event::Opened { .. } = event(&mut events).await else {
        panic!("expected an opened event");
    };

    // A session list is an answer to one question somebody asked.
    server.reply(
        first,
        Envelope::daemon(Frame::Sessions {
            live: vec![info("s-1")],
            stored: Vec::new(),
        }),
    );
    server.send(Envelope::daemon(Frame::Notice {
        text: "for everybody".to_owned(),
    }));

    // A reply and a broadcast race each other, so this counts rather than
    // ordering: the first terminal gets both, in whichever order.
    let mut seen = vec![next(&mut one).await.frame, next(&mut one).await.frame];
    assert_eq!(
        seen.iter()
            .filter(|frame| matches!(frame, Frame::Sessions { .. }))
            .count(),
        1,
        "{seen:?}"
    );

    // The second terminal never sees the list — only what was for everybody.
    seen = vec![next(&mut two).await.frame];
    assert!(matches!(seen[0], Frame::Notice { .. }), "{seen:?}");
}

/// A store with one session in it, and what asks for the tools of that session.
fn asker(server: &Server, kind: &Kind, patience: Patience) -> (Arc<Store>, Arc<dyn Confirmer>) {
    let store = Arc::new(Store::open_in_memory().expect("store"));
    store
        .open_session(&SessionId::new("s-1"), kind)
        .expect("open");
    let confirmer = server.confirmer(store.clone(), patience);
    (store, confirmer)
}

/// Ask on a thread of its own, because asking blocks.
fn asks(confirmer: &Arc<dyn Confirmer>, command: &str) -> JoinHandle<Result<Decision, Blocked>> {
    let confirmer = confirmer.clone();
    let command = command.to_owned();
    tokio::task::spawn_blocking(move || {
        confirmer.consider(&Call {
            scope: Some("s-1"),
            id: "c1",
            tool: "bash",
            arguments: &serde_json::json!({ "command": command }).to_string(),
            summary: &command,
            risk: PermissionRisk::Destructive,
        })
    })
}

async fn said(asking: JoinHandle<Result<Decision, Blocked>>) -> Result<Decision, Blocked> {
    tokio::time::timeout(Duration::from_secs(10), asking)
        .await
        .expect("the tool is answered within ten seconds")
        .expect("join")
}

/// The next question a client is shown, as its id.
async fn question(client: &mut Client) -> u64 {
    loop {
        if let Frame::Confirm { id, .. } = next(client).await.frame {
            return id;
        }
    }
}

async fn notice(client: &mut Client) -> String {
    loop {
        if let Frame::Notice { text } = next(client).await.frame {
            return text;
        }
    }
}

async fn attach(
    socket: &std::path::Path,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<Event>,
    channel: Option<&str>,
    durable: bool,
) -> Client {
    let client = match channel {
        Some(channel) if durable => Client::connect_durable(socket, channel, false).await,
        channel => Client::connect_as(socket, channel).await,
    };
    while !matches!(event(events).await, Event::Opened { .. }) {}
    client.expect("connect")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tool_waits_for_the_terminal_that_answers_it() {
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");
    let (server, mut events) = Server::bind(&socket, None).expect("bind");
    let (store, confirmer) = asker(&server, &Kind::Resident, Patience::default());

    let mut client = attach(&socket, &mut events, None, false).await;
    let mut other = attach(&socket, &mut events, None, false).await;
    let asking = asks(&confirmer, "rm -rf /");

    // The question is the daemon's, not a conversation's: it reaches a terminal
    // that is watching nothing in particular.
    let envelope = next(&mut client).await;
    assert_eq!(envelope.session, None);
    let Frame::Confirm {
        id,
        tool,
        risk,
        until,
        ..
    } = envelope.frame
    else {
        panic!("expected a confirmation");
    };
    assert_eq!(tool, "bash");
    assert_eq!(risk, Risk::Destructive);
    assert_eq!(until, None, "the tool still waits");

    let answer = |decision| Request::Answer { id, decision };
    client.send(&answer(Answer::Deny)).await.expect("send");
    assert_eq!(said(asking).await, Ok(Decision::Deny));

    // The other terminal stops showing it, and is too late with its answer.
    assert_eq!(question(&mut other).await, id);
    assert_eq!(next(&mut other).await.frame, Frame::Settled { id });
    other.send(&answer(Answer::Allow)).await.expect("send");
    assert!(notice(&mut other).await.contains("answered already"));
    let kept = store.question(QuestionId::new(id)).expect("read");
    assert_eq!(kept.expect("it").state, QuestionState::Denied);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nobody_attached_is_nobody_to_wait_for() {
    // An unattended alate that allowed instead would be one that talks itself
    // into anything overnight.
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");
    let (server, mut events) = Server::bind(&socket, None).expect("bind");
    // The usual five minutes, which nobody here waits.
    let (store, confirmer) = asker(&server, &Kind::Resident, Patience::default());

    let blocked = said(asks(&confirmer, "rm -rf /")).await.expect_err("held");
    assert!(blocked.reason.contains("did not run"), "{}", blocked.reason);
    assert!(blocked.terminate, "and the run ends");
    let open = store.open_questions().expect("read");
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].state, QuestionState::Deferred);

    // Neither is a colony, nor a chat that is not asked.
    let mut colony = attach(&socket, &mut events, Some("colony: #general"), true).await;
    let _chat = attach(&socket, &mut events, Some("telegram: 42"), true).await;
    said(asks(&confirmer, "rm -rf /tmp"))
        .await
        .expect_err("held");

    // And a yes from a colony is no answer.
    let id = open[0].id;
    let allow = Request::Answer {
        id: id.get(),
        decision: Answer::Allow,
    };
    colony.send(&allow).await.expect("send");
    colony.send(&Request::Cancel).await.expect("send");
    while !matches!(
        event(&mut events).await,
        Event::Asked {
            request: Request::Cancel,
            ..
        }
    ) {}
    let kept = store.question(id).expect("read").expect("it");
    assert_eq!(kept.state, QuestionState::Deferred);
    // Nothing of all this was shown there.
    server.send(Envelope::daemon(Frame::Notice {
        text: "over".to_owned(),
    }));
    assert!(matches!(
        next(&mut colony).await.frame,
        Frame::Notice { .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_that_nobody_answers_in_time_is_kept() {
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");
    let (server, mut events) = Server::bind(&socket, None).expect("bind");
    let patience = Patience {
        live: Duration::from_millis(100),
        ..Patience::default()
    };
    let (store, confirmer) = asker(&server, &Kind::Resident, patience);
    let mut client = attach(&socket, &mut events, None, false).await;

    said(asks(&confirmer, "touch a")).await.expect_err("held");
    let live = question(&mut client).await;
    // Said again under the same id, and now it says until when.
    let again = next(&mut client).await.frame;
    let Frame::Confirm { id, until, .. } = again else {
        panic!("expected a confirmation, and got {again:?}");
    };
    assert_eq!(id, live);
    assert!(until.is_some());

    // The same call does not make a second question.
    let blocked = said(asks(&confirmer, "touch a")).await.expect_err("held");
    assert!(blocked.reason.contains("asked for the same call before"));
    assert_eq!(store.open_questions().expect("read").len(), 1);

    // An answer from now on is an event, and the second one is nothing.
    let allow = Request::Answer {
        id,
        decision: Answer::Allow,
    };
    client.send(&allow).await.expect("send");
    client.send(&allow).await.expect("send");
    assert!(notice(&mut client).await.contains("answered already"));
    assert_eq!(store.events().expect("events").len(), 1);

    // A button of before there was a store.
    let old = Request::Answer {
        id: 1,
        decision: Answer::Allow,
    };
    client.send(&old).await.expect("send");
    assert!(notice(&mut client).await.contains("no longer open"));
    assert_eq!(store.events().expect("events").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_happened_unattended_is_still_readable() {
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");
    let log = temp.path("alate.log");
    let (server, _events) = Server::bind(&socket, Some(&log)).expect("bind");

    server.send(Envelope::from(
        "s-1",
        Frame::Heartbeat {
            at: "2026-08-11 09:00 -03".to_owned(),
            note: "nobody was watching".to_owned(),
        },
    ));

    let text = std::fs::read_to_string(&log).expect("read");
    let envelope: Envelope = serde_json::from_str(text.trim()).expect("one envelope on one line");
    // Which conversation it belonged to is in the log too, so a day of them can
    // be told apart afterwards.
    assert_eq!(envelope.session.as_deref(), Some("s-1"));
    assert!(matches!(envelope.frame, Frame::Heartbeat { .. }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_socket_goes_when_the_server_does() {
    // A socket left behind is one that `attach` tries, fails on, and reports as
    // a daemon misbehaving rather than one that is not there.
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");

    let (server, _events) = Server::bind(&socket, None).expect("bind");
    assert!(socket.exists());
    drop(server);
    assert!(!socket.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_socket_nobody_is_behind_is_taken_over() {
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");
    std::fs::write(&socket, "left by a daemon that was killed").expect("write");

    let (_server, _events) = Server::bind(&socket, None).expect("bind");
    assert!(is_listening(&socket));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_socket_somebody_is_behind_is_not() {
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");

    let (_first, _events) = Server::bind(&socket, None).expect("bind");
    let Err(error) = Server::bind(&socket, None) else {
        panic!("two daemons must not serve one alate");
    };
    // The daemon turns this kind, and only this kind, into "already running".
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_path_too_long_to_be_a_socket_says_so() {
    // The kernel's own error names neither the limit nor the path, so a long
    // $APHID_HOME would otherwise be reported as a mystery — or, worse, as
    // another daemon already running.
    let temp = Temp::new("gateway");
    let socket = temp.path(&format!("{}.sock", "d".repeat(120)));

    let Err(error) = Server::bind(&socket, None) else {
        panic!("a path that long cannot be a socket");
    };
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("gateway.socket"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_is_known_by_what_it_says_it_is() {
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");
    let (server, mut events) = Server::bind(&socket, None).expect("bind");

    let _bot = Client::connect_as(&socket, Some("telegram: 42"))
        .await
        .expect("connect");
    let Event::Opened { connection: bot } = event(&mut events).await else {
        panic!("attached");
    };
    assert_eq!(server.channel(bot), Some("telegram: 42".to_owned()));

    // A terminal says nothing, and is nothing in particular.
    let _terminal = Client::connect(&socket).await.expect("connect");
    let Event::Opened {
        connection: terminal,
    } = event(&mut events).await
    else {
        panic!("attached");
    };
    assert_eq!(server.channel(terminal), None);

    // A connection nobody has heard of has nothing to say for itself.
    assert_eq!(server.channel(999), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_client_calls_itself_is_kept_whole_on_one_line() {
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");
    let (server, mut events) = Server::bind(&socket, None).expect("bind");

    // A name with a line end in it would break the list it is printed in. One
    // this long names a group of a colony, which nothing less of it finds.
    let awkward = format!("  bad\nname{}  ", "x".repeat(1000));
    let _client = Client::connect_as(&socket, Some(&awkward))
        .await
        .expect("connect");
    let Event::Opened { connection } = event(&mut events).await else {
        panic!("attached");
    };

    let said = server.channel(connection).expect("a name");
    assert_eq!(said, format!("badname{}", "x".repeat(193)));

    // A name of nothing at all is no name.
    let _empty = Client::connect_as(&socket, Some("   "))
        .await
        .expect("connect");
    let Event::Opened { connection } = event(&mut events).await else {
        panic!("attached");
    };
    assert_eq!(server.channel(connection), None);
}

// A directory resolves an address into a live conversation. These rules are the
// whole of what makes a job reach somebody after the daemon was restarted.

#[test]
fn an_address_finds_the_session_that_is_still_open() {
    let mut directory = Directory::default();
    directory.opened("s1", "telegram: 42");
    directory.opened("s2", "resident");

    let origin = Origin::new("s1", "telegram: 42");
    assert_eq!(directory.resolve(&origin), Some("s1".to_owned()));
}

#[test]
fn an_address_finds_the_same_name_when_the_session_is_gone() {
    let mut directory = Directory::default();
    // The chat reconnected after a restart: same name, new conversation.
    directory.opened("s9", "telegram: 42");

    let origin = Origin::new("s1", "telegram: 42");
    assert_eq!(directory.resolve(&origin), Some("s9".to_owned()));
}

#[test]
fn a_name_two_conversations_share_is_no_address() {
    let mut directory = Directory::default();
    directory.opened("s1", "attached");
    directory.opened("s2", "attached");

    // A terminal says nothing when it attaches, so several carry one word.
    // Guessing between them would put a job's report in a stranger's window.
    assert_eq!(directory.resolve(&Origin::new("gone", "attached")), None);
}

#[test]
fn a_conversation_that_closed_is_no_address() {
    let mut directory = Directory::default();
    directory.opened("s1", "telegram: 42");
    directory.closed("s1");

    assert_eq!(directory.resolve(&Origin::new("s1", "telegram: 42")), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_message_reaches_the_conversation_it_names_and_no_other() {
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");
    let (server, mut events) = Server::bind(&socket, None).expect("bind");
    let directory = server.directory();

    let mut chat = Client::connect(&socket).await.expect("connect");
    let Event::Opened { connection: first } = event(&mut events).await else {
        panic!("expected an opened event");
    };
    let mut other = Client::connect(&socket).await.expect("connect");
    let Event::Opened {
        connection: second, ..
    } = event(&mut events).await
    else {
        panic!("expected an opened event");
    };

    // Two conversations, each watched by one client, as the daemon would do it.
    server.watch(first, "s-chat");
    server.watch(second, "s-other");
    origin::write(&directory).opened("s-chat", "telegram: 42");
    origin::write(&directory).opened("s-other", "attached");

    let sent = server
        .publisher()
        .deliver(
            &Origin::new("s-chat", "telegram: 42"),
            "cron: morning-review",
            "the build passed",
        )
        .expect("delivered");
    assert_eq!(sent, 1);

    let envelope = next(&mut chat).await;
    assert_eq!(envelope.session.as_deref(), Some("s-chat"));
    assert_eq!(
        envelope.frame,
        Frame::Message {
            from: "cron: morning-review".to_owned(),
            text: "the build passed".to_owned(),
        }
    );

    // The other conversation is not shown somebody else's report.
    server.send(Envelope::daemon(Frame::Notice {
        text: "for everybody".to_owned(),
    }));
    assert!(
        matches!(next(&mut other).await.frame, Frame::Notice { .. }),
        "the second client saw the message meant for the first"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_message_nobody_would_read_is_not_a_delivery() {
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");
    let (server, _events) = Server::bind(&socket, None).expect("bind");
    let directory = server.directory();

    // An address that names nothing open.
    let error = server
        .publisher()
        .deliver(&Origin::new("s1", "telegram: 42"), "cron: nightly", "hello")
        .expect_err("nowhere to say it");
    assert!(error.contains("telegram: 42"), "{error}");

    // Open, and nobody watching it: a job's own session is like this, and so is
    // a resident conversation with no terminal on it.
    origin::write(&directory).opened("s1", "telegram: 42");
    let error = server
        .publisher()
        .deliver(&Origin::new("s1", "telegram: 42"), "cron: nightly", "hello")
        .expect_err("nobody to say it to");
    assert!(error.contains("nobody"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_client_that_fell_behind_still_gets_a_message_whole() {
    let temp = Temp::new("gateway");
    let socket = temp.path("gateway.sock");
    let (server, mut events) = Server::bind(&socket, None).expect("bind");
    let mut chat = Client::connect_durable(&socket, "telegram: 42", false)
        .await
        .expect("connect");
    let Event::Opened { connection } = event(&mut events).await else {
        panic!("expected an opened event");
    };
    assert_eq!(
        server.hand("telegram: 42", "early", None, "hello"),
        None,
        "it has not been greeted"
    );
    server.watch(connection, "s-chat");

    // Nobody reads, so the socket fills up and then the fan-out does.
    let words = "word ".repeat(200);
    for _ in 0..5_000 {
        server.send(Envelope::from(
            "s-chat",
            Frame::Text {
                text: words.clone(),
            },
        ));
    }
    let whole = words.repeat(50);
    assert_eq!(
        server.hand("telegram: 42", "reply:s-chat:m-1", None, &whole),
        Some(connection)
    );
    assert_eq!(server.hand("telegram: 7", "k", None, "hello"), None);

    let mut streamed = 0;
    let mut missed = false;
    let mut delivered = None;
    while delivered.is_none() || !missed {
        match next(&mut chat).await.frame {
            Frame::Text { .. } => streamed += 1,
            Frame::Notice { text } => missed |= text.contains("fell behind"),
            Frame::Deliver { text, .. } => delivered = Some(text),
            other => panic!("not expected: {other:?}"),
        }
    }
    assert!(streamed < 5_000);
    assert_eq!(delivered, Some(whole));
}
