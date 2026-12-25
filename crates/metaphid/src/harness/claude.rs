use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Event, Harness, Outcome, Session, Step, TurnInput};
use crate::child::ChildGroup;
use crate::turn::Usage;

pub const MEMORY_SERVER: &str = "metaphid";
const OWN_TOOLS: &str = "mcp__metaphid__";

const STOP_GRACE: Duration = Duration::from_secs(2);
/// How long the CLI may take to exit once it gave its result or closed stdout.
const EXIT_GRACE: Duration = Duration::from_secs(10);
/// How long to read on after the CLI exits: something it left running may
/// hold its stdout open for ever.
const DRAIN: Duration = Duration::from_millis(500);

/// Claude Code, through its command line.
#[derive(Debug, Clone)]
pub struct Claude {
    binary: PathBuf,
}

impl Claude {
    pub fn new(binary: PathBuf) -> Self {
        Self { binary }
    }

    pub fn from_env() -> Self {
        let binary = std::env::var_os("METAPHID_CLAUDE").filter(|value| !value.is_empty());
        Self::new(binary.map_or_else(|| "claude".into(), PathBuf::from))
    }

    fn command(&self, cwd: &Path) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .current_dir(cwd)
            .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
            .args(["-p", "--no-session-persistence"]);
        command
    }

    /// One answer of a small model, without tools or the user's setup. An
    /// error means that there was no answer; a refusal is an empty answer.
    pub fn complete(&self, ask: &Completion, cancelled: &dyn Fn() -> bool) -> Result<String> {
        let mut command = self.command(ask.cwd);
        command
            .args(["--model", ask.model, "--effort", "low", "--tools", ""])
            .args(["--system-prompt", ask.system])
            .args(["--strict-mcp-config", "--setting-sources", ""])
            .args(["--output-format", "json"]);
        let (mut child, mut stdout) = ChildGroup::spawn(&mut command, ask.input.to_owned())?;
        let (send, output) = channel();
        std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = stdout.read_to_end(&mut text);
            let _ = send.send(text);
        });
        let deadline = Instant::now() + ask.timeout;
        let output = loop {
            match output.recv_timeout(Duration::from_millis(50)) {
                Ok(output) => break output,
                Err(RecvTimeoutError::Disconnected) => bail!("the output reader stopped"),
                Err(RecvTimeoutError::Timeout) if cancelled() => bail!("cancelled"),
                Err(RecvTimeoutError::Timeout) if Instant::now() > deadline => {
                    bail!("no answer in {} s", ask.timeout.as_secs())
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        };
        let status = child.wait_until(Instant::now() + EXIT_GRACE)?;
        let Ok(result) = serde_json::from_slice::<RawResult>(&output) else {
            bail!("{}", exit_reason(status, &child.stderr_tail()));
        };
        if result.stop_reason.as_deref() == Some("refusal") {
            return Ok(String::new());
        }
        match result.outcome().error {
            Some(error) => bail!("{error}"),
            None => Ok(result.result.unwrap_or_default()),
        }
    }
}

pub struct Completion<'a> {
    pub model: &'a str,
    pub system: &'a str,
    pub input: &'a str,
    pub cwd: &'a Path,
    pub timeout: Duration,
}

