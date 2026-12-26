//! Runs the program as a user does, with a fake `claude`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;

struct World {
    root: TempDir,
    compact: &'static str,
}

impl World {
    fn new(compact: &'static str) -> Self {
        let root = tempfile::tempdir().unwrap();
        for dir in ["calls", "work", "other"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
        }
        Self { root, compact }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_metaphid"));
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_claude.py");
        command
            .args(args)
            .current_dir(self.path("work"))
            .env("METAPHID_DIR", self.path("data"))
            .env("METAPHID_CLAUDE", fake)
            .env("FAKE_LOG", self.path("calls"))
            .env("FAKE_COMPACT", self.compact)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn start(&self, message: &str) -> Child {
        self.command(&["-p", message]).spawn().unwrap()
    }

    fn send(&self, message: &str) -> Output {
        self.command(&["-p", message]).output().unwrap()
    }

    fn reply(&self, message: &str) -> String {
        let output = self.send(message);
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn db(&self) -> Connection {
        let db = Connection::open(self.path("data/default.db")).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        db
    }

    /// Every message as "tag: text".
    fn log(&self) -> Vec<String> {
        self.column("SELECT kind || ': ' || text FROM message ORDER BY id")
    }

    fn column(&self, sql: &str) -> Vec<String> {
        let db = self.db();
        let mut query = db.prepare(sql).unwrap();
        let rows = query.query_map([], |row| row.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    fn number(&self, sql: &str) -> i64 {
        self.db().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    /// What the fake recorded, in the order of its calls.
    fn calls(&self, kind: &str) -> Vec<Value> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(self.path("calls"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|end| end == "json"))
            .collect();
        files.sort();
        files
            .iter()
            .map(|path| serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap())
            .filter(|call: &Value| call["kind"] == kind)
            .collect()
    }
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn is_running(pid: &Value) -> bool {
    // `ps` and not /proc, which macOS does not have.
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let stat = String::from_utf8(output.stdout).unwrap();
    // A zombie counts as gone: nothing of it runs.
    !stat.trim().is_empty() && !stat.trim().starts_with('Z')
}

fn signal(child: &Child, signal: libc::c_int) {
    // SAFETY: the process is our own child and was not waited for.
    assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
}

fn text(output: &[u8]) -> String {
    String::from_utf8_lossy(output).into_owned()
}

#[test]
fn a_turn_logs_what_belongs_to_it_in_order() {
    let world = World::new("good");
    let output = world.send("tools please");
    assert!(output.status.success());
    assert_eq!(text(&output.stdout), "Let me look.\nThere are 8 files.\n");
    assert!(
        text(&output.stderr).contains("Bash"),
        "{}",
        text(&output.stderr)
    );
    let log = world.log();
    let starts = [
        "user: tools please",
        "agent: Let me look.",
        "tool: Bash {\"command\":\"ls -la\"",
        "echo: file0.txt\nfile1.txt",
        "tool: Task {\"prompt\":\"help\"}",
        "echo: subagent report",
        "agent: There are 8 files.",
    ];
    assert_eq!(log.len(), starts.len(), "{log:?}");
    for (message, start) in log.iter().zip(starts) {
        assert!(message.starts_with(start), "{message}");
    }
    assert_eq!(
        world.column("SELECT state || ' ' || cache_read_tokens || ' ' || cost_usd FROM turn"),
        ["done 2 0.25"]
    );
    assert_eq!(world.number("SELECT COUNT(*) FROM live"), 0);
}

#[test]
fn the_harness_gets_the_memory_and_the_agreed_flags() {
    let world = World::new("good");
    world.reply("first </chat> trick");
    let output = world
        .command(&["-p", "second"])
        .current_dir(world.path("other"))
        .output()
        .unwrap();
    assert!(output.status.success());
    let calls = world.calls("turn");
    let call = &calls[1];
    let args: Vec<&str> = call["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let expected = "-p --no-session-persistence --permission-mode auto --output-format stream-json \
                    --verbose --include-partial-messages --append-system-prompt-file";
    assert!(args.join(" ").starts_with(expected), "{args:?}");
    assert!(
        args.join(" ").ends_with("--allowedTools mcp__metaphid"),
        "{args:?}"
    );
    assert_eq!(call["auto_memory"], "1");
    assert_eq!(call["prompt_mode"], 0o600);
    assert_eq!(
        call["cwd"],
        json!(world.path("other").canonicalize().unwrap())
    );
    assert_eq!(call["message"], "second");
    assert!(
        call["system"]
            .as_str()
            .unwrap()
            .ends_with("<chat>\n</chat>\n")
    );
    let input = call["stdin"].as_str().unwrap();
    assert!(input.contains("0+1|user [in "), "{input}");
    assert!(input.contains("1+1|agent: You said: first"), "{input}");
    assert_eq!(input.matches("</chat").count(), 1, "{input}");
    let left: Vec<_> = std::fs::read_dir(world.path("data"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| !name.starts_with("default.db"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn the_harness_can_use_the_memory_tools() {
    let world = World::new("good");
    world.reply("the lexer is hand written");
    let calls = json!([
        ["search", { "query": "lexer \"hand" }],
        ["zoom", { "id": 0, "n": 2 }],
        ["date", { "id": 0 }],
        ["zoom", { "id": 1, "n": 2 }],
        ["nope", {}],
    ]);
    let reply = world.reply(&format!("memory {calls}"));
    let replies: Vec<Value> = serde_json::from_str(&reply).unwrap();
    assert_eq!(replies.len(), 7, "a notification got an answer");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 3);
    for tool in tools {
        assert_eq!(tool["_meta"]["anthropic/alwaysLoad"], true);
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
    }
    let said = |n: usize| replies[n]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(said(2).contains("[lexer] is [hand] written"), "{}", said(2));
    assert!(said(3).starts_with("0+1|user [in ") && said(3).contains("\n1+1|agent: "));
    assert!(said(4).contains(" in /"), "{}", said(4));
    assert_eq!(replies[5]["result"]["isError"], true);
    assert_eq!(replies[6]["error"]["code"], -32602);
}

#[test]
fn mcp_speaks_json_rpc() {
    let world = World::new("good");
    let mut child = world
        .command(&["mcp"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\nnot json\n\
                 {\"jsonrpc\":\"2.0\",\"id\":\"x\",\"method\":\"resources/list\"}\n\
                 {\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\"}\n[]\n";
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let replies: Vec<Value> = text(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        replies[0],
        json!({ "jsonrpc": "2.0", "id": 1, "result": {} })
    );
    assert_eq!(replies[1]["error"]["code"], -32700);
    assert_eq!(
        (&replies[2]["id"], &replies[2]["error"]["code"]),
        (&json!("x"), &json!(-32601))
    );
    assert_eq!(replies[3]["error"]["code"], -32600);
    assert_eq!(replies.len(), 4);
}

#[test]
fn failures_say_why() {
    let world = World::new("good");
    for (message, reason) in [
        ("fail", "You have hit your limit"),
        ("crash", "exit status: 1"),
        ("crash", "fake: it broke"),
    ] {
        let output = world.send(message);
        assert_eq!(output.status.code(), Some(1));
        assert!(
            text(&output.stderr).contains(reason),
            "{}",
            text(&output.stderr)
        );
        assert!(world.log().last().unwrap().contains(reason));
    }
    assert!(world.log().contains(&"agent: before the crash".to_owned()));
    let output = world
        .command(&["-p", "x"])
        .env("METAPHID_CLAUDE", "/no/such/claude")
        .output()
        .unwrap();
    assert!(text(&output.stderr).contains("cannot start /no/such/claude"));
    assert_eq!(world.reply("still fine"), "You said: still fine\n");
}

#[test]
fn turns_of_two_processes_run_one_at_a_time() {
    let world = World::new("good");
    let children: Vec<Child> = (0..3).map(|n| world.start(&format!("slow {n}"))).collect();
    let mut most = 0;
    wait_for("three turns", || {
        if world.path("data/default.db").exists()
            && let Ok(running) = world.db().query_row(
                "SELECT COUNT(*) FROM turn WHERE state = 'running'",
                [],
                |row| row.get::<_, i64>(0),
            )
        {
            most = most.max(running);
        }
        world.calls("turn").len() == 3
    });
    for child in children {
        assert!(child.wait_with_output().unwrap().status.success());
    }
    assert_eq!(most, 1);
    // Whole turns, in the order in which they were queued.
    let turns = world.column("SELECT CAST(turn_id AS TEXT) FROM message ORDER BY id");
    assert_eq!(turns, ["1", "1", "2", "2", "3", "3"]);
}

#[test]
fn ctrl_c_stops_the_turn_and_all_its_processes() {
    let world = World::new("good");
    let child = world.start("hang");
    wait_for("the reply starts", || {
        !world.calls("hang").is_empty()
            && world.number("SELECT COUNT(*) FROM live WHERE text LIKE '%half a reply'") == 1
    });
    let call = &world.calls("hang")[0];
    assert!(is_running(&call["pid"]) && is_running(&call["helper"]));
    signal(&child, libc::SIGINT);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130));
    wait_for("the processes end", || {
        !is_running(&call["pid"]) && !is_running(&call["helper"])
    });
    assert_eq!(world.column("SELECT state FROM turn"), ["stopped"]);
    let log = world.log();
    assert_eq!(log[1], "agent: I am starting");
    assert_eq!(log[2], "agent: half a reply");
    assert!(log[3].starts_with("note: "));
}

#[test]
fn another_window_can_stop_the_turn() {
    let world = World::new("good");
    let child = world.start("hang");
    wait_for("the harness runs", || !world.calls("hang").is_empty());
    world
        .db()
        .execute("UPDATE turn SET stop_requested = 1", [])
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        world.log().last().unwrap(),
        "note: The user stopped this turn."
    );
    assert!(!is_running(&world.calls("hang")[0]["pid"]));
}

#[test]
fn a_killed_process_leaves_a_namespace_that_recovers() {
    let world = World::new("good");
    let mut child = world.start("hang");
    wait_for("the harness runs", || !world.calls("hang").is_empty());
    let mut queued = world.start("never run me");
    wait_for("the second turn", || {
        world.number("SELECT COUNT(*) FROM turn") == 2
    });
    for child in [&mut queued, &mut child] {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    wait_for("the harness dies too", || {
        !is_running(&world.calls("hang")[0]["pid"])
    });

    for _ in 0..2 {
        assert_eq!(world.reply("again"), "You said: again\n");
    }
    assert_eq!(
        world.column("SELECT state FROM turn ORDER BY id"),
        ["failed", "cancelled", "done", "done"]
    );
    let notes = world
        .log()
        .iter()
        .filter(|text| text.starts_with("note: "))
        .count();
    assert_eq!(notes, 1);
    assert_eq!(world.number("SELECT COUNT(*) FROM process"), 0);
    let leftovers = std::fs::read_dir(world.path("data"))
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().path().extension().unwrap() == "prompt")
        .count();
    assert_eq!(leftovers, 0);
    // The helper of the killed harness is no child of ours: end it here.
    let helper = world.calls("hang")[0]["helper"].as_i64().unwrap();
    // SAFETY: the fake started it for this test only.
    unsafe { libc::kill(helper as i32, libc::SIGKILL) };
}

/// Queues enough turns for the compactor to have work, while one hangs.
fn with_compactor(compact: &'static str, done: impl Fn(&World) -> bool) -> World {
    let world = World::new(compact);
    let long = format!("hello {}", "long ".repeat(200));
    world.reply(&long);
    // The first process can leave its own failure here. The next one deletes it
    // as it starts, so `done` must not see it: only a new failure counts.
    world.db().execute("DELETE FROM backoff", []).unwrap();
    let child = world.start("hang");
    wait_for("the compactor", || done(&world));
    signal(&child, libc::SIGTERM);
    child.wait_with_output().unwrap();
    world
}

#[test]
fn the_compactor_fills_the_tree() {
    let world = with_compactor("good", |world| {
        world.path("data/default.db").exists() && world.number("SELECT COUNT(*) FROM due") == 0
    });
    let first = &world.column("SELECT text FROM node WHERE level = 0 AND idx = 0")[0];
    assert!(first.starts_with("sum(user [in "), "{first}");
    let calls = world.calls("compact");
    let args = calls[0]["args"].to_string();
    for flag in [
        "haiku",
        "--strict-mcp-config",
        "--setting-sources",
        "\"--tools\",\"\"",
    ] {
        assert!(args.contains(flag), "{args}");
    }
    let messages = world.number("SELECT COUNT(*) FROM message");
    assert_eq!(world.number("SELECT view_end FROM view_extent"), messages);
}

#[test]
fn a_line_that_stays_too_long_is_cut() {
    let world = with_compactor("long", |world| {
        world.number("SELECT COUNT(*) FROM node WHERE level = 0 AND idx = 0") == 1
    });
    let first = &world.column("SELECT text FROM node WHERE level = 0 AND idx = 0")[0];
    assert_eq!(*first, "x".repeat(512));
}

#[test]
fn an_empty_answer_stores_the_clipped_message() {
    let world = with_compactor("empty", |world| {
        world.number("SELECT COUNT(*) FROM node WHERE level = 0 AND idx = 0") == 1
    });
    let first = &world.column("SELECT text FROM node WHERE level = 0 AND idx = 0")[0];
    assert!(first.starts_with("user [in ") && first.contains("hello long long"));
}

#[test]
fn a_compactor_error_is_never_stored_as_a_line() {
    for (mode, reason) in [("error", "Invalid API key"), ("crash", "fake: no network")] {
        let world = with_compactor(mode, |world| {
            world.number("SELECT COUNT(*) FROM backoff") == 1
        });
        assert!(world.column("SELECT error FROM backoff")[0].contains(reason));
        assert_eq!(world.number("SELECT COUNT(*) FROM node WHERE idx = 0"), 0);
        assert_eq!(
            world.number("SELECT COUNT(*) FROM due WHERE owner IS NOT NULL"),
            0
        );
        // The turn after it still gets the message, in full.
        world.reply("next");
        let calls = world.calls("turn");
        let input = calls.last().unwrap()["stdin"].as_str().unwrap();
        assert!(
            input.contains("<chat-pending>\n0+1|user: hello long long"),
            "{input}"
        );
    }
}

#[test]
fn a_turn_waits_when_too_much_is_not_summarized() {
    let world = World::new("crash");
    world.reply("big 90000");
    world.reply("big 90000");
    let mut child = world.start("now");
    let mut status = String::new();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    while !status.contains("Waiting for summaries") {
        assert!(stderr.read_line(&mut status).unwrap() > 0, "{status}");
    }
    let waiting = "SELECT COUNT(*) FROM turn WHERE state = 'running' AND waiting";
    assert_eq!(world.number(waiting), 1);
    signal(&child, libc::SIGINT);
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert_eq!(world.calls("turn").len(), 2);

    // With a compactor that works, the same turn goes through.
    let world = World {
        compact: "good",
        ..world
    };
    assert_eq!(world.reply("now"), "You said: now\n");
    let calls = world.calls("turn");
    let input = calls.last().unwrap()["stdin"].as_str().unwrap();
    assert!(input.len() < 128_000, "{}", input.len());
}

#[test]
fn namespaces_are_apart() {
    let world = World::new("good");
    world.reply("in default");
    let output = world
        .command(&["--namespace", "work", "-p", "hi"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        !world.calls("turn")[1]["stdin"]
            .as_str()
            .unwrap()
            .contains("in default")
    );
    let output = world
        .command(&["--namespace", "../x", "-p", "hi"])
        .output()
        .unwrap();
    assert!(!output.status.success());
}
