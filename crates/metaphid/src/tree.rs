use std::fmt;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use crate::log::{self, MessageId};
use crate::registry::ProcessId;
use crate::text::{flat, head};

pub const LINE_BYTES: usize = 512;

/// How many summaries one namespace writes at a time, over all its windows.
const PARALLEL: i64 = 4;

/// The text of a tree node: not empty, no newline, at most `LINE_BYTES` bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line(String);

#[derive(Debug, PartialEq, Eq)]
pub enum LineError {
    Empty,
    /// The text as one line, and too long.
    TooLong(String),
}

impl Line {
    pub fn parse(raw: &str) -> Result<Self, LineError> {
        let text = flat(raw.trim());
        if text.is_empty() {
            Err(LineError::Empty)
        } else if text.len() > LINE_BYTES {
            Err(LineError::TooLong(text))
        } else {
            Ok(Self(text))
        }
    }

    /// The part of `raw` that fits.
    pub fn cut(raw: &str) -> Result<Self, LineError> {
        match Self::parse(raw) {
            Err(LineError::TooLong(text)) => Self::parse(head(&text, LINE_BYTES)),
            result => result,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Node (level, index) covers the messages `[index * 2^level, (index + 1) * 2^level)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Node {
    pub level: u32,
    pub index: i64,
}

impl Node {
    pub fn leaf(id: MessageId) -> Self {
        Self {
            level: 0,
            index: id.0,
        }
    }

    /// The node that `start+len` names, if there can be one.
    pub fn at(start: i64, len: i64) -> Option<Self> {
        let valid = start >= 0 && len > 0 && len.count_ones() == 1 && start % len == 0;
        valid.then(|| Self {
            level: len.trailing_zeros(),
            index: start / len,
        })
    }

    pub fn len(self) -> i64 {
        1 << self.level
    }

    pub fn start(self) -> i64 {
        self.index << self.level
    }

    pub fn end(self) -> i64 {
        (self.index + 1) << self.level
    }

    pub fn parent(self) -> Self {
        Self {
            level: self.level + 1,
            index: self.index >> 1,
        }
    }

    pub fn sibling(self) -> Self {
        Self {
            level: self.level,
            index: self.index ^ 1,
        }
    }

    /// None for a leaf.
    pub fn children(self) -> Option<[Self; 2]> {
        let level = self.level.checked_sub(1)?;
        let index = self.index << 1;
        Some([index, index + 1].map(|index| Self { level, index }))
    }
}

impl fmt::Display for Node {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}+{}", self.start(), self.len())
    }
}

pub fn line(conn: &Connection, node: Node) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached("SELECT text FROM node WHERE level = ? AND idx = ?")?
        .query_row(params![node.level, node.index], |row| row.get(0))
        .optional()?)
}

/// What a node is made from: its message on one line, or its two child lines.
#[derive(Debug, Clone)]
pub enum Source {
    Leaf(String),
    Merge([(Node, String); 2]),
}

impl Source {
    pub fn text(&self) -> String {
        match self {
            Self::Leaf(text) => text.clone(),
            Self::Merge([(_, a), (_, b)]) => format!("{a} {b}"),
        }
    }
}

fn source(conn: &Connection, node: Node) -> Result<Option<Source>> {
    let Some([a, b]) = node.children() else {
        return Ok(log::leaf_source(conn, MessageId(node.index))?.map(Source::Leaf));
    };
    Ok(match (line(conn, a)?, line(conn, b)?) {
        (Some(left), Some(right)) => Some(Source::Merge([(a, left), (b, right)])),
        _ => None,
    })
}

pub fn add_leaf(conn: &Connection, id: MessageId) -> Result<()> {
    grow(conn, Node::leaf(id))
}

/// Stores the line of a node, unless it has one, and what follows from it.
pub fn put(conn: &Connection, node: Node, line: &Line) -> Result<()> {
    if insert(conn, node, line)? && self::line(conn, node.sibling())?.is_some() {
        grow(conn, node.parent())?;
    }
    Ok(())
}

/// First write wins; false if the node had a line.
fn insert(conn: &Connection, node: Node, line: &Line) -> Result<bool> {
    conn.prepare_cached("DELETE FROM due WHERE level = ? AND idx = ?")?
        .execute(params![node.level, node.index])?;
    let inserted = conn
        .prepare_cached("INSERT OR IGNORE INTO node(level, idx, text) VALUES (?, ?, ?)")?
        .execute(params![node.level, node.index, line.as_str()])?;
    Ok(inserted == 1)
}

/// Builds `node` and the nodes above it while their sources fit a line. The
/// first that does not fit is due for the compactor.
fn grow(conn: &Connection, mut node: Node) -> Result<()> {
    while let Some(source) = source(conn, node)? {
        let Ok(line) = Line::parse(&source.text()) else {
            conn.prepare_cached(
                "INSERT OR IGNORE INTO due(level, idx, covered_end) VALUES (?, ?, ?)",
            )?
            .execute(params![node.level, node.index, node.end()])?;
            break;
        };
        if !insert(conn, node, &line)? {
            break;
        }
        node = node.parent();
    }
    Ok(())
}

/// How many nodes wait for the compactor or are with it.
pub fn due_count(conn: &Connection) -> Result<i64> {
    Ok(conn
        .prepare_cached("SELECT COUNT(*) FROM due")?
        .query_row([], |row| row.get(0))?)
}

/// The due node to summarize next, if one is free and the limit allows it:
/// oldest covered end first, on a tie the merge.
pub fn next_due(conn: &Connection) -> Result<Option<Node>> {
    let claimed: i64 = conn
        .prepare_cached("SELECT COUNT(*) FROM due WHERE owner IS NOT NULL")?
        .query_row([], |row| row.get(0))?;
    if claimed >= PARALLEL {
        return Ok(None);
    }
    Ok(conn
        .prepare_cached(
            "SELECT level, idx FROM due WHERE owner IS NULL
             ORDER BY covered_end, level DESC LIMIT 1",
        )?
        .query_row([], |row| {
            Ok(Node {
                level: row.get(0)?,
                index: row.get(1)?,
            })
        })
        .optional()?)
}

/// Takes the next due node for `owner`.
pub fn claim(conn: &Connection, owner: ProcessId) -> Result<Option<(Node, Source)>> {
    let Some(node) = next_due(conn)? else {
        return Ok(None);
    };
    let Some(source) = source(conn, node)? else {
        anyhow::bail!("node {node} is due but has no source");
    };
    conn.execute(
        "UPDATE due SET owner = ? WHERE level = ? AND idx = ?",
        params![owner, node.level, node.index],
    )?;
    Ok(Some((node, source)))
}

pub fn release(conn: &Connection, node: Node, owner: ProcessId) -> Result<()> {
    conn.execute(
        "UPDATE due SET owner = NULL WHERE level = ? AND idx = ? AND owner = ?",
        params![node.level, node.index, owner],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry;
    use crate::store::testing::store;

    #[test]
    fn line_limit_is_in_bytes() {
        let fits = "é".repeat(256);
        assert_eq!(Line::parse(&fits).unwrap().as_str(), fits);
        let long = format!("{fits}a");
        assert_eq!(Line::parse(&long), Err(LineError::TooLong(long.clone())));
        // 511 bytes, then a character of two: the cut must not split it.
        let split = format!("{}é", "a".repeat(511));
        assert_eq!(Line::cut(&split).unwrap().as_str(), "a".repeat(511));
        assert_eq!(Line::cut(&long).unwrap().as_str(), fits);
    }

    #[test]
    fn line_is_one_line_and_not_empty() {
        assert_eq!(Line::parse(" a\n b\r\n").unwrap().as_str(), "a b");
        assert_eq!(Line::parse(" \n "), Err(LineError::Empty));
        assert_eq!(Line::cut(""), Err(LineError::Empty));
    }

    #[test]
    fn node_names() {
        let node = Node::at(12, 4).unwrap();
        assert_eq!((node.level, node.index), (2, 3));
        assert_eq!(node.to_string(), "12+4");
        assert_eq!(
            node.children().unwrap().map(|n| n.to_string()),
            ["12+2", "14+2"]
        );
        for (start, len) in [(1, 2), (0, 3), (0, 0), (-2, 2), (0, i64::MIN)] {
            assert_eq!(Node::at(start, len), None, "{start}+{len}");
        }
    }

    #[test]
    fn short_messages_need_no_compactor() {
        let mut test = store();
        for n in 0..8 {
            test.say(&format!("m{n}"));
        }
        test.store
            .read(|tx| {
                let root = line(tx, Node::at(0, 8).unwrap())?.unwrap();
                assert!(root.starts_with("user [in /w]: m0 user: m1"), "{root}");
                assert_eq!(due_count(tx)?, 0);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn first_write_wins() {
        let mut test = store();
        test.say(&"x".repeat(600));
        let node = Node::at(0, 1).unwrap();
        test.store
            .write(|tx| {
                assert_eq!(due_count(tx)?, 1);
                put(tx, node, &Line::parse("first").unwrap())?;
                put(tx, node, &Line::parse("second").unwrap())?;
                assert_eq!(line(tx, node)?.as_deref(), Some("first"));
                assert_eq!(due_count(tx)?, 0);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn claims_go_oldest_first_and_stop_at_the_limit() {
        let mut test = store();
        for _ in 0..6 {
            test.say(&"x".repeat(600));
        }
        test.store
            .write(|tx| {
                let owner = registry::join(tx, 1)?;
                let take = || claim(tx, owner).unwrap().map(|(node, _)| node.to_string());
                assert_eq!(take().as_deref(), Some("0+1"));
                assert_eq!(take().as_deref(), Some("1+1"));
                let wide = Line::parse(&"y".repeat(400)).unwrap();
                put(tx, Node::at(0, 1).unwrap(), &wide)?;
                put(tx, Node::at(1, 1).unwrap(), &wide)?;
                // The merge ends where the leaf 1+1 did, so before 2+1.
                for expected in ["0+2", "2+1", "3+1", "4+1"] {
                    assert_eq!(take().as_deref(), Some(expected));
                }
                assert_eq!(take(), None);
                release(tx, Node::at(2, 1).unwrap(), owner)?;
                assert_eq!(take().as_deref(), Some("2+1"));
                Ok(())
            })
            .unwrap();
    }
}