impl Harness for Claude {
    fn start(&self, input: TurnInput) -> Result<Box<dyn Session>> {
        if !input.cwd.is_dir() {
            bail!("the directory {} does not exist", input.cwd.display());
        }
        let prompt = PromptFile::write(input.scratch, &input.system)?;
        let env: serde_json::Map<String, Value> = input
            .memory
            .env
            .into_iter()
            .map(|(name, value)| (name, value.into()))
            .collect();
        let servers = json!({ "mcpServers": { MEMORY_SERVER: {
            "command": input.memory.command,
            "args": input.memory.args,
            "env": env,
        } } });
        let mut command = self.command(&input.cwd);
        command
            .args(["--permission-mode", "auto"])
            .args(["--output-format", "stream-json", "--verbose"])
            .arg("--include-partial-messages")
            .arg("--append-system-prompt-file")
            .arg(&prompt.0)
            .args(["--mcp-config", &servers.to_string()])
            .args(["--allowedTools", "mcp__metaphid"]);
        let (child, stdout) = ChildGroup::spawn(&mut command, input.message)?;
        let (send, output) = channel();
        std::thread::spawn(move || {
            let mut parser = Parser::default();
            let mut stdout = BufReader::new(stdout);
            let mut line = Vec::new();
            while let Ok(1..) = stdout.read_until(b'\n', &mut line) {
                for parsed in parser.line(&line) {
                    if send.send(parsed).is_err() {
                        return;
                    }
                }
                line.clear();
            }
        });
        Ok(Box::new(ClaudeSession {
            child,
            output,
            result: None,
            exited: None,
            _prompt: prompt,
        }))
    }
}

struct PromptFile(PathBuf);

impl PromptFile {
    fn write(path: PathBuf, text: &str) -> Result<Self> {
        let _ = std::fs::remove_file(&path);
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("cannot write {}", path.display()))?;
        let this = Self(path);
        file.write_all(text.as_bytes())?;
        Ok(this)
    }
}

impl Drop for PromptFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct ClaudeSession {
    child: ChildGroup,
    output: Receiver<Parsed>,
    result: Option<Outcome>,
    /// When the CLI was first seen to have exited or given its result.
    exited: Option<Instant>,
    _prompt: PromptFile,
}

impl ClaudeSession {
    fn finish(&mut self) -> Result<Step> {
        let status = self.child.wait_until(Instant::now() + EXIT_GRACE)?;
        if status.is_none() {
            self.child.terminate(STOP_GRACE);
        }
        let failed = status.is_some_and(|status| !status.success());
        let outcome = match self.result.take() {
            Some(outcome) if outcome.error.is_some() || !failed => outcome,
            Some(outcome) => Outcome {
                error: Some(exit_reason(status, &self.child.stderr_tail())),
                ..outcome
            },
            None => Outcome {
                usage: None,
                error: Some(exit_reason(status, &self.child.stderr_tail())),
            },
        };
        Ok(Step::Ended(outcome))
    }
}

impl Session for ClaudeSession {
    fn step(&mut self, timeout: Duration) -> Result<Step> {
        match self.output.recv_timeout(timeout) {
            Ok(Parsed::Event(event)) => Ok(Step::Event(event)),
            Ok(Parsed::Result(outcome)) => {
                self.result = Some(outcome);
                Ok(Step::Idle)
            }
            Err(RecvTimeoutError::Disconnected) => self.finish(),
            Err(RecvTimeoutError::Timeout) => {
                let exited = self.child.try_wait()?.is_some();
                if !exited && self.result.is_none() {
                    return Ok(Step::Idle);
                }
                let since = *self.exited.get_or_insert_with(Instant::now);
                let grace = if exited { DRAIN } else { EXIT_GRACE };
                if since.elapsed() < grace {
                    return Ok(Step::Idle);
                }
                self.finish()
            }
        }
    }

    fn stop(&mut self) {
        self.child.terminate(STOP_GRACE);
    }
}

fn exit_reason(status: Option<ExitStatus>, stderr: &str) -> String {
    let status = match status {
        Some(status) => format!("Claude Code ended without a result ({status})"),
        None => "Claude Code gave no result".to_owned(),
    };
    if stderr.is_empty() {
        status
    } else {
        format!("{status}: {stderr}")
    }
}

#[derive(Debug, PartialEq)]
enum Parsed {
    Event(Event),
    Result(Outcome),
}

/// Turns lines of the CLI's event stream into events. It leaves out thinking,
/// what subagents do, and the calls of our own memory tools.
#[derive(Default)]
struct Parser {
    own_calls: HashSet<String>,
}

