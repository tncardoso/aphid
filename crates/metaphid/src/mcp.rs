use std::io::{BufRead, Write};

use anyhow::Result;
use jiff::{Timestamp, tz::TimeZone};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::log::{self, MessageId};
use crate::store::Store;
use crate::text::flat;
use crate::tree::{self, Node};

const PAGE_CHARS: usize = 30_000;
const PROTOCOL: &str = "2025-06-18";
const DEFAULT_HITS: u32 = 10;
const MAX_HITS: u32 = 30;

#[derive(Deserialize)]
struct Request {
    /// Absent in a notification.
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
struct Call {
    name: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Deserialize)]
struct Zoom {
    id: i64,
    n: i64,
    #[serde(default)]
    at: usize,
}

#[derive(Deserialize)]
struct Date {
    id: i64,
}

#[derive(Deserialize)]
struct Search {
    query: String,
    limit: Option<u32>,
}

struct RpcError {
    code: i64,
    message: String,
}

/// Serves the memory tools as JSON-RPC, one message a line, until the input ends.
pub fn serve(store: &mut Store, input: impl BufRead, mut output: impl Write) -> Result<()> {
    for line in input.split(b'\n') {
        let line = line?;
        if line.trim_ascii().is_empty() {
            continue;
        }
        if let Some(reply) = answer(store, &line) {
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }
    Ok(())
}

fn answer(store: &mut Store, line: &[u8]) -> Option<Value> {
    let failure = |id: Value, code: i64, message: String| json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } });
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return Some(failure(Value::Null, -32700, "not JSON".to_owned()));
    };
    let Ok(request) = serde_json::from_value::<Request>(value) else {
        return Some(failure(Value::Null, -32600, "not a request".to_owned()));
    };
    let id = request.id?;
    Some(match handle(store, &request.method, request.params) {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(error) => failure(id, error.code, error.message),
    })
}

fn handle(store: &mut Store, method: &str, params: Value) -> Result<Value, RpcError> {
    match method {
        "initialize" => Ok(json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or(PROTOCOL),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "metaphid", "version": env!("CARGO_PKG_VERSION") },
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => call(store, params),
        _ => Err(RpcError {
            code: -32601,
            message: format!("no method {method}"),
        }),
    }
}

fn tools() -> Value {
    let tool = |name: &str, description: &str, schema: Value| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": schema,
            "annotations": { "readOnlyHint": true },
            // Without this, Claude Code hides the tool until it is searched for.
            "_meta": { "anthropic/alwaysLoad": true },
        })
    };
    let id = json!({ "type": "integer", "minimum": 0, "description": "Message id" });
    json!([
        tool(
            "zoom",
            "Open line id+n of your memory into the two lines under it. With n = 1, get \
             message id in full; a long one comes in pages.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "minimum": 0, "description": "First message of the line" },
                    "n": { "type": "integer", "minimum": 1, "description": "Messages in the line: a power of 2" },
                    "at": { "type": "integer", "minimum": 0, "description": "With n = 1: the character to start from" },
                },
                "required": ["id", "n"],
            }),
        ),
        tool(
            "date",
            "Get the local date and time of message id, and its working directory.",
            json!({ "type": "object", "properties": { "id": id }, "required": ["id"] }),
        ),
        tool(
            "search",
            "Find messages of the whole chat that contain every word of the query, best match \
             first. Use it when no line of the view leads to what you need.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_HITS, "description": "Default 10" },
                },
                "required": ["query"],
            }),
        ),
    ])
}

fn call(store: &mut Store, params: Value) -> Result<Value, RpcError> {
    let invalid = |error: serde_json::Error| RpcError {
        code: -32602,
        message: error.to_string(),
    };
    let call: Call = serde_json::from_value(params).map_err(invalid)?;
    let result = store.read(|tx| match call.name.as_str() {
        "zoom" => zoom(tx, serde_json::from_value(call.arguments)?).map(Some),
        "date" => date(tx, serde_json::from_value(call.arguments)?).map(Some),
        "search" => search(tx, serde_json::from_value(call.arguments)?).map(Some),
        _ => Ok(None),
    });
    let (text, is_error) = match result {
        Ok(Some(text)) => (text, false),
        Ok(None) => {
            return Err(RpcError {
                code: -32602,
                message: format!("no tool {}", call.name),
            });
        }
        Err(error) => (format!("{error:#}"), true),
    };
    Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }))
}

fn zoom(conn: &Connection, zoom: Zoom) -> Result<String> {
    let count = log::count(conn)?;
    let node = Node::at(zoom.id, zoom.n)
        .filter(|node| zoom.id < count && zoom.n <= count && node.end() <= count);
    let Some(node) = node else {
        let roots: Vec<String> = roots(count).iter().map(Node::to_string).collect();
        anyhow::bail!(
            "no line {}+{}: n is a power of 2 and id a multiple of n. The largest lines are: {}",
            zoom.id,
            zoom.n,
            roots.join(", ")
        );
    };
    match node.children() {
        None => page(conn, MessageId(zoom.id), zoom.at),
        Some(children) => {
            let lines: Vec<String> = children
                .into_iter()
                .map(|child| {
                    let text = tree::line(conn, child)?;
                    let text = text.as_deref().unwrap_or("(not summarized yet)");
                    Ok(format!("{child}|{text}"))
                })
                .collect::<Result<_>>()?;
            Ok(lines.join("\n"))
        }
    }
}

