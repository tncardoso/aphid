use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::log::{self, MessageId, MessageKind};
use crate::registry::ProcessId;
use crate::store::{now_ms, row_id};

row_id!(TurnId);

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    pub input_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TurnState {
    Queued,
    Running {
        started_at: i64,
        /// The turn cannot start its harness before more of the log is summarized.
        waiting: bool,
    },
    Done,
    Stopped,
    Failed {
        error: String,
    },
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct Turn {
    pub text: String,
    pub state: TurnState,
}

impl Turn {
    fn from_row(row: &Row) -> Result<Self> {
        let state: String = row.get("state")?;
        Ok(Self {
            text: row.get("text")?,
            state: match state.as_str() {
                "queued" => TurnState::Queued,
                "running" => TurnState::Running {
                    started_at: row.get("started_at")?,
                    waiting: row.get("waiting")?,
                },
                "done" => TurnState::Done,
                "stopped" => TurnState::Stopped,
                "failed" => TurnState::Failed {
                    error: row.get("error")?,
                },
                "cancelled" => TurnState::Cancelled,
                other => bail!("unknown turn state {other}"),
            },
        })
    }
}

/// How a turn that ran came to its end.
#[derive(Debug, Clone, PartialEq)]
pub enum Ending {
    Done,
    StoppedByUser,
    WindowClosed,
    Failed(String),
}

/// The right of one process to write for the turn that it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lease {
    pub turn: TurnId,
    owner: ProcessId,
}

#[derive(Debug)]
pub struct Started {
    pub lease: Lease,
    pub message: MessageId,
    pub text: String,
    pub cwd: String,
}

pub fn enqueue(conn: &Connection, owner: ProcessId, text: &str, cwd: &str) -> Result<TurnId> {
    conn.execute(
        "INSERT INTO turn(state, text, cwd, owner) VALUES ('queued', ?, ?, ?)",
        params![text, cwd, owner],
    )?;
    Ok(TurnId(conn.last_insert_rowid()))
}

pub fn get(conn: &Connection, id: TurnId) -> Result<Turn> {
    conn.prepare_cached("SELECT * FROM turn WHERE id = ?")?
        .query_and_then([id], Turn::from_row)?
        .next()
        .context("no such turn")?
}

/// The running turn, then the queued ones in order.
pub fn open_turns(conn: &Connection) -> Result<Vec<Turn>> {
    conn.prepare_cached(
        "SELECT * FROM turn WHERE state IN ('running', 'queued') ORDER BY state = 'queued', id",
    )?
    .query_and_then([], Turn::from_row)?
    .collect()
}

/// Whether turns that came before `id` are still to end.
pub fn has_turns_before(conn: &Connection, id: TurnId) -> Result<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM turn WHERE state IN ('running', 'queued') AND id < ?)",
        )?
        .query_row([id], |row| row.get(0))?)
}

/// Whether `owner` has a turn running or queued.
pub fn is_busy(conn: &Connection, owner: ProcessId) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM turn WHERE state IN ('running', 'queued') AND owner = ?)",
        [owner],
        |row| row.get(0),
    )?)
}

/// Whether the next turn is one of `owner` and nothing runs.
pub fn can_start(conn: &Connection, owner: ProcessId) -> Result<bool> {
    Ok(next(conn, owner)?.is_some())
}

fn next(conn: &Connection, owner: ProcessId) -> Result<Option<(TurnId, String, String)>> {
    Ok(conn
        .prepare_cached(
            "SELECT id, text, cwd FROM turn
             WHERE id = (SELECT MIN(id) FROM turn WHERE state = 'queued') AND owner = ?
               AND NOT EXISTS (SELECT 1 FROM turn WHERE state = 'running')",
        )?
        .query_row([owner], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .optional()?)
}

/// Starts the next turn if it is one of `owner`: its message enters the log
/// as the turn starts to run.
pub fn start_next(conn: &Connection, owner: ProcessId) -> Result<Option<Started>> {
    let Some((turn, text, cwd)) = next(conn, owner)? else {
        return Ok(None);
    };
    let message = log::append(conn, turn, MessageKind::User, &text, &cwd)?;
    conn.execute(
        "UPDATE turn SET state = 'running', message_id = ?, started_at = ? WHERE id = ?",
        params![message, now_ms(), turn],
    )?;
    Ok(Some(Started {
        lease: Lease { turn, owner },
        message,
        text,
        cwd,
    }))
}

/// The directory of the turn, if the lease still holds.
fn held(conn: &Connection, lease: &Lease) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached("SELECT cwd FROM turn WHERE id = ? AND owner = ? AND state = 'running'")?
        .query_row(params![lease.turn, lease.owner], |row| row.get(0))
        .optional()?)
}

fn require(conn: &Connection, lease: &Lease) -> Result<String> {
    held(conn, lease)?.context("another process ended this turn")
}

