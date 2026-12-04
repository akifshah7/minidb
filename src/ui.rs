//! The full-screen interface: `minidb -ui DATABASE`.
//!
//! ```text
//!  minidb  shop.db                          TRANSACTION OPEN · 2 changes not saved
//! ─ Tables (3) ────────┬─ Query ───────────────────────────────────────────────
//! › customers      120 │ select name, total from orders
//!   orders       4,301 │ where total > 100;
//!   products        58 │
//! ─ customers ─────────┼─ Results ───────────────────────── 12 rows · 0.4 ms ──
//!   id    int  key     │ name     total
//!   name  text         │ Ann        310
//! ─ Transactions ──────┴───────────────── 3 terminals have this database open ─
//! ● this terminal  open 12s · writing · 2 changes not saved yet
//! ● pid 4250       open 40s · reading · sees older data
//!  Enter run · Ctrl-J new line · Tab next pane · F1 help · Ctrl-Q quit
//! ```
//!
//! [`App`] holds everything shown and reacts to keys; it draws onto a
//! [`Screen`], which is only a grid of characters, so all of it can be
//! tested without a terminal. [`run`] connects it to the real one.

use std::io::IsTerminal;
use std::time::{Duration, Instant};

use crate::ast::Stmt;
use crate::engine::{Database, Outcome};
use crate::error::{BUSY, Error, ErrorKind};
use crate::parser::Parser;
use crate::sessions::{self, Session, Stage};
use crate::shell;
use crate::table::Table;
use crate::term::{Color, Key, Screen, Style, Terminal, char_width, text_width};
use crate::value::{Affinity, Value};

/// Choosing a table shows at most this many of its rows.
const BROWSE_LIMIT: usize = 1000;
/// No column is drawn wider than this; the whole value is a key away.
const WIDEST_COLUMN: usize = 40;
/// How often the tables and transactions shown are brought up to date.
const REFRESH: Duration = Duration::from_secs(1);

const ACCENT: Style = Style::color(Color::Cyan).bold();
const ERROR: Style = Style::color(Color::Red);
const WARNING: Style = Style::color(Color::Yellow);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Pane {
    Tables,
    Query,
    Results,
}

#[derive(PartialEq)]
enum Overlay {
    None,
    Help,
    /// Quitting would abandon an open transaction: asked to confirm.
    ConfirmQuit,
}

// ----- the query being typed ----------------------------------------------------

#[derive(Default)]
struct Editor {
    text: String,
    /// Byte position in `text` where typing goes.
    cursor: usize,
    /// First line shown.
    top: usize,
}

impl Editor {
    fn set(&mut self, text: &str) {
        self.text = text.to_string();
        self.cursor = self.text.len();
        self.top = 0;
    }

    fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    fn before(&self) -> Option<char> {
        self.text[..self.cursor].chars().next_back()
    }

    fn after(&self) -> Option<char> {
        self.text[self.cursor..].chars().next()
    }

    fn left(&mut self) -> bool {
        match self.before() {
            Some(c) => {
                self.cursor -= c.len_utf8();
                true
            }
            None => false,
        }
    }

    fn right(&mut self) -> bool {
        match self.after() {
            Some(c) => {
                self.cursor += c.len_utf8();
                true
            }
            None => false,
        }
    }

    fn word_left(&mut self) {
        while self.before().is_some_and(|c| !c.is_alphanumeric()) {
            self.left();
        }
        while self.before().is_some_and(char::is_alphanumeric) {
            self.left();
        }
    }

    fn word_right(&mut self) {
        while self.after().is_some_and(|c| !c.is_alphanumeric()) {
            self.right();
        }
        while self.after().is_some_and(char::is_alphanumeric) {
            self.right();
        }
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..].find('\n').map_or(self.text.len(), |i| self.cursor + i)
    }

    /// (line, column) of the cursor, the column counted in screen columns.
    fn position(&self) -> (usize, usize) {
        let line = self.text[..self.cursor].matches('\n').count();
        (line, text_width(&self.text[self.line_start()..self.cursor]))
    }

    /// Move to the line above or below, staying in the same column if the
    /// line is long enough. False if there is no such line.
    fn vertical(&mut self, down: bool) -> bool {
        let (_, column) = self.position();
        let target_start = if down {
            let end = self.line_end();
            if end == self.text.len() {
                return false;
            }
            end + 1
        } else {
            let start = self.line_start();
            if start == 0 {
                return false;
            }
            self.text[..start - 1].rfind('\n').map_or(0, |i| i + 1)
        };
        self.cursor = target_start;
        let mut width = 0;
        while let Some(c) = self.after() {
            if c == '\n' || width + char_width(c) > column {
                break;
            }
            width += char_width(c);
            self.right();
        }
        true
    }

    fn delete_back_to(&mut self, start: usize) {
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }
}

// ----- what a statement produced --------------------------------------------------

enum Body {
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
        /// How wide each column is drawn.
        widths: Vec<usize>,
        /// Something to say about the rows, such as that there are more.
        note: Option<String>,
    },
    Text {
        lines: Vec<String>,
        error: bool,
    },
}

struct ResultSet {
    /// The statement, on one line.
    title: String,
    body: Body,
    /// First row (or line) shown.
    top: usize,
    /// The chosen row.
    at: usize,
    /// First column shown.
    left: usize,
    /// When the chosen row is shown on its own, in full: its first line shown.
    detail: Option<usize>,
}

impl ResultSet {
    fn new(title: &str, body: Body) -> ResultSet {
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        ResultSet { title, body, top: 0, at: 0, left: 0, detail: None }
    }

    fn rows(title: &str, columns: Vec<String>, rows: Vec<Vec<Value>>) -> ResultSet {
        let mut widths: Vec<usize> = columns.iter().map(|c| text_width(c).clamp(1, WIDEST_COLUMN)).collect();
        // Enough rows to settle the widths in most cases; rows that turn
        // out to need more get it when they come into view.
        for row in rows.iter().take(1000) {
            widen(&mut widths, row);
        }
        ResultSet::new(title, Body::Rows { columns, rows, widths, note: None })
    }

    fn text(title: &str, text: &str, error: bool) -> ResultSet {
        let lines = text.lines().map(str::to_string).collect();
        ResultSet::new(title, Body::Text { lines, error })
    }

    /// How many rows, or lines, there are to move through.
    fn len(&self) -> usize {
        match &self.body {
            Body::Rows { rows, .. } => rows.len(),
            Body::Text { lines, .. } => lines.len(),
        }
    }
}

/// Make each column wide enough for its value in `row`, up to the limit.
fn widen(widths: &mut [usize], row: &[Value]) {
    for (width, value) in widths.iter_mut().zip(row) {
        if *width < WIDEST_COLUMN {
            *width = (*width).max(text_width(&cell_text(value, WIDEST_COLUMN + 1)).min(WIDEST_COLUMN));
        }
    }
}

/// A value as shown in a cell, cut off after about `limit` characters.
fn cell_text(value: &Value, limit: usize) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Text(text) => text.chars().take(limit).collect(),
        Value::Blob(bytes) => {
            let mut text = String::from("x'");
            for byte in bytes.iter().take(limit / 2) {
                text.push_str(&format!("{byte:02x}"));
            }
            text.push_str(if bytes.len() > limit / 2 { "…" } else { "'" });
            text
        }
        number => number.to_text().unwrap_or_default(),
    }
}

/// 1234567 as "1,234,567".
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn plural(n: usize, what: &str) -> String {
    format!("{} {what}{}", grouped(n), if n == 1 { "" } else { "s" })
}

