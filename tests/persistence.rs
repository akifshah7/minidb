//! Tests that data is kept between runs, and that nothing is lost when
//! minidb dies part-way through its work.
//!
//! Dying is done for real: a debug build of minidb kills itself (as
//! `kill -9` would) at a point named in the `MINIDB_CRASH_AT` variable.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

struct Run {
    stdout: String,
    stderr: String,
    /// The exit status, or `None` if minidb was killed.
    status: Option<i32>,
}

/// A directory of its own for one test, removed when the test ends.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let name = format!("minidb-test-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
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

fn run_with(db: &Path, input: &str, crash_at: Option<&str>) -> Run {
    match crash_at {
        Some(point) => run_set(db, input, &[("MINIDB_CRASH_AT", point)]),
        None => run_set(db, input, &[]),
    }
}

/// The settings minidb's debug build takes from its environment: where to
/// die, and the ones described in `src/testing.rs`.
const SETTINGS: [&str; 4] = ["MINIDB_CRASH_AT", "MINIDB_LOG_LIMIT", "MINIDB_BLOCK_SIZE", "MINIDB_CHECK"];

/// Run minidb with some of those settings, and no others.
fn run_set(db: &Path, input: &str, settings: &[(&str, &str)]) -> Run {
    let mut command = Command::new(env!("CARGO_BIN_EXE_minidb"));
    command.arg(db).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for name in SETTINGS {
        command.env_remove(name);
    }
    command.envs(settings.iter().copied());
    let mut child = command.spawn().expect("minidb starts");
    // minidb may die before it has read everything; that is the point.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let output = child.wait_with_output().unwrap();
    Run {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        status: output.status.code(),
    }
}

/// Run SQL that is expected to work, and return what it printed.
fn sql(db: &Path, input: &str) -> String {
    let run = run_with(db, input, None);
    assert_eq!((run.stderr.as_str(), run.status), ("", Some(0)), "running {input:?}");
    run.stdout
}

/// Run SQL with minidb set to die at `point`, and check that it did.
fn crash(db: &Path, input: &str, point: &str) -> Run {
    let run = run_with(db, input, Some(point));
    assert_eq!(run.status, None, "minidb should have been killed at {point}; stderr: {}", run.stderr);
    run
}

fn size(path: &Path) -> u64 {
    fs::metadata(path).unwrap().len()
}

#[test]
fn data_is_kept_between_runs() {
    let dir = Dir::new();
    let db = dir.file("db");
    sql(&db, "create table t(id integer primary key, name text, score real, raw blob);");
    sql(&db, "insert into t values (1, 'one', 1.5, x'00ff'), (2, null, -0.0, x''), (3, 'thrée', 1e300, null);");
    sql(&db, "update t set name = 'TWO' where id = 2; delete from t where id = 1;");
    sql(&db, "create table other(a); insert into other values (1); drop table other;");
    assert_eq!(
        sql(&db, "select id, name, score, length(raw), typeof(raw) from t;\n.tables\n"),
        "2|TWO|0.0|0|blob\n3|thrée|1.0e+300||null\nt\n"
    );
    assert_eq!(
        sql(&db, ".schema"),
        "CREATE TABLE t(id integer primary key, name text, score real, raw blob);\n"
    );
}

#[test]
fn a_statement_that_fails_saves_nothing() {
    let dir = Dir::new();
    let db = dir.file("db");
    sql(&db, "create table t(a unique); insert into t values (1), (2);");
    let before = size(&db);
    let run = run_with(&db, "insert into t values (3), (4), (1);\nupdate t set a = 1;\n", None);
    assert_eq!(run.status, Some(1));
    assert!(run.stderr.contains("UNIQUE constraint failed"), "{}", run.stderr);
    assert_eq!(size(&db), before);
    assert_eq!(sql(&db, "select * from t;"), "1\n2\n");
}

#[test]
fn rowids_are_not_reused_after_a_restart() {
    let dir = Dir::new();
    let db = dir.file("db");
    sql(&db, "create table t(id integer primary key autoincrement, v);");
    sql(&db, "insert into t(v) values ('a'), ('b'), ('c'); delete from t where id > 1;");
    sql(&db, "insert into t(v) values ('d');");
    assert_eq!(sql(&db, "select * from t;"), "1|a\n4|d\n");
    // The same again across a rewrite of the file, which must carry the
    // highest rowid over even though the row that had it is gone.
    sql(&db, "delete from t;");
    let churn: String = (0..3000).map(|i| format!("insert into t(v) values ({i}); delete from t;\n")).collect();
    sql(&db, &churn);
    // Left alone, 6000 statements would take some 190,000 bytes.
    assert!(size(&db) < 60_000, "the file was not rewritten: {} bytes", size(&db));
    sql(&db, "insert into t(v) values ('e');");
    assert_eq!(sql(&db, "select * from t;"), "3005|e\n");
}

