//! The tables, and the version they are.
//!
//! `FULL` and not the `NORMAL` a colony takes: an event is here because
//! somebody was told it is safe, and `NORMAL` can lose the last ones when the
//! machine loses power.

/// The schema this build writes, kept in `meta`.
pub const SCHEMA: u32 = 1;

/// The key `SCHEMA` is stored under.
pub const KEY: &str = "schema";

pub const PRAGMAS: &str = "\
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
PRAGMA foreign_keys = ON;
";

/// What to run when the file is new.
///
/// Times are milliseconds since the epoch. `source` and `target` are the JSON
/// of the types in the parent module, so a `target` compares as text, and so
/// does the `destination` of a message. The `asker` of a question is a job or a
/// session, because a job has a new session in each run.
///
/// `runs_one_per_session` is the rule that a session does one thing at a time,
/// held where no code path can forget it.
pub const CREATE: &str = "\
CREATE TABLE meta (
    key   TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
) STRICT;

CREATE TABLE sessions (
    id        TEXT PRIMARY KEY NOT NULL,
    label     TEXT NOT NULL,
    kind      TEXT NOT NULL,
    durable   INTEGER NOT NULL,
    released  INTEGER NOT NULL DEFAULT 0,
    open      INTEGER NOT NULL DEFAULT 1,
    tip       TEXT,
    opened_at INTEGER NOT NULL,
    closed_at INTEGER
) STRICT;

CREATE TABLE runs (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    session    TEXT NOT NULL REFERENCES sessions(id),
    start_tip  TEXT,
    attempt    INTEGER NOT NULL,
    state      TEXT NOT NULL
               CHECK (state IN ('running', 'waiting', 'finished', 'cancelled', 'failed')),
    until      INTEGER,
    error      TEXT,
    started_at INTEGER NOT NULL,
    ended_at   INTEGER
) STRICT;

CREATE UNIQUE INDEX runs_one_per_session
    ON runs(session) WHERE state IN ('running', 'waiting');

CREATE TABLE events (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    key        TEXT UNIQUE NOT NULL,
    source     TEXT NOT NULL,
    target     TEXT NOT NULL,
    body       TEXT NOT NULL CHECK (body IN ('text', 'recording')),
    content    TEXT NOT NULL,
    state      TEXT NOT NULL
               CHECK (state IN ('pending', 'claimed', 'done', 'cancelled', 'dead')),
    run        INTEGER REFERENCES runs(id),
    reason     TEXT,
    not_before INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    ended_at   INTEGER
) STRICT;

CREATE INDEX events_waiting ON events(target, not_before) WHERE state = 'pending';
CREATE INDEX events_claimed ON events(target) WHERE state = 'claimed';
CREATE INDEX events_run     ON events(run);

CREATE TABLE questions (
    id         INTEGER PRIMARY KEY,
    session    TEXT NOT NULL REFERENCES sessions(id),
    asker      TEXT NOT NULL,
    tool       TEXT NOT NULL,
    call       TEXT NOT NULL,
    arguments  TEXT NOT NULL,
    summary    TEXT NOT NULL,
    risk       TEXT NOT NULL,
    state      TEXT NOT NULL
               CHECK (state IN ('live', 'deferred', 'allowed', 'running',
                                'done', 'denied', 'expired', 'void')),
    answer     TEXT,
    created_at INTEGER NOT NULL,
    expires_at INTEGER,
    result     TEXT
) STRICT;

CREATE INDEX questions_open ON questions(session)
    WHERE state IN ('live', 'deferred', 'allowed', 'running');

CREATE TABLE messages (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    key         TEXT UNIQUE NOT NULL,
    destination TEXT NOT NULL,
    sender      TEXT,
    body        TEXT NOT NULL,
    question    INTEGER,
    state       TEXT NOT NULL CHECK (state IN ('pending', 'sent', 'failed')),
    next        INTEGER NOT NULL,
    attempts    INTEGER NOT NULL DEFAULT 0,
    reason      TEXT,
    created_at  INTEGER NOT NULL,
    ended_at    INTEGER
) STRICT;

CREATE INDEX messages_waiting ON messages(destination, id) WHERE state = 'pending';

CREATE TABLE cursors (
    name TEXT PRIMARY KEY NOT NULL,
    at   INTEGER NOT NULL
) STRICT;
";