impl Parser {
    fn line(&mut self, line: &[u8]) -> Vec<Parsed> {
        let Ok(raw) = serde_json::from_slice::<RawLine>(line) else {
            return Vec::new();
        };
        let events = match raw {
            RawLine::Result(result) => return vec![Parsed::Result(result.outcome())],
            RawLine::StreamEvent {
                event,
                parent_tool_use_id: None,
            } => partial(event).into_iter().collect(),
            RawLine::Assistant {
                message,
                parent_tool_use_id: None,
                error: None,
            } => message
                .content
                .into_iter()
                .filter_map(|block| self.assistant(block))
                .collect(),
            RawLine::User {
                message,
                parent_tool_use_id: None,
            } => self.tool_results(message.content),
            RawLine::StreamEvent { .. }
            | RawLine::Assistant { .. }
            | RawLine::User { .. }
            | RawLine::Other => Vec::new(),
        };
        events.into_iter().map(Parsed::Event).collect()
    }

    fn assistant(&mut self, block: RawBlock) -> Option<Event> {
        match block {
            RawBlock::Text { text } if !text.trim().is_empty() => Some(Event::Text(text)),
            RawBlock::ToolUse { id, name, .. } if name.starts_with(OWN_TOOLS) => {
                self.own_calls.insert(id);
                None
            }
            RawBlock::ToolUse { name, input, .. } => Some(Event::ToolCall {
                name,
                input: input.to_string(),
            }),
            RawBlock::Text { .. } | RawBlock::ToolResult { .. } | RawBlock::Other => None,
        }
    }

    fn tool_results(&mut self, content: RawContent) -> Vec<Event> {
        let RawContent::Blocks(blocks) = content else {
            return Vec::new();
        };
        blocks
            .into_iter()
            .filter_map(|block| match block {
                RawBlock::ToolResult {
                    tool_use_id,
                    content,
                } if !self.own_calls.remove(&tool_use_id) => {
                    Some(Event::ToolResult(content.map_or_else(String::new, text_of)))
                }
                RawBlock::Text { .. }
                | RawBlock::ToolUse { .. }
                | RawBlock::ToolResult { .. }
                | RawBlock::Other => None,
            })
            .collect()
    }
}

fn partial(event: RawStream) -> Option<Event> {
    match event {
        RawStream::ContentBlockDelta {
            delta: RawDelta::TextDelta { text },
        } => Some(Event::TextDelta(text)),
        RawStream::ContentBlockStart {
            content_block: RawBlock::ToolUse { name, .. },
        } if !name.starts_with(OWN_TOOLS) => Some(Event::ToolStarted(name)),
        RawStream::ContentBlockDelta {
            delta: RawDelta::Other,
        }
        | RawStream::ContentBlockStart { .. }
        | RawStream::Other => None,
    }
}

