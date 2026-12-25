use std::fs::{DirBuilder, OpenOptions, Permissions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior};

use crate::namespace::Location;

const VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE message(
  id INTEGER PRIMARY KEY,
  turn_id INTEGER NOT NULL REFERENCES turn(id),
  kind TEXT NOT NULL,
  text TEXT NOT NULL,
  cwd TEXT NOT NULL,
  created_at INTEGER NOT NULL
);
CREATE INDEX message_turn ON message(turn_id);
CREATE TRIGGER message_no_update BEFORE UPDATE ON message
  BEGIN SELECT RAISE(ABORT, 'the log is append-only'); END;
CREATE TRIGGER message_no_delete BEFORE DELETE ON message
  BEGIN SELECT RAISE(ABORT, 'the log is append-only'); END;
CREATE VIRTUAL TABLE message_fts USING fts5(
  text, content='message', content_rowid='id', tokenize='unicode61 remove_diacritics 2'
);
CREATE TRIGGER message_index AFTER INSERT ON message
  BEGIN INSERT INTO message_fts(rowid, text) VALUES (new.id, new.text); END;

CREATE TABLE node(
  level INTEGER NOT NULL,
  idx INTEGER NOT NULL,
  text TEXT NOT NULL,
  PRIMARY KEY(level, idx)
) WITHOUT ROWID;
CREATE TRIGGER node_no_update BEFORE UPDATE ON node
  BEGIN SELECT RAISE(ABORT, 'tree nodes are immutable'); END;

-- Nodes whose source exists but does not fit a line. `owner` is the process
-- that is summarizing one now.
CREATE TABLE due(
  level INTEGER NOT NULL,
  idx INTEGER NOT NULL,
  covered_end INTEGER NOT NULL,
  owner INTEGER REFERENCES process(id),
  PRIMARY KEY(level, idx)
) WITHOUT ROWID;
CREATE INDEX due_order ON due(covered_end, level DESC);

CREATE TABLE view(
  level INTEGER NOT NULL,
  idx INTEGER NOT NULL,
  PRIMARY KEY(level, idx)
) WITHOUT ROWID;
CREATE TABLE view_extent(
  one INTEGER PRIMARY KEY CHECK(one = 1),
  view_end INTEGER NOT NULL,
  bytes INTEGER NOT NULL,
  frozen_end INTEGER NOT NULL,
  frozen_bytes INTEGER NOT NULL
);
INSERT INTO view_extent VALUES (1, 0, 0, 0, 0);

CREATE TABLE backoff(
  one INTEGER PRIMARY KEY CHECK(one = 1),
  failures INTEGER NOT NULL,
  retry_at INTEGER NOT NULL,
  error TEXT NOT NULL
);

CREATE TABLE turn(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  state TEXT NOT NULL,
  text TEXT NOT NULL,
  cwd TEXT NOT NULL,
  owner INTEGER NOT NULL,
  message_id INTEGER REFERENCES message(id),
  started_at INTEGER,
  waiting INTEGER NOT NULL DEFAULT 0,
  stop_requested INTEGER NOT NULL DEFAULT 0,
  error TEXT,
  input_tokens INTEGER,
  cache_read_tokens INTEGER,
  cache_write_tokens INTEGER,
  output_tokens INTEGER,
  cost_usd REAL
);
CREATE INDEX turn_state ON turn(state, id);
CREATE UNIQUE INDEX turn_one_running ON turn(state) WHERE state = 'running';

CREATE TABLE live(
  turn_id INTEGER PRIMARY KEY REFERENCES turn(id),
  kind TEXT NOT NULL,
  text TEXT NOT NULL
);

CREATE TABLE process(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  pid INTEGER NOT NULL,
  heartbeat INTEGER NOT NULL
);
";

