# Alate — the live agent

An alate is the winged form of an aphid. It is the form that leaves the plant
and lives away from it.

The coding agent starts in a repository, does the work you ask for, and forgets
everything when you close the terminal. An alate is different in five ways:

- It has a **home directory** that it owns. The home is also its workspace.
- It has a **memory**. What it learns in one session, it knows in the next.
- It has a **heartbeat**. It wakes on a clock and looks at what it has.
- It has a **crontab**. It can schedule a prompt to run at a time, in a
  conversation of its own. It can also come back to a conversation one time.
- It has a **[gateway](alate/gateway.md)**. You attach a terminal to it, and you
  detach again. The agent continues either way.

The agent itself is the same agent. The tools, the instruction files, the
sessions and the plugins all work as they do in the [coding
agent](aphid.md).

```console
$ aphid alate run --name work        # one terminal
$ aphid alate attach --name work     # another, whenever you want it
$ aphid alate gui --name work        # or a window, on the desktop
```

[CLI](alate/gateway/cli.md) gives the commands that start an alate and the
terminal that attaches to one, and [Window](alate/gateway/gui.md) the one that
puts it on your desktop. This chapter gives what an alate *is*: its home,
its configuration, its memory, its clock and its gate.

## Sessions

An alate has more than one conversation at a time. Each is a **session**: one
context, one transcript, one file in `~/.aphid/sessions`. Sessions run at the
same time, so a job that starts at nine does not wait for you to stop typing.

Three things make a session, and each ends differently:

| Kind | Made when | Ends when |
| --- | --- | --- |
| resident | The alate starts. | Never. It stops with the alate. |
| attached | A client attaches. | That client detaches. For a bridge, when its work is also complete. |
| cron | A job comes due. | Its run ends. It stays open while the run waits for a new attempt, or while a follow-up or a permission question waits. |

The **resident** session is where the heartbeat wakes. It keeps its context all
day, which is what makes an alate resident and not new every quarter of an hour.
Give it the work that must continue after you close the terminal.

An **attached** session is yours, and it ends with your terminal. A run still in
progress is stopped, and the prompts that wait are cancelled. This is
deliberate: it keeps a day of attaching and detaching from filling the alate
with conversations nobody returns to.