fn duration_text(elapsed: Duration) -> String {
    let ms = elapsed.as_secs_f64() * 1000.0;
    if ms < 10.0 {
        format!("{ms:.1} ms")
    } else if ms < 1000.0 {
        format!("{ms:.0} ms")
    } else {
        format!("{:.1} s", ms / 1000.0)
    }
}

/// A table or column name as it must be written in SQL to be taken as it is.
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn type_name(affinity: Affinity) -> &'static str {
    match affinity {
        Affinity::Integer => "int",
        Affinity::Text => "text",
        Affinity::Real => "real",
        Affinity::Numeric => "num",
        Affinity::Blob => "any",
    }
}

// ----- where things go on the screen ----------------------------------------------

/// Rows and columns given to each part, for a screen of a certain size.
#[derive(Clone, Copy, Default)]
struct Layout {
    width: usize,
    /// Width of the tables pane; 0 when it is not shown.
    side: usize,
    /// First column and width of the query and results panes.
    main_x: usize,
    main_width: usize,
    /// Row of the "Query" rule; the text follows it.
    query_y: usize,
    query_rows: usize,
    /// Row of the "Results" rule.
    results_y: usize,
    /// Rows under the results rule.
    results_rows: usize,
    /// Row of the "Transactions" rule.
    transactions_y: usize,
    transaction_rows: usize,
    footer_y: usize,
    /// False when the screen is too small to show anything useful.
    usable: bool,
}

// ----- the application ------------------------------------------------------------

pub struct App {
    db: Database,
    /// The database's name, for the top line.
    name: String,
    focus: Pane,
    editor: Editor,
    /// What has been run, oldest first.
    history: Vec<String>,
    /// Which entry of `history` is in the editor, if one was called back,
    /// and what was being typed before.
    recalled: Option<usize>,
    draft: String,
    /// The chosen table, and the first one shown.
    table_at: usize,
    table_top: usize,
    results: Vec<ResultSet>,
    /// Which of `results` is shown.
    showing: usize,
    /// About the last run: how many statements, how long.
    summary: String,
    sessions: Vec<Session>,
    refreshed: Instant,
    /// `.eqp on`: show how each query is run.
    show_plans: bool,
    overlay: Overlay,
    /// Said once on the bottom line, until the next key.
    message: Option<String>,
    /// Text waiting to be run. Running happens after the screen has been
    /// drawn once more, so that it can say "Running".
    pending: Option<(String, bool)>,
    layout: Layout,
    /// Set when the person has asked to leave.
    pub quit: bool,
    /// Set when the database file can no longer be relied on: the reason.
    pub fatal: Option<String>,
}

impl App {
    pub fn new(db: Database, name: &str) -> App {
        let mut app = App {
            db,
            name: name.to_string(),
            focus: Pane::Query,
            editor: Editor::default(),
            history: Vec::new(),
            recalled: None,
            draft: String::new(),
            table_at: 0,
            table_top: 0,
            results: Vec::new(),
            showing: 0,
            summary: String::new(),
            sessions: Vec::new(),
            refreshed: Instant::now(),
            show_plans: false,
            overlay: Overlay::None,
            message: None,
            pending: None,
            layout: Layout::default(),
            quit: false,
            fatal: None,
        };
        app.refresh();
        app
    }

    /// Finish with the database. Call once, after the last key.
    pub fn close(&mut self) -> Result<(), Error> {
        self.db.close()
    }

    /// True if something is waiting to be run: call [`App::work`].
    pub fn has_work(&self) -> bool {
        self.pending.is_some()
    }

    /// True once a second has passed since the last look at what other
    /// terminals are doing.
    pub fn is_stale(&self) -> bool {
        self.refreshed.elapsed() >= REFRESH
    }

    /// See what other terminals have saved and what transactions they have
    /// open.
    pub fn refresh(&mut self) {
        self.refreshed = Instant::now();
        // What is shown must be safely on disk, here as anywhere.
        if let Err(e) = self.db.peek().and_then(|_| self.db.sync()) {
            self.fail(e);
            return;
        }
        self.sessions = self.db.sessions();
        self.table_at = self.table_at.min(self.db.tables().len().saturating_sub(1));
    }

    fn fail(&mut self, error: Error) {
        if error.kind == ErrorKind::Fatal {
            self.fatal = Some(error.message);
        } else {
            self.message = Some(error.display_message());
        }
    }

    // ----- running things ---------------------------------------------------------

    /// Run what is waiting to be run.
    pub fn work(&mut self) {
        let Some((text, remember)) = self.pending.take() else { return };
        self.message = None;
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if remember && self.history.last().map(String::as_str) != Some(text) {
            self.history.push(text.to_string());
        }
        self.recalled = None;
        let started = Instant::now();
        let mut results = Vec::new();
        let (count, failed) = if text.starts_with('.') {
            (1, !self.run_command(text, &mut results))
        } else {
            self.run_sql(text, &mut results)
        };
        if self.fatal.is_some() {
            return;
        }
        // Results tell the reader the statements are done: make it so.
        if let Err(e) = self.db.sync() {
            self.fail(e);
            return;
        }
        self.summary = format!("{} · {}", plural(count, "statement"), duration_text(started.elapsed()));
        if failed {
            self.summary.push_str(" · stopped at an error");
        }
        if results.is_empty() {
            results.push(ResultSet::text(text, "Done. Nothing to show.", false));
        }
        self.showing = results.len() - 1;
        self.results = results;
        self.refresh();
    }

    /// Run every statement in `sql`, stopping at the first error. Returns
    /// how many ran and whether one failed.
    fn run_sql(&mut self, sql: &str, results: &mut Vec<ResultSet>) -> (usize, bool) {
        let mut parser = Parser::new(sql);
        let mut count = 0;
        loop {
            let parsed = parser.next_statement();
            let start = parser.statement_start();
            let outcome = match parsed {
                Ok(None) => return (count, false),
                Ok(Some(stmt)) => {
                    let piece = &sql[start..parser.statement_end().max(start)];
                    if self.show_plans && !matches!(stmt, Stmt::Explain(_)) {
                        let explain = Stmt::Explain(Box::new(stmt.clone()));
                        if let Ok(Outcome::Plan(steps)) = self.db.execute(&explain)
                            && !steps.is_empty()
                        {
                            results.push(ResultSet::text(&format!("plan of: {piece}"), &plan_text(&steps), false));
                        }
                    }
                    self.db.execute(&stmt).map(|outcome| (outcome, piece))
                }
                Err(e) => Err(e),
            };
            match outcome {
                Ok((Outcome::Rows { columns, rows }, piece)) => {
                    results.push(ResultSet::rows(piece, columns, rows));
                }
                Ok((Outcome::Plan(steps), piece)) if !steps.is_empty() => {
                    results.push(ResultSet::text(piece, &plan_text(&steps), false));
                }
                Ok(_) => {}
                Err(e) if e.kind == ErrorKind::Fatal => {
                    self.fatal = Some(e.message);
                    return (count, true);
                }
                Err(e) => {
                    let kind = if e.kind == ErrorKind::Parse { "Parse error" } else { "Runtime error" };
                    let mut text = format!("{kind}: {}", e.display_message());
                    if let Some(offset) = e.offset
                        && offset >= start
                    {
                        text.push_str(&shell::error_context(&sql[start..], offset - start));
                    }
                    if e.code == Some(BUSY) {
                        text.push_str(
                            "\n\nAnother terminal is writing, or this transaction has read data that\n\
                             has since been changed (then ROLLBACK and start again).\n\
                             See Transactions below.",
                        );
                    }
                    results.push(ResultSet::text(&sql[start..], &text, true));
                    return (count, true);
                }
            }
            count += 1;
            for warning in std::mem::take(&mut self.db.warnings) {
                results.push(ResultSet::text("warning", &format!("Warning: {warning}"), true));
            }
        }
    }

