use anyhow::Result;
use rusqlite::types::{Assign, FromSql, FromSqlError, FromSqlResult, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, ToSql, params};

use crate::store::{now_ms, row_id};
use crate::text::flat;
use crate::turn::TurnId;
use crate::{tree, view};

row_id!(MessageId);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    User,
    Assistant,
    Tool,
    ToolResult,
    Note,
}

impl MessageKind {
    const ALL: [Self; 5] = [
        Self::User,
        Self::Assistant,
        Self::Tool,
        Self::ToolResult,
        Self::Note,
    ];

    /// The name that models and the database use.
    pub fn tag(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "agent",
            Self::Tool => "tool",
            Self::ToolResult => "echo",
            Self::Note => "note",
        }
    }
}

impl ToSql for MessageKind {
    fn to_sql(&self, assign: Assign) -> rusqlite::Result<()> {
        self.tag().to_sql(assign)
    }
}

impl FromSql for MessageKind {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let raw = value.as_str()?;
        Self::ALL
            .into_iter()
            .find(|kind| kind.tag() == raw)
            .ok_or(FromSqlError::InvalidType)
    }
}

#[derive(Debug, Clone)]
pub struct Message {
    pub id: MessageId,
    pub kind: MessageKind,
    pub text: String,
    pub cwd: String,
    pub created_at: i64,
}

impl Message {
    fn from_row(row: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            kind: row.get("kind")?,
            text: row.get("text")?,
            cwd: row.get("cwd")?,
            created_at: row.get("created_at")?,
        })
    }
}

/// Appends a message, then brings the tree and the view up to it as far as
/// that needs no compactor.
pub fn append(
    conn: &Connection,
    turn: TurnId,
    kind: MessageKind,
    text: &str,
    cwd: &str,
) -> Result<MessageId> {
    let id = MessageId(count(conn)?);
    conn.prepare_cached(
        "INSERT INTO message(id, turn_id, kind, text, cwd, created_at) VALUES (?, ?, ?, ?, ?, ?)",
    )?
    .execute(params![id, turn, kind, text, cwd, now_ms()])?;
    tree::add_leaf(conn, id)?;
    view::advance(conn)?;
    Ok(id)
}

pub fn count(conn: &Connection) -> Result<i64> {
    Ok(conn
        .prepare_cached("SELECT COALESCE(MAX(id) + 1, 0) FROM message")?
        .query_row([], |row| row.get(0))?)
}

pub fn get(conn: &Connection, id: MessageId) -> Result<Option<Message>> {
    Ok(conn
        .prepare_cached("SELECT * FROM message WHERE id = ?")?
        .query_row([id], Message::from_row)
        .optional()?)
}