The Telegram bot and the colony bridge are different. They come back under the
same name, so their work continues without them. Refer to [Work that is not
lost](#work-that-is-not-lost).

A terminal is not the only client that can attach. A client can say what it is
when it attaches, and the session list then shows that in place of `attached`. A
chat on the Telegram bot is listed as `telegram: <chat id>`, and a channel in a
colony as `colony: #general`, so a list of conversations tells you where each
one is being had.

A **cron** session starts empty each time. It cannot see what you are saying,
and you cannot see it in your own window — but the memory is shared, so a job
can write a fact that you recall an hour later, and it can say one thing out
loud in the conversation that scheduled it. Refer to [Cron](#cron).

A chat on the Telegram bot is attached from the moment the alate starts, and not
only once somebody writes to it. That is what gives a job at three in the
morning somewhere to report to; the cost is a conversation in `/sessions` for
each allowed chat, whether or not anybody is using it.

What sessions share is everything that is *the alate* and not a conversation:
the memory, the crontab, the plugins, the model and the permission gate.

A session that ended still has its transcript. Ending a session loses the
context, never the record. `/session <id>` opens any of them, including the ones
that finished last week.

A client that connects opens a session, so a window that reconnects after the
daemon was restarted is in a new conversation and says so.

## Work that is not lost

Each reason to run is an **event**: a prompt, a chat message, a mention, a
heartbeat, a job that is due, a follow-up, a late answer to a permission
question, or a `prompt` from a plugin. The alate writes each event to `alate.db`
before it does anything with it. A **run** is one period of
work in one session. It starts with one or more events.

**One run at a time.** A session does one run at a time. Different sessions run
at the same time. An event that arrives during a run waits. When the run ends,
all the events that wait in that session become one prompt.

**Cancel.** `cancel` stops only the run in progress. The events that wait then
start the next run.

### After a stop

If the alate stops during a run, the next start continues that run in the same
session:

- If the agent did not see the prompt, the alate gives the prompt again.
- If a tool did not return, the agent is told that the call was interrupted. It
  is also told to check the result before it runs the tool again. The alate does
  not run the tool again by itself.
- If the answer was complete, the alate only records that the run is complete.

The alate starts a run three times at most. After that it gives up, and says so
in a notice.

A chat and the resident session go back to their old session only when that
session has work left. If not, they start a new one. A permission question that
waits for an answer is work. A terminal does not come
back to its session, so the alate cancels the work of a terminal that was
attached at the stop. A follow-up that waits is work, also when its time is days
ahead. The alate does not cancel the follow-ups of a terminal. Refer to
[Follow-ups](#follow-ups).

The alate waits up to five seconds for a chat to attach again before it
continues the work of that chat.

### Messages that wait for delivery

The alate writes each message that somebody must get to `alate.db` before it
sends it. These are:

- each answer in a Telegram chat, and the error when a run fails
- each `send_message` from a job to a Telegram chat, to a terminal with a name,
  or to a colony
- each `colony_send`
- each permission question that a chat did not answer in time. Refer to
  [Permissions](#permissions)

If the chat, the terminal or the colony is not there, the message waits. The
alate sends the messages for one destination in order, one at a time. A
destination that does not answer does not stop the others.

If a delivery fails, the alate tries again after five seconds. It then waits
longer after each failure, up to ten minutes. It gives up after seven days, or
immediately if the destination refuses the message for a permanent cause, such
as a bot that was blocked. It then says so in a notice.

If the alate stops immediately after it sends a message, it can send the message
again at the next start. Thus you can see a message two times, but you do not
lose it.

The text that a terminal shows during a run is live, and does not wait. The
transcript has all of it.

### When the model provider fails

If a job, a follow-up, a heartbeat, a colony message or a late answer to a
permission question fails because of the provider, the alate tries the run again
after one minute, and then after five minutes. After three attempts it gives up,
and says so in a notice.

If you write in a conversation while its run waits for a new attempt, that
attempt starts immediately. It is one of the three. Your message runs after it.

If a person or a plugin asked, the alate does not try again. The error is shown,
and you decide.

### `alate.db`

`alate.db` is a SQLite database. The alate removes the records of completed work
and of messages that were sent after 30 days. It keeps the records of work and
messages that failed. The transcripts and
`alate.log` are separate, and the alate does not remove them.

If `alate.db` is damaged, or a newer aphid wrote it, the alate does not start.
The message gives the file and the cause. To start with no record of old work,
stop the alate and move the file and its `-wal` and `-shm` files away.

## The home directory

Each instance has one directory:

```
~/.aphid/alate/<name>/
  alate.json      the configuration
  AGENTS.md       the instructions this alate always carries
  HEARTBEAT.md    what to say when it wakes itself
  memory/         the facts, as markdown
  cron.json       the jobs it has scheduled
  state.json      when the heartbeat last woke
  alate.db        its work, its messages and its open permission questions
  gateway.sock    the socket that clients attach to
  alate.log       each frame the gateway sent
  .aphid/
    skills/       skills for this alate
    plugins/      Rhai plugins for this alate
    sessions/     the transcripts
```

The directory is made when you first run the instance.

The home is also the workspace of the agent. Two results follow:

- `read`, `write` and `edit` can touch only this directory. To let the agent
  work somewhere different, set `workspace` in `alate.json`.
- `AGENTS.md`, `.aphid/skills`, `.agents/skills` and `.aphid/plugins` are found
  in the usual way, because they are in the usual place.

The `bash` tool is not limited to the home. This is true of the coding agent
also.

## Sandbox

Alate runs each `bash` command and each plugin `exec` command in a sandbox.
The sandbox can write only to the workspace. It can read the system files that
the command needs to run, but it cannot see your other home directories. It
also has its own process list, temporary files and home directory.

The sandbox uses Bubblewrap on Linux. Bubblewrap must be installed and the
system must allow user namespaces. Alate refuses to start when it cannot make
the sandbox. This is deliberate: a warning would make a resident agent run
with more access than its configuration says.

The policy is outside the agent workspace, so the agent cannot give itself more
access:

```text
~/.aphid/alate/.sandbox/<name>.json
```

An absent file gives the strict default. This example allows a toolchain to be
read and one directory to be changed:

```json
{
  "version": 1,
  "enabled": true,
  "network": "host",
  "read_only": ["/opt/toolchain"],
  "read_write": ["/var/tmp/alate-output"],
  "host_environment": ["DEPLOY_TOKEN"]
}
```

Paths must be absolute and exist when Alate starts. `network` is `host` by
default. Set it to `none` to remove the network from commands and plugin HTTP
calls. It does not remove the model or gateway network of Alate itself.

On a system without Bubblewrap, or on macOS, set `enabled` to `false` in this
file to run without a sandbox. This is an explicit opt-out.

`alate.json` can set variables for sandboxed commands:

```json
{
  "environment": {
    "MODE": "production",
    "TOKEN": "${DEPLOY_TOKEN}"
  }
}
```

A complete `${NAME}` value copies the host variable named `NAME`. The name must
be in `host_environment` in the sandbox policy. `$${NAME}` writes the literal
text `${NAME}`. Values do not expand inside larger strings and do not expand
again. A missing allowed host variable stops Alate at start.

A name can hold letters, digits, dot, dash and underscore. It cannot start with
a dot, and it cannot hold a path separator. These rules keep `--name` inside the
root directory.

## `alate.json`

Each field has a default. An absent file, and an empty file, give the defaults.

```json
{
  "version": 1,
  "model": null,
  "thinking": "medium",
  "workspace": null,
  "permissions": "ask",
  "heartbeat": { "every": "15m", "prompt": null },
  "memory": { "recall": 5 },
  "gateway": { "socket": null, "attachment_limit": 20971520, "telegram": null, "colony": null },
  "environment": {}
}
```

| Field | Effect |
| --- | --- |
| `model` | The model, by the name `aphid model list` shows. The first configured model when absent. An alate with no configured model fails and says to run `aphid models add`. |
| `thinking` | `off`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max`. |
| `workspace` | Where the agent works. The home when absent. |
| `permissions` | `ask`, `allow` or `deny`. See [Permissions](#permissions). |
| `heartbeat.every` | The time between wakes: `30s`, `15m`, `2h`, `1d`. Use `off` for none. |
| `heartbeat.prompt` | What to say on a wake. See [The heartbeat](#the-heartbeat). |
| `memory.recall` | The quantity of facts offered for each prompt. Use `0` for none. |
| `gateway.socket` | The socket file. `gateway.sock` in the home when absent. |
| `gateway.attachment_limit` | The largest file, in bytes, an attachment-capable gateway can receive. It is 20 MiB when absent. Set `0` to turn attachments off. |
| `gateway.telegram` | A Telegram bot on the gateway. No bot when absent. See [Telegram](alate/gateway/telegram.md). |
| `gateway.colony` | A colony on the gateway. No colony when absent. See [Colony](alate/gateway/colony.md). |
| `environment` | Literal variables for sandboxed commands. `${NAME}` copies an allowed host variable. See [Sandbox](#sandbox). |

A file with a higher `version` than this build understands is refused by name.
This prevents a new file from being read as an old one.

## The memory

The memory is a set of facts. A fact is one short sentence. Each fact belongs to
a path, such as `/projects/aphid` or `/people/thiago`.

The facts are markdown files in the home. The path `/projects/aphid` is the file
`memory/projects/aphid.md`:

```markdown
# /projects/aphid

- 2026-08-11 — The plugin API stays as small as it can be.
- 2026-08-11 — Docs are written in ASD-STE100.
```

You can read these files with `cat`, search them with `grep`, and change them
with an editor. The agent can also read and change them with its own file tools,
because they are in its workspace. A memory that only the agent can open is a
memory that nobody can check.

### The two tools

| Tool | Effect |
| --- | --- |
| `remember` | Write one fact under one path. A path is made the first time it is used. |
| `recall` | Search the memory. With no query, it gives the newest facts. |

### Recall that you do not ask for

Before each prompt, the alate searches its memory with the words of the prompt.
It puts the best `memory.recall` facts in front of the model as a system note.
The facts are never put in the message of the person who spoke. The model can
always see which words came from the memory and which came from you.

Recall gives more weight to a word that is rare in the memory than to a word
that is common in it. Facts that answer equally well come back newest first.

The paths, but not the facts, are in the system prompt. The agent sees which
subjects exist, and calls `recall` for what is in them.

### Size

There is no index. The memory reads all of its files for each search. For the
hundreds of facts that one agent writes, this takes a fraction of a millisecond.
A memory of tens of thousands of facts needs a database, and this is not one.

## The heartbeat

The heartbeat is a pulse at a fixed interval. `heartbeat.every` sets it: `15m`,
`2h`, `30s`, or `off` for none. The first wake comes one interval after the
alate starts.

It wakes in the **resident** session, so the alate comes back to a conversation
that remembers this morning. A wake does not happen while that session is
already running or has an event that is due, and missed wakes do not collect.

What the alate hears is, in order:

1. `heartbeat.prompt` from `alate.json`;
2. `HEARTBEAT.md` in the home;
3. a standard line, which tells it to look at its memory and either act or stop.

Every attached terminal sees the wake, whichever conversation it is looking at.

Use the heartbeat for "look around and see". Use [cron](#cron) for anything that
must happen at a particular time, one time or again and again.

## Cron

The alate schedules its own work with the `cron` tool. A **job** runs again and
again, on a schedule. A **follow-up** runs one time. Each has a name, a time and
a prompt.

| Argument | Effect |
| --- | --- |
| `name` | Which job or follow-up. A name that exists is replaced. |
| `schedule` | For a job: five fields, in local time. Use `off` to remove a job or a follow-up. |
| `at` | For a follow-up: a local date and time, or a wait such as `+2h`. |
| `prompt` | What to do. |

Each call gives `schedule` or `at`, and not both. A call with no arguments lists
the jobs and the follow-ups. One name cannot be a job and a follow-up at the
same time: the tool refuses the second one.

A job runs in a session of its own, which starts empty. The prompt must
therefore hold everything the job needs: the session that runs it does not
remember the conversation that scheduled it.

The jobs are in `cron.json` in the home. You can edit that file yourself.

```json
{
  "version": 1,
  "entries": [
    {
      "name": "morning-review",
      "schedule": "0 9 * * *",
      "prompt": "Read yesterday's notes and tell me what is still open.",
      "origin": {
        "session": "20260810T201400-0007",
        "label": "telegram: 42"
      },
      "since": "2026-08-10T20:14:00-03:00",
      "last": "2026-08-11T09:00:00-03:00"
    }
  ]
}
```

### Follow-ups

Use a follow-up for something that happens one time, such as "look at the deploy
in two hours":

| `at` | When it runs |
| --- | --- |
| `2026-12-24 09:00` | At that local time. |
| `+30m`, `+2h`, `+3d` | After that wait. |

The tool answers with the local time that it understood. It refuses a time that
is past, and a time more than one year ahead.

A follow-up runs **in the session that made it**, so the agent remembers the
conversation. The agent is told that the prompt is a follow-up and not the words
of a person. If the session has a run in progress at that time, the follow-up
waits for the end of the run.

A follow-up is in `alate.db` and not in `cron.json`. It stays there when the
alate stops:

- After a restart, a chat goes back to the session that has the follow-up.
- If the time went past while the alate was stopped, the follow-up runs at the
  next start.
- If you start a new conversation with `/new`, the old one stays open until the
  follow-up has run.
- If you detach the terminal that made it, or the alate stops while that
  terminal is attached, the session closes. The follow-up then runs in a new
  session, like a job. That session starts empty, and it answers with
  `send_message`.

`cancel` does not remove a follow-up. To remove one, ask the agent for it. The
heartbeat continues while a follow-up waits.

An alate can hold 64 jobs and 64 follow-ups. If you write a job in `cron.json`
under the name of a follow-up that waits, both run. The `cron` tool then uses
that name for both: `off` removes the two of them.

### Answering back

Nobody is watching a job's own session, so what it says there reaches its
transcript and no person. To reach one it has a `send_message` tool, which says
one thing in **the conversation the job was scheduled in** — a Telegram chat, a
colony channel, a terminal, the resident conversation. That conversation is
`origin` on the job, written when the job was written, and the tool takes only
the words: a job cannot choose somewhere else to write.

The tool is not gated by `permissions`. The destination is not the agent's to
pick, and a question at three in the morning would hold the message until
somebody woke up.

A conversation is found again by its name. A Telegram chat, a window and a
colony channel each have one. The message goes there when the destination can
get it, which can be after the job ended. Refer to [Messages that wait for
delivery](#messages-that-wait-for-delivery). The tool waits up to five seconds.
It then tells the job that the message was said, that the message is kept, or
why the message was refused.

A terminal that gave no name when it attached is listed as `attached`, and
several of them carry that one word. `aphid alate attach` is such a terminal. A
job scheduled from there is answered while the terminal is there. After it
closes, nothing tells those terminals apart. The job then gets a failed tool
call, and can write what it found to the memory instead.

### The schedule

Five fields, as in Vixie cron: minute, hour, day of month, month, day of week.
Seconds are not accepted; a pattern with six fields is refused, and the message
says so.

```
0 9 * * *          every day at 09:00
*/15 * * * *       every 15 minutes
0 9 * * MON-FRI    at 09:00 on the days of work
0 3 1 * *          at 03:00 on the first day of each month
```

**The times are local.** `0 9 * * *` is nine in the morning where the machine
is, not nine UTC.

A new job waits for the first time its schedule names **after you write it**.
`since` records that moment. A job written at 20:00 for `0 9 * * *` runs at
09:00 the next morning, and not at once. Writing over a job that exists starts
its clock again in the same way.

A job that goes past while the alate is stopped runs **one time** when the alate
comes back. A daily job and a week of stopped time make one run, not seven.

A job has one run at a time. If the job comes due again during its run, one
occurrence waits and then runs. The alate skips the others. If you remove a job,
the occurrence that waits does not run.

If the alate stops during the run of a job, the run continues at the next start.
Refer to [Work that is not lost](#work-that-is-not-lost).

The names of the jobs and the follow-ups, their times and their prompts are in
the system prompt, so the alate knows what it already told itself to do.

## Permissions

`permissions` in `alate.json` controls the `bash`, `write` and `edit` tools.

| Value | Effect |
| --- | --- |
| `ask` | Ask you. The first answer decides. |
| `allow` | Permit each call. |
| `deny` | Refuse each call. |

A command that only reads, such as `ls`, does not need permission.

**With `ask`, no call that needs permission runs without an answer from a
person.** Time does not permit a call, and an alate that nobody watches does not
permit one either. The one exception is yours to make: a plugin that you install
can answer for you.

These get the question:

- each terminal and each window that is attached, whichever conversation it
  shows
- the Telegram chat of the conversation that asks. For a job, this is the chat
  that scheduled it.

A colony never gets a question, and cannot answer one. The question shows the
full call: the command, or the file and what the agent writes to it.

### A question that nobody answers immediately

The call waits five minutes for an answer. If nobody is there to answer, it does
not wait. The question is then **deferred**:

1. The call does not run. The agent is told that the call waits for approval,
   and its run ends.
2. The question stays open for 24 hours. The chat gets it as a message. A
   terminal or a window that attaches later shows it.
3. The conversation continues. You can write to the agent, and the next run of a
   job is not held up.

| Your answer | Result |
| --- | --- |
| Allow | The alate runs the call that you saw, one time. The agent gets the result. |
| Allow always | The same. The alate also does not ask again for the same command, or for a change to the same file, until it stops. |
| Deny | The call does not run. The agent is told. |
| No answer in 24 hours | The call does not run. The agent is told. |

**Allow** is for that call only. If the agent asks for the same call while the
question is open, there is no second question. An answer to a question that is
no longer open does nothing, and you are told so.

A call that you approve late can still be stopped:

- The plugins see the call again, and a plugin can refuse it. If a plugin changes
  the arguments, the call does not run.
- If `permissions` is `deny` when you answer, the call does not run.

The deferred question of a chat or a job stays open when the alate stops. If the
alate stops before it starts the call that you approved, it runs the call at the
next start. If it stops during that call, it does not run the call again. The
agent is told that the result is not known, and that it must check.

A question closes without an answer in these conditions:

- You cancel the run while the call waits for the answer.
- The alate stops while the call waits for the answer. The agent can then ask
  again.
- The session closes. This occurs when you detach the terminal of that session,
  and also when the alate stops while that terminal is attached.

`send_attachment` is different. Its question is not deferred. If nobody answers
in five minutes, the file is not sent.

## Plugins and skills

Rhai plugins in `<home>/.aphid/plugins` load when the alate starts. They are not
gated by a trust question: there is no terminal to ask at, and the home is a
directory that you made for this agent.

A plugin that calls `prompt` puts words to the agent in the **resident**
session. They wait there for the run in progress, as a typed line does. A plugin listening for `code/tick` runs four times each second. See
[Plugins](aphid/plugins.md).

Skills in `<home>/.aphid/skills` and `<home>/.agents/skills` work as they do in
the coding agent. See [Skills](aphid/skills.md).

## Logs

There are two, and they are not the same thing.

`alate.log` in the home is the **frames**: one line for each thing the gateway
sent, as JSON. Read it with `jq`. Refer to [The
log](alate/gateway.md#the-log).

The daemon also writes a log of the program to standard error, which says when a
session opened, when a client connected, when the socket was bound, and what
Telegram did. `RUST_LOG` controls it, and it shows messages of level `info` and
higher when the variable is absent.

```console
$ RUST_LOG=debug aphid alate run --name work
$ RUST_LOG=aphid_alate::telegram=debug aphid alate run --name work
$ aphid alate run --name work 2> ~/.aphid/alate/work/daemon.log
```

The terminal that runs the alate is the terminal that gets this. A daemon that
you start with `systemd` or `nohup` sends it where you told that tool to send
it.

## Files and environment variables

| Path | Content |
| --- | --- |
| `~/.aphid/alate/<name>/` | One instance. `$APHID_HOME` moves the parent of this. |
| `~/.aphid/models.json` | The model catalogue, shared with the other front ends. |
| `~/.aphid/gui.sock` | Where a running [window](alate/gateway/gui.md) is told to show itself. One for the machine, because there is one window. |
| `~/.aphid/gui.json` | What that window remembers: its mode, its familiar, and the alate it was last pointed at. |

| Variable | Effect |
| --- | --- |
| `APHID_HOME` | Move `~/.aphid`. The alates move with it. |
| `DEEPSEEK_API_KEY` | The key for the standard models. A model in the catalogue can name a different variable. |
| `TELEGRAM_BOT_TOKEN` | The token of the Telegram bot. `gateway.telegram.token_env` can name a different variable. |
| `APHID_COLONY_KEY` | The key this agent speaks with in a colony. `gateway.colony.key_env` can name a different variable. |
| `RUST_LOG` | Which messages the daemon writes to standard error. `info` when absent. |
