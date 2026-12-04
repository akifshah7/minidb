//! The command-line front end: reads SQL and dot-commands, prints results
//! and errors the way the sqlite3 shell does.

use std::io::{self, BufRead, BufReader, IsTerminal, Write};

use crate::ast::Stmt;
use crate::engine::{Database, Outcome};
use crate::error::{Error, ErrorKind};
use crate::expr::like;
use crate::parser::Parser;
use crate::value::Value;

const HELP: &str = "\
.eqp on|off              Show the plan of each query before running it
.exit                    Exit this program
.headers on|off          Turn display of headers on or off
.help                    Show this message
.indexes ?TABLE?         List names of indexes
.quit                    Exit this program
.schema ?TABLE?          Show the CREATE statements for tables and indexes
.tables ?TABLE?          List names of tables
.timeout MS              Wait this long for another minidb that is writing
                           (default 5000; 0 gives up at once)
.transactions            Show who has the database open and what
                           transactions are open

To see how one query would be run: EXPLAIN QUERY PLAN SELECT ...
To make several changes all-or-nothing: BEGIN; ...; COMMIT;  (or ROLLBACK;)
";

const COMMANDS: &[&str] =
    &["eqp", "exit", "headers", "help", "indexes", "quit", "schema", "tables", "timeout", "transactions"];

/// Output is collected and written in pieces of about this size.
const OUTPUT_CHUNK: usize = 64 * 1024;

pub struct Shell {
    db: Database,
    /// Output not yet written to the terminal or pipe. Nothing is written
    /// until the changes that came before it are safely on disk.
    out: Vec<u8>,
    headers: bool,
    /// `.eqp on`: show each query's plan before running it.
    show_plans: bool,
    /// Set once anything fails; decides the exit status.
    failed: bool,
}

/// Where a piece of SQL came from, which decides how its errors are worded.
enum Origin {
    /// Typed at the prompt.
    Prompt,
    /// Read from piped input; the statement began on this line.
    Line(usize),
    /// Given as a command-line argument.
    Argument,
}

impl Shell {
    pub fn new(db: Database, headers: bool) -> Shell {
        Shell { db, out: Vec::new(), headers, show_plans: false, failed: false }
    }

    /// Run SQL given on the command line. Returns the exit status.
    pub fn run_arguments(&mut self, sql: &[String]) -> i32 {
        for arg in sql {
            let ok = if arg.starts_with('.') {
                self.dot_command(arg) != Some(Flow::Quit) && !self.failed
            } else {
                self.run_sql(arg, &Origin::Argument)
            };
            if !ok {
                break;
            }
        }
        self.finish()
    }

    /// Wrap up before the program ends. Returns the exit status.
    fn finish(&mut self) -> i32 {
        self.flush();
        if let Err(e) = self.db.close() {
            stop(&e.message);
        }
        self.failed as i32
    }

    /// Read statements from standard input until it ends. Returns the exit
    /// status: 1 if anything failed.
    pub fn run_stdin(&mut self, saving: bool) -> i32 {
        let stdin = io::stdin();
        let interactive = stdin.is_terminal();
        if interactive {
            self.print(&format!(
                "minidb version {}\nEnter \".help\" for usage hints.\n",
                env!("CARGO_PKG_VERSION")
            ));
            if !saving {
                self.print("No database file given: everything is gone when you exit.\n");
            }
        }

        let mut input = BufReader::with_capacity(1 << 20, stdin.lock());
        let mut pending = String::new(); // SQL collected so far, not yet complete
        let mut scanner = Completeness::default();
        let mut start_line = 0;
        let mut line_number = 0;
        let mut raw = Vec::new();
        loop {
            if interactive {
                self.print(if pending.is_empty() { "minidb> " } else { "   ...> " });
            }
            // About to wait for more input: first make sure everything done
            // so far is on disk, and show what there is to show.
            if input.buffer().is_empty() {
                self.flush();
            }
            raw.clear();
            match input.read_until(b'\n', &mut raw) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            line_number += 1;
            let line = String::from_utf8_lossy(&raw);
            let line = line.strip_suffix('\n').unwrap_or(&line);

            if pending.is_empty() {
                if line.starts_with('.') {
                    if self.dot_command(line.trim()) == Some(Flow::Quit) {
                        return self.finish();
                    }
                    continue;
                }
                start_line = line_number;
            }
            if !pending.is_empty() {
                pending.push('\n');
            }
            pending.push_str(line);
            scanner.feed(line);
            scanner.feed("\n");

            if scanner.is_blank() {
                // Only whitespace and comments so far: nothing to run or wait for.
                pending.clear();
                scanner = Completeness::default();
            } else if scanner.is_complete() {
                let origin = if interactive { Origin::Prompt } else { Origin::Line(start_line) };
                self.run_sql(&pending, &origin);
                pending.clear();
                scanner = Completeness::default();
            }
        }

        // Input ended. Run what is left, even without a closing semicolon.
        if !pending.trim().is_empty() {
            let origin = if interactive { Origin::Prompt } else { Origin::Line(start_line) };
            self.run_sql(&pending, &origin);
        }
        if interactive {
            self.print("\n");
        }
        self.finish()
    }