    /// Run a line starting with `.`. False if it is not a command.
    fn run_command(&mut self, line: &str, results: &mut Vec<ResultSet>) -> bool {
        let mut words = line[1..].split_whitespace();
        let name = words.next().unwrap_or("");
        let args: Vec<&str> = words.collect();
        let pattern = args.first().copied();
        let command = shell::command_named(name);
        if matches!(command, "indexes" | "tables" | "schema")
            && let Err(e) = self.db.refresh()
        {
            self.fail(e);
            return false;
        }
        let on_off = |setting: &str| match setting.to_ascii_lowercase().as_str() {
            "on" | "yes" | "true" | "1" => Some(true),
            "off" | "no" | "false" | "0" => Some(false),
            _ => None,
        };
        let text = match (command, args.as_slice()) {
            ("quit" | "exit", _) => {
                self.ask_to_quit();
                return true;
            }
            ("help", _) => {
                self.overlay = Overlay::Help;
                shell::help().to_string()
            }
            ("tables", _) => shell::tables_listing(&self.db, pattern),
            ("indexes", _) => shell::indexes_listing(&self.db, pattern),
            ("schema", _) => shell::schema_listing(&self.db, pattern),
            ("transactions", _) => shell::transactions_listing(&mut self.db),
            ("timeout", [ms]) if ms.parse::<i64>().is_ok() => {
                let ms = ms.parse::<i64>().unwrap_or(0).max(0) as u64;
                self.db.timeout = Duration::from_millis(ms);
                format!("A statement now waits up to {ms} ms for another terminal that is writing.")
            }
            ("eqp", [setting]) if on_off(setting).is_some() => {
                self.show_plans = on_off(setting) == Some(true);
                let state = if self.show_plans { "is now shown" } else { "is no longer shown" };
                format!("How each query is run {state}.")
            }
            ("headers", [setting]) if on_off(setting).is_some() => "Column names are always shown here.".to_string(),
            ("timeout", _) => return usage(results, line, "Usage: .timeout MS"),
            ("eqp", _) => return usage(results, line, "Usage: .eqp on|off"),
            ("headers", _) => return usage(results, line, "Usage: .headers on|off"),
            _ => {
                let text = format!(
                    "Error: unknown command or invalid arguments:  \"{name}\". Enter \".help\" for help"
                );
                return usage(results, line, &text);
            }
        };
        let text = if text.is_empty() { "Nothing to show.".to_string() } else { text };
        results.push(ResultSet::text(line, &text, false));
        true
    }

    /// Show the rows of the chosen table.
    fn browse(&mut self) {
        let Some(table) = self.db.tables().get(self.table_at) else { return };
        let sql = format!("select * from {} limit {BROWSE_LIMIT};", quoted(&table.name));
        self.pending = Some((sql, false));
        self.work();
        let total = self.db.tables().get(self.table_at).map_or(0, Table::len);
        if let Some(ResultSet { body: Body::Rows { note, rows, .. }, .. }) = self.results.last_mut()
            && total > rows.len()
        {
            *note = Some(format!("the first {} of {} rows", grouped(rows.len()), grouped(total)));
        }
        self.focus = Pane::Results;
    }

    fn ask_to_quit(&mut self) {
        if self.db.transaction().is_some() {
            self.overlay = Overlay::ConfirmQuit;
        } else {
            self.quit = true;
        }
    }

    // ----- keys -------------------------------------------------------------------

    pub fn key(&mut self, key: Key) {
        self.message = None;
        match self.overlay {
            Overlay::Help => {
                self.overlay = Overlay::None;
                return;
            }
            Overlay::ConfirmQuit => {
                self.overlay = Overlay::None;
                self.quit = matches!(key, Key::Char('y' | 'Y'));
                return;
            }
            Overlay::None => {}
        }
        match key {
            Key::Ctrl('q') => self.ask_to_quit(),
            Key::F(1) => self.overlay = Overlay::Help,
            Key::F(5) => self.run_editor(),
            Key::Tab => {
                self.focus = match self.focus {
                    Pane::Tables => Pane::Query,
                    Pane::Query => Pane::Results,
                    Pane::Results => Pane::Tables,
                }
            }
            Key::BackTab => {
                self.focus = match self.focus {
                    Pane::Tables => Pane::Results,
                    Pane::Query => Pane::Tables,
                    Pane::Results => Pane::Query,
                }
            }
            Key::Unknown => {}
            key => match self.focus {
                Pane::Query => self.query_key(key),
                Pane::Tables => self.tables_key(key),
                Pane::Results => self.results_key(key),
            },
        }
    }

    fn run_editor(&mut self) {
        if self.editor.text.trim().is_empty() {
            return;
        }
        self.pending = Some((std::mem::take(&mut self.editor.text), true));
        self.editor = Editor::default();
        self.message = Some("Running… (if another terminal is writing, this waits for it)".to_string());
    }

    /// Is what has been typed ready to run when Enter is pressed at its end?
    fn is_complete(&self) -> bool {
        let text = self.editor.text.trim_end();
        if text.starts_with('.') {
            return !text.contains('\n');
        }
        let mut scanner = shell::Completeness::default();
        scanner.feed(text);
        scanner.feed("\n");
        scanner.is_complete()
    }

    fn query_key(&mut self, key: Key) {
        let editor = &mut self.editor;
        match key {
            Key::Char(c) => editor.insert(c.encode_utf8(&mut [0; 4])),
            Key::Paste(text) => editor.insert(&text),
            Key::Enter => {
                let at_end = editor.text[editor.cursor..].trim().is_empty();
                if at_end && self.is_complete() {
                    self.run_editor();
                } else {
                    self.editor.insert("\n");
                }
            }
            Key::Ctrl('j') | Key::Alt('\n') => editor.insert("\n"),
            Key::Backspace => {
                if editor.left() {
                    let end = editor.cursor + editor.after().map_or(0, char::len_utf8);
                    editor.text.replace_range(editor.cursor..end, "");
                }
            }
            Key::Delete => {
                if let Some(c) = editor.after() {
                    editor.text.replace_range(editor.cursor..editor.cursor + c.len_utf8(), "");
                }
            }
            Key::Ctrl('d') => {
                if editor.text.is_empty() {
                    self.ask_to_quit();
                } else if let Some(c) = editor.after() {
                    editor.text.replace_range(editor.cursor..editor.cursor + c.len_utf8(), "");
                }
            }
            Key::Left | Key::Ctrl('b') => {
                editor.left();
            }
            Key::Right | Key::Ctrl('f') => {
                editor.right();
            }
            Key::WordLeft => editor.word_left(),
            Key::WordRight => editor.word_right(),
            Key::Home | Key::Ctrl('a') => editor.cursor = editor.line_start(),
            Key::End | Key::Ctrl('e') => editor.cursor = editor.line_end(),
            Key::Up | Key::Ctrl('p') => {
                if !editor.vertical(false) {
                    self.recall(false);
                }
            }
            Key::Down | Key::Ctrl('n') => {
                if !editor.vertical(true) {
                    self.recall(true);
                }
            }
            Key::Ctrl('k') => {
                let end = editor.line_end();
                editor.text.replace_range(editor.cursor..end, "");
            }
            Key::Ctrl('w') => {
                let end = editor.cursor;
                editor.word_left();
                let start = editor.cursor;
                editor.cursor = end;
                editor.delete_back_to(start);
            }
            Key::Ctrl('u') => *editor = Editor::default(),
            Key::Ctrl('c') => {
                if editor.text.is_empty() {
                    self.message = Some("Nothing to clear. Ctrl-Q quits.".to_string());
                }
                self.editor = Editor::default();
                self.recalled = None;
            }
            // Handy without leaving the query: move through the results.
            Key::PageUp | Key::PageDown => self.results_key(key),
            _ => {}
        }
    }

