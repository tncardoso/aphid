# Metaphid

This chapter tells you how to run metaphid, what it is, how its memory works, and
why. It assumes that you know what a coding agent is. The first version supports
one harness, Claude Code.

## Run it

Metaphid is a program of its own, and not a command of `aphid`. The `claude`
program must be installed. The installer gets the binary of the last release:

```console
$ curl --proto '=https' --tlsv1.2 -LsSf https://github.com/tncardoso/aphid/releases/latest/download/metaphid-installer.sh | sh
```

Cargo compiles it from the registry, or from a clone:

```console
$ cargo install metaphid
$ cargo install --path crates/metaphid
```

Then start it:

```console
$ metaphid                             # open the chat
$ metaphid -p "what did we do today?"  # send one message, and print the reply
$ metaphid --namespace work            # use a different memory
```

Two environment variables change its defaults:

| Variable | What it sets |
|---|---|
| `METAPHID_DIR` | The directory of the memories. The default is `$XDG_DATA_HOME/metaphid`, or `~/.local/share/metaphid`. |
| `METAPHID_CLAUDE` | The `claude` program that metaphid starts. |

## The idea

Metaphid is a meta-harness: an agent whose backends are other agent harnesses.

A **harness** is a program that runs a model in a loop with tools, for example
Claude Code, Codex or Aphid. Harnesses do the work well, but each one keeps its
own sessions. A session ends, fills its context window, or is compacted, and its
knowledge does not reach the next session or another harness.

Metaphid separates the two concerns:

- **Metaphid owns the memory.** A chat never ends.
- **The harness does the work.** It receives the content of the memory with each
  request, and it can be replaced at any time.

The user talks to one agent that remembers everything, whichever harness runs
the current turn.

## Namespaces

A **namespace** is a named memory with its own log, tree and view. It belongs to
the user, not to a project. Metaphid uses the namespace `default` until the user
selects another one.

One namespace can thus hold work from many directories. The log records the
directory of each message, and the memory shows when the directory changes.

Two windows can share a namespace. Both show the same chat, and one turn runs at a
time.

## The memory model

The model comes from [UniiChat](https://github.com/VictorTaelin/UniiChat). It has
three layers.

| Layer | Content | Changes |
|---|---|---|
| Log | Every message, in full | Append only |
| Tree | Summaries of the log, in a binary tree | Append only |
| View | The tree nodes that a harness receives | Rebuilt from the tree |

### Log

The log holds each message in order: user messages, agent replies, tool calls
and tool results. It is the source of truth. The other layers derive from it.

### Tree

Each message becomes a leaf: one line of at most 512 bytes. A short message is
its own line. A cheap model, the **compactor**, summarizes a longer one.

Each pair of adjacent nodes is then merged into a parent line of the same maximum
size. The merges repeat up the tree:

```text
                  [0+4]
              /           \
         [0+2]             [2+2]
        /     \           /     \
     [0+1]   [1+1]     [2+1]   [3+1]     leaves
       |       |         |       |
      m0      m1        m2      m3       log
```

`id+n` names the line that covers `n` messages from message `id`. A node never
changes after it is written. The compactor works in the background, as messages
arrive.

### View

The view is a list of nodes that covers the whole chat once, oldest first.
Recent messages have one line each. Older lines cover more messages:

```text
0+1024|user: started the parser; chose a hand-written lexer because ...
1024+512|user: asked for error recovery; unii: added sync points ...
...
2042+1|user: now rename the crate
2043+1|tool: edit Cargo.toml
```

The view has a size budget of 128 KB, as in UniiChat. When the view exceeds the
budget, metaphid replaces pairs of lines with their parents until the view is
half the budget. Older pairs go first. The number of lines thus grows with the
logarithm of the chat length, and detail fades with age.

The view changes only at its end between these merges. A stable prefix lets a
model vendor serve most of the input from its prompt cache.

Claude Code caches its system prompt between sessions, but not the first part of
a message that grew. Metaphid therefore splits the view. The older, **frozen**
lines go in the system prompt, and the newest lines go in the message. In a test
with a view of about 27,000 tokens, a new session read about 26,400 tokens from
the cache. With the whole view in the message, it read none.

### Memory tools

A summary drops detail, but the log does not. The harness has three tools to get
the detail back:

- `zoom(id, n)` returns the two lines under `id+n`. `zoom(id, 1)` returns message
  `id` in full.
- `date(id)` returns the date and the directory of message `id`.
- `search(query)` finds words in the full log. UniiChat does not have this tool.
  It finds what a summary left out.

## How a turn works

```text
 user ──▶ metaphid ── view + message ──▶ harness ──▶ model
              ▲                              │
              ├────── zoom, date, search ────┤
              └── replies, tool calls, results
              │
              ▼
        log ─▶ tree ─▶ view
```

1. The user sends a message. Metaphid appends it to the log.
2. Metaphid builds the view of all that came before the message.
3. Metaphid starts a new session of the chosen harness. The input is the view,
   instructions for its use, and the message in full.
4. The harness does the work with its own loop, tools and permissions. It calls
   the memory tools when it needs detail from the past.
5. Metaphid appends the replies, tool calls and tool results to the log.
6. The session ends, and metaphid discards it. The compactor extends the tree.

A message can arrive before the last summaries are ready. Metaphid then sends
the messages without a summary in full, and shortens the long ones. The user does
not wait for the compactor.

During a turn, the harness has the full output of its tools. After the turn, only
the memory remains. The next turn can use a different harness and lose nothing
that the memory holds.

## Who is responsible for what

| Metaphid | Harness |
|---|---|
| Log, tree and view | Agent loop within a turn |
| Compactor | Model calls for the turn |
| Memory tools | Tools, sandbox and permissions |
| Choice of harness for a turn | Its project files and skills |

An **adapter** connects each harness. It has three duties:

- Start a session with a given input, and stop it.
- Translate the harness output into log messages.
- Make the memory tools available to the harness. Claude Code gets them over MCP.

A harness that cannot report its tool calls can still be a backend, but the
memory then holds only its replies.

## Principles

- **The log is never edited.** A bad summary or a bug in the tree can be repaired
  from it.
- **Harness sessions are disposable.** No knowledge may exist only in a session.
- **The memory is neutral.** No layer depends on the format of one harness.
- **The harness is not modified.** Metaphid uses its public interfaces only.

## Known limits of the model

- **Omissions are hard to find.** The agent zooms only where a line suggests that
  something is there. Search helps only when the agent knows which words to use.
- **Tool output fades fast.** After a turn, a long result is one line. The
  instructions must tell the harness to state lasting findings in its reply.
- **Merges follow position, not topic.** Unrelated neighbours can share a line.

## Open questions

- **View budget:** a harness adds its own system prompt and tools. Is 128 KB the
  right size for each backend?
- **Long turns:** a harness can compact its session within a turn. Is that
  acceptable, or must metaphid end the turn first?
- **Other harnesses:** which ones can report their tool calls and keep the frozen
  lines in their prompt cache?