#[test]
fn killed_while_writing_a_statement() {
    let dir = Dir::new();
    let db = dir.file("db");
    sql(&db, "create table t(a); insert into t values (1);");
    // Dies half-way through writing the second of these two statements.
    crash(&db, "insert into t values (2);\ninsert into t values (3), (4), (5);\n", "commit:torn:2");
    // The first is there whole, the second not at all.
    assert_eq!(sql(&db, "select * from t;"), "1\n2\n");
    // And the file carries on working.
    sql(&db, "insert into t values (6);");
    assert_eq!(sql(&db, "select * from t;"), "1\n2\n6\n");
}

#[test]
fn killed_right_after_a_statement() {
    let dir = Dir::new();
    let db = dir.file("db");
    sql(&db, "create table t(a); insert into t values (1);");
    // Dies the moment the statement is written: before any sync, before
    // anything is printed, before a clean exit.
    let run = crash(&db, "insert into t values (2), (3); select 'not reached';\n", "commit:written:1");
    assert_eq!(run.stdout, "");
    assert_eq!(sql(&db, "select * from t;"), "1\n2\n3\n");
}

#[test]
fn killed_while_creating_the_file() {
    for point in ["rewrite:torn:1", "rewrite:written:1"] {
        let dir = Dir::new();
        let db = dir.file("db");
        crash(&db, "create table t(a);\n", point);
        // Nothing was saved, and what is left is a usable empty database.
        assert_eq!(sql(&db, ".tables"), "", "{point}");
        sql(&db, "create table t(a); insert into t values (1);");
        assert_eq!(sql(&db, "select * from t;"), "1\n", "{point}");
        assert!(!dir.file("db-minidb-tmp").exists(), "{point}: temporary file left behind");
    }
    let dir = Dir::new();
    let db = dir.file("db");
    crash(&db, "create table t(a);\n", "rewrite:renamed:1");
    assert_eq!(sql(&db, ".tables"), "t\n");
}

#[test]
fn killed_while_rewriting_the_file() {
    // Enough updates that the file gets rewritten during the last run.
    let pad = "x".repeat(200);
    let fill: String = (0..40).map(|i| format!("insert into t values ({i}, 0, '{pad}');\n")).collect();
    let churn: String = (0..40).map(|_| "update t set n = n + 1;\n").collect();
    for point in ["rewrite:torn:1", "rewrite:written:1", "rewrite:renamed:1"] {
        let dir = Dir::new();
        let db = dir.file("db");
        sql(&db, "create table t(id integer primary key, n, pad);");
        sql(&db, &fill);
        // Dies during the rewrite; the statements after it never run.
        crash(&db, &churn, point);
        // Whichever file survived, it holds every statement that did run:
        // each row has been updated the same number of times.
        let rows = sql(&db, "select n from t;");
        let n: u32 = rows.lines().next().unwrap().parse().unwrap();
        assert!(n > 3 && n < 40, "{point}: {n} updates");
        assert_eq!(rows, format!("{n}\n").repeat(40), "{point}");
        assert!(!dir.file("db-minidb-tmp").exists(), "{point}: temporary file left behind");
        sql(&db, "update t set n = n + 1 where id = 0;");
        assert_eq!(sql(&db, "select n from t where id = 0;"), format!("{}\n", n + 1), "{point}");
    }
}

#[test]
fn the_file_does_not_grow_without_end() {
    let dir = Dir::new();
    let db = dir.file("db");
    sql(&db, "create table t(id integer primary key, n); insert into t values (1, 0);");
    // Six hundred thousand bytes of changes, all to the one small row.
    let churn: String = (0..20_000).map(|_| "update t set n = n + 1;\n").collect();
    sql(&db, &churn);
    assert_eq!(sql(&db, "select * from t;"), "1|20000\n");
    assert!(size(&db) < 80_000, "the file is {} bytes", size(&db));
}

