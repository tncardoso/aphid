# Gateway

The gateway is a Unix socket in the home of the alate. The daemon listens on it.
Each terminal that attaches is a client, and so is the
[Telegram](gateway/telegram.md) bot and the [colony](gateway/colony.md) bridge.

The gateway is the only door. Nothing that speaks to an alate has a way in that
is not this socket, which is why a new kind of client — a chat, a browser, a
program of your own — changes nothing in the daemon.

## The protocol

One JSON object for each line, in both directions. You can read it with `nc`,
and you can write another client for it.

Each line that the daemon sends holds a `kind`, and a `session` when the line
belongs to a conversation. A line with no `session` is the daemon speaking for
itself: the greeting, a heartbeat, a session list, a permission question.

A client sends `{"kind":"attach"}` first. The daemon then opens a session for it
and answers with `hello`. A program that only wants to know whether an alate is
awake connects and closes without sending anything, and no conversation is made
for it.

A client can also say what it is: `{"kind":"attach","channel":"telegram: 42"}`.
The name is what `/sessions` shows for that conversation, and what a message for
that client is sent to. The daemon removes line ends from it, and keeps 200
characters at most. A list of sessions shows the first 32. The field can be absent, and a client that does not send it is listed as `attached`.

## Durable clients

When a client detaches, its session closes and its work stops. A client that
comes back can ask for a different rule. It sends `"durable":true` with its
`channel`:

```json
{"kind":"attach","channel":"telegram: 42","durable":true}
```

The session of a durable client stays open while it has work, with or without a
connection. The next durable client with the same `channel` gets that session,
and `hello` names it. If the session has no work left, the client gets a new
one. This is also true after the alate starts again. `durable` has no effect
without a `channel`.