    /// Put an earlier (or, going `forward`, a later) query in the editor.
    fn recall(&mut self, forward: bool) {
        let next = match (self.recalled, forward) {
            (None, false) if !self.history.is_empty() => {
                self.draft = self.editor.text.clone();
                Some(self.history.len() - 1)
            }
            (Some(i), false) if i > 0 => Some(i - 1),
            (Some(i), true) if i + 1 < self.history.len() => Some(i + 1),
            // Past the latest: back to what was being typed.
            (Some(_), true) => None,
            _ => return,
        };
        self.recalled = next;
        match next {
            Some(i) => self.editor.set(&self.history[i].clone()),
            None => self.editor.set(&self.draft.clone()),
        }
    }

    fn tables_key(&mut self, key: Key) {
        let last = self.db.tables().len().saturating_sub(1);
        let page = self.layout.results_rows.max(2) - 1;
        match key {
            Key::Up => self.table_at = self.table_at.saturating_sub(1),
            Key::Down => self.table_at = (self.table_at + 1).min(last),
            Key::PageUp => self.table_at = self.table_at.saturating_sub(page),
            Key::PageDown => self.table_at = (self.table_at + page).min(last),
            Key::Home => self.table_at = 0,
            Key::End => self.table_at = last,
            Key::Enter | Key::Right => self.browse(),
            Key::Esc => self.focus = Pane::Query,
            // Typing means a query is being written.
            Key::Char(_) | Key::Paste(_) => {
                self.focus = Pane::Query;
                self.query_key(key);
            }
            _ => {}
        }
    }

    fn results_key(&mut self, key: Key) {
        let page = self.layout.results_rows.saturating_sub(3).max(1);
        let sets = self.results.len();
        let Some(set) = self.results.get_mut(self.showing) else {
            if matches!(key, Key::Char(_) | Key::Paste(_)) {
                self.focus = Pane::Query;
                self.query_key(key);
            } else if key == Key::Esc {
                self.focus = Pane::Query;
            }
            return;
        };
        let last = set.len().saturating_sub(1);
        if let Some(top) = &mut set.detail {
            // The whole of one row is on show: the keys move through it.
            match key {
                Key::Up => *top = top.saturating_sub(1),
                Key::Down => *top += 1,
                Key::PageUp => *top = top.saturating_sub(page),
                Key::PageDown => *top += page,
                Key::Left if set.at > 0 => {
                    set.at -= 1;
                    *top = 0;
                }
                Key::Right if set.at < last => {
                    set.at += 1;
                    *top = 0;
                }
                Key::Enter | Key::Esc | Key::Char('q') => set.detail = None,
                _ => {}
            }
            return;
        }
        match key {
            Key::Up => set.at = set.at.saturating_sub(1),
            Key::Down => set.at = (set.at + 1).min(last),
            Key::PageUp => set.at = set.at.saturating_sub(page),
            Key::PageDown => set.at = (set.at + page).min(last),
            Key::Home => set.at = 0,
            Key::End => set.at = last,
            Key::Left => set.left = set.left.saturating_sub(1),
            Key::Right => {
                if let Body::Rows { columns, .. } = &set.body {
                    set.left = (set.left + 1).min(columns.len().saturating_sub(1));
                }
            }
            Key::Enter => {
                if matches!(&set.body, Body::Rows { rows, .. } if !rows.is_empty()) {
                    set.detail = Some(0);
                }
            }
            Key::Char('[') => self.showing = self.showing.saturating_sub(1),
            Key::Char(']') => self.showing = (self.showing + 1).min(sets - 1),
            Key::Esc => self.focus = Pane::Query,
            Key::Char(_) | Key::Paste(_) => {
                self.focus = Pane::Query;
                self.query_key(key);
            }
            _ => {}
        }
    }

    // ----- drawing ----------------------------------------------------------------

    fn arrange(&self, width: usize, height: usize) -> Layout {
        let usable = width >= 40 && height >= 12;
        if !usable {
            return Layout { width, usable, ..Layout::default() };
        }
        // Top line, bottom line, and between them the three parts.
        let body = height - 2;
        let listed = self.listed_sessions().len().clamp(1, 4);
        let transaction_rows = listed.min(body / 4);
        let upper = body - transaction_rows - 1;
        // A narrow screen shows the tables only while they are being chosen.
        let side = if width >= 60 {
            (width / 4).clamp(20, 34)
        } else if self.focus == Pane::Tables {
            width
        } else {
            0
        };
        let (main_x, main_width) = match side {
            0 => (0, width),
            side if side >= width => (width, 0),
            side => (side + 1, width - side - 1),
        };
        let wanted = self.editor.text.matches('\n').count() + 1;
        let query_rows = wanted.clamp(3, (upper / 3).max(3));
        let results_rows = upper.saturating_sub(query_rows + 2);
        Layout {
            width,
            side,
            main_x,
            main_width,
            query_y: 1,
            query_rows,
            results_y: 2 + query_rows,
            results_rows,
            transactions_y: 1 + upper,
            transaction_rows,
            footer_y: height - 1,
            usable,
        }
    }

    /// Draw everything.
    pub fn draw(&mut self, screen: &mut Screen) {
        let layout = self.arrange(screen.width, screen.height);
        self.layout = layout;
        if !layout.usable {
            screen.put(0, 0, screen.width, "minidb: make this window bigger", Style::BOLD);
            screen.put(0, 1, screen.width, "(at least 40 wide and 12 high)", Style::DIM);
            return;
        }
        self.draw_top(screen);
        if layout.side > 0 {
            self.draw_tables(screen);
        }
        if layout.main_width > 0 {
            self.draw_query(screen);
            self.draw_results(screen);
        }
        if layout.side > 0 && layout.main_width > 0 {
            // The line between the tables and the rest, joined to the
            // rules that run into it from either side.
            for y in 1..layout.transactions_y {
                let from_left = screen.char_at(layout.side - 1, y) == '─';
                let from_right = screen.char_at(layout.side + 1, y) == '─';
                let joint = match (from_left, from_right) {
                    _ if y == 1 => '┬',
                    (true, true) => '┼',
                    (true, false) => '┤',
                    (false, true) => '├',
                    (false, false) => '│',
                };
                screen.fill(layout.side, y, 1, joint, Style::DIM);
            }
        }
        self.draw_transactions(screen);
        self.draw_bottom(screen);
        match self.overlay {
            Overlay::Help => {
                draw_help(screen);
                screen.cursor = None;
            }
            Overlay::ConfirmQuit => screen.cursor = None,
            Overlay::None => {}
        }
    }

    fn draw_top(&self, screen: &mut Screen) {
        let width = screen.width;
        screen.fill(0, 0, width, ' ', Style::REVERSE);
        let used = screen.put(1, 0, width, "minidb", Style::REVERSE.bold());
        screen.put(used + 3, 0, width.saturating_sub(used + 4), &self.name, Style::REVERSE);
        if let Some(transaction) = self.db.transaction() {
            let mut badge = " TRANSACTION OPEN".to_string();
            if transaction.changes > 0 {
                badge.push_str(&format!(" · {} not saved", plural(transaction.changes, "change")));
            }
            badge.push(' ');
            let badge_width = text_width(&badge).min(width);
            screen.put(width - badge_width, 0, badge_width, &badge, WARNING.reverse().bold());
        }
    }