/// Logs a whole message. The partial one it completes goes away with it.
pub fn log(conn: &Connection, lease: &Lease, kind: MessageKind, text: &str) -> Result<()> {
    let cwd = require(conn, lease)?;
    clear_live(conn, lease.turn)?;
    log::append(conn, lease.turn, kind, text, &cwd)?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Live {
    pub turn: TurnId,
    pub kind: MessageKind,
    pub text: String,
}

pub fn set_live(conn: &Connection, lease: &Lease, kind: MessageKind, text: &str) -> Result<()> {
    require(conn, lease)?;
    conn.prepare_cached("INSERT OR REPLACE INTO live(turn_id, kind, text) VALUES (?, ?, ?)")?
        .execute(params![lease.turn, kind, text])?;
    Ok(())
}

pub fn live(conn: &Connection) -> Result<Option<Live>> {
    Ok(conn
        .prepare_cached("SELECT turn_id, kind, text FROM live")?
        .query_row([], |row| {
            Ok(Live {
                turn: row.get(0)?,
                kind: row.get(1)?,
                text: row.get(2)?,
            })
        })
        .optional()?)
}

fn clear_live(conn: &Connection, turn: TurnId) -> Result<()> {
    conn.prepare_cached("DELETE FROM live WHERE turn_id = ?")?
        .execute([turn])?;
    Ok(())
}

pub fn set_waiting(conn: &Connection, lease: &Lease, waiting: bool) -> Result<()> {
    require(conn, lease)?;
    conn.execute(
        "UPDATE turn SET waiting = ? WHERE id = ?",
        params![waiting, lease.turn],
    )?;
    Ok(())
}

/// Asks the process that runs a turn to stop it. False if no turn runs.
pub fn request_stop(conn: &Connection) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE turn SET stop_requested = 1 WHERE state = 'running'",
        [],
    )? > 0)
}

pub fn stop_requested(conn: &Connection, lease: &Lease) -> Result<bool> {
    require(conn, lease)?;
    Ok(conn
        .prepare_cached("SELECT stop_requested FROM turn WHERE id = ?")?
        .query_row([lease.turn], |row| row.get(0))?)
}

/// Ends a turn. A turn that is over already stays as it is.
pub fn end(conn: &Connection, lease: &Lease, ending: &Ending, usage: Option<Usage>) -> Result<()> {
    let Some(cwd) = held(conn, lease)? else {
        return Ok(());
    };
    // The start of a reply that was cut off is all that is left of it.
    if let Some(live) = live(conn)?
        && live.kind == MessageKind::Assistant
        && !live.text.trim().is_empty()
    {
        log::append(conn, lease.turn, live.kind, &live.text, &cwd)?;
    }
    clear_live(conn, lease.turn)?;
    let (state, note, error) = match ending {
        Ending::Done => ("done", None, None),
        Ending::StoppedByUser => (
            "stopped",
            Some("The user stopped this turn.".to_owned()),
            None,
        ),
        Ending::WindowClosed => (
            "stopped",
            Some("This turn stopped because its window was closed.".to_owned()),
            None,
        ),
        Ending::Failed(error) => (
            "failed",
            Some(format!("This turn failed: {error}")),
            Some(error),
        ),
    };
    if let Some(note) = note {
        log::append(conn, lease.turn, MessageKind::Note, &note, &cwd)?;
    }
    conn.execute(
        "UPDATE turn SET state = ?, error = ?, waiting = 0 WHERE id = ?",
        params![state, error, lease.turn],
    )?;
    if let Some(usage) = usage {
        conn.execute(
            "UPDATE turn SET input_tokens = ?, cache_read_tokens = ?, cache_write_tokens = ?,
               output_tokens = ?, cost_usd = ? WHERE id = ?",
            params![
                usage.input_tokens,
                usage.cache_read_tokens,
                usage.cache_write_tokens,
                usage.output_tokens,
                usage.cost_usd,
                lease.turn
            ],
        )?;
    }
    Ok(())
}

/// Ends the running turn of a process that no longer runs it.
pub fn end_running(conn: &Connection, owner: ProcessId, ending: &Ending) -> Result<()> {
    let running: Option<TurnId> = conn
        .prepare_cached("SELECT id FROM turn WHERE state = 'running' AND owner = ?")?
        .query_row([owner], |row| row.get(0))
        .optional()?;
    if let Some(turn) = running {
        end(conn, &Lease { turn, owner }, ending, None)?;
    }
    Ok(())
}

/// Ends the running turn of a process that is gone. Its queued turns are
/// cancelled, so that they never run later by surprise.
pub fn settle_owner(conn: &Connection, owner: ProcessId, ending: &Ending) -> Result<()> {
    end_running(conn, owner, ending)?;
    conn.execute(
        "UPDATE turn SET state = 'cancelled' WHERE state = 'queued' AND owner = ?",
        [owner],
    )?;
    Ok(())
}
