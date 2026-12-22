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