    /// A line across a pane with its name on it, and something on the right.
    /// `place` is where it starts and how long it is: (x, y, width).
    fn rule(&self, screen: &mut Screen, place: (usize, usize, usize), title: &str, pane: Option<Pane>, right: &str) {
        let (x, y, width) = place;
        screen.fill(x, y, width, '─', Style::DIM);
        let focused = pane == Some(self.focus) && self.overlay == Overlay::None;
        let style = if focused { ACCENT } else { Style::BOLD };
        let label = format!(" {title} ");
        let used = screen.put(x + 1, y, width.saturating_sub(2), &label, style);
        let right_width = text_width(right) + 2;
        if !right.is_empty() && used + right_width + 4 <= width {
            screen.put(x + width - right_width - 1, y, right_width, &format!(" {right} "), Style::DIM);
        }
    }

    fn draw_tables(&mut self, screen: &mut Screen) {
        let Layout { side, transactions_y, .. } = self.layout;
        let rows = transactions_y - 2;
        let tables = self.db.tables();
        self.rule(screen, (0, 1, side), &format!("Tables ({})", tables.len()), Some(Pane::Tables), "");
        if tables.is_empty() {
            screen.put(1, 2, side.saturating_sub(2), "No tables yet.", Style::DIM);
            return;
        }
        // The list gets what it needs, up to half the height; the chosen
        // table's columns get the rest.
        let list_rows = tables.len().min((rows / 2).max(3)).min(rows);
        if self.table_at < self.table_top {
            self.table_top = self.table_at;
        } else if self.table_at >= self.table_top + list_rows {
            self.table_top = self.table_at + 1 - list_rows;
        }
        self.table_top = self.table_top.min(tables.len() - list_rows);
        let focused = self.focus == Pane::Tables;
        for (line, table) in tables.iter().enumerate().skip(self.table_top).take(list_rows) {
            let y = 2 + line - self.table_top;
            let chosen = line == self.table_at;
            let count = grouped(table.len());
            let count_width = count.len().min(side.saturating_sub(4));
            let name_room = side.saturating_sub(count_width + 4);
            screen.put(0, y, 2, if chosen { "›" } else { " " }, ACCENT);
            screen.put(2, y, name_room, &table.name, if chosen { Style::BOLD } else { Style::PLAIN });
            screen.put(side - count_width - 1, y, count_width, &count, Style::DIM);
            if chosen && focused {
                screen.restyle(0, y, side, Style::reverse);
            }
        }
        let details_y = 2 + list_rows;
        let details_rows = rows - list_rows;
        if details_rows < 2 {
            return;
        }
        let table = &tables[self.table_at];
        self.rule(screen, (0, details_y, side), &table.name, None, "");
        let name_width =
            table.columns.iter().map(|c| text_width(&c.name)).max().unwrap_or(0).min(side.saturating_sub(12));
        let mut lines: Vec<(String, String)> = Vec::new();
        for (i, column) in table.columns.iter().enumerate() {
            let mut about = type_name(column.affinity).to_string();
            if table.rowid_alias == Some(i) {
                about.push_str(" key");
            }
            if column.not_null {
                about.push_str(" not null");
            }
            lines.push((column.name.clone(), about));
        }
        for index in &table.indexes {
            let columns: Vec<&str> = index.columns.iter().map(|&c| table.columns[c].name.as_str()).collect();
            let kind = if index.unique { "unique" } else { "index" };
            lines.push((String::new(), format!("{kind} ({})", columns.join(", "))));
        }
        for (i, (name, about)) in lines.iter().enumerate().take(details_rows - 1) {
            let y = details_y + 1 + i;
            if i == details_rows - 2 && lines.len() > details_rows - 1 {
                screen.put(2, y, side.saturating_sub(3), "…", Style::DIM);
                break;
            }
            if name.is_empty() {
                screen.put(2, y, side.saturating_sub(3), about, Style::DIM);
            } else {
                screen.put(2, y, name_width, name, Style::PLAIN);
                screen.put(3 + name_width, y, side.saturating_sub(name_width + 4), about, Style::DIM);
            }
        }
    }

    fn draw_query(&mut self, screen: &mut Screen) {
        let Layout { main_x: x, main_width: width, query_y, query_rows, .. } = self.layout;
        self.rule(screen, (x, query_y, width), "Query", Some(Pane::Query), "");
        let focused = self.focus == Pane::Query;
        let room = width.saturating_sub(2);
        if self.editor.text.is_empty() {
            let hint = "Type SQL here. End it with ; and press Enter.";
            screen.put(x + 1, query_y + 1, room, hint, Style::DIM);
        }
        let (line, column) = self.editor.position();
        if line < self.editor.top {
            self.editor.top = line;
        } else if line >= self.editor.top + query_rows {
            self.editor.top = line + 1 - query_rows;
        }
        // A line longer than the pane slides left to keep the cursor in view.
        let slide = (column + 1).saturating_sub(room);
        for (i, text) in self.editor.text.split('\n').enumerate().skip(self.editor.top).take(query_rows) {
            let y = query_y + 1 + i - self.editor.top;
            let mut skipped = 0;
            let visible: String = text
                .chars()
                .skip_while(|c| {
                    let skip = skipped < slide;
                    skipped += char_width(*c);
                    skip
                })
                .collect();
            screen.put(x + 1, y, room, &visible, Style::PLAIN);
        }
        if focused {
            screen.cursor = Some((x + 1 + column.saturating_sub(slide), query_y + 1 + line - self.editor.top));
        }
    }