    /// Run every statement in `sql`, stopping at the first error.
    /// Returns false if there was one.
    fn run_sql(&mut self, sql: &str, origin: &Origin) -> bool {
        let mut parser = Parser::new(sql);
        loop {
            let result = match parser.next_statement() {
                Ok(None) => return true,
                Ok(Some(stmt)) => {
                    if self.show_plans && !matches!(stmt, Stmt::Explain(_)) {
                        // If the statement is wrong, running it will say so.
                        let explain = Stmt::Explain(Box::new(stmt.clone()));
                        if let Ok(Outcome::Plan(steps)) = self.db.execute(&explain) {
                            self.print_plan(&steps);
                        }
                    }
                    self.db.execute(&stmt)
                }
                Err(e) => Err(e),
            };
            match result {
                Ok(Outcome::Rows { columns, rows }) => self.print_rows(&columns, &rows),
                Ok(Outcome::Plan(steps)) => self.print_plan(&steps),
                Ok(Outcome::Done) => {}
                Err(e) => {
                    self.report(&e, &sql[parser.statement_start()..], parser.statement_start(), origin);
                    return false;
                }
            }
            for warning in std::mem::take(&mut self.db.warnings) {
                self.flush();
                eprintln!("Warning: {warning}");
            }
        }
    }

    /// Print a query plan the way sqlite3 draws it.
    fn print_plan(&mut self, steps: &[String]) {
        if steps.is_empty() {
            return;
        }
        let mut text = String::from("QUERY PLAN\n");
        for (i, step) in steps.iter().enumerate() {
            text.push_str(if i + 1 == steps.len() { "`--" } else { "|--" });
            text.push_str(step);
            text.push('\n');
        }
        self.print(&text);
    }

    fn print_rows(&mut self, columns: &[String], rows: &[Vec<Value>]) {
        if rows.is_empty() {
            return;
        }
        let mut buf: Vec<u8> = Vec::new();
        if self.headers {
            buf.extend_from_slice(columns.join("|").as_bytes());
            buf.push(b'\n');
        }
        for row in rows {
            for (i, value) in row.iter().enumerate() {
                if i > 0 {
                    buf.push(b'|');
                }
                buf.extend_from_slice(&value.output_bytes());
            }
            buf.push(b'\n');
        }
        self.write(&buf);
    }

    /// Print an error to stderr in sqlite3's format. `statement` is the SQL
    /// from the start of the failing statement, which began `base` bytes
    /// into the text the error's offset refers to.
    fn report(&mut self, error: &Error, statement: &str, base: usize, origin: &Origin) {
        if error.kind == ErrorKind::Fatal {
            // The statement was not saved. Results of the statements before
            // it are still shown, but only if those are safely on disk.
            if self.db.earlier_work_is_safe() {
                self.write_out();
            }
            stop(&error.message);
        }
        self.failed = true;
        self.flush();
        let message = error.display_message();
        let context = match error.offset {
            Some(offset) if offset >= base => error_context(statement, offset - base),
            _ => String::new(),
        };
        let kind = match error.kind {
            ErrorKind::Parse => "Parse error",
            ErrorKind::Runtime | ErrorKind::Fatal => "Runtime error",
        };
        match origin {
            Origin::Prompt => eprintln!("{kind}: {message}{context}"),
            Origin::Line(n) => eprintln!("{kind} near line {n}: {message}{context}"),
            Origin::Argument => {
                let stage = match error.kind {
                    ErrorKind::Parse => "in prepare",
                    ErrorKind::Runtime | ErrorKind::Fatal => "stepping",
                };
                eprintln!("Error: {stage}, {message}{context}");
            }
        }
    }