/// One connection to the database of a namespace. Each thread opens its own.
pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(location: &Location) -> Result<Self> {
        let path = location.database();
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(location.dir())
            .with_context(|| format!("cannot create {}", location.dir().display()))?;
        // SQLite gives the wal and shm files the mode of the database file.
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
            .and_then(|file| file.set_permissions(Permissions::from_mode(0o600)))
            .with_context(|| format!("cannot open {}", path.display()))?;
        let conn = Connection::open(&path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        use_wal(&conn)?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        let mut store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&mut self) -> Result<()> {
        let version = |conn: &Connection| -> rusqlite::Result<i64> {
            conn.pragma_query_value(None, "user_version", |row| row.get(0))
        };
        if version(&self.conn)? == VERSION {
            return Ok(());
        }
        self.write(|tx| match version(tx)? {
            0 => {
                tx.execute_batch(SCHEMA)?;
                tx.pragma_update(None, "user_version", VERSION)?;
                Ok(())
            }
            VERSION => Ok(()),
            other => {
                bail!("the memory has format {other}; this metaphid reads only format {VERSION}")
            }
        })
    }

    /// Runs `f` in a transaction that holds the write lock from its start.
    pub fn write<T>(&mut self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = f(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    /// Runs `f` on one consistent snapshot.
    pub fn read<T>(&mut self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let tx = self.conn.transaction()?;
        f(&tx)
    }

    /// Changes when another connection commits.
    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .pragma_query_value(None, "data_version", |row| row.get(0))?)
    }
}

/// SQLite does not call the busy handler while it changes the journal mode, so
/// two processes that create the database together need this loop.
fn use_wal(conn: &Connection) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Err(rusqlite::Error::SqliteFailure(error, _))
                if matches!(
                    error.code,
                    ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
                ) && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return Ok(result?),
        }
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// A newtype over a row id that SQLite stores as an integer.
macro_rules! row_id {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub i64);

        impl rusqlite::ToSql for $name {
            fn to_sql(&self, assign: rusqlite::types::Assign) -> rusqlite::Result<()> {
                self.0.to_sql(assign)
            }
        }

        impl rusqlite::types::FromSql for $name {
            fn column_result(
                value: rusqlite::types::ValueRef<'_>,
            ) -> rusqlite::types::FromSqlResult<Self> {
                i64::column_result(value).map(Self)
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}
pub(crate) use row_id;

#[cfg(test)]
pub mod testing {
    use super::*;
    use crate::log::{self, MessageId, MessageKind};
    use crate::turn::TurnId;

    pub struct TestStore {
        pub store: Store,
        pub location: Location,
        _dir: tempfile::TempDir,
    }

    pub fn store() -> TestStore {
        let dir = tempfile::tempdir().unwrap();
        let location = Location::new(dir.path().join("memory"), Default::default());
        let mut store = Store::open(&location).unwrap();
        store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO turn(id, state, text, cwd, owner) VALUES (1, 'cancelled', '', '/', 0)",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        TestStore {
            store,
            location,
            _dir: dir,
        }
    }

    impl TestStore {
        /// Appends a user message under a turn that is over.
        pub fn say(&mut self, text: &str) -> MessageId {
            self.store
                .write(|tx| log::append(tx, TurnId(1), MessageKind::User, text, "/w"))
                .unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::store;
    use super::*;

    #[test]
    fn files_are_private() {
        let mut test = store();
        test.say("hello");
        let mode = |path: &std::path::Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(test.location.dir()), 0o700);
        let mut names = Vec::new();
        for entry in std::fs::read_dir(test.location.dir()).unwrap() {
            let entry = entry.unwrap();
            assert_eq!(mode(&entry.path()), 0o600, "{:?}", entry.path());
            names.push(entry.file_name().into_string().unwrap());
        }
        names.sort();
        assert_eq!(names, ["default.db", "default.db-shm", "default.db-wal"]);
    }

    #[test]
    fn log_and_tree_refuse_changes() {
        let mut test = store();
        test.say("hello");
        for sql in [
            "UPDATE message SET text = 'x'",
            "DELETE FROM message",
            "UPDATE node SET text = 'x'",
        ] {
            let result = test.store.write(|tx| Ok(tx.execute(sql, [])?));
            assert!(result.is_err(), "{sql}");
        }
    }
}