/// The largest complete nodes that cover the log.
fn roots(count: i64) -> Vec<Node> {
    let mut roots = Vec::new();
    let mut start = 0;
    while start < count {
        let len = 1 << (count - start).ilog2();
        roots.extend(Node::at(start, len));
        start += len;
    }
    roots
}

fn message(conn: &Connection, id: MessageId) -> Result<log::Message> {
    match log::get(conn, id)? {
        Some(message) => Ok(message),
        None => anyhow::bail!(
            "no message {id}: the log has {} messages",
            log::count(conn)?
        ),
    }
}

fn page(conn: &Connection, id: MessageId, at: usize) -> Result<String> {
    let message = message(conn, id)?;
    let total = message.text.chars().count();
    if at > 0 && at >= total {
        anyhow::bail!("message {id} has {total} characters");
    }
    let page: String = message.text.chars().skip(at).take(PAGE_CHARS).collect();
    let next = at + PAGE_CHARS;
    let more = if next < total {
        format!("\n[characters {at} to {next} of {total}; go on with zoom({id}, 1, at={next})]")
    } else {
        String::new()
    };
    Ok(format!("{id}+1|{}: {page}{more}", message.kind.tag()))
}

pub fn local_time(ms: i64) -> String {
    Timestamp::from_millisecond(ms).map_or_else(
        |_| "unknown time".to_owned(),
        |time| {
            let zoned = time.to_zoned_datetime(TimeZone::system());
            zoned.strftime("%Y-%m-%d %H:%M:%S").to_string()
        },
    )
}

fn date(conn: &Connection, date: Date) -> Result<String> {
    let message = message(conn, MessageId(date.id))?;
    Ok(format!(
        "{} in {}",
        local_time(message.created_at),
        message.cwd
    ))
}

fn search(conn: &Connection, search: Search) -> Result<String> {
    let limit = search.limit.unwrap_or(DEFAULT_HITS).clamp(1, MAX_HITS);
    let hits = log::search(conn, &search.query, limit)?;
    if hits.is_empty() {
        return Ok("No message contains all these words. Try fewer or other words.".to_owned());
    }
    let lines: Vec<String> = hits
        .iter()
        .map(|hit| {
            let (kind, time) = (hit.kind.tag(), local_time(hit.created_at));
            format!("{}+1|{kind} ({time}): {}", hit.id, flat(&hit.snippet))
        })
        .collect();
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testing::{TestStore, store};

    fn ask(test: &mut TestStore, name: &str, arguments: Value) -> (String, bool) {
        let result = call(
            &mut test.store,
            json!({ "name": name, "arguments": arguments }),
        );
        let Ok(result) = result else {
            panic!("a protocol error")
        };
        let text = result["content"][0]["text"].as_str().unwrap().to_owned();
        (text, result["isError"].as_bool().unwrap())
    }

    #[test]
    fn zoom_opens_lines_down_to_messages() {
        let mut test = store();
        for n in 0..3 {
            test.say(&format!("m{n}"));
        }
        test.say(&"x".repeat(600));
        let zoom = |id: i64, n: i64| json!({ "id": id, "n": n });
        let ok = |text: &str| (text.to_owned(), false);
        assert_eq!(
            ask(&mut test, "zoom", zoom(0, 2)),
            ok("0+1|user [in /w]: m0\n1+1|user: m1")
        );
        assert_eq!(
            ask(&mut test, "zoom", zoom(0, 4)),
            ok("0+2|user [in /w]: m0 user: m1\n2+2|(not summarized yet)")
        );
        assert_eq!(ask(&mut test, "zoom", zoom(1, 1)), ok("1+1|user: m1"));
        for (id, n) in [
            (1, 2),
            (0, 3),
            (0, 8),
            (9, 1),
            (-1, 1),
            (0, 0),
            (i64::MAX, 1),
            (0, 1 << 62),
        ] {
            let (text, is_error) = ask(&mut test, "zoom", zoom(id, n));
            assert!(is_error && text.ends_with("lines are: 0+4"), "{text}");
        }
        assert!(ask(&mut test, "zoom", json!({ "id": "x" })).1);
    }

    #[test]
    fn long_messages_come_in_pages() {
        let mut test = store();
        test.say(&format!("{}END", "é".repeat(PAGE_CHARS)));
        let (first, _) = ask(&mut test, "zoom", json!({ "id": 0, "n": 1 }));
        assert!(
            first.ends_with("go on with zoom(0, 1, at=30000)]"),
            "{}",
            &first[first.len() - 80..]
        );
        let (rest, _) = ask(&mut test, "zoom", json!({ "id": 0, "n": 1, "at": 30_000 }));
        assert_eq!(rest, "0+1|user: END");
        assert!(ask(&mut test, "zoom", json!({ "id": 0, "n": 1, "at": 99_999 })).1);
    }

    #[test]
    fn roots_cover_the_log() {
        let names: Vec<String> = roots(13).iter().map(Node::to_string).collect();
        assert_eq!(names, ["0+8", "8+4", "12+1"]);
        assert!(roots(0).is_empty());
    }
}
