use std::collections::HashMap;

use anyhow::Result;
use iocraft::prelude::KeyCode;
use rusqlite::Connection;

use super::row::{Row, Style, span};
use super::text::{fit, sanitize, wrap};
use crate::log::{self, MessageId};
use crate::mcp::local_time;
use crate::tree::{self, Node};
use crate::view;

/// The view as a list whose lines open in place, down to the messages.
pub struct Browser {
    /// The lines of the view, then the messages after it.
    roots: Vec<Node>,
    frozen_end: i64,
    /// The text of each line shown; none if it is not summarized yet.
    lines: HashMap<Node, Option<String>>,
    open: HashMap<Node, Opened>,
    selected: Node,
    /// The first row on the screen.
    top: usize,
    /// Rows for the list, as last drawn.
    height: usize,
    width: usize,
}

enum Opened {
    Lines,
    Message { head: String, text: String },
}

struct Item {
    node: Node,
    depth: usize,
}

/// Where an item is among all rows of the list.
struct Place {
    node: Node,
    start: usize,
    end: usize,
}

impl Browser {
    /// None if the memory is empty.
    pub fn load(conn: &Connection) -> Result<Option<Self>> {
        let mut browser = Self {
            roots: Vec::new(),
            frozen_end: 0,
            lines: HashMap::new(),
            open: HashMap::new(),
            selected: Node { level: 0, index: 0 },
            top: 0,
            height: 1,
            width: 1,
        };
        browser.refresh(conn)?;
        let Some(last) = browser.roots.last() else {
            return Ok(None);
        };
        browser.selected = *last;
        Ok(Some(browser))
    }