#[test]
fn an_unfinished_end_is_dropped_but_damage_is_reported() {
    let dir = Dir::new();
    let db = dir.file("db");
    sql(&db, "create table t(a);");
    sql(&db, "insert into t values ('first');");
    let good = fs::read(&db).unwrap();
    sql(&db, "insert into t values ('second');");
    let full = fs::read(&db).unwrap();

    // Cut anywhere inside the last statement: opens, without that statement.
    for cut in good.len()..full.len() - 24 {
        fs::write(&db, &full[..cut]).unwrap();
        assert_eq!(sql(&db, "select * from t;"), "first\n", "cut at {cut}");
    }
    // Rubbish after the end, as a power cut can leave: dropped.
    let mut with_rubbish = full.clone();
    with_rubbish.extend_from_slice(&[0u8; 300]);
    with_rubbish.extend_from_slice(b"\xd1mdb and some more bytes that are not a statement");
    fs::write(&db, &with_rubbish).unwrap();
    assert_eq!(sql(&db, "select * from t;"), "first\nsecond\n");

    // A changed byte in the middle is damage. minidb must say so, and must
    // not "repair" the file by throwing the rest away.
    let mut damaged = full.clone();
    damaged[good.len() - 30] ^= 0x01;
    fs::write(&db, &damaged).unwrap();
    let run = run_with(&db, "insert into t values ('third');\n", None);
    assert_eq!(run.status, Some(1));
    assert!(run.stderr.contains("unable to open database") && run.stderr.contains("damaged"), "{}", run.stderr);
    assert_eq!(fs::read(&db).unwrap(), damaged, "a damaged file must be left alone");
}

#[test]
fn other_files_are_never_overwritten() {
    let dir = Dir::new();
    let notes = dir.file("notes.txt");
    fs::write(&notes, "not a database\n").unwrap();
    let run = run_with(&notes, "create table t(a);\n", None);
    assert_eq!(run.status, Some(1));
    assert!(run.stderr.contains("file is not a minidb database"), "{}", run.stderr);
    assert_eq!(fs::read_to_string(&notes).unwrap(), "not a database\n");

    let run = run_with(&dir.file("no/such/dir/db"), "select 1;\n", None);
    assert_eq!(run.status, Some(1));
    assert!(run.stderr.starts_with("Error: unable to open database"), "{}", run.stderr);
}