    /// Run a line starting with `.`. `None` means the command failed.
    fn dot_command(&mut self, line: &str) -> Option<Flow> {
        let mut words = line[1..].split_whitespace();
        let Some(name) = words.next() else { return Some(Flow::Continue) };
        let args: Vec<&str> = words.collect();

        let command = command_named(name);
        if matches!(command, "indexes" | "tables" | "schema") {
            // These show what is in the database: see what other
            // processes have saved first, as a query would.
            if let Err(e) = self.db.refresh() {
                self.report(&e, "", 0, &Origin::Prompt);
                return None;
            }
        }
        match (command, args.as_slice()) {
            ("quit" | "exit", _) => return Some(Flow::Quit),
            ("timeout", [ms]) => match ms.parse::<i64>() {
                Ok(ms) => self.db.timeout = std::time::Duration::from_millis(ms.max(0) as u64),
                Err(_) => return self.dot_error("Usage: .timeout MS"),
            },
            ("timeout", _) => return self.dot_error("Usage: .timeout MS"),
            ("help", _) => self.print(HELP),
            ("transactions", _) => {
                if let Err(e) = self.db.peek() {
                    self.report(&e, "", 0, &Origin::Prompt);
                    return None;
                }
                let listing = transactions_listing(&mut self.db);
                self.print(&listing);
            }
            ("headers", [setting]) => match setting.to_ascii_lowercase().as_str() {
                "on" | "yes" | "true" | "1" => self.headers = true,
                "off" | "no" | "false" | "0" => self.headers = false,
                _ => return self.dot_error("Usage: .headers on|off"),
            },
            ("headers", _) => return self.dot_error("Usage: .headers on|off"),
            ("eqp", [setting]) => match setting.to_ascii_lowercase().as_str() {
                "on" | "yes" | "true" | "1" => self.show_plans = true,
                "off" | "no" | "false" | "0" => self.show_plans = false,
                _ => return self.dot_error("Usage: .eqp on|off"),
            },
            ("eqp", _) => return self.dot_error("Usage: .eqp on|off"),
            ("indexes", _) => {
                let listing = indexes_listing(&self.db, args.first().copied());
                self.print(&listing);
            }
            ("tables", _) => {
                let listing = tables_listing(&self.db, args.first().copied());
                self.print(&listing);
            }
            ("schema", _) => {
                let listing = schema_listing(&self.db, args.first().copied());
                self.print(&listing);
            }
            _ => {
                return self.dot_error(&format!(
                    "Error: unknown command or invalid arguments:  \"{name}\". Enter \".help\" for help"
                ));
            }
        }
        self.flush();
        Some(Flow::Continue)
    }

    fn dot_error(&mut self, message: &str) -> Option<Flow> {
        self.failed = true;
        self.flush();
        eprintln!("{message}");
        None
    }

    fn print(&mut self, text: &str) {
        self.write(text.as_bytes());
    }

    fn write(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
        if self.out.len() >= OUTPUT_CHUNK {
            self.flush();
        }
    }

    /// Write out everything printed so far. Output tells whoever is reading
    /// that the statements before it are done, so those statements are
    /// first forced onto disk.
    fn flush(&mut self) {
        if let Err(e) = self.db.sync() {
            stop(&e.message);
        }
        self.write_out();
    }

    fn write_out(&mut self) {
        let mut stdout = io::stdout().lock();
        if stdout.write_all(&self.out).and_then(|_| stdout.flush()).is_err() {
            output_closed();
        }
        self.out.clear();
    }
}

#[derive(PartialEq)]
enum Flow {
    Continue,
    Quit,
}

/// The database file could not be written. Carrying on would mean showing
/// data that is not saved, so stop here; what is already in the file is safe.
/// Any output not yet shown is dropped on purpose: it may describe changes
/// that never reached the disk.
fn stop(message: &str) -> ! {
    eprintln!("Error: {message}\nminidb is stopping. Everything saved before this is safe in the file.");
    std::process::exit(1);
}

/// Whoever was reading our output went away (e.g. `minidb db | head`).
/// There is nothing left to do; exit quietly like a program killed by SIGPIPE.
fn output_closed() -> ! {
    std::process::exit(141);
}

