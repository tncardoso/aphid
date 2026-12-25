# Aphid

The words that aphid uses for its agents, and for the work that they do.

## Language

### Alate

**Event**:
One durable reason for an alate to start a run, such as a message or a job that is due. Write "gateway event", "stream event" or "Nostr event" for the other kinds.
_Avoid_: Wake, inbox item

**Inbox**:
The durable list of the events that an alate received.
_Avoid_: Queue, prompt queue

**Run**:
One period of work in one session. It starts with one or more events and continues until the agent stops.
_Avoid_: Job, task

**Session**:
One conversation: one context and one transcript. A session can have many runs.
_Avoid_: Run, connection

**Outbox**:
The durable list of the messages that an alate must deliver.
_Avoid_: Send queue

### Metaphid

Metaphid is a meta-harness: it owns an endless chat memory and uses other agent harnesses to do the work of each turn.

**Namespace**:
A named, independent memory that belongs to the user, with its own log, tree and view. The namespace named `default` is used until the user changes it.
_Avoid_: Project, workspace, profile, chat

**Harness**:
A program that runs a model in a loop with tools and serves as a replaceable backend for a turn.
_Avoid_: Engine, provider, agent

**Log**:
The append-only record of every message in a namespace, in full.
_Avoid_: History, transcript

**Tree**:
The binary tree of immutable summary lines over the log.
_Avoid_: Index, summary store

**View**:
The list of tree lines that covers the log once, oldest first, and that a harness receives.
_Avoid_: Context, prompt

**Compactor**:
The model that writes the lines of the tree.
_Avoid_: Summarizer

**Zoom**:
The operation that opens one line of the view into the two lines or the message under it.
_Avoid_: Expand, drill down

**Frozen lines**:
The older part of the view, which stays identical between turns so that a harness can cache it.
_Avoid_: Prefix, static context

**Pending message**:
A message in the log that has no line in the tree yet.
_Avoid_: Raw message, unsummarized message

**Turn**:
One user message and all the work that a harness does to answer it.
_Avoid_: Run, request, session
