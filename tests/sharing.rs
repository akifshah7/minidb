//! Tests for transactions, and for several minidb processes using one
//! database file at the same time.
//!
//! Each `Session` is a real minidb process fed through a pipe, the way a
//! person types into a terminal: one statement, then its answer.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

/// A directory of its own for one test, removed when the test ends.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let name = format!("minidb-share-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(name);
        fs::create_dir_all(&path).unwrap();
        Dir(path)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    /// Every line minidb prints, output and errors alike, in order.
    lines: Receiver<String>,
    sent: u32,
}

impl Session {
    fn open(db: &Path) -> Session {
        Session::open_with(db, None)
    }

    /// `crash_at` makes the process kill itself at that point: see
    /// `tests/persistence.rs`.
    fn open_with(db: &Path, crash_at: Option<&str>) -> Session {
        match crash_at {
            Some(point) => Session::open_set(db, &[("MINIDB_CRASH_AT", point)]),
            None => Session::open_set(db, &[]),
        }
    }

    /// With some of the settings minidb's debug build takes from its
    /// environment (see `src/testing.rs`), and no others.
    fn open_set(db: &Path, settings: &[(&str, &str)]) -> Session {
        let (reader, writer) = std::io::pipe().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_minidb"));
        command.arg(db).stdin(Stdio::piped()).stdout(writer.try_clone().unwrap()).stderr(writer);
        for name in ["MINIDB_CRASH_AT", "MINIDB_LOG_LIMIT", "MINIDB_BLOCK_SIZE", "MINIDB_CHECK"] {
            command.env_remove(name);
        }
        command.envs(settings.iter().copied());
        let mut child = command.spawn().expect("minidb starts");
        drop(command); // our copies of the pipe's writing end
        let stdin = child.stdin.take();
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(reader).lines() {
                if sender.send(line.unwrap_or_default()).is_err() {
                    break;
                }
            }
        });
        Session { child, stdin, lines, sent: 0 }
    }

    /// Type a statement, without waiting for its answer.
    fn send(&mut self, sql: &str) {
        self.sent += 1;
        let text = format!("{sql}\nselect '@{}@';\n", self.sent);
        // The process may have been made to die: then there is nobody to tell.
        let _ = self.stdin.as_mut().unwrap().write_all(text.as_bytes());
    }

    /// The answer to what was last sent, if it comes within `wait`.
    /// `None` also if minidb died before answering.
    fn answer_within(&mut self, wait: Duration) -> Option<String> {
        let marker = format!("@{}@", self.sent);
        let mut answer = String::new();
        loop {
            let line = self.lines.recv_timeout(wait).ok()?;
            if line == marker {
                return Some(answer);
            }
            // "Runtime error near line 12: ..." without the line number.
            let line = match line.split_once(" near line ") {
                Some((kind, rest)) => format!("{kind}:{}", rest.split_once(':').map_or("", |(_, m)| m)),
                None => line,
            };
            answer.push_str(&line);
            answer.push('\n');
        }
    }

    /// Type a statement and wait for its answer.
    fn run(&mut self, sql: &str) -> String {
        self.send(sql);
        self.answer_within(Duration::from_secs(60)).unwrap_or_else(|| panic!("no answer to {sql:?}"))
    }

    /// Leave the way a person does: end of input.
    fn end(mut self) {
        drop(self.stdin.take());
        let _ = self.child.wait();
    }

    /// `kill -9`.
    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const LOCKED: &str = "Runtime error: database is locked (5)\n";