/// The lines sqlite3 prints under a parse error to point at the bad token:
///
/// ```text
///   selec 1;
///   ^--- error here
/// ```
pub fn error_context(sql: &str, offset: usize) -> String {
    let bytes = sql.as_bytes();
    if offset >= bytes.len() {
        return String::new();
    }
    // Show a window of up to 78 bytes, slid right if the error is far in,
    // keeping to character boundaries.
    let (mut start, mut offset) = (0, offset);
    while offset > 50 {
        offset -= 1;
        start += 1;
        while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
            start += 1;
            offset -= 1;
        }
    }
    let rest = &bytes[start..];
    let mut len = rest.len().min(78);
    while len < rest.len() && len > 0 && (rest[len] & 0xc0) == 0x80 {
        len -= 1;
    }
    let code: String = String::from_utf8_lossy(&rest[..len])
        .chars()
        .map(|c| if c.is_ascii_whitespace() || c == '\x0b' { ' ' } else { c })
        .collect();
    if offset < 25 {
        format!("\n  {code}\n  {:offset$}^--- error here", "")
    } else {
        format!("\n  {code}\n  {:width$}error here ---^", "", width = offset - 14)
    }
}

/// The dot-command meant by `name`, which may be any unambiguous
/// abbreviation of it (`.q` for `.quit`); `""` if there is none.
pub fn command_named(name: &str) -> &'static str {
    let candidates: Vec<&str> = COMMANDS.iter().copied().filter(|c| c.starts_with(name)).collect();
    match candidates.as_slice() {
        [only] => only,
        _ => COMMANDS.iter().copied().find(|c| *c == name).unwrap_or(""),
    }
}

/// What `.help` prints.
pub fn help() -> &'static str {
    HELP
}

/// What `.indexes ?TABLE?` prints.
pub fn indexes_listing(db: &Database, pattern: Option<&str>) -> String {
    let mut names: Vec<&str> = db
        .tables()
        .iter()
        .filter(|t| pattern.is_none_or(|pattern| like(pattern, &t.name, None)))
        .flat_map(|t| t.indexes.iter().map(|i| i.name.as_str()))
        .collect();
    names.sort();
    columnize(&names)
}

/// What `.tables ?TABLE?` prints.
pub fn tables_listing(db: &Database, pattern: Option<&str>) -> String {
    let mut names: Vec<&str> = db
        .tables()
        .iter()
        .map(|t| t.name.as_str())
        .filter(|n| pattern.is_none_or(|pattern| like(pattern, n, None)))
        .collect();
    names.sort();
    columnize(&names)
}

/// What `.schema ?TABLE?` prints: tables and the indexes made for them,
/// oldest first.
pub fn schema_listing(db: &Database, pattern: Option<&str>) -> String {
    let mut made: Vec<(u64, String)> = Vec::new();
    for table in db.tables() {
        if pattern.is_some_and(|pattern| !like(pattern, &table.name, None)) {
            continue;
        }
        made.push((table.id, schema_line(&table.sql)));
        for index in &table.indexes {
            if let Some(sql) = &index.sql {
                made.push((index.id, sql.clone()));
            }
        }
    }
    made.sort();
    made.iter().map(|(_, sql)| format!("{sql};\n")).collect()
}

/// One line for each process that has the database open: its process id
/// (marked `*` for this one) and what it is doing.
pub fn transactions_listing(db: &mut Database) -> String {
    let now = crate::sessions::now();
    let mut listing = String::new();
    for session in db.sessions() {
        let mark = if session.ours { '*' } else { ' ' };
        listing.push_str(&format!("{mark} {:<7} {}\n", session.pid, session.describe(now)));
    }
    listing
}

/// A CREATE TABLE statement as `.schema` prints it. sqlite3 adds
/// `IF NOT EXISTS` when the table name is quoted, and so does this.
fn schema_line(sql: &str) -> String {
    match sql.strip_prefix("CREATE TABLE ") {
        Some(rest) if rest.starts_with(['"', '\'']) => format!("CREATE TABLE IF NOT EXISTS {rest}"),
        _ => sql.to_string(),
    }
}

/// Lay names out in columns the way `.tables` does: sorted down each column,
/// as many columns as fit in 80 characters.
fn columnize(names: &[&str]) -> String {
    if names.is_empty() {
        return String::new();
    }
    let width = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
    let per_row = (80 / (width + 2)).max(1);
    let row_count = names.len().div_ceil(per_row);
    let mut out = String::new();
    for row in 0..row_count {
        for (n, i) in (row..names.len()).step_by(row_count).enumerate() {
            if n > 0 {
                out.push_str("  ");
            }
            out.push_str(&format!("{:width$}", names[i]));
        }
        out.push('\n');
    }
    out
}