    /// Reads the view again. What is open stays open where it still shows.
    pub fn refresh(&mut self, conn: &Connection) -> Result<()> {
        let extent = view::extent(conn)?;
        self.frozen_end = extent.frozen_end;
        self.roots.clear();
        for line in view::lines(conn)? {
            self.roots.push(line.node);
            self.lines.insert(line.node, Some(line.text));
        }
        for id in extent.end..log::count(conn)? {
            let node = Node::leaf(MessageId(id));
            self.roots.push(node);
            self.lines.insert(node, None);
        }
        // Lines without a summary may have one now.
        for (node, text) in &mut self.lines {
            if text.is_none() {
                *text = tree::line(conn, *node)?;
            }
        }
        // A merge may have taken the selected line into a larger one.
        let items = self.items();
        let shown = |node: Node| items.iter().any(|item| item.node == node);
        let end = extent.end;
        let mut selected = self.selected;
        while !shown(selected) && selected.end() < end {
            selected = selected.parent();
        }
        if shown(selected) {
            self.selected = selected;
        } else if let Some(last) = self.roots.last() {
            self.selected = *last;
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.roots.len()
    }

    fn items(&self) -> Vec<Item> {
        fn visit(browser: &Browser, node: Node, depth: usize, items: &mut Vec<Item>) {
            items.push(Item { node, depth });
            if let (Some(Opened::Lines), Some(children)) =
                (browser.open.get(&node), node.children())
            {
                for child in children {
                    visit(browser, child, depth + 1, items);
                }
            }
        }
        let mut items = Vec::new();
        for root in &self.roots {
            visit(self, *root, 0, &mut items);
        }
        items
    }

    pub fn key(&mut self, conn: &Connection, code: KeyCode) -> Result<()> {
        let (_, places) = self.draw();
        let Some(at) = places.iter().position(|place| place.node == self.selected) else {
            return Ok(());
        };
        let page = self.height.saturating_sub(1).max(1);
        match code {
            // A message can be longer than the screen: scroll through it first.
            KeyCode::Down if places[at].end > self.top + self.height => self.top += 1,
            KeyCode::Up if places[at].start < self.top => self.top -= 1,
            KeyCode::Down => self.select(places.get(at + 1)),
            KeyCode::Up => self.select(at.checked_sub(1).and_then(|at| places.get(at))),
            KeyCode::PageDown | KeyCode::PageUp => {
                let last = places.last().map_or(0, |place| place.end);
                self.top = if code == KeyCode::PageDown {
                    (self.top + page).min(last.saturating_sub(self.height))
                } else {
                    self.top.saturating_sub(page)
                };
                let row = if code == KeyCode::PageDown {
                    self.top + self.height - 1
                } else {
                    self.top
                };
                if let Some(place) = places.iter().find(|place| place.end > row) {
                    self.selected = place.node;
                }
            }
            KeyCode::Home => self.select(places.first()),
            KeyCode::End => self.select(places.last()),
            KeyCode::Enter | KeyCode::Right => self.open(conn)?,
            KeyCode::Left => self.back(),
            _ => {}
        }
        Ok(())
    }

    fn select(&mut self, place: Option<&Place>) {
        if let Some(place) = place {
            self.selected = place.node;
            self.reveal();
        }
    }

    /// Scrolls as little as it takes to show the selected line.
    fn reveal(&mut self) {
        let (_, places) = self.draw();
        if let Some(place) = places.iter().find(|place| place.node == self.selected) {
            let lowest = place.end.saturating_sub(self.height);
            self.top = self.top.clamp(lowest.min(place.start), place.start);
        }
    }

    fn open(&mut self, conn: &Connection) -> Result<()> {
        let node = self.selected;
        let opened = match node.children() {
            Some(children) => {
                for child in children {
                    self.lines.insert(child, tree::line(conn, child)?);
                }
                Opened::Lines
            }
            None => {
                let Some(message) = log::get(conn, MessageId(node.index))? else {
                    return Ok(());
                };
                let (time, kind) = (local_time(message.created_at), message.kind.tag());
                Opened::Message {
                    head: format!("{kind}, {time}, in {}", sanitize(&message.cwd)),
                    text: sanitize(&message.text),
                }
            }
        };
        self.open.insert(node, opened);
        self.reveal();
        Ok(())
    }

    /// Closes the selected line, or else the one that it came out of.
    fn back(&mut self) {
        if self.open.remove(&self.selected).is_none() && !self.roots.contains(&self.selected) {
            self.selected = self.selected.parent();
            self.open.remove(&self.selected);
        }
        self.reveal();
    }

    /// All rows of the list, and where each line is in them.
    fn draw(&self) -> (Vec<Row>, Vec<Place>) {
        let mut rows: Vec<Row> = Vec::new();
        let mut places = Vec::new();
        for item in self.items() {
            let start = rows.len();
            self.draw_item(&item, &mut rows);
            places.push(Place {
                node: item.node,
                start,
                end: rows.len(),
            });
            let boundary = item.node.end() == self.frozen_end;
            if boundary && item.node.end() < self.roots.last().map_or(0, |node| node.end()) {
                let label = "── cached above, recent below ";
                let rest = self.width.saturating_sub(label.chars().count());
                let rule = format!("{label}{}", "─".repeat(rest));
                rows.push(vec![span(fit(&rule, self.width), Style::Dim)]);
            }
        }
        (rows, places)
    }

    fn draw_item(&self, item: &Item, rows: &mut Vec<Row>) {
        let selected = item.node == self.selected;
        let mark = if selected { "› " } else { "  " };
        let column = self.roots.iter().map(|node| node.to_string().len()).max();
        let name = format!(
            "{mark}{}{:<2$} ",
            "  ".repeat(item.depth),
            item.node.to_string(),
            column.unwrap_or_default(),
        );
        let indent = name.chars().count();
        let room = self.width.saturating_sub(indent);
        let line = self.lines.get(&item.node).and_then(Option::as_deref);
        let text = line.map_or_else(|| "(not summarized yet)".to_owned(), sanitize);
        let style = if selected {
            Style::Strong
        } else {
            Style::Plain
        };
        let name_style = if selected { Style::Accent } else { Style::Dim };
        let shown = if selected {
            wrap(&text, room)
        } else {
            vec![fit(&text, room)]
        };
        for (n, part) in shown.into_iter().enumerate() {
            let name = if n == 0 {
                name.clone()
            } else {
                " ".repeat(indent)
            };
            rows.push(vec![
                span(fit(&name, self.width), name_style),
                span(part, style),
            ]);
        }
        if let Some(Opened::Message { head, text }) = self.open.get(&item.node) {
            let margin = " ".repeat(indent.min(self.width / 4));
            let room = self.width.saturating_sub(margin.len());
            rows.push(vec![span(
                format!("{margin}{}", fit(head, room)),
                Style::Dim,
            )]);
            for part in wrap(text, room) {
                rows.push(vec![span(format!("{margin}{part}"), Style::Plain)]);
            }
        }
    }

    pub fn render(&mut self, width: usize, height: usize) -> Vec<Row> {
        let resized = (self.width, self.height) != (width, height);
        (self.width, self.height) = (width, height);
        if resized {
            self.reveal();
        }
        let (rows, _) = self.draw();
        self.top = self.top.min(rows.len().saturating_sub(height));
        rows.into_iter().skip(self.top).take(height).collect()
    }
}