/// The messages from `from` up to, not including, `to`.
pub fn range(conn: &Connection, from: i64, to: i64) -> Result<Vec<Message>> {
    let mut query =
        conn.prepare_cached("SELECT * FROM message WHERE id >= ? AND id < ? ORDER BY id")?;
    let rows = query.query_map([from, to], Message::from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The messages of `turn` from `from` on.
pub fn of_turn(conn: &Connection, turn: TurnId, from: i64) -> Result<Vec<Message>> {
    let mut query =
        conn.prepare_cached("SELECT * FROM message WHERE turn_id = ? AND id >= ? ORDER BY id")?;
    let rows = query.query_map(params![turn, from], Message::from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The size in bytes of the messages from `from` up to, not including, `to`.
pub fn range_bytes(conn: &Connection, from: i64, to: i64) -> Result<i64> {
    Ok(conn
        .prepare_cached(
            "SELECT COALESCE(SUM(OCTET_LENGTH(text)), 0) FROM message WHERE id >= ? AND id < ?",
        )?
        .query_row([from, to], |row| row.get(0))?)
}

/// What the leaf of a message is made from, on one line. It names the
/// directory where that differs from the message before.
pub fn leaf_source(conn: &Connection, id: MessageId) -> Result<Option<String>> {
    let Some(message) = get(conn, id)? else {
        return Ok(None);
    };
    let previous: Option<String> = conn
        .prepare_cached("SELECT cwd FROM message WHERE id = ?")?
        .query_row([id.0 - 1], |row| row.get(0))
        .optional()?;
    let tag = message.kind.tag();
    let source = if previous.as_ref() == Some(&message.cwd) {
        format!("{tag}: {}", message.text)
    } else {
        format!("{tag} [in {}]: {}", message.cwd, message.text)
    };
    Ok(Some(flat(&source)))
}

#[derive(Debug)]
pub struct Hit {
    pub id: MessageId,
    pub kind: MessageKind,
    pub created_at: i64,
    pub snippet: String,
}

/// Messages that hold every word of `query`, best match first.
pub fn search(conn: &Connection, query: &str, limit: u32) -> Result<Vec<Hit>> {
    // Quoted, a word is a plain phrase: no operator or column name in it counts.
    let terms: Vec<String> = query
        .replace('\0', " ")
        .split_whitespace()
        .filter(|term| term.contains(char::is_alphanumeric))
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect();
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let mut statement = conn.prepare_cached(
        "SELECT m.id, m.kind, m.created_at, snippet(message_fts, 0, '[', ']', '...', 32) AS snippet
         FROM message_fts JOIN message m ON m.id = message_fts.rowid
         WHERE message_fts MATCH ? ORDER BY rank, m.id DESC LIMIT ?",
    )?;
    let rows = statement.query_map(params![terms.join(" "), limit], |row| {
        Ok(Hit {
            id: row.get("id")?,
            kind: row.get("kind")?,
            created_at: row.get("created_at")?,
            snippet: flat(&row.get::<_, String>("snippet")?),
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testing::store;

    #[test]
    fn ids_are_dense_from_zero() {
        let mut test = store();
        let ids: Vec<i64> = (0..5).map(|n| test.say(&format!("m{n}")).0).collect();
        assert_eq!(ids, [0, 1, 2, 3, 4]);
    }

    #[test]
    fn leaf_names_the_directory_only_when_it_changes() {
        let mut test = store();
        test.say("one\ntwo");
        test.say("three");
        test.store
            .write(|tx| {
                append(tx, TurnId(1), MessageKind::Tool, "Bash {}", "/other")?;
                let sources: Vec<_> = (0..4)
                    .map(|id| leaf_source(tx, MessageId(id)).unwrap())
                    .collect();
                assert_eq!(sources[0].as_deref(), Some("user [in /w]: one two"));
                assert_eq!(sources[1].as_deref(), Some("user: three"));
                assert_eq!(sources[2].as_deref(), Some("tool [in /other]: Bash {}"));
                assert_eq!(sources[3], None);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn search_survives_hostile_queries() {
        let mut test = store();
        test.say("the lexer is in src/parse/lexer.rs, ação \"quoted\" NEAR text:x");
        test.say("nothing to see");
        let mut find = |query: &str| -> Vec<i64> {
            test.store
                .read(|tx| search(tx, query, 10))
                .unwrap()
                .iter()
                .map(|hit| hit.id.0)
                .collect()
        };
        for hit in [
            "lexer",
            "src/parse/lexer.rs",
            "acao",
            "\"quoted\"",
            "NEAR",
            "text:x",
            "lexer --- *",
            "lexer (",
        ] {
            assert_eq!(find(hit), [0], "{hit}");
        }
        for miss in [
            "",
            "   ",
            "\"",
            "\"\"\"",
            "*",
            "()",
            "-",
            "^",
            "lexer missing",
            "a\0b",
            "' OR 1=1 --",
            "NOT",
            "{x y}:z",
            "\u{1F600}",
        ] {
            assert_eq!(find(miss), [] as [i64; 0], "{miss:?}");
        }
    }
}