/// Tracks whether the SQL typed so far is a finished statement, i.e. ends
/// with a semicolon that is not inside a string or comment. Text is fed in
/// as it arrives, so long statements are not rescanned on every line.
#[derive(Default)]
pub struct Completeness {
    state: ScanState,
    /// What has been seen outside whitespace and comments.
    seen: Seen,
    /// `seen` as it was before the latest character, so that the `-` or `/`
    /// that turns out to open a comment can be un-counted.
    seen_before: Seen,
    /// The previous character, to spot `--`, `/*` and `*/`.
    previous: Option<char>,
}

#[derive(Default, Clone, Copy)]
struct Seen {
    /// Anything at all.
    content: bool,
    /// The most recent thing was a semicolon.
    semicolon_last: bool,
}

#[derive(Default, PartialEq, Clone, Copy)]
enum ScanState {
    #[default]
    Sql,
    /// Inside a quoted token that ends at this character.
    Quoted(char),
    LineComment,
    BlockComment,
}

impl Completeness {
    pub fn feed(&mut self, text: &str) {
        for c in text.chars() {
            let previous = self.previous.replace(c);
            match self.state {
                ScanState::Sql => match c {
                    '-' if previous == Some('-') => {
                        self.state = ScanState::LineComment;
                        self.seen = self.seen_before;
                    }
                    '*' if previous == Some('/') => {
                        self.state = ScanState::BlockComment;
                        self.seen = self.seen_before;
                        self.previous = None;
                    }
                    c if c.is_whitespace() => {}
                    _ => {
                        self.seen_before = self.seen;
                        self.seen = Seen { content: true, semicolon_last: c == ';' };
                        match c {
                            '\'' | '"' | '`' => self.state = ScanState::Quoted(c),
                            '[' => self.state = ScanState::Quoted(']'),
                            _ => {}
                        }
                    }
                },
                ScanState::Quoted(end) => {
                    if c == end {
                        self.state = ScanState::Sql;
                    }
                }
                ScanState::LineComment => {
                    if c == '\n' {
                        self.state = ScanState::Sql;
                    }
                }
                ScanState::BlockComment => {
                    if c == '/' && previous == Some('*') {
                        self.state = ScanState::Sql;
                        self.previous = None;
                    }
                }
            }
        }
    }

    /// Ends with a semicolon, outside any string or comment.
    pub fn is_complete(&self) -> bool {
        self.state == ScanState::Sql && self.seen.semicolon_last
    }

    /// Nothing but whitespace and finished comments so far.
    fn is_blank(&self) -> bool {
        self.state == ScanState::Sql && !self.seen.content
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(text: &str) -> Completeness {
        let mut c = Completeness::default();
        // Feed in two pieces to exercise sequences split across calls.
        let middle = text.char_indices().nth(text.chars().count() / 2).map_or(0, |(i, _)| i);
        c.feed(&text[..middle]);
        c.feed(&text[middle..]);
        c
    }

    #[test]
    fn statement_completeness() {
        assert!(scan("select 1;").is_complete());
        assert!(scan("select 1; -- done\n").is_complete());
        assert!(scan("select 1; /* done */ \n").is_complete());
        assert!(!scan("select 1").is_complete());
        assert!(!scan("select 'a;").is_complete());
        assert!(!scan("select \"a;").is_complete());
        assert!(!scan("select 1; /* open").is_complete());
        assert!(!scan("select 1; select 2").is_complete());
        assert!(scan("select 'it''s';").is_complete());
        assert!(scan("select 1 - -1;").is_complete());
        assert!(scan("select 4/2;").is_complete());
    }

    #[test]
    fn blank_input() {
        assert!(scan("  \n").is_blank());
        assert!(scan("-- note\n").is_blank());
        assert!(scan("/* a */ -- b\n").is_blank());
        assert!(!scan("/* open").is_blank());
        assert!(!scan("-\n").is_blank());
        assert!(!scan(";\n").is_blank());
    }

    #[test]
    fn error_marker() {
        assert_eq!(error_context("selec 1;", 0), "\n  selec 1;\n  ^--- error here");
        assert_eq!(
            error_context("select a from u order by 1, 0;", 28),
            "\n  select a from u order by 1, 0;\n                error here ---^"
        );
        assert_eq!(error_context("select", 6), "");
    }

    #[test]
    fn table_listing() {
        assert_eq!(columnize(&["t1", "t2"]), "t1  t2\n");
        assert_eq!(columnize(&[]), "");
        let long = "x".repeat(50);
        assert_eq!(columnize(&["a", &long]), format!("{:50}\n{long}\n", "a"));
    }
}
