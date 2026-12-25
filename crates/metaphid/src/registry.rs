use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use crate::store::{Store, now_ms, row_id};
use crate::turn::{self, Ending};

/// How long a process may be silent before the others take it for dead.
pub const STALE_MS: i64 = 10_000;

row_id!(ProcessId);

/// Registers this process, after it cleaned up what dead ones left.
pub fn join(conn: &Connection, pid: u32) -> Result<ProcessId> {
    let alone: bool = conn.query_row("SELECT NOT EXISTS (SELECT 1 FROM process)", [], |row| {
        row.get(0)
    })?;
    if alone {
        // A new launch is a reason to try the compactor again now.
        conn.execute("DELETE FROM backoff", [])?;
    }
    conn.execute(
        "INSERT INTO process(pid, heartbeat) VALUES (?, ?)",
        params![pid, now_ms()],
    )?;
    Ok(ProcessId(conn.last_insert_rowid()))
}

/// Says that `id` is alive. It registers again if the others gave it up.
pub fn beat(conn: &Connection, id: ProcessId, pid: u32) -> Result<()> {
    conn.execute(
        "INSERT INTO process(id, pid, heartbeat) VALUES (?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET heartbeat = ?3",
        params![id, pid, now_ms()],
    )?;
    Ok(())
}

/// When `id` last said that it is alive; none if the others gave it up.
pub fn last_beat(store: &mut Store, id: ProcessId) -> Result<Option<i64>> {
    store.read(|tx| {
        Ok(tx
            .prepare_cached("SELECT heartbeat FROM process WHERE id = ?")?
            .query_row([id], |row| row.get(0))
            .optional()?)
    })
}

/// Retires every dead process and returns them.
pub fn reap(conn: &Connection) -> Result<Vec<ProcessId>> {
    let stale = now_ms() - STALE_MS;
    let dead: Vec<ProcessId> = conn
        .prepare_cached("SELECT id, pid, heartbeat FROM process")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .filter_map(|row: rusqlite::Result<(ProcessId, i32, i64)>| match row {
            Ok((id, pid, heartbeat)) => (heartbeat < stale || is_gone(pid)).then_some(Ok(id)),
            Err(error) => Some(Err(error)),
        })
        .collect::<Result<_, _>>()?;
    for id in &dead {
        retire(
            conn,
            *id,
            &Ending::Failed("metaphid ended while the turn was running".to_owned()),
        )?;
    }
    Ok(dead)
}

/// Removes a process and settles what it held. Running it again changes nothing.
pub fn retire(conn: &Connection, id: ProcessId, ending: &Ending) -> Result<()> {
    turn::settle_owner(conn, id, ending)?;
    conn.execute("UPDATE due SET owner = NULL WHERE owner = ?", [id])?;
    conn.execute("DELETE FROM process WHERE id = ?", [id])?;
    Ok(())
}

fn is_gone(pid: i32) -> bool {
    // SAFETY: signal 0 only asks whether the process exists.
    let result = unsafe { libc::kill(pid, 0) };
    result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::{self, MessageKind};
    use crate::store::testing::store;
    use crate::tree;
    use crate::turn::TurnState;

    #[test]
    fn a_dead_owner_leaves_nothing_behind() {
        let mut test = store();
        test.store
            .write(|tx| {
                let dead = join(tx, std::process::id())?;
                let live = join(tx, std::process::id())?;
                let running = turn::enqueue(tx, dead, "first", "/w")?;
                let queued = turn::enqueue(tx, dead, "second", "/w")?;
                let mine = turn::enqueue(tx, live, "third", "/w")?;
                let lease = turn::start_next(tx, dead)?.unwrap().lease;
                turn::set_live(tx, &lease, MessageKind::Assistant, "half a rep")?;
                log::append(tx, running, MessageKind::Tool, &"x".repeat(900), "/w")?;
                assert!(tree::claim(tx, dead)?.is_some());
                assert!(turn::start_next(tx, live)?.is_none());

                tx.execute(
                    "UPDATE process SET heartbeat = heartbeat - ? WHERE id = ?",
                    params![STALE_MS + 1000, dead],
                )?;
                assert_eq!(reap(tx)?, [dead]);
                assert_eq!(reap(tx)?, []);

                assert!(matches!(
                    turn::get(tx, running)?.state,
                    TurnState::Failed { .. }
                ));
                assert!(matches!(turn::get(tx, queued)?.state, TurnState::Cancelled));
                let texts: Vec<String> = log::of_turn(tx, running, 0)?
                    .into_iter()
                    .map(|message| message.text)
                    .collect();
                assert_eq!(texts[0], "first");
                assert_eq!(texts[2], "half a rep");
                assert!(texts[3].contains("ended while the turn was running"));
                assert!(tree::claim(tx, live)?.is_some(), "the claim was not freed");

                // What the dead process still tries to write is refused.
                assert!(turn::log(tx, &lease, MessageKind::Assistant, "late").is_err());
                assert_eq!(turn::start_next(tx, live)?.unwrap().lease.turn, mine);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn a_process_that_was_given_up_comes_back() {
        let mut test = store();
        test.store
            .write(|tx| {
                let id = join(tx, std::process::id())?;
                retire(tx, id, &Ending::Failed(String::new()))?;
                beat(tx, id, std::process::id())?;
                assert_eq!(reap(tx)?, []);
                assert!(join(tx, 1)? != id);
                Ok(())
            })
            .unwrap();
    }
}