    fn draw_results(&mut self, screen: &mut Screen) {
        let Layout { main_x: x, main_width: width, results_y, results_rows, .. } = self.layout;
        let focused = self.focus == Pane::Results;
        let sets = self.results.len();
        let showing = self.showing;
        let mut right = self.summary.clone();
        if sets > 1 {
            right = format!("result {} of {sets} · {right}", showing + 1);
        }
        self.rule(screen, (x, results_y, width), "Results", Some(Pane::Results), &right);
        let (x, y, width, rows) = (x + 1, results_y + 1, width.saturating_sub(2), results_rows);
        if rows == 0 {
            return;
        }
        let Some(set) = self.results.get_mut(showing) else {
            let welcome = [
                "Nothing has been run yet.",
                "",
                "Write a query above, or press Tab to choose a table and Enter to see its rows.",
                "F1 lists the keys.",
            ];
            for (i, line) in welcome.iter().enumerate().take(rows) {
                screen.put(x, y + i, width, line, Style::DIM);
            }
            return;
        };
        // First the statement, so that it is clear what the rows are of.
        let count = match &set.body {
            Body::Rows { rows, note, .. } => {
                let position = if rows.is_empty() { String::new() } else { format!("row {} of ", grouped(set.at + 1)) };
                let note = note.as_ref().map_or(String::new(), |note| format!(" ({note})"));
                format!("{position}{}{note}", plural(rows.len(), "row"))
            }
            Body::Text { .. } => String::new(),
        };
        let count_width = text_width(&count).min(width.saturating_sub(12));
        screen.put(x, y, width.saturating_sub(count_width + 2), &set.title, Style::DIM);
        screen.put(x + width - count_width, y, count_width, &count, Style::DIM);
        let (y, rows) = (y + 1, rows - 1);
        if rows == 0 {
            return;
        }

        match &mut set.body {
            Body::Text { lines, error } => {
                set.at = set.at.min(lines.len().saturating_sub(1));
                // Text is moved through a line at a time.
                set.top = set.at.min(lines.len().saturating_sub(rows));
                for (i, line) in lines.iter().skip(set.top).take(rows).enumerate() {
                    let style = if *error && set.top + i == 0 { ERROR.bold() } else { Style::PLAIN };
                    screen.put(x, y + i, width, line, style);
                }
            }
            Body::Rows { rows: all, columns, .. } if set.detail.is_some() && !all.is_empty() => {
                // One row, every column in full.
                let name_width = columns.iter().map(|c| text_width(c)).max().unwrap_or(0).min(width / 3);
                let value_room = width.saturating_sub(name_width + 3).max(1);
                let mut lines: Vec<(String, String, bool)> = Vec::new();
                for (name, value) in columns.iter().zip(&all[set.at.min(all.len() - 1)]) {
                    let text = cell_text(value, 100_000);
                    let mut first = true;
                    for piece in text.split('\n') {
                        for part in wrapped(piece, value_room) {
                            let label = if first { name.clone() } else { String::new() };
                            lines.push((label, part, value.is_null()));
                            first = false;
                        }
                    }
                }
                let top = set.detail.unwrap_or(0).min(lines.len().saturating_sub(rows));
                set.detail = Some(top);
                for (i, (name, value, null)) in lines.iter().skip(top).take(rows).enumerate() {
                    screen.put(x, y + i, name_width, name, Style::BOLD);
                    screen.put(x + name_width + 1, y + i, 1, "│", Style::DIM);
                    let style = if *null { Style::DIM } else { Style::PLAIN };
                    screen.put(x + name_width + 3, y + i, value_room, value, style);
                }
            }
            Body::Rows { rows: all, columns, widths, .. } => {
                set.at = set.at.min(all.len().saturating_sub(1));
                set.left = set.left.min(columns.len().saturating_sub(1));
                let visible = rows - 1;
                if visible == 0 {
                    return;
                }
                if set.at < set.top {
                    set.top = set.at;
                } else if set.at >= set.top + visible {
                    set.top = set.at + 1 - visible;
                }
                for row in all.iter().skip(set.top).take(visible) {
                    widen(widths, row);
                }
                // Where each column that fits starts.
                let mut places: Vec<(usize, usize, usize)> = Vec::new();
                let mut at = if set.left > 0 { 2 } else { 0 };
                for (i, &column_width) in widths.iter().enumerate().skip(set.left) {
                    if at >= width {
                        break;
                    }
                    places.push((i, at, column_width.min(width - at)));
                    at += column_width + 2;
                }
                let more_right =
                    places.last().is_none_or(|&(i, _, shown)| i + 1 < columns.len() || shown < widths[i]);
                if set.left > 0 {
                    screen.put(x, y, 1, "‹", ACCENT);
                }
                for &(i, start, room) in &places {
                    // A heading sits over its values: to the right if they
                    // are numbers.
                    let numeric = all.iter().skip(set.top).take(visible).all(|row| !matches!(row[i], Value::Text(_) | Value::Blob(_)))
                        && all.iter().skip(set.top).take(visible).any(|row| !row[i].is_null());
                    let indent = if numeric { room.saturating_sub(text_width(&columns[i])) } else { 0 };
                    screen.put(x + start + indent, y, room - indent, &columns[i], Style { underline: true, ..Style::BOLD });
                }
                if more_right && width > 0 {
                    screen.put(x + width - 1, y, 1, "›", ACCENT);
                }
                if all.is_empty() {
                    screen.put(x, y + 1, width, "(no rows)", Style::DIM);
                }
                for (line, row) in all.iter().enumerate().skip(set.top).take(visible) {
                    let row_y = y + 1 + line - set.top;
                    for &(i, start, room) in &places {
                        let value = &row[i];
                        let text = cell_text(value, room + 1);
                        let style = if value.is_null() { Style::DIM } else { Style::PLAIN };
                        // Numbers line up on the right, as in a ledger.
                        let numeric = matches!(value, Value::Integer(_) | Value::Real(_));
                        let indent = if numeric { room.saturating_sub(text_width(&text)) } else { 0 };
                        screen.put(x + start + indent, row_y, room - indent, &text, style);
                    }
                    if line == set.at && focused {
                        screen.restyle(x, row_y, width, Style::reverse);
                    }
                }
            }
        }
    }

    /// The sessions worth a line each: this one if it has a transaction
    /// open, then every other that has one or is waiting.
    fn listed_sessions(&self) -> Vec<&Session> {
        let busy = |s: &&Session| s.status.stage != Stage::None || s.status.waiting != 0;
        let ours = self.sessions.iter().filter(|s| s.ours).filter(busy);
        let others = self.sessions.iter().filter(|s| !s.ours).filter(busy);
        ours.chain(others).collect()
    }

    fn draw_transactions(&self, screen: &mut Screen) {
        let Layout { width, transactions_y: y, transaction_rows: rows, side, main_width, .. } = self.layout;
        let others = self.sessions.len().saturating_sub(1);
        let right = match others {
            _ if self.db.in_memory_only() => "kept in memory only: nothing is saved".to_string(),
            0 => "no other terminal has this database open".to_string(),
            1 => "1 other terminal has this database open".to_string(),
            n => format!("{n} other terminals have this database open"),
        };
        self.rule(screen, (0, y, width), "Transactions", None, &right);
        if side > 0 && main_width > 0 {
            screen.fill(side, y, 1, '┴', Style::DIM);
        }
        let listed = self.listed_sessions();
        if listed.is_empty() {
            screen.put(1, y + 1, width.saturating_sub(2), "No transactions are open.", Style::DIM);
            return;
        }
        let now = sessions::now();
        let changes = self.db.transaction().map_or(0, |t| t.changes);
        for (i, session) in listed.iter().enumerate().take(rows) {
            let y = y + 1 + i;
            if i + 1 == rows && listed.len() > rows {
                let more = format!("… and {} more (.transactions lists them all)", listed.len() - rows + 1);
                screen.put(1, y, width.saturating_sub(2), &more, Style::DIM);
                break;
            }
            let status = &session.status;
            let color = match status.stage {
                _ if status.waiting != 0 => Color::Red,
                Stage::Writing => Color::Yellow,
                Stage::Reading => Color::Cyan,
                _ => Color::Plain,
            };
            let who = if session.ours { "this terminal".to_string() } else { format!("pid {}", session.pid) };
            let mut parts: Vec<String> = Vec::new();
            if status.stage != Stage::None {
                parts.push(format!("open {}", sessions::age(status.since, now)));
            }
            match status.stage {
                Stage::None => {}
                Stage::Begun => parts.push("nothing read yet".to_string()),
                Stage::Reading => parts.push("reading".to_string()),
                Stage::Writing => parts.push("writing: others wait to write until it ends".to_string()),
            }
            if session.ours && changes > 0 {
                parts.push(format!("{} not saved yet", plural(changes, "change")));
            }
            if status.stage == Stage::Reading && session.behind == Some(true) {
                parts.push("sees older data, cannot write until it starts again".to_string());
            }
            if status.waiting != 0 {
                parts.push(format!("waiting {} for its turn to write", sessions::age(status.waiting, now)));
            }
            screen.put(1, y, 1, "●", Style::color(color));
            let used = screen.put(3, y, width.saturating_sub(4), &who, Style::BOLD);
            screen.put(5 + used, y, width.saturating_sub(used + 6), &parts.join(" · "), Style::PLAIN);
        }
    }