/// Run a whole script in a process of its own; returns (output, errors).
fn script(db: &Path, input: &str) -> (String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_minidb"))
        .arg(db)
        .env_remove("MINIDB_CRASH_AT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    (String::from_utf8_lossy(&output.stdout).into_owned(), String::from_utf8_lossy(&output.stderr).into_owned())
}

#[test]
fn a_transaction_is_all_or_nothing() {
    let dir = Dir::new();
    let db = dir.file("db");
    let mut a = Session::open(&db);
    a.run("create table t(id integer primary key autoincrement, v text unique); create index t_v on t(v);");
    a.run("insert into t(v) values ('one'), ('two');");

    // Rolled back: rows, a table, an index and the id counter all return.
    assert_eq!(a.run("begin;"), "");
    a.run("insert into t(v) values ('three'); update t set v = 'ONE' where id = 1; delete from t where id = 2;");
    a.run("create table extra(x); insert into extra values (1); drop index t_v; create index t_id_v on t(id, v);");
    assert_eq!(a.run("select * from t;"), "1|ONE\n3|three\n");
    assert_eq!(a.run("rollback;"), "");
    assert_eq!(a.run("select * from t;"), "1|one\n2|two\n");
    assert_eq!(a.run(".tables"), "t\n");
    assert_eq!(a.run(".indexes"), "sqlite_autoindex_t_1  t_v                 \n");
    assert_eq!(a.run("select id from t where v = 'two';"), "2\n");

    // A statement that fails inside a transaction undoes only itself.
    a.run("begin;");
    a.run("insert into t(v) values ('three');");
    assert_eq!(
        a.run("insert into t(v) values ('four'), ('one');"),
        "Runtime error: UNIQUE constraint failed: t.v (19)\n"
    );
    a.run("delete from t where id = 1;");
    assert_eq!(a.run("commit;"), "");
    assert_eq!(a.run("select * from t;"), "2|two\n3|three\n");

    // DELETE of everything, rolled back.
    a.run("begin; delete from t; insert into t(v) values ('x');");
    assert_eq!(a.run("select * from t;"), "4|x\n");
    a.run("rollback;");
    assert_eq!(a.run("select * from t; select id from t where v = 'three';"), "2|two\n3|three\n3\n");

    // Leaving with a transaction open abandons it.
    a.run("begin; insert into t(v) values ('never');");
    a.end();
    let (out, err) = script(&db, "select * from t;\ninsert into t(v) values ('next');\nselect max(id) from t;\n");
    assert_eq!((out.as_str(), err.as_str()), ("2|two\n3|three\n4\n", ""));
}

#[test]
fn transaction_mistakes_are_reported_like_sqlite() {
    let dir = Dir::new();
    let mut a = Session::open(&dir.file("db"));
    assert_eq!(a.run("commit;"), "Runtime error: cannot commit - no transaction is active\n");
    assert_eq!(a.run("end;"), "Runtime error: cannot commit - no transaction is active\n");
    assert_eq!(a.run("rollback;"), "Runtime error: cannot rollback - no transaction is active\n");
    assert_eq!(a.run("begin;"), "");
    assert_eq!(a.run("begin immediate;"), "Runtime error: cannot start a transaction within a transaction\n");
    assert_eq!(a.run("end transaction;"), "");
    assert_eq!(a.run("begin exclusive transaction; rollback transaction;"), "");
    assert_eq!(a.run("explain query plan begin;"), "");
    assert_eq!(a.run("commit;"), "Runtime error: cannot commit - no transaction is active\n");
}

#[test]
fn others_see_a_transaction_only_once_it_commits() {
    let dir = Dir::new();
    let db = dir.file("db");
    let (mut a, mut b) = (Session::open(&db), Session::open(&db));
    a.run("create table t(id integer primary key, v);");
    b.run(".timeout 0");

    a.run("begin; insert into t values (1, 'a'); insert into t values (2, 'b');");
    assert_eq!(a.run("select count(*) from t;"), "2\n");
    assert_eq!(b.run("select count(*) from t;"), "0\n");
    // Only one may write at a time; the other is told at once (timeout 0).
    assert_eq!(b.run("insert into t values (3, 'c');"), LOCKED);
    assert_eq!(b.run("begin immediate;"), LOCKED);
    assert_eq!(a.run("commit;"), "");
    assert_eq!(b.run("select count(*) from t;"), "2\n");
    assert_eq!(b.run("insert into t values (3, 'c');"), "");
    assert_eq!(a.run("select count(*) from t;"), "3\n");
    assert_eq!(b.run(".tables"), "t\n");
}

#[test]
fn a_writer_waits_for_the_one_before_it() {
    let dir = Dir::new();
    let db = dir.file("db");
    let (mut a, mut b) = (Session::open(&db), Session::open(&db));
    a.run("create table t(n);");
    a.run("begin immediate; insert into t values (1);");
    // B's insert does not fail: it waits (five seconds by default) ...
    b.send("insert into t values (2);");
    assert_eq!(b.answer_within(Duration::from_millis(300)), None);
    // ... and goes ahead as soon as A is done.
    a.run("commit;");
    assert_eq!(b.answer_within(Duration::from_secs(30)).as_deref(), Some(""));
    assert_eq!(a.run("select * from t;"), "1\n2\n");

    // With a short timeout it gives up.
    a.run("begin immediate;");
    b.run(".timeout 50");
    assert_eq!(b.run("insert into t values (3);"), LOCKED);
    a.run("rollback;");
    assert_eq!(b.run("insert into t values (3);"), "");
}

#[test]
fn a_transaction_keeps_seeing_what_it_first_saw() {
    let dir = Dir::new();
    let db = dir.file("db");
    let (mut a, mut b) = (Session::open(&db), Session::open(&db));
    a.run("create table t(id integer primary key, n); insert into t values (1, 100);");
    a.run(".timeout 0");

    assert_eq!(a.run("begin; select n from t;"), "100\n");
    assert_eq!(b.run("update t set n = n + 1; insert into t values (2, 5);"), "");
    // A still sees the database as it was when it first looked.
    assert_eq!(a.run("select n from t;"), "100\n");
    // And may not write on the strength of what it saw: that would undo
    // B's change. It has to start again.
    assert_eq!(a.run("update t set n = 100 + 10 where id = 1;"), LOCKED);
    assert_eq!(a.run("select n from t;"), "100\n");
    assert_eq!(a.run("rollback;"), "");
    assert_eq!(a.run("begin; select n from t where id = 1;"), "101\n");
    assert_eq!(a.run("update t set n = 101 + 10 where id = 1; commit;"), "");
    assert_eq!(b.run("select * from t;"), "1|111\n2|5\n");

    // A transaction that has not looked yet starts from the latest state.
    a.run("begin;");
    b.run("insert into t values (3, 7);");
    assert_eq!(a.run("update t set n = n + 1; select count(*) from t; commit;"), "3\n");
    assert_eq!(b.run("select sum(n) from t;"), "126\n");
}

/// What `.transactions` prints, with each process id replaced by the name
/// given for it here.
fn transactions(session: &mut Session, names: &[(&Session, &str)]) -> String {
    let mut listing = session.run(".transactions");
    for (other, name) in names {
        listing = listing.replace(&format!("{:<7}", other.child.id()), name);
    }
    listing
}

#[test]
fn open_transactions_can_be_seen_from_any_terminal() {
    let dir = Dir::new();
    let db = dir.file("db");
    let (mut a, mut b, mut c) = (Session::open(&db), Session::open(&db), Session::open(&db));
    a.run("create table t(n); insert into t values (1);");
    let listing = transactions(&mut b, &[(&a, "A"), (&c, "C")]);
    assert_eq!(listing.lines().filter(|l| l.ends_with("no transaction")).count(), 3, "{listing}");
    assert_eq!(listing.lines().filter(|l| l.starts_with('*')).count(), 1, "{listing}");

    assert_eq!(a.run("begin; select count(*) from t;"), "1\n");
    b.run("begin immediate; insert into t values (2);");
    // C wants to write too, and has to wait for B.
    c.send("insert into t values (3);");
    std::thread::sleep(Duration::from_millis(1100));
    let listing = transactions(&mut a, &[(&b, "B"), (&c, "C")]);
    let line = |who: &str| listing.lines().find(|l| l.contains(who)).unwrap_or("").to_string();
    assert!(line("*").contains("transaction open") && line("*").ends_with("reading"), "{listing}");
    assert!(line("B").contains("writing (others cannot write until it ends)"), "{listing}");
    assert!(line("C").contains("no transaction; waiting 1s for its turn to write"), "{listing}");

    // B commits: C gets its turn, and A is left looking at old data.
    b.run("commit;");
    assert_eq!(c.answer_within(Duration::from_secs(30)).as_deref(), Some(""));
    let a_id = format!("{:<7}", a.child.id());
    let listing = b.run(".transactions").replace(&a_id, "A");
    assert!(
        listing.contains("A transaction open") && listing.contains("reading (sees older data;"),
        "{listing}"
    );

    // A terminal that dies is forgotten; when all have left, so is the list.
    a.kill();
    let listing = b.run(".transactions");
    assert_eq!(listing.lines().count(), 2, "{listing}");
    b.end();
    c.end();
    let left: Vec<_> = fs::read_dir(&dir.0).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(left, ["db"]);
}

#[test]
fn someone_else_leaving_does_not_disturb_a_transaction() {
    let dir = Dir::new();
    let db = dir.file("db");
    let mut a = Session::open(&db);
    a.run("create table t(n); insert into t values (1);");
    a.run(".timeout 0");
    assert_eq!(a.run("begin; select count(*) from t;"), "1\n");
    // Another minidb comes, only looks, and goes. Leaving, it marks the
    // file as complete, which changes nothing A has seen.
    assert_eq!(script(&db, "select count(*) from t;").0, "1\n");
    assert_eq!(a.run("insert into t values (2); commit; select count(*) from t;"), "2\n");
}

#[test]
fn a_rewritten_file_is_picked_up_by_everyone() {
    let dir = Dir::new();
    let db = dir.file("db");
    let (mut a, mut b, mut c) = (Session::open(&db), Session::open(&db), Session::open(&db));
    a.run("create table t(id integer primary key, n); insert into t values (1, 0);");
    assert_eq!(b.run("select n from t;"), "0\n");
    assert_eq!(c.run("begin; select n from t;"), "0\n");
    let before = fs::metadata(&db).unwrap().len();

    // Enough changes for A to write the file afresh, more than once.
    let churn: String = (0..4000).map(|_| "update t set n = n + 1;\n").collect();
    assert_eq!(a.run(&churn), "");
    // (Kept in full, 4000 updates would take some 150,000 bytes.)
    let after = fs::metadata(&db).unwrap().len();
    assert!(after < before + 60_000, "the file was not rewritten: {after} bytes");

    // B, still holding the old file, finds the new one, and can add to it.
    assert_eq!(b.run("select n from t;"), "4000\n");
    assert_eq!(b.run("update t set n = n + 1;"), "");
    assert_eq!(a.run("select n from t;"), "4001\n");
    // C's transaction goes on seeing what it first saw.
    assert_eq!(c.run("select n from t;"), "0\n");
    assert_eq!(c.run("commit; select n from t;"), "4001\n");
    assert!(!dir.file("db-minidb-tmp").exists());
}

#[test]
fn rows_are_read_right_while_the_file_is_replaced_again_and_again() {
    // Rows in tiny blocks, and the file written afresh every few
    // statements: what each session reads comes partly from a file, not
    // always the same one, and partly from what it has in memory.
    let settings = [("MINIDB_BLOCK_SIZE", "60"), ("MINIDB_LOG_LIMIT", "400"), ("MINIDB_CHECK", "1")];
    let dir = Dir::new();
    let db = dir.file("db");
    let mut a = Session::open_set(&db, &settings);
    let mut b = Session::open_set(&db, &settings);
    let mut c = Session::open_set(&db, &settings);
    a.run("create table t(id integer primary key, n int, v text unique); create index t_n on t(n);");
    for i in 0..150 {
        assert_eq!(a.run(&format!("insert into t values ({i}, {}, 'v{i}');", i % 10)), "");
    }
    let look = "select count(*), sum(n), min(v), max(v) from t; select id from t where n = 3; \
                select v from t where v > 'v5' order by v desc limit 5; select id from t order by id desc limit 3;";
    let first = b.run(look);
    assert!(first.starts_with("150|675|v0|v99\n3\n13\n"), "{first}");
    assert_eq!(c.run(&format!("begin; {look}")), first);

    for round in 0..6 {
        assert_eq!(a.run("update t set n = n + 1 where id % 2 = 0;"), "");
        assert_eq!(a.run(&format!("delete from t where id % 7 = {round};")), "");
        assert_eq!(b.run(&format!("insert into t values ({}, 3, 'new{round}');", 1000 + round)), "");
        assert_eq!(a.run(&format!("update t set id = id + 2000 where id = {};", 100 + round * 7 + 1)), "");
        // Both see the same, wherever each has its rows from.
        let seen = a.run(look);
        assert_eq!(b.run(look), seen, "round {round}");
        // And C's transaction goes on seeing what it first saw.
        assert_eq!(c.run(look), first, "round {round}");
    }
    assert_eq!(c.run("update t set n = 0;"), "Runtime error: database is locked (5)\n");
    assert_eq!(c.run("rollback;"), "");
    assert_eq!(c.run(look), a.run(look));
    assert_eq!(c.run("update t set n = 0; select sum(n) from t;"), "0\n");
    assert_eq!(b.run("select sum(n) from t;"), "0\n");
}

#[test]
fn many_writers_lose_nothing() {
    let dir = Dir::new();
    let db = dir.file("db");
    script(&db, "create table c(id integer primary key, n); insert into c values (1, 0); create table log(id integer primary key, who);");
    let writers: Vec<_> = (0..5)
        .map(|who| {
            let db = db.clone();
            std::thread::spawn(move || {
                let work = format!("update c set n = n + 1;\ninsert into log(who) values ({who});\n").repeat(300);
                script(&db, &work)
            })
        })
        .collect();
    for writer in writers {
        let (out, err) = writer.join().unwrap();
        assert_eq!((out.as_str(), err.as_str()), ("", ""));
    }
    let (out, err) =
        script(&db, "select n from c; select count(*), count(distinct id), count(distinct who) from log;");
    assert_eq!((out.as_str(), err.as_str()), ("1500\n1500|1500|5\n", ""));
}

#[test]
fn a_new_database_may_be_created_by_several_at_once() {
    for _ in 0..8 {
        let dir = Dir::new();
        let db = dir.file("db");
        let starters: Vec<_> = (0..6)
            .map(|k| {
                let db = db.clone();
                std::thread::spawn(move || {
                    script(&db, &format!("create table if not exists t(k);\ninsert into t values ({k});\n"))
                })
            })
            .collect();
        for starter in starters {
            let (out, err) = starter.join().unwrap();
            assert_eq!((out.as_str(), err.as_str()), ("", ""));
        }
        assert_eq!(script(&db, "select count(*), sum(k) from t;").0, "6|15\n");
    }
}

#[test]
fn a_writer_that_dies_does_not_hold_the_others_up() {
    let dir = Dir::new();
    let db = dir.file("db");
    let mut b = Session::open(&db);
    b.run("create table t(n); insert into t values (1);");
    b.run(".timeout 0");

    // Killed while holding the write lock, mid-transaction.
    let mut a = Session::open(&db);
    a.run("begin immediate; insert into t values (2);");
    assert_eq!(b.run("insert into t values (3);"), LOCKED);
    a.kill();
    assert_eq!(b.run("insert into t values (3);"), "");
    assert_eq!(b.run("select * from t;"), "1\n3\n");

    // Killed half-way through writing a transaction to the file.
    let mut a = Session::open_with(&db, Some("commit:torn:2"));
    assert_eq!(a.run("insert into t values (4);"), "");
    a.send("begin; insert into t values (5); insert into t values (6); commit;");
    assert_eq!(a.answer_within(Duration::from_secs(30)), None); // it died
    // B reads past the wreckage, and its next write clears it away.
    assert_eq!(b.run("select * from t;"), "1\n3\n4\n");
    assert_eq!(b.run("insert into t values (7);"), "");
    b.end();
    let (out, err) = script(&db, "select * from t;");
    assert_eq!((out.as_str(), err.as_str()), ("1\n3\n4\n7\n", ""));

    // Killed just after: the whole transaction is there.
    let mut a = Session::open_with(&db, Some("commit:written:1"));
    a.send("begin; insert into t values (8); insert into t values (9); commit;");
    assert_eq!(a.answer_within(Duration::from_secs(30)), None);
    assert_eq!(script(&db, "select count(*), max(n) from t;").0, "6|9\n");
}