#[test]
fn nothing_is_saved_without_a_file_name() {
    let dir = Dir::new();
    let run = Command::new(env!("CARGO_BIN_EXE_minidb"))
        .current_dir(&dir.0)
        .args([":memory:", "create table t(a); insert into t values (1); select * from t;"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout), "1\n");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn links_and_permissions_survive_a_rewrite() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new();
    let real = dir.file("real");
    let link = dir.file("link");
    sql(&real, "create table t(id integer primary key, n); insert into t values (1, 0);");
    fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let churn: String = (0..3000).map(|_| "update t set n = n + 1;\n").collect();
    sql(&link, &churn);
    assert!(size(&real) < 50_000, "the file was not rewritten: {} bytes", size(&real));
    assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert_eq!(fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(sql(&real, "select * from t;"), "1|3000\n");
}

#[test]
fn indexes_are_kept_between_runs() {
    let dir = Dir::new();
    let db = dir.file("db");
    sql(&db, "create table t(id integer primary key, a int, b text);");
    sql(&db, "insert into t values (1, 10, 'x'), (2, 20, 'y'), (3, 10, 'z');");
    sql(&db, "create index t_a on t(a); create unique index t_b on t(b); create index gone on t(a, b);");
    sql(&db, "drop index gone; insert into t values (4, 10, 'w'); delete from t where id = 1;");

    assert_eq!(sql(&db, ".indexes"), "t_a  t_b\n");
    assert_eq!(
        sql(&db, ".schema"),
        "CREATE TABLE t(id integer primary key, a int, b text);\n\
         CREATE INDEX t_a on t(a);\n\
         CREATE UNIQUE INDEX t_b on t(b);\n"
    );
    // The index is used, and knows about the changes made since.
    assert_eq!(
        sql(&db, "explain query plan select id from t where a = 10;\nselect id from t where a = 10;"),
        "QUERY PLAN\n`--SEARCH t USING COVERING INDEX t_a (a=?)\n3\n4\n"
    );
    // A unique index still refuses duplicates after a restart.
    let run = run_with(&db, "insert into t values (5, 30, 'y');", None);
    assert_eq!(run.stderr.lines().next(), Some("Runtime error near line 1: UNIQUE constraint failed: t.b (19)"));
    assert_eq!(sql(&db, "select count(*) from t;"), "3\n");

    // Dropping the table takes its indexes with it, for good.
    sql(&db, "drop table t;");
    assert_eq!(sql(&db, ".indexes\n.schema\n"), "");
    sql(&db, "create table t(a); create index t_a on t(a);");
    assert_eq!(sql(&db, ".indexes"), "t_a\n");
}

#[test]
fn indexes_survive_a_rewrite_and_a_crash() {
    let dir = Dir::new();
    let db = dir.file("db");
    sql(&db, "create table t(id integer primary key, a int, pad); create index t_a on t(a);");
    let pad = "x".repeat(200);
    sql(&db, &format!("insert into t values (1, 1, '{pad}'), (2, 2, '{pad}'), (3, 3, '{pad}');"));
    // Enough changes to have the file written out afresh, several times.
    let churn: String = (0..1500).map(|i| format!("update t set a = {i} where id = 1;\n")).collect();
    let big = size(&db);
    sql(&db, &churn);
    sql(&db, "update t set a = 7 where id = 2;");
    assert!(size(&db) < big + 80_000, "the file was not rewritten: {} bytes", size(&db));
    assert_eq!(sql(&db, ".indexes"), "t_a\n");
    assert_eq!(sql(&db, "select id from t where a = 7;\nselect id from t where a = 1499;"), "2\n1\n");

    // Killed part-way through creating an index: the index is not there,
    // and everything else is.
    crash(&db, "create index t_id_a on t(id, a);\n", "commit:torn:1");
    assert_eq!(sql(&db, ".indexes"), "t_a\n");
    assert_eq!(sql(&db, "select count(*), sum(a) from t;"), "3|1509\n");
    // Killed just after: it is.
    crash(&db, "create index t_id_a on t(id, a);\n", "commit:written:1");
    assert_eq!(sql(&db, ".indexes"), "t_a     t_id_a\n");
}

// ----- the layout of the file ---------------------------------------------------

/// How much of the file is rows laid out for finding, and how much is the
/// log of changes made since, which is read whenever the file is opened.
fn settled_and_log(db: &Path) -> (u64, u64) {
    let file = fs::read(db).unwrap();
    assert_eq!(&file[..16], b"minidb format 2\n");
    let settled = u64::from_le_bytes(file[24..32].try_into().unwrap());
    (settled, file.len() as u64 - settled)
}

#[test]
fn the_log_stays_short_however_much_is_added() {
    let dir = Dir::new();
    let db = dir.file("db");
    sql(&db, "create table t(id integer primary key, pad text);");
    let pad = "p".repeat(100);
    for session in 0..4 {
        let rows: String = (0..1000)
            .map(|i| format!("insert into t values ({}, '{pad}');\n", session * 1000 + i))
            .collect();
        sql(&db, &rows);
        // What a start has to read is a fraction of the whole, where the
        // whole is big enough for that to matter.
        let (settled, log) = settled_and_log(&db);
        assert!(log <= (settled / 4).max(64 << 10), "{settled} bytes settled, {log} of log");
    }
    let (settled, _) = settled_and_log(&db);
    assert!(settled > 300_000, "most of the rows are settled: {settled} bytes");
    assert_eq!(sql(&db, "select count(*), sum(id) from t;"), "4000|7998000\n");
}

#[test]
fn deleting_rows_gives_their_space_back() {
    let dir = Dir::new();
    let db = dir.file("db");
    sql(&db, "create table t(id integer primary key, n int, pad text); create index t_n on t(n);");
    let pad = "p".repeat(100);
    let rows: String = (0..4000).map(|i| format!("insert into t values ({i}, {i}, '{pad}');\n")).collect();
    sql(&db, &rows);
    let full = size(&db);
    sql(&db, "delete from t where id >= 400;");
    assert!(size(&db) < full / 5, "{full} bytes before, {} after", size(&db));
    assert_eq!(sql(&db, "select count(*), sum(id) from t where n >= 0;"), "400|79800\n");
    // So does emptying a table,
    sql(&db, "delete from t where id < 400;");
    sql(&db, &rows);
    sql(&db, "delete from t;");
    assert!(size(&db) < 2000, "{} bytes for an empty table", size(&db));
    // and dropping one.
    sql(&db, &rows);
    sql(&db, "drop table t;");
    assert!(size(&db) < 2000, "{} bytes for no tables", size(&db));
}

#[test]
fn rows_in_the_file_read_the_same_as_rows_in_memory() {
    // A table kept in a file in tiny blocks, the file written afresh every
    // few statements, must answer as the same table kept in memory does.
    let mut script = String::from(
        "create table t(id integer primary key, a int, b text unique, c);
         create index t_a on t(a, c);
         create table u(k text primary key, v int);\n",
    );
    for i in 0..300 {
        script += &format!("insert into t values ({}, {}, 'b{i}', {});\n", i * 3, i % 17, i % 5);
        script += &format!("insert into u values ('k{}', {i});\n", (i * 7919) % 1000);
    }
    let queries = "
        select count(*), sum(id), min(b), max(b) from t;
        select id from t where id between 100 and 160;
        select id from t where id > 850 order by id desc;
        select id from t where id < 20 order by id desc;
        select id, b from t where a = 5 order by c, id;
        select id from t where a between 3 and 4 and c > 2 order by a desc, c desc, id desc;
        select b from t where b >= 'b28' and b < 'b3' order by b;
        select id from t order by id desc limit 3;
        select k, v from u where k > 'k95' order by k;
        select t.id, u.v from t join u on u.k = 'k' || t.a order by t.id limit 20;
        select a, count(*) from t group by a;
        insert into t values (null, 1, 'last', 1);
        insert into t values (5, 1, 'b7', 1);
        insert into u values ('k7', 1);
        select max(id), count(*) from t;\n";
    script += queries;
    let changes = [
        "update t set a = a + 1 where id % 2 = 0;",
        "delete from t where id between 300 and 450;",
        "update t set id = id + 1000 where id < 60;",
        "update t set b = b || 'x', c = null where a = 9;",
        "begin; delete from t where a < 3; insert into t values (2, 2, 'two', 2); rollback;",
        "begin; update t set c = c + 1 where c is not null; delete from u where v % 3 = 0; commit;",
        "delete from u where k < 'k3'; insert into t values (301, 8, 'back', 0), (302, 8, 'again', 4);",
        "drop index t_a; create index t_c on t(c); update t set c = 7 where id > 800;",
    ];
    for change in changes {
        script += change;
        script += queries;
    }
    let expected = run_with(Path::new(":memory:"), &script, None);

    for (block, log) in [("40", "300"), ("200", "0"), ("90", "5000"), ("4096", "700")] {
        let dir = Dir::new();
        let db = dir.file("db");
        let settings = [("MINIDB_BLOCK_SIZE", block), ("MINIDB_LOG_LIMIT", log), ("MINIDB_CHECK", "7")];
        // In sessions of sixty statements, so that every answer comes
        // from a file that has been closed and opened again.
        let (mut stdout, mut stderr) = (String::new(), String::new());
        for session in script.lines().collect::<Vec<_>>().chunks(60) {
            let run = run_set(&db, &(session.join("\n") + "\n"), &settings);
            stdout += &run.stdout;
            stderr += &run.stderr.lines().map(without_line_number).collect::<String>();
        }
        let expected_errors: String = expected.stderr.lines().map(without_line_number).collect();
        assert_eq!(stdout, expected.stdout, "blocks of {block} bytes, a log of up to {log}");
        assert_eq!(stderr, expected_errors, "blocks of {block} bytes, a log of up to {log}");
    }
}

/// "Runtime error near line 12: ..." without the line number.
fn without_line_number(line: &str) -> String {
    match line.split_once(" near line ") {
        Some((kind, rest)) => format!("{kind}:{}\n", rest.split_once(':').map_or("", |(_, message)| message)),
        None => format!("{line}\n"),
    }
}

#[test]
fn damage_among_the_rows_is_reported_when_they_are_read() {
    let dir = Dir::new();
    let db = dir.file("db");
    let rows: String = (0..50).map(|i| format!("insert into t values ({i}, 'row {i}');\n")).collect();
    // (The log limit has the rows settled in the file, not left in its log.)
    let made = run_set(
        &db,
        &format!("create table t(id integer primary key, v);\ncreate table u(w);\n{rows}insert into u values ('fine');\n"),
        &[("MINIDB_LOG_LIMIT", "0")],
    );
    assert_eq!((made.stderr.as_str(), made.status), ("", Some(0)));
    let mut bytes = fs::read(&db).unwrap();
    // The first rows of the first table come right after the header.
    bytes[100] ^= 0x04;
    fs::write(&db, &bytes).unwrap();

    // Nothing is said of it until those rows are wanted.
    assert_eq!(sql(&db, "select * from u;"), "fine\n");
    let read = run_with(&db, "select * from u;\nselect * from t;\nselect 'not reached';\n", None);
    assert_eq!(read.stdout, "fine\n");
    assert!(read.stderr.contains("damaged"), "{}", read.stderr);
    assert_eq!(read.status, Some(1));
    // Changing them is refused too, and nothing is made worse.
    let write = run_with(&db, "update t set v = 'x';\n", None);
    assert!(write.stderr.contains("damaged"), "{}", write.stderr);
    assert_eq!(fs::read(&db).unwrap(), bytes);
}

// ----- files made by earlier versions of minidb ---------------------------------------

/// A copy, in `dir`, of one of the databases in `tests/old-format`, with
/// the queries to try on it and what it should answer.
fn old_database(dir: &Dir, name: &str) -> (PathBuf, String, String) {
    let kept = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/old-format");
    let db = dir.file("db");
    fs::copy(kept.join(format!("{name}.db")), &db).unwrap();
    let queries = fs::read_to_string(kept.join("queries.sql")).unwrap();
    let answers = fs::read_to_string(kept.join(format!("{name}.txt"))).unwrap();
    (db, queries, answers)
}

fn form_of(db: &Path) -> String {
    String::from_utf8_lossy(&fs::read(db).unwrap()[..15]).into_owned()
}

#[test]
fn databases_made_by_earlier_versions_still_work() {
    // `next_note` is the id a new note gets: AUTOINCREMENT must carry on
    // from the highest ever used, which in two of them was since deleted.
    for (name, next_note) in [("several-sessions", 5), ("rewritten", 6), ("cut-off", 5)] {
        let dir = Dir::new();
        let (db, queries, answers) = old_database(&dir, name);
        assert_eq!(form_of(&db), "minidb format 1");
        assert_eq!(sql(&db, &queries), answers, "{name}, first opened");
        // Opening it has brought it into the present form...
        assert_eq!(form_of(&db), "minidb format 2", "{name}");
        assert!(!dir.file("db-minidb-tmp").exists());
        // ... with nothing changed,
        assert_eq!(sql(&db, &queries), answers, "{name}, opened again");
        // and it can be worked on as before.
        sql(&db, "insert into notes(person, body) values (2, 'new'); update people set age = 0 where city = 'Oslo';");
        let changed = "select max(id) from notes; select sum(age) from people where city = 'Oslo';";
        assert_eq!(sql(&db, changed), format!("{next_note}\n0\n"), "{name}");
        let clash = run_with(&db, "insert into people values (500, 'twin', null, 1, 'p17@example.com');", None);
        assert!(clash.stderr.contains("UNIQUE constraint failed: people.email"), "{}", clash.stderr);
        sql(&db, "delete from big where n = 41; delete from people;");
        let left = "select count(*) from big where n = 41; select count(*) > 0 from big; select count(*) from people;";
        assert_eq!(sql(&db, left), "0\n1\n0\n", "{name}");
    }
}

#[test]
fn an_old_database_can_be_changed_by_the_statement_that_first_opens_it() {
    let dir = Dir::new();
    let (db, queries, answers) = old_database(&dir, "rewritten");
    sql(&db, "update counters set n = n + 100;");
    assert_eq!(form_of(&db), "minidb format 2");
    assert_eq!(sql(&db, "select * from counters;"), "a|106\nb|101\n");
    sql(&db, "update counters set n = n - 100;");
    assert_eq!(sql(&db, &queries), answers);
}

#[test]
fn an_old_database_survives_being_killed_while_it_is_converted() {
    for point in ["rewrite:torn:1", "rewrite:torn:9", "rewrite:written:1", "rewrite:renamed:1"] {
        let dir = Dir::new();
        let (db, queries, answers) = old_database(&dir, "several-sessions");
        crash(&db, "select 1;\n", point);
        // Whichever of the two files survived, it is whole.
        assert_eq!(sql(&db, &queries), answers, "{point}");
        assert_eq!(form_of(&db), "minidb format 2", "{point}");
        assert!(!dir.file("db-minidb-tmp").exists(), "{point}: temporary file left behind");
        assert_eq!(sql(&db, &queries), answers, "{point}, opened again");
    }
}