    fn draw_bottom(&self, screen: &mut Screen) {
        let (y, width) = (self.layout.footer_y, screen.width);
        if self.overlay == Overlay::ConfirmQuit {
            screen.fill(0, y, width, ' ', ERROR.reverse());
            let question = " A transaction is open; quitting abandons its changes. Quit?  y = yes, any other key = no";
            screen.put(0, y, width, question, ERROR.reverse().bold());
            return;
        }
        if let Some(message) = &self.message {
            screen.put(1, y, width.saturating_sub(2), message, WARNING.bold());
            return;
        }
        let detail = self.results.get(self.showing).is_some_and(|set| set.detail.is_some());
        let keys = match self.focus {
            Pane::Query => "Enter run · Ctrl-J new line · ↑↓ earlier queries · Tab tables, results · F1 help · Ctrl-Q quit",
            Pane::Tables => "↑↓ choose · Enter show rows · Tab query · F1 help · Ctrl-Q quit",
            Pane::Results if detail => "↑↓ scroll · ←→ other rows · Enter back to all rows · F1 help · Ctrl-Q quit",
            Pane::Results => "↑↓ rows · ←→ columns · Enter whole row · [ ] other results · Tab tables · F1 help · Ctrl-Q quit",
        };
        screen.put(1, y, width.saturating_sub(2), keys, Style::DIM);
    }
}

fn usage(results: &mut Vec<ResultSet>, line: &str, text: &str) -> bool {
    results.push(ResultSet::text(line, text, true));
    false
}

/// A query plan the way sqlite3 draws it.
fn plan_text(steps: &[String]) -> String {
    let mut text = String::from("QUERY PLAN\n");
    for (i, step) in steps.iter().enumerate() {
        text.push_str(if i + 1 == steps.len() { "`--" } else { "|--" });
        text.push_str(step);
        text.push('\n');
    }
    text
}

/// `text` cut into pieces no wider than `room` columns.
fn wrapped(text: &str, room: usize) -> Vec<String> {
    let mut pieces = vec![String::new()];
    let mut width = 0;
    for c in text.chars() {
        let w = char_width(c);
        if width + w > room && width > 0 {
            pieces.push(String::new());
            width = 0;
        }
        pieces.last_mut().expect("never empty").push(c);
        width += w;
    }
    pieces
}

const HELP: &[(&str, &str)] = &[
    ("Tab, Shift-Tab", "move between Tables, Query and Results"),
    ("Ctrl-Q", "quit (asks first if a transaction is open)"),
    ("", ""),
    ("Query", ""),
    ("Enter", "run, once the statement ends with ;"),
    ("F5", "run whatever is typed, ; or not"),
    ("Ctrl-J", "start a new line"),
    ("Up, Down", "move; past the first or last line: earlier queries"),
    ("Ctrl-U, Ctrl-C", "clear what is typed"),
    ("PgUp, PgDn", "move through the results without leaving"),
    ("", ""),
    ("Tables", ""),
    ("Enter", "show the rows of the chosen table"),
    ("", ""),
    ("Results", ""),
    ("arrows, PgUp, PgDn", "move through rows and columns"),
    ("Enter", "show the chosen row in full; Enter again to go back"),
    ("[ and ]", "switch between the results of several statements"),
    ("", ""),
    ("Dot-commands", ".schema  .tables  .timeout MS  .eqp on  .help"),
];

fn draw_help(screen: &mut Screen) {
    let width = 76.min(screen.width.saturating_sub(4));
    let height = (HELP.len() + 4).min(screen.height.saturating_sub(2));
    let (x, y) = ((screen.width - width) / 2, (screen.height - height) / 2);
    for row in 0..height {
        screen.fill(x, y + row, width, ' ', Style::PLAIN);
        screen.fill(x, y + row, 1, '│', Style::DIM);
        screen.fill(x + width - 1, y + row, 1, '│', Style::DIM);
    }
    screen.fill(x, y, width, '─', Style::DIM);
    screen.fill(x, y + height - 1, width, '─', Style::DIM);
    for (corner_x, corner_y, corner) in
        [(x, y, '┌'), (x + width - 1, y, '┐'), (x, y + height - 1, '└'), (x + width - 1, y + height - 1, '┘')]
    {
        screen.fill(corner_x, corner_y, 1, corner, Style::DIM);
    }
    screen.put(x + 2, y, width.saturating_sub(4), " Keys ", ACCENT);
    for (i, (keys, what)) in HELP.iter().enumerate().take(height.saturating_sub(4)) {
        let line_y = y + 2 + i;
        if what.is_empty() {
            screen.put(x + 2, line_y, width.saturating_sub(4), keys, ACCENT);
        } else {
            screen.put(x + 3, line_y, 19, keys, Style::BOLD);
            screen.put(x + 23, line_y, width.saturating_sub(25), what, Style::PLAIN);
        }
    }
    screen.put(x + 2, y + height - 1, width.saturating_sub(4), " any key closes this ", Style::DIM);
}

