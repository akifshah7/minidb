//! End-to-end tests: run the real `minidb` binary and check what it prints.
//!
//! Each `tests/sql/NAME.sql` is fed to minidb on standard input. Its output
//! must equal `NAME.out` and its error output `NAME.err`, which were
//! recorded from sqlite3 (3.43.2) running the same script. To re-record them
//! after changing a script, run `tests/compare.sh --save`.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

struct Run {
    stdout: String,
    stderr: String,
    status: i32,
}

fn minidb(args: &[&str], input: &str) -> Run {
    let mut child = Command::new(env!("CARGO_BIN_EXE_minidb"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("minidb starts");
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    Run {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        status: output.status.code().unwrap_or(-1),
    }
}

#[test]
fn scripts_print_what_sqlite3_prints() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/sql");
    let mut scripts: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
        .collect();
    scripts.sort();
    assert!(scripts.len() >= 11, "expected the SQL scripts in {}", dir.display());

    let mut failures = Vec::new();
    for script in scripts {
        let read = |path: &Path| String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned();
        let run = minidb(&[":memory:"], &read(&script));
        if run.stdout != read(&script.with_extension("out")) {
            failures.push(format!("{}: output differs", script.display()));
        }
        if run.stderr != read(&script.with_extension("err")) {
            failures.push(format!("{}: error output differs", script.display()));
        }
    }
    assert!(failures.is_empty(), "{}\nrun tests/compare.sh to see the differences", failures.join("\n"));
}

#[test]
fn sql_given_as_arguments() {
    let run = minidb(&[":memory:", "create table t(a); insert into t values (1), (2)", "select a * 10 from t"], "");
    assert_eq!((run.stdout.as_str(), run.stderr.as_str(), run.status), ("10\n20\n", "", 0));

    // The first error stops everything after it.
    let run = minidb(&[":memory:", "select 1; select * from missing; select 2", "select 3"], "");
    assert_eq!(run.stdout, "1\n");
    assert_eq!(run.stderr, "Error: in prepare, no such table: missing\n");
    assert_eq!(run.status, 1);

    let run = minidb(&["-header", ":memory:", "select 1 as one, 'x' as two"], "");
    assert_eq!(run.stdout, "one|two\n1|x\n");
}

#[test]
fn exit_status_reports_errors() {
    assert_eq!(minidb(&[], "select 1;").status, 0);
    assert_eq!(minidb(&[], "select 1; select nope; select 2;\nselect 3;").status, 1);
    assert_eq!(minidb(&[], ".nonsense\n").status, 1);
    assert_eq!(minidb(&["-nonsense"], "").status, 1);
}

#[test]
fn a_failed_statement_changes_nothing() {
    let run = minidb(
        &[],
        "create table t (id integer primary key, v unique);
         insert into t values (1, 'a'), (2, 'b'), (3, 'c');
         insert into t values (4, 'd'), (5, 'e'), (6, 'a');
         update t set v = 'c' where id >= 1;
         update t set id = id + 1;
         select * from t;",
    );
    assert_eq!(run.stdout, "1|a\n2|b\n3|c\n");
    assert_eq!(run.stderr.lines().filter(|l| l.contains("UNIQUE constraint failed")).count(), 3);
}

#[test]
fn unsupported_sql_says_so() {
    let cases = [
        ("select * from a right join b on a.x = b.x;", "RIGHT and FULL joins are not supported yet"),
        ("select * from a full outer join b on a.x = b.x;", "RIGHT and FULL joins are not supported yet"),
        ("select * from (select 1);", "subqueries are not supported yet"),
        ("create index i on t(a + 1);", "indexes on expressions are not supported yet"),
        ("create index i on t(a) where a > 1;", "indexes with a WHERE clause are not supported yet"),
        ("select (select 1);", "subqueries are not supported yet"),
        ("select case when 1 then 2 end;", "CASE expressions are not supported yet"),
        ("savepoint here;", "savepoints are not supported yet"),
        ("rollback to here;", "savepoints are not supported yet"),
        ("create table t (a references u);", "foreign keys are not supported yet"),
        ("create table t (a check (a > 0));", "CHECK constraints are not supported yet"),
        ("insert into t select 1;", "INSERT ... SELECT is not supported yet"),
        ("alter table t add column b;", "ALTER is not supported yet"),
        ("select 1 | 2;", "bitwise operators are not supported yet"),
    ];
    for (sql, message) in cases {
        let run = minidb(&[], sql);
        let first_line = run.stderr.lines().next().unwrap_or("");
        assert_eq!(first_line, format!("Parse error near line 1: {message}"), "for: {sql}");
        assert_eq!(run.stdout, "", "for: {sql}");
    }
}

#[test]
fn large_inputs_do_not_overflow_the_stack() {
    let nested = format!("select {}1{};", "(".repeat(900), ")".repeat(900));
    assert_eq!(minidb(&[], &nested).stdout, "1\n");
    let too_nested = format!("select {}1{};", "(".repeat(100_000), ")".repeat(100_000));
    assert!(minidb(&[], &too_nested).stderr.contains("Expression tree is too large"));
    let wide = format!("select 1 where 5 in ({});", vec!["1"; 200_000].join(","));
    assert_eq!(minidb(&[], &wide).stdout, "");
}

#[test]
fn plans_are_shown_on_request() {
    let setup = "create table t (id integer primary key, a int, b text);
                 create table u (id integer primary key, t_id int);
                 create index t_a on t (a);
                 insert into t values (1, 5, 'x'), (2, 6, 'y');
                 insert into u values (1, 2), (2, 2);\n";
    let run = minidb(&[], &format!("{setup}explain query plan select * from t where a = 5;"));
    assert_eq!(run.stdout, "QUERY PLAN\n`--SEARCH t USING INDEX t_a (a=?)\n");

    // A join with nothing to look the second table up by gets an index
    // made for the occasion.
    let run = minidb(&[], &format!("{setup}explain query plan select * from t join u on u.t_id = t.id;"));
    assert_eq!(run.stdout, "QUERY PLAN\n|--SCAN u\n`--SEARCH t USING INTEGER PRIMARY KEY (rowid=?)\n");
    let run = minidb(&[], &format!("{setup}explain query plan select * from t cross join u on u.t_id = t.a;"));
    assert_eq!(run.stdout, "QUERY PLAN\n|--SCAN t\n`--SEARCH u USING AUTOMATIC INDEX (t_id=?)\n");

    // `.eqp on` shows the plan before the rows of every query.
    let run = minidb(&[], &format!("{setup}.eqp on\nselect b from t where id = 2;\n.eqp off\nselect b from t;"));
    assert_eq!(
        run.stdout,
        "QUERY PLAN\n`--SEARCH t USING INTEGER PRIMARY KEY (rowid=?)\ny\nx\ny\n"
    );
    assert_eq!(run.stderr, "");

    // Plain EXPLAIN (SQLite's byte-code listing) has no meaning here: it
    // shows the plan as well.
    let run = minidb(&[], &format!("{setup}explain select * from t where id = 1;"));
    assert_eq!(run.stdout, "QUERY PLAN\n`--SEARCH t USING INTEGER PRIMARY KEY (rowid=?)\n");
}

#[test]
fn joins_and_totals_on_many_rows() {
    // Big enough that reading every row for every row would take minutes.
    let mut script = String::from(
        "create table users (id integer primary key, name text, city text);
         create table orders (id integer primary key, user_id int, amount int);\n",
    );
    for chunk in 0..40 {
        let users: Vec<String> =
            (chunk * 500..chunk * 500 + 500).map(|i| format!("({i}, 'user{i}', 'city{}')", i % 7)).collect();
        script += &format!("insert into users values {};\n", users.join(", "));
        let orders: Vec<String> = (chunk * 1500..chunk * 1500 + 1500)
            .map(|i| format!("({i}, {}, {})", (i * 7919) % 20_000, i % 100))
            .collect();
        script += &format!("insert into orders values {};\n", orders.join(", "));
    }
    script += "select count(*), sum(o.amount) from orders o join users u on u.id = o.user_id;
               select count(*) from users a join users b on b.name = a.name;
               select u.city, count(*), sum(o.amount) from users u join orders o on o.user_id = u.id
                 group by u.city order by 1 limit 2;
               create index orders_user on orders (user_id);
               select count(*), sum(amount) from orders where user_id = 4242;
               select count(*) from users u left join orders o on o.user_id = u.id where o.id is null;\n";
    let started = std::time::Instant::now();
    let run = minidb(&[], &script);
    assert_eq!(run.stderr, "");
    assert_eq!(
        run.stdout,
        "60000|2970000\n20000\ncity0|8574|423927\ncity1|8571|424773\n3|54\n0\n"
    );
    assert!(started.elapsed().as_secs() < 60, "took {:?}", started.elapsed());
}
