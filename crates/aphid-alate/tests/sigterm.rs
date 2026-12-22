//! An alate that a service manager stops in the middle of a run.
//!
//! A file of its own, and one test in it: the signal goes to the whole
//! process, and every daemon in it stops.

mod common;

use std::process::Command;
use std::time::Duration;

use aphid_agent::testing::{Turn, scripted};
use aphid_alate::config::{Config, Heartbeat, Permissions};
use aphid_alate::daemon::{self, Options};
use aphid_alate::home::Home;
use aphid_alate::store::{EventState, RunState, Store};
use aphid_core::Model;
use aphid_core::catalog::ModelEntry;
use common::Temp;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_that_is_told_to_stop_is_left_for_the_next_process() {
    let temp = Temp::new("sigterm");
    let home = Home::open_in(&temp.root, "test").expect("open");
    let sandbox = home.sandbox_file();
    std::fs::create_dir_all(sandbox.parent().expect("parent")).expect("dirs");
    std::fs::write(&sandbox, r#"{"version":1,"enabled":false}"#).expect("write");
    std::fs::write(
        home.cron_file(),
        r#"{"version":1,"entries":[{"name":"sweep","schedule":"0 0 1 1 *",
            "prompt":"Sweep the yard.","last":"2020-01-01T00:00:00Z"}]}"#,
    )
    .expect("write");
    let entry: ModelEntry = serde_json::from_value(serde_json::json!({
        "id": "test-model",
        "base_url": "http://localhost:8080/v1",
        "context_window": 32768,
        "max_tokens": 4096,
    }))
    .expect("a valid entry");
    let (stream_fn, _script) = scripted([Turn::call(
        "c1",
        "bash",
        r#"{"command":"echo reached >> reached; sleep 300"}"#,
    )]);
    let daemon = tokio::spawn(daemon::run(Options {
        home: home.clone(),
        config: Config {
            permissions: Permissions::Allow,
            heartbeat: Heartbeat {
                every: "off".to_owned(),
                prompt: None,
            },
            ..Config::default()
        },
        model: Some(Model::try_from(&entry).expect("a valid model")),
        stream_fn: Some(stream_fn),
        sessions_dir: temp.path("sessions"),
    }));

    let limit = Duration::from_secs(20);
    tokio::time::timeout(limit, async {
        while !home.root().join("reached").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the tool runs");
    let sent = Command::new("kill")
        .args(["-TERM", &std::process::id().to_string()])
        .status()
        .expect("kill");
    assert!(sent.success());
    tokio::time::timeout(limit, daemon)
        .await
        .expect("it stops")
        .expect("no panic")
        .expect("and it stops well");

    let store = Store::open(&home.database()).expect("the store");
    let events = store.events().expect("events");
    let EventState::Claimed { run } = events[0].state else {
        panic!("still claimed: {events:?}");
    };
    let run = store.run(run).expect("read").expect("the run");
    assert_eq!(run.state, RunState::Running);
    // The tool was not told that somebody cancelled it: nobody did.
    let file = aphid_code::session::resolve(&temp.path("sessions"), run.session.as_str())
        .expect("the session")
        .path;
    let contents = aphid_code::session::read(&file).expect("read");
    let last = contents.records.last().expect("a record");
    assert_eq!(last.role, aphid_core::Role::Assistant);
}