/// Run the full-screen interface until the person quits. Returns the exit
/// status.
pub fn run(db: Database, name: &str) -> i32 {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!("minidb: the full-screen interface needs a terminal to draw on");
        return 1;
    }
    let mut terminal = match Terminal::start() {
        Ok(terminal) => terminal,
        Err(e) => {
            eprintln!("minidb: cannot take over the terminal: {e}");
            return 1;
        }
    };
    let mut app = App::new(db, name);
    while !app.quit && app.fatal.is_none() && !terminal.asked_to_end() {
        let (width, height) = terminal.size();
        let mut screen = Screen::new(width, height);
        app.draw(&mut screen);
        if terminal.draw(&screen).is_err() {
            break; // the terminal has gone away
        }
        if app.has_work() {
            app.work();
            continue;
        }
        if let Some(key) = terminal.key() {
            app.key(key);
        }
        if app.is_stale() && !app.has_work() {
            app.refresh();
        }
    }
    drop(terminal);
    if let Some(reason) = &app.fatal {
        eprintln!("Error: {reason}\nminidb is stopping. Everything saved before this is safe in the file.");
        return 1;
    }
    match app.close() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {}", e.message);
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        App::new(Database::in_memory(), "test")
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            app.key(if c == '\n' { Key::Enter } else { Key::Char(c) });
            app.work();
        }
    }

    fn picture(app: &mut App, width: usize, height: usize) -> String {
        let mut screen = Screen::new(width, height);
        app.draw(&mut screen);
        screen.text()
    }

    #[test]
    fn a_query_is_typed_run_and_shown() {
        let mut app = app();
        type_text(&mut app, "create table pets(id integer primary key, name text not null, legs int);\n");
        type_text(&mut app, "insert into pets values (1, 'Rex', 4), (2, 'Tweety', 2), (3, 'Nemo', null);\n");
        // Enter before the statement is finished starts a new line instead.
        type_text(&mut app, "select name, legs\nfrom pets;");
        let before = picture(&mut app, 90, 24);
        assert!(before.contains("select name, legs\n"), "{before}");
        assert!(!before.contains("3 rows"), "{before}");
        app.key(Key::Enter);
        // The screen says it is running before it does.
        assert!(picture(&mut app, 90, 24).contains("Running"));
        app.work();
        let after = picture(&mut app, 90, 24);
        let expected =
            ["Tables (1)", "› pets", "name text not null", "id   int key", "Rex", "Tweety", "3 rows", "1 statement"];
        for expected in expected {
            assert!(after.contains(expected), "no {expected:?} in:\n{after}");
        }
        // Numbers are lined up on the right under their heading.
        let column_of = |line: &str, what: &str| line[..line.rfind(what).unwrap()].chars().count();
        let heading = after.lines().find(|l| l.contains("name") && l.contains("legs") && !l.contains("select"));
        let rex = after.lines().find(|l| l.contains("Rex")).unwrap();
        assert_eq!(column_of(heading.unwrap(), "legs") + 3, column_of(rex, "4"), "{after}");
        // The editor is empty again, ready for the next one.
        assert!(after.contains("Type SQL here"));
    }

    #[test]
    fn errors_point_at_the_mistake() {
        let mut app = app();
        type_text(&mut app, "selec 1;\n");
        let shown = picture(&mut app, 80, 24);
        assert!(shown.contains("Parse error: near \"selec\": syntax error"), "{shown}");
        assert!(shown.contains("^--- error here"), "{shown}");
        // Statements before the bad one have run; those after have not.
        type_text(&mut app, "create table a(x); select * from nowhere; create table b(x);\n");
        let shown = picture(&mut app, 80, 24);
        assert!(shown.contains("no such table: nowhere") && shown.contains("stopped at an error"), "{shown}");
        assert!(shown.contains("Tables (1)") && shown.contains("› a"), "{shown}");
    }

    #[test]
    fn an_open_transaction_is_hard_to_miss() {
        let mut app = app();
        type_text(&mut app, "create table t(n);\nbegin;\ninsert into t values (1), (2);\n");
        let shown = picture(&mut app, 100, 24);
        assert!(shown.contains("TRANSACTION OPEN · 2 changes not saved"), "{shown}");
        assert!(shown.contains("● this terminal") && shown.contains("2 changes not saved yet"), "{shown}");
        // Quitting now would lose them, so it asks.
        app.key(Key::Ctrl('q'));
        assert!(!app.quit);
        assert!(picture(&mut app, 100, 24).contains("Quit?"));
        app.key(Key::Char('n'));
        assert!(!app.quit);
        type_text(&mut app, "rollback;\n");
        let shown = picture(&mut app, 100, 24);
        assert!(!shown.contains("TRANSACTION OPEN") && shown.contains("No transactions are open."), "{shown}");
        app.key(Key::Ctrl('q'));
        assert!(app.quit);
    }

    #[test]
    fn tables_can_be_browsed() {
        let mut app = app();
        type_text(&mut app, "create table small(a); create table big(n int, note text);\n");
        let values: Vec<String> = (1..=1500).map(|n| format!("({n}, 'note {n}')")).collect();
        app.pending = Some((format!("insert into big values {};", values.join(",")), false));
        app.work();
        app.key(Key::BackTab);
        app.key(Key::Down);
        app.key(Key::Enter);
        let shown = picture(&mut app, 100, 30);
        assert!(shown.contains("› big") && shown.contains("1,500"), "{shown}");
        assert!(shown.contains("row 1 of 1,000 rows (the first 1,000 of 1,500 rows)"), "{shown}");
        assert!(shown.contains("note 1\n") || shown.contains("note 1 "), "{shown}");
        // Now in the results: move down, and look at one row in full.
        app.key(Key::End);
        let shown = picture(&mut app, 100, 30);
        assert!(shown.contains("note 1000"), "{shown}");
        app.key(Key::Enter);
        let shown = picture(&mut app, 100, 30);
        assert!(shown.contains("n    │ 1000") && shown.contains("note │ note 1000"), "{shown}");
        app.key(Key::Esc);
        // Typing anywhere goes to the query.
        app.key(Key::Char('s'));
        assert_eq!((app.focus, app.editor.text.as_str()), (Pane::Query, "s"));
    }

    #[test]
    fn earlier_queries_come_back() {
        let mut app = app();
        type_text(&mut app, "select 1;\nselect 2;\n");
        type_text(&mut app, "sel");
        app.key(Key::Up);
        assert_eq!(app.editor.text, "select 2;");
        app.key(Key::Up);
        assert_eq!(app.editor.text, "select 1;");
        app.key(Key::Up);
        assert_eq!(app.editor.text, "select 1;");
        app.key(Key::Down);
        app.key(Key::Down);
        assert_eq!(app.editor.text, "sel");
    }

    #[test]
    fn editing_keys() {
        let mut app = app();
        app.key(Key::Paste("select 'héllo',\n  42".to_string()));
        assert!(!app.has_work(), "pasting never runs anything");
        app.key(Key::Up);
        app.key(Key::End);
        app.key(Key::Backspace);
        app.key(Key::WordLeft);
        app.key(Key::Char('X'));
        app.key(Key::Home);
        app.key(Key::Delete);
        app.key(Key::Down);
        app.key(Key::Ctrl('k'));
        assert_eq!(app.editor.text, "elect 'Xhéllo'\n");
        app.key(Key::Ctrl('u'));
        assert_eq!(app.editor.text, "");
        // Several statements at once: each result can be looked at.
        type_text(&mut app, "select 'one'; select 'two';\n");
        let shown = picture(&mut app, 80, 24);
        assert!(shown.contains("result 2 of 2") && shown.contains("two"), "{shown}");
        app.key(Key::Tab);
        app.key(Key::Char('['));
        let shown = picture(&mut app, 80, 24);
        assert!(shown.contains("result 1 of 2") && shown.contains("one"), "{shown}");
    }

    #[test]
    fn dot_commands_and_plans() {
        let mut app = app();
        type_text(&mut app, "create table t(a, b); create index t_a on t(a);\n");
        type_text(&mut app, ".schema\n");
        let shown = picture(&mut app, 80, 24);
        assert!(shown.contains("CREATE TABLE t(a, b);") && shown.contains("CREATE INDEX t_a on t(a);"), "{shown}");
        type_text(&mut app, "explain query plan select * from t where a = 1;\n");
        assert!(picture(&mut app, 80, 24).contains("`--SEARCH t USING INDEX t_a (a=?)"));
        type_text(&mut app, ".timeout 250\n");
        assert_eq!(app.db.timeout, Duration::from_millis(250));
        type_text(&mut app, ".nonsense\n");
        assert!(picture(&mut app, 80, 24).contains("unknown command"));
        type_text(&mut app, ".quit\n");
        assert!(app.quit);
    }

    #[test]
    fn what_a_database_holds_cannot_take_over_the_screen() {
        let mut app = app();
        app.key(Key::Paste("select 'a\x1b[2J\nb', x'00ff', null;".to_string()));
        app.key(Key::Enter);
        app.work();
        let shown = picture(&mut app, 80, 24);
        assert!(shown.contains("a·[2J↵b") && shown.contains("x'00ff'") && shown.contains("NULL"), "{shown}");
        assert!(!shown.contains('\x1b'));
    }

    #[test]
    fn any_size_and_any_keys() {
        // Whatever is pressed, on a screen of whatever size, it must not
        // fall over: a cheap random number generator presses the keys.
        let mut seed = 12345u64;
        let mut random = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let mut app = app();
        type_text(&mut app, "create table t(a, b, c); insert into t values (1, '日本語 text', 2.5), (2, null, x'aa');\n");
        type_text(&mut app, "create table u(x integer primary key, y unique);\n");
        let keys = [
            Key::Up, Key::Down, Key::Left, Key::Right, Key::Enter, Key::Tab, Key::BackTab, Key::Esc,
            Key::PageUp, Key::PageDown, Key::Home, Key::End, Key::Backspace, Key::Delete, Key::F(1),
            Key::F(5), Key::WordLeft, Key::WordRight, Key::Ctrl('k'), Key::Ctrl('w'), Key::Ctrl('u'),
            Key::Ctrl('j'), Key::Char('['), Key::Char(']'), Key::Char('s'), Key::Char(';'), Key::Char('語'),
            Key::Paste("select * from t;".to_string()), Key::Paste("begin;\nselect a,\n b from t; .schema".to_string()),
            Key::Paste("rollback;".to_string()), Key::Unknown,
        ];
        for _ in 0..4000 {
            app.key(keys[random(keys.len() as u64) as usize].clone());
            app.work();
            app.quit = false;
            let (width, height) = (random(130) as usize, random(45) as usize);
            let mut screen = Screen::new(width, height);
            app.draw(&mut screen);
        }
    }
}
