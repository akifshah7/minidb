//! minidb: a small SQL database, written from scratch.
//!
//! How a statement flows through the code:
//!
//! ```text
//! shell.rs    reads a line, decides when a statement is complete
//! lexer.rs    text -> tokens
//! parser.rs   tokens -> syntax tree (ast.rs)
//! engine.rs   runs the statement, changing rows (table.rs). For a query:
//!   query.rs      works out what each name refers to (expr.rs)
//!   plan.rs       decides how to find the rows: which index, what order
//!   exec.rs       reads the tables, joins, groups (aggregate.rs), sorts
//!             all of it following SQLite's rules for values (value.rs)
//! storage.rs  appends the statement's changes to the database file
//! shell.rs    prints the rows, or the error
//! ```
//!
//! `minidb -ui` swaps the shell for a full-screen interface (ui.rs, drawn
//! with term.rs). sessions.rs is how each minidb lets the others using the
//! same file see what transaction it has open.
//!
//! All the data is held in memory while minidb runs. The file is a log of
//! changes that is read back in full when the database is opened.
//!
//! ```text
//! ```

mod aggregate;
mod ast;
mod base;
mod engine;
mod error;
mod exec;
mod expr;
mod lexer;
mod parser;
mod plan;
mod query;
mod sessions;
mod shell;
mod storage;
mod table;
mod term;
mod testing;
mod ui;
mod value;

use std::path::Path;

use engine::Database;
use shell::Shell;

/// Parsing and evaluating nested expressions is recursive, so the work runs
/// on a thread with plenty of stack rather than the default main thread.
pub const STACK_SIZE: usize = 256 * 1024 * 1024;

const USAGE: &str = "\
Usage: minidb [OPTIONS] [DATABASE] [SQL...]

Reads SQL from standard input, or runs the SQL given after DATABASE.
DATABASE is the file the data is kept in; it is created if it does not
exist. Without it, or with the name :memory:, nothing is saved.

Options:
  -ui          Full screen: write queries, browse tables, watch transactions
  -header      Print column names above the rows
  -noheader    Do not print column names (default)
  -help        Show this message
  -version     Show the version
";

fn main() {
    // The worker ends the program itself once everything is saved and
    // shown: letting it return would first take the whole database apart
    // row by row, only for the memory to be handed back all at once anyway.
    let worker =
        std::thread::Builder::new().stack_size(STACK_SIZE).spawn(|| std::process::exit(run()));
    let status = match worker.map(|w| w.join()) {
        Ok(Ok(status)) => status,
        _ => 101,
    };
    std::process::exit(status);
}

fn run() -> i32 {
    let mut headers = false;
    let mut full_screen = false;
    let mut positional: Vec<String> = Vec::new();
    for arg in std::env::args().skip(1) {
        // Like sqlite3, options may be written with one dash or two.
        let option = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
        match option {
            Some("header") => headers = true,
            Some("ui") => full_screen = true,
            Some("noheader") => headers = false,
            Some("help") => {
                print!("{USAGE}");
                return 0;
            }
            Some("version") => {
                println!("minidb {}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            Some(_) if positional.is_empty() => {
                eprintln!("minidb: Error: unknown option: {arg}\nUse -help for a list of options.");
                return 1;
            }
            _ => positional.push(arg),
        }
    }

    let (name, sql) = match positional.split_first() {
        Some((name, sql)) => (name.as_str(), sql),
        None => ("", &[][..]),
    };
    let saving = !name.is_empty() && name != ":memory:";
    let db = if saving {
        match Database::open(Path::new(name)) {
            Ok(db) => db,
            Err(reason) => {
                eprintln!("Error: unable to open database \"{name}\": {reason}");
                return 1;
            }
        }
    } else {
        Database::in_memory()
    };

    if full_screen {
        if !sql.is_empty() {
            eprintln!("minidb: Error: -ui takes no SQL on the command line");
            return 1;
        }
        return ui::run(db, if saving { name } else { "in memory" });
    }
    let mut shell = Shell::new(db, headers);
    if sql.is_empty() { shell.run_stdin(saving) } else { shell.run_arguments(sql) }
}