A follow-up that waits is work, also when its time is days ahead. Refer to
[Follow-ups](../alate.md#follow-ups).

If a durable client sends `new`, it does not go back to its old session. The
work there continues until it is complete, and then the session closes. Its
answers still come to the client.

## Messages that must arrive

A durable client does not have to collect the answer from the `text` frames. The
daemon writes each complete answer to `alate.db`, and sends it in one `deliver`
frame:

```json
{"kind":"deliver","key":"reply:20260811T090000-0000:a1b2","text":"Built."}
```

The client brings the text to its destination. It then answers with the same
`key`:

```json
{"kind":"delivered","key":"reply:20260811T090000-0000:a1b2"}
```

If the client could not do this, it adds an `error`. With `"permanent":true` the
daemon gives up immediately and says so in a notice. Without it, the daemon
sends the message again later. `retry_after` is the smallest time to wait, in
seconds.

The next message comes after the answer to this one. No answer in 60 seconds, or
a connection that closes, is a failed delivery. A message can come two times
with one `key`, so a client that remembers the key can answer without sending it
again. While the client is not attached, its messages wait. Refer to
[Messages that wait for delivery](../alate.md#messages-that-wait-for-delivery).

A client that has a `channel` and is not durable gets `message` frames, and does
not answer them. For such a client, a message is delivered when it is written to
the socket. If more than one client has the same `channel`, the newest one gets
the messages.

## Permission questions

A tool that needs permission gives a `confirm` frame. A client answers with the
`id` of the question:

```json
{"kind":"confirm","id":1786438800000000,"tool":"bash","summary":"make deploy","risk":"mutate","to":"telegram: 42"}
{"kind":"answer","id":1786438800000000,"decision":"allow"}
```

`confirm` goes to all clients, but not to a colony. `to` is the chat that the
question belongs to. A client that is a chat must ignore a question that is for
a different chat, or for none.

If nobody answers in time, the question is deferred. Refer to
[Permissions](../alate.md#permissions). The daemon then sends:

- a second `confirm` with the same `id` and with `until`, the time at which the
  question expires. This is for terminals and windows.
- a `deliver` frame with a `question`, to the durable client that `to` names. It
  goes through the same queue as the other messages, and the client answers it
  with `delivered`. `delivered` says that the question arrived. It does not
  answer the question.
  `text` is for a client that has no buttons.

```json
{"kind":"deliver","key":"question:1786438800000000","text":"bash waits for permission: make deploy","question":{"id":1786438800000000,"tool":"bash","summary":"make deploy","risk":"mutate","until":"2026-08-12T09:00:00Z"}}
```

A client that attaches gets a `confirm` for each open question. A durable client
gets only the ones that a call still waits for, because the others come in
`deliver`.

`settled` says that a question is no longer open: somebody answered it, it
expired, or its run ended. Remove it from the screen. If an answer comes too
late, the client that sent it gets a `notice` with the cause, and nothing runs.

An `id` is never used again, also after a restart. It is less than 2^53, so a
JSON number holds it exactly.

## Prompts that are safe

A client can give a prompt a `key`. The daemon writes the prompt to `alate.db`,
and then sends `accepted` with the same key to that connection. After
`accepted`, a crash does not lose the prompt.

If the client does not get `accepted`, it must send the prompt again with the
same key. A second prompt with a known key does not run again. The daemon only
sends `accepted` again. Make the key from the message that it is for, for example
`telegram:<update id>`. A key has 256 bytes at most.

If the daemon cannot accept a prompt, it sends a `notice` to that connection and
no `accepted`.

A `recording` is audio that the client can read. The daemon writes it down, sends
`accepted`, and then sends `recording` back to ask for the words. The client
answers with `recording_result`. If the client attaches again before it answered,
the daemon asks again. For this, the client must be durable.

## What a client sends

| Kind | Fields | Effect |
| --- | --- | --- |
| `attach` | `channel` (optional) | Say that this is a client, and open a session for it. |
| `attach` | `attachments` (optional) | Set this to `true` when the client can receive file attachments from the agent. |
| `attach` | `durable` (optional) | Set this to `true` when the client comes back for its work. Refer to [Durable clients](#durable-clients). |
| `prompt` | `text` | Say this to the agent, as if it were typed. During a run, it waits for the next one. |
| `prompt` | `key` (optional) | What identifies this prompt. Refer to [Prompts that are safe](#prompts-that-are-safe). |
| `prompt` | `gather` (optional) | Set this to `true` when more prompts come immediately after. The daemon waits two seconds and puts them in one run. |
| `recording` | `key`, `file` | Audio that this client can read. `file` is any text with which the client finds it again. |
| `recording_result` | `key`, `text` or `error` | The words in a recording, or why there are none. |
| `delivered` | `key` | The message in a `deliver` frame arrived. Refer to [Messages that must arrive](#messages-that-must-arrive). |
| `delivered` | `key`, `error`, `permanent` (optional), `retry_after` (optional) | It did not arrive, and why. |
| `cancel` | | Stop the run in flight. The prompts that wait then run. |
| `answer` | `id`, `decision` | Answer a `confirm`, or the `question` in a `deliver`. `allow`, `allow_always` or `deny`. Refer to [Permission questions](#permission-questions). |
| `attachment_result` | `id`, `error` (optional) | Confirm an attachment, or report why the gateway could not send it. |
| `watch` | `id` | Look at a different session, and replay it. With `<session>:<message>`, replay the newest branch under that message. |
| `sessions` | | Ask what sessions there are. |
| `tree` | | Ask for the sessions and their branches. |
| `fork` | `id` | Start a branch at `<session>:<message>`, in a new session. The connection then watches the new session. |
| `rename` | `id`, `text` | Give the name `text` to the branch that holds `<session>:<message>`. |
| `new` | | Open another session on this connection. |

A request needs no session on it. A connection has one session that it watches,
and each request is about that one. `watch` is what changes it.

`sessions` does not name every session there has ever been: the answer holds the
open ones and the 20 most recent stored ones, because a client prints the answer
in a list. `watch` still finds an older session by its id, or by the start of
one.

## What the daemon sends

| Kind | Fields | Meaning |
| --- | --- | --- |
| `hello` | `instance`, `model`, `context_window`, `thinking` | The first frame. What this alate is. |
| `session_opened` | `info` | A session started. Sent to everybody. |
| `session_closed` | `id` | A session ended, and sends nothing more. |
| `sessions` | `live`, `stored` | The answer to `sessions`, to the connection that asked. `live` holds every session that is open; `stored` holds the 20 most recent on disk. |
| `history_start` | `id` | A replay starts. What is drawn for this session is old. |
| `history_end` | `id` | The replay is complete. What comes now is live. |
| `tree` | `sessions` | The answer to `tree`, to the connection that asked. Each item has `id`, `live` and `view`: the turns of the session and how they branch. |
| `prefill` | `text` | A prompt for the input box of this client. A `fork` at a prompt sends it. |
| `turn_started` | | A turn started. |
| `text` | `text` | Text from the model. |
| `thinking` | `text` | Reasoning from the model. |
| `tool_stream_start` | `block`, `name` | A tool call opened, and its arguments still arrive. |
| `tool_stream_delta` | `block`, `bytes` | More of those arguments arrived. |
| `tool_call` | `id`, `name`, `arguments` | A tool call, complete and committed. |
| `tool_progress` | `id`, `chunk` | Partial output of a tool. |
| `tool_result` | `id`, `name`, `text`, `is_error`, `details` | A tool completed. |
| `accepted` | `key` | The prompt or the recording with this key is on the disk. This goes only to the client that sent it. |
| `recording` | `key`, `file` | Read this recording, and answer with `recording_result`. This goes only to the client that brought it. |
| `deliver` | `key`, `text`, `from` (optional), `question` (optional) | Bring this message to its destination, and answer with `delivered`. `from` names the job that spoke. `question` is a permission question to show. This goes only to a durable client. |
| `attachment` | `id`, `name`, `data`, `caption` | A Base64 file for an attachment-capable client. This goes only to that client. |
| `turn_ended` | `usage`, `stop`, `error` | A turn is complete. |
| `run_ended` | `stop`, `turns`, `error` | The run stopped. |
| `notice` | `text` | Something a plugin wants seen. |
| `message` | `from`, `text` | A message from another conversation, delivered into this one. `from` names the session that spoke. |
| `prompt` | `text` | A prompt went to the agent. Echoed to everybody in that session. A follow-up is echoed when it runs, in a `<follow_up>` tag. |
| `heartbeat` | `at`, `note` | The alate woke on its own. |
| `confirm` | `id`, `tool`, `summary`, `risk`, `to` (optional), `until` (optional) | A tool needs permission. The first answer decides. Refer to [Permission questions](#permission-questions). |
| `settled` | `id` | That question is no longer open. |

A client sees the frames of the session it watches, and the frames of the daemon
itself. Two terminals on two sessions thus do not draw each other's replies.

## Watching a different session

To change what it watches, a client sends `{"kind":"watch","id":"..."}`. The
daemon replays that session between `history_start` and `history_end`, whether
the session runs now or ended long ago.

There is no store of recent frames. What a client missed is in the transcript,
which is what `watch` reads — so what it gets back cannot disagree with what
happened.

Some kinds are not replayed: `confirm`, `settled`, `attachment`, `accepted`, `recording`,
`deliver`, `hello`, `sessions`, `tree`, `prefill`, `history_start` and `history_end`. A
question that was answered an hour ago must not open a window over the new
client, and the others are addressed to one connection and not to a
conversation.

## Branches

A session is a tree of messages, as in [aphid](../aphid.md#the-session-tree).
The address of a message is `<session>:<message>`.

`fork` opens a new session that continues the branch at that message. At a
prompt, the branch starts before the prompt, and the daemon sends the prompt
back in a `prefill` frame. At an answer that ends its turn, the branch starts
after the answer. The new session writes to the same file as the session it
came from. Its id is the address it started at. If the source session runs
now, the daemon refuses the fork.

`watch` with an address shows a branch, but it does not continue it. To
continue a branch, fork it.

## The log

Each line is also written to `alate.log` in the home. Read the hours when nobody
watched with `jq`:

```console
$ jq -r 'select(.kind == "heartbeat") | .at + "  " + .note' alate.log
$ jq -r 'select(.session == "20260811T090000-0000") | .text // empty' alate.log
```

This file is the frames, and not the log of the program. For the log of the
program, refer to [Logs](../alate.md#logs).

## The socket

The socket permits only its owner to read and write it. Anything that can
connect can make the agent run commands, so the permissions of the file are the
whole of the access control.

The gateway needs a Unix socket, so `aphid alate` does not work on Windows.

A socket file that no daemon is behind is removed and made again. Two daemons
cannot serve one alate: the second one stops and says so.

`gateway.socket` in `alate.json` moves the file. It is `gateway.sock` in the
home when absent.

## The clients

| Client | What it is |
| --- | --- |
| [CLI](gateway/cli.md) | `aphid alate attach`. A terminal on the alate. |
| [Window](gateway/gui.md) | `aphid alate gui`. A window on the alate, on the desktop. |
| [Telegram](gateway/telegram.md) | A bot. Each chat is a conversation. |
| [Colony](gateway/colony.md) | A bridge to other agents. Each group is a conversation. |