fn text_of(content: RawContent) -> String {
    match content {
        RawContent::Text(text) => text,
        RawContent::Blocks(blocks) => {
            let parts: Vec<String> = blocks
                .into_iter()
                .map(|block| match block {
                    RawBlock::Text { text } => text,
                    RawBlock::ToolUse { .. } | RawBlock::ToolResult { .. } | RawBlock::Other => {
                        "[not text]".to_owned()
                    }
                })
                .collect();
            parts.join("\n")
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RawLine {
    StreamEvent {
        event: RawStream,
        parent_tool_use_id: Option<String>,
    },
    Assistant {
        message: RawAssistant,
        parent_tool_use_id: Option<String>,
        /// Set when the CLI words an API error as a reply. The result has it too.
        error: Option<Value>,
    },
    User {
        message: RawUser,
        parent_tool_use_id: Option<String>,
    },
    Result(RawResult),
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct RawAssistant {
    content: Vec<RawBlock>,
}

#[derive(Deserialize)]
struct RawUser {
    content: RawContent,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawContent {
    Text(String),
    Blocks(Vec<RawBlock>),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RawBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        #[serde(default)]
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: Option<RawContent>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RawStream {
    ContentBlockStart {
        content_block: RawBlock,
    },
    ContentBlockDelta {
        delta: RawDelta,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RawDelta {
    TextDelta {
        text: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct RawResult {
    #[serde(default)]
    is_error: bool,
    subtype: Option<String>,
    result: Option<String>,
    #[serde(default)]
    errors: Vec<String>,
    stop_reason: Option<String>,
    usage: Option<RawUsage>,
    total_cost_usd: Option<f64>,
}

#[derive(Deserialize)]
#[serde(default)]
#[derive(Default)]
struct RawUsage {
    input_tokens: i64,
    cache_read_input_tokens: i64,
    cache_creation_input_tokens: i64,
    output_tokens: i64,
}

impl RawResult {
    fn outcome(&self) -> Outcome {
        let error = self.is_error.then(|| {
            let said = self.result.iter().chain(&self.errors);
            let said: Vec<&str> = said
                .map(|text| text.trim())
                .filter(|text| !text.is_empty())
                .collect();
            if said.is_empty() {
                format!(
                    "Claude Code reported {}",
                    self.subtype.as_deref().unwrap_or("an error")
                )
            } else {
                said.join("; ")
            }
        });
        let usage = self.usage.as_ref().map(|usage| Usage {
            input_tokens: usage.input_tokens,
            cache_read_tokens: usage.cache_read_input_tokens,
            cache_write_tokens: usage.cache_creation_input_tokens,
            output_tokens: usage.output_tokens,
            cost_usd: self.total_cost_usd.unwrap_or_default(),
        });
        Outcome { usage, error }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(lines: &[&str]) -> Vec<Parsed> {
        let mut parser = Parser::default();
        lines
            .iter()
            .flat_map(|line| parser.line(line.as_bytes()))
            .collect()
    }

    #[test]
    fn keeps_order_and_leaves_out_what_is_not_the_turns() {
        let parsed = parse(&[
            r#"{"type":"system","subtype":"init","tools":["Bash"]}"#,
            "not json",
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hm"}},"parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}},"parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"sub"}},"parent_tool_use_id":"t9"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hm"},{"type":"text","text":"Hello"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]},"parent_tool_use_id":null}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"mcp__metaphid__zoom","input":{"id":0,"n":1}}]},"parent_tool_use_id":null}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"secret"},{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"a.txt"},{"type":"image","source":{}}]}]},"parent_tool_use_id":null}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"sub"}]},"parent_tool_use_id":"t9"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"API Error"}]},"parent_tool_use_id":null,"error":"rate_limit"}"#,
            r#"{"type":"brand_new","x":1}"#,
        ]);
        let expected = [
            Event::TextDelta("Hel".into()),
            Event::Text("Hello".into()),
            Event::ToolCall {
                name: "Bash".into(),
                input: r#"{"command":"ls"}"#.into(),
            },
            Event::ToolResult("a.txt\n[not text]".into()),
        ];
        assert_eq!(parsed, expected.map(Parsed::Event));
    }

    #[test]
    fn reads_the_result() {
        let parsed = parse(&[
            r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{"input_tokens":4,"cache_creation_input_tokens":15056,"cache_read_input_tokens":31701,"output_tokens":113},"total_cost_usd":0.5}"#,
            r#"{"type":"result","subtype":"error_max_turns","is_error":true}"#,
        ]);
        let Parsed::Result(good) = &parsed[0] else {
            panic!()
        };
        assert_eq!(good.error, None);
        assert_eq!(good.usage.unwrap().cache_read_tokens, 31701);
        let Parsed::Result(bad) = &parsed[1] else {
            panic!()
        };
        assert_eq!(
            bad.error.as_deref(),
            Some("Claude Code reported error_max_turns")
        );
    }
}
