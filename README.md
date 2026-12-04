# minidb

A small SQL database written from scratch in Rust. It works like the
`sqlite3` command line: run `minidb mydb`, type SQL or pipe it in, and get
the rows back printed the way `sqlite3` prints them.

It uses no crates at all: the SQL parser, the query planner, the file
format and the terminal interface are all in this repository.

## Build

```sh
cargo build --release
```

The program is then at `target/release/minidb`.

## Use

```sh
$ minidb mydb "create table people(id integer primary key, name text, city text);"
$ minidb mydb "insert into people values (1, 'Ada', 'London'), (2, 'Linus', 'Helsinki'), (3, 'Grace', 'New York');"
$ minidb mydb "select * from people where city <> 'London' order by name;"
3|Grace|New York
2|Linus|Helsinki
$ echo "select count(*) from people;" | minidb mydb
3
$ minidb -header mydb "select city, count(*) as n from people group by city;"
city|n
Helsinki|1
London|1
New York|1
```

Run `minidb mydb` with nothing after it to type statements at a prompt.
Without a file name, or with the name `:memory:`, nothing is saved.

```
Usage: minidb [OPTIONS] [DATABASE] [SQL...]

Options:
  -ui          Full screen: write queries, browse tables, watch transactions
  -header      Print column names above the rows
  -noheader    Do not print column names (default)
  -help        Show this message
  -version     Show the version
```

Dot commands at the prompt: `.tables`, `.schema`, `.indexes`, `.headers`,
`.eqp`, `.timeout`, `.transactions`, `.help`, `.quit`.

### Full-screen interface

`minidb -ui mydb` opens a full-screen view with a place to write queries, the
results, a list of tables to browse, and the transactions that are open in
every terminal using the database. Press F1 in it for the keys.

## What it supports

- `CREATE TABLE`, `DROP TABLE`, `INSERT`, `UPDATE`, `DELETE`
- `SELECT` with `WHERE`, `ORDER BY`, `LIMIT`, `DISTINCT`
- Joins: inner, cross, left, `USING`, `NATURAL`
- `GROUP BY`, `HAVING` and the aggregate functions
- `CREATE [UNIQUE] INDEX`, `DROP INDEX`, `PRIMARY KEY`, `UNIQUE`, `NOT NULL`,
  `DEFAULT`, `AUTOINCREMENT`
- Transactions: `BEGIN [DEFERRED|IMMEDIATE|EXCLUSIVE]`, `COMMIT`, `ROLLBACK`
- `EXPLAIN QUERY PLAN`, to see how a query will be run:

  ```sh
  $ minidb mydb "create index people_city on people(city);"
  $ minidb mydb "explain query plan select name from people where city = 'London';"
  QUERY PLAN
  `--SEARCH people USING INDEX people_city (city=?)
  ```

Output, error messages, the order rows come back in, and query plans are
meant to match `sqlite3`.

Not supported yet: subqueries, `RIGHT` and `FULL` joins, `FILTER`, savepoints,
indexes on expressions, partial indexes, and some functions (`round`,
`substr`).

## Keeping your data

- **Nothing is lost in a crash.** A statement, or a whole transaction, is
  saved completely or not at all, and it is forced to disk before its result
  is shown. This holds if minidb is killed or the power goes.
- **Several terminals can use one database at once.** Reading never waits.
  One writes at a time; another that wants to write waits for it (five
  seconds by default, see `.timeout`) and then reports
  `database is locked`.
- **Starting is quick however big the database is.** Rows are read from the
  file as they are needed, not all at the start.
- **The file stays close to the size of what is in it.** It is tidied up
  automatically as rows are changed and deleted.

The file is minidb's own format, not SQLite's. Databases made by earlier
versions of minidb are converted the first time they are opened; after that,
an older build of minidb cannot open them.

## How it is put together

| File | What it does |
| --- | --- |
| `src/lexer.rs`, `src/parser.rs`, `src/ast.rs` | Turn SQL text into statements |
| `src/query.rs`, `src/plan.rs` | Decide how to run a query: which index, which order of tables |
| `src/exec.rs`, `src/expr.rs`, `src/aggregate.rs`, `src/value.rs` | Run it |
| `src/engine.rs` | Statements, transactions, and seeing that every change is saved |
| `src/table.rs` | Tables and indexes: rows in the file plus recent changes in memory |
| `src/storage.rs`, `src/base.rs` | The database file: its layout, crash safety, sharing |
| `src/sessions.rs` | Who has the database open, for `.transactions` and the interface |
| `src/shell.rs` | The prompt, dot commands and output |
| `src/ui.rs`, `src/term.rs` | The full-screen interface |

Each file starts with a note explaining its part in more detail.

## Tests

```sh
cargo test
```

- `tests/sql/` holds SQL scripts with the output recorded from `sqlite3`;
  minidb must print the same. `tests/compare.sh` runs them against the
  `sqlite3` on your machine, and `tests/compare.sh --save` records its output
  again.
- `tests/persistence.rs` checks that data is kept, including when minidb is
  killed part-way through its work, and that databases made by earlier
  versions (`tests/old-format/`) still open.
- `tests/sharing.rs` runs several minidb processes on one file.
- `tests/screen.rs` runs the full-screen interface in a real terminal.

It has been built and run on macOS. The terminal code has a Linux layout
too, but that has not been run.
