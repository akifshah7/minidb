//! Runs statements against the tables, and sees that every change is saved.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::ast::*;
use crate::base::{Catalog, Damage, TableEntry};
use crate::error::{BUSY, Error, MISMATCH, Result};
use crate::expr::{Aggregates, BoundExpr, Row, Scope, Source, bind};
use crate::parser::Parser;
use crate::query::{Query, RowChange, bind_select, scope_source, single_table};
use crate::sessions::{self, Registry, Session, Stage, Status};
use crate::storage::{Change, Journal, Loaded, Storage};
use crate::table::{Column, Contents, Index, Table};
use crate::value::{Affinity, Value};
use crate::{exec, plan, testing};

/// Rows read from the file are kept in memory, decoded, for the next
/// statement that wants them, until what is kept came from this many
/// bytes of the file. Then all of it is let go.
const KEEP_AT_MOST: u64 = 128 << 20;

/// What running a statement produced.
pub enum Outcome {
    /// A query result. `columns` are the header names.
    Rows { columns: Vec<String>, rows: Vec<Vec<Value>> },
    /// The steps of a query plan, for EXPLAIN QUERY PLAN.
    Plan(Vec<String>),
    /// The statement changed something and returns no rows.
    Done,
}

/// A transaction that has been begun and not yet committed or rolled back.
#[derive(Clone, Copy)]
struct Transaction {
    /// True once the transaction has looked at the data. From then on it
    /// must go on seeing the same data, whatever other processes save, so
    /// the copy in memory is no longer brought up to date.
    reading: bool,
    /// True once it holds the file's write lock, which it keeps to its end.
    writing: bool,
    /// When it began (milliseconds since 1970).
    began: u64,
}

/// The open transaction, as shown to the person using minidb.
pub struct TransactionView {
    /// How many changes it has made that are not saved yet.
    pub changes: usize,
}

/// How to take back one change made inside a transaction.
enum Undo {
    Inserted { table: u64, rowid: i64 },
    Deleted { table: u64, rowid: i64, row: Vec<Value> },
    Moved { table: u64, old_rowid: i64, new_rowid: i64, old_row: Vec<Value> },
    Cleared { table: u64, rows: Box<Contents> },
    /// The table's `highest_rowid` was this before a statement.
    Highest { table: u64, value: i64 },
    CreatedTable { id: u64 },
    DroppedTable { position: usize, table: Box<Table> },
    CreatedIndex { table: u64, id: u64 },
    DroppedIndex { table: u64, position: usize, index: Box<Index> },
    /// `next_id` was this before a table or index was made.
    NextId(u64),
}

/// How long a statement waits, by default, for another process to finish
/// writing before it gives up with "database is locked".
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Database {
    /// Tables in the order they were created.
    ///
    /// With a file, this is this process's copy of what the file holds. It
    /// is brought up to date with what other processes have saved before
    /// each statement, except inside a transaction that has begun reading.
    tables: Vec<Table>,
    /// The number the next table or index will be given. They share one
    /// sequence, so the numbers also say in what order things were made.
    next_id: u64,
    /// The file the data is kept in. `None` for an in-memory database.
    storage: Option<Storage>,
    /// The file's name, for error messages and for opening it again.
    file_name: String,
    path: PathBuf,
    /// The changes made by the statement now running, or by the open
    /// transaction so far. They are saved to the file, all together, once
    /// the statement has succeeded or the transaction commits.
    journal: Journal,
    transaction: Option<Transaction>,
    /// How to take back each change the open transaction has made in
    /// memory, oldest first.
    undo: Vec<Undo>,
    /// How long to wait for another process that is writing.
    pub timeout: Duration,
    /// Where other processes read what this one is doing: see `sessions`.
    registry: Option<Registry>,
    /// When this database was opened (milliseconds since 1970).
    opened: u64,
    /// Since when a statement has been waiting for the write lock, or 0.
    waiting: u64,
    /// After a rewrite of the file has failed: do not try again until
    /// this much has been added to the file since it was last rewritten.
    rewrite_after: u64,
    /// Where trouble reading rows from the file is reported: reading a
    /// row happens inside a query, which has no way to fail.
    damage: Damage,
    /// Problems worth telling the user about that did not stop a statement.
    pub warnings: Vec<String>,
}

impl Database {
    /// A database that lives only as long as the program runs.
    pub fn in_memory() -> Database {
        Database {
            tables: Vec::new(),
            next_id: 1,
            storage: None,
            file_name: String::new(),
            path: PathBuf::new(),
            journal: Journal::new(false),
            transaction: None,
            undo: Vec::new(),
            timeout: DEFAULT_TIMEOUT,
            registry: None,
            opened: sessions::now(),
            waiting: 0,
            rewrite_after: 0,
            damage: Damage::default(),
            warnings: Vec::new(),
        }
    }

    /// Open the database kept in the file at `path`, creating it if needed.
    pub fn open(path: &Path) -> std::result::Result<Database, String> {
        let mut db = Database::in_memory();
        let damage = Damage::clone(&db.damage);
        let storage = Storage::open(path, &damage, &mut |loaded| db.apply(loaded))?;
        db.storage = Some(storage);
        db.file_name = path.display().to_string();
        db.path = path.to_path_buf();
        db.journal = Journal::new(true);
        db.registry = Registry::join(path);
        // A file that has grown a long tail of changes, or one in the form
        // earlier versions of minidb wrote, is written afresh now, unless
        // another process is busy with it.
        if db.is_wasteful(0) && db.lock_for_writing(false, Duration::ZERO).is_ok() {
            let tidied = if db.is_wasteful(0) { db.tidy() } else { Ok(()) };
            db.unlock();
            tidied.map_err(|e| e.message)?;
        }
        Ok(db)
    }

    pub fn tables(&self) -> &[Table] {
        &self.tables
    }

    /// Run one statement. If it changes anything outside a transaction, the
    /// change has been handed to the operating system by the time this
    /// returns; see [`Database::sync`].
    pub fn execute(&mut self, stmt: &Stmt) -> Result<Outcome> {
        match stmt {
            Stmt::Begin(mode) => return self.begin(*mode).map(|_| Outcome::Done),
            Stmt::Commit => return self.commit().map(|_| Outcome::Done),
            Stmt::Rollback => return self.rollback().map(|_| Outcome::Done),
            _ => {}
        }
        let writes = !matches!(stmt, Stmt::Select(_) | Stmt::Explain(_));
        match stmt {
            // Nothing in the database is looked at: `SELECT 1 + 1`.
            Stmt::Select(select) if select.from.is_empty() => {}
            // A plan depends on what tables and indexes there are, but
            // showing one does not count as the transaction reading.
            Stmt::Explain(_) => {
                if !self.transaction.is_some_and(|t| t.reading) {
                    self.catch_up()?;
                }
            }
            _ => self.prepare(writes)?,
        }
        if self.tables.iter().map(Table::kept).sum::<u64>() > KEEP_AT_MOST {
            self.tables.iter_mut().for_each(Table::trim);
        }
        // On its own, a statement is saved as soon as it has succeeded.
        // Inside a transaction its changes join those made so far.
        let alone = self.transaction.is_none();
        let mark = (self.journal.mark(), self.undo.len());
        let result = match stmt {
            Stmt::Select(s) => self.select(s),
            Stmt::Explain(s) => self.explain(s),
            Stmt::CreateTable(s) => self.create_table(s).map(|_| Outcome::Done),
            Stmt::DropTable(s) => self.drop_table(s).map(|_| Outcome::Done),
            Stmt::CreateIndex(s) => self.create_index(s).map(|_| Outcome::Done),
            Stmt::DropIndex(s) => self.drop_index(s).map(|_| Outcome::Done),
            Stmt::Insert(s) => self.insert(s).map(|_| Outcome::Done),
            Stmt::Update(s) => self.update(s).map(|_| Outcome::Done),
            Stmt::Delete(s) => self.delete(s).map(|_| Outcome::Done),
            Stmt::Begin(_) | Stmt::Commit | Stmt::Rollback => unreachable!(),
        };
        // If part of the file could not be read, the statement worked
        // with rows missing: whatever it came to is not to be shown, let
        // alone saved.
        let result = match self.damage.borrow().as_ref() {
            Some(problem) => Err(Error::fatal(format!("cannot read \"{}\": {problem}", self.file_name))),
            None => result,
        };
        let result = result.and_then(|outcome| self.check().map(|_| outcome));
        let result = match result {
            Ok(outcome) if alone && writes => self.save().map(|_| outcome),
            Ok(outcome) => Ok(outcome),
            Err(e) => {
                // A failed statement has undone its own work in memory:
                // forget what it recorded. The transaction it is part of,
                // if any, carries on.
                self.journal.rewind(mark.0);
                self.undo.truncate(mark.1);
                Err(e)
            }
        };
        if alone && writes {
            self.unlock();
        }
        result
    }

    /// Get ready to run a statement: see what other processes have saved,
    /// and for a statement that writes, make sure nobody else is writing.
    fn prepare(&mut self, writes: bool) -> Result<()> {
        if self.storage.is_none() {
            // Nobody to share with: only keep track of how far it has got.
            if let Some(transaction) = &mut self.transaction {
                transaction.reading = true;
                transaction.writing |= writes;
            }
            return Ok(());
        }
        match (self.transaction, writes) {
            (None, false) => self.catch_up().map(|_| ()),
            (None, true) => self.lock_for_writing(false, self.timeout),
            (Some(Transaction { reading: true, .. }), false) => Ok(()),
            (Some(transaction), false) => {
                self.catch_up()?;
                self.transaction = Some(Transaction { reading: true, ..transaction });
                self.note();
                Ok(())
            }
            (Some(Transaction { writing: true, .. }), true) => Ok(()),
            (Some(transaction), true) => {
                self.lock_for_writing(transaction.reading, self.timeout)?;
                self.transaction = Some(Transaction { reading: true, writing: true, ..transaction });
                self.note();
                Ok(())
            }
        }
    }

    /// See what other processes have saved, for a command that reads
    /// outside of `execute` (the shell's `.tables` and the like).
    pub fn refresh(&mut self) -> Result<()> {
        self.prepare(false)
    }

    /// Bring the copy in memory up to date with the file. Returns true if
    /// the file had been replaced by another process and was opened afresh,
    /// which also lets go of any lock held on the old file.
    fn catch_up(&mut self) -> Result<bool> {
        let Some(mut storage) = self.storage.take() else { return Ok(false) };
        let refreshed = storage.refresh(&mut |loaded| self.apply(loaded));
        let replaced = match refreshed {
            Ok(replaced) => replaced,
            // Part of what was read may already be in memory: there is no
            // carrying on from here.
            Err(e) => return Err(Error::fatal(format!("cannot read \"{}\": {e}", self.file_name))),
        };
        if !replaced {
            self.storage = Some(storage);
            return Ok(false);
        }
        drop(storage);
        self.tables.clear();
        self.next_id = 1;
        let (path, damage) = (self.path.clone(), Damage::clone(&self.damage));
        let storage = Storage::open(&path, &damage, &mut |loaded| self.apply(loaded))
            .map_err(|e| Error::fatal(format!("cannot read \"{}\": {e}", self.file_name)))?;
        self.storage = Some(storage);
        Ok(true)
    }

    /// Take the write lock, waiting up to `timeout` for another process to
    /// let go of it, and bring memory up to date: with the lock held
    /// nothing more can arrive, so what is then written follows on from
    /// everything in the file.
    ///
    /// `pinned` says the open transaction has already read. If another
    /// process has saved something since, what it read is out of date, and
    /// letting it write would undo the other's work or build on data that
    /// is gone: it is refused, as by SQLite, and must be rolled back.
    fn lock_for_writing(&mut self, pinned: bool, timeout: Duration) -> Result<()> {
        let busy = || Error::runtime_code("database is locked", BUSY);
        let file_name = self.file_name.clone();
        let failed = |e: io::Error| Error::fatal(format!("cannot read \"{file_name}\": {e}"));
        let deadline = Instant::now() + timeout;
        loop {
            let Some(storage) = &mut self.storage else { return Ok(()) };
            let mut locked = storage.lock(Duration::ZERO).map_err(&failed)?;
            let patience = deadline.saturating_duration_since(Instant::now());
            if !locked && !patience.is_zero() {
                // Someone else is writing. Let it be seen that we wait.
                self.waiting = sessions::now();
                self.note();
                let waited = self.storage.as_mut().map(|storage| storage.lock(patience));
                self.waiting = 0;
                self.note();
                locked = waited.unwrap_or(Ok(false)).map_err(&failed)?;
            }
            if !locked {
                return Err(busy());
            }
            let Some(storage) = &mut self.storage else { return Ok(()) };
            if pinned && storage.is_behind().map_err(&failed)? {
                storage.unlock();
                return Err(busy());
            }
            // If the file had been replaced the lock was on the old one:
            // go round again for the new one.
            if !self.catch_up()? {
                return Ok(());
            }
        }
    }

    fn unlock(&mut self) {
        if let Some(storage) = &mut self.storage {
            storage.unlock();
        }
    }

    // ----- BEGIN / COMMIT / ROLLBACK -----------------------------------------

    fn begin(&mut self, mode: TransactionMode) -> Result<()> {
        if self.transaction.is_some() {
            return Err(Error::runtime("cannot start a transaction within a transaction"));
        }
        let mut transaction = Transaction { reading: false, writing: false, began: sessions::now() };
        if mode == TransactionMode::Immediate && self.storage.is_some() {
            self.lock_for_writing(false, self.timeout)?;
            transaction = Transaction { reading: true, writing: true, ..transaction };
        }
        self.journal.clear();
        self.undo.clear();
        self.transaction = Some(transaction);
        self.note();
        Ok(())
    }

    /// Save everything the transaction did, as one piece: after a crash,
    /// and for every other process, it has happened completely or not at
    /// all.
    fn commit(&mut self) -> Result<()> {
        if self.transaction.take().is_none() {
            return Err(Error::runtime("cannot commit - no transaction is active"));
        }
        self.undo.clear();
        let saved = self.save();
        self.unlock();
        self.note();
        saved
    }

    fn rollback(&mut self) -> Result<()> {
        if self.transaction.take().is_none() {
            return Err(Error::runtime("cannot rollback - no transaction is active"));
        }
        self.undo_changes();
        self.journal.clear();
        self.unlock();
        self.note();
        Ok(())
    }

    // ----- who is doing what ---------------------------------------------------

    fn status(&self) -> Status {
        let (stage, since) = match self.transaction {
            None => (Stage::None, 0),
            Some(Transaction { writing: true, began, .. }) => (Stage::Writing, began),
            Some(Transaction { reading: true, began, .. }) => (Stage::Reading, began),
            Some(Transaction { began, .. }) => (Stage::Begun, began),
        };
        let seen = self.storage.as_ref().map_or((0, 0), Storage::position);
        Status { stage, since, waiting: self.waiting, seen }
    }

    /// Let other processes see what this one is now doing.
    fn note(&mut self) {
        let status = self.status();
        if let Some(registry) = &mut self.registry {
            registry.set(status);
        }
    }

    /// True if nothing is kept in a file.
    pub fn in_memory_only(&self) -> bool {
        self.storage.is_none()
    }

    /// The transaction this process has open, if any.
    pub fn transaction(&self) -> Option<TransactionView> {
        self.transaction?;
        let bookkeeping = |undo: &&Undo| matches!(undo, Undo::Highest { .. } | Undo::NextId(_));
        let changes = self.undo.iter().filter(|undo| !bookkeeping(undo)).count();
        Some(TransactionView { changes })
    }

    /// Every process that has this database open, this one included, with
    /// what each is doing. Best asked just after [`Database::peek`], which
    /// is what lets it tell who is looking at old data.
    pub fn sessions(&mut self) -> Vec<Session> {
        let status = self.status();
        let mut sessions = match &self.registry {
            Some(registry) => registry.list(),
            None => vec![Session {
                pid: std::process::id(),
                opened: self.opened,
                status,
                ours: true,
                behind: None,
            }],
        };
        // If we are up to date ourselves, anyone who has seen something
        // else has seen less.
        let up_to_date = status.stage == Stage::None || status.stage == Stage::Begun;
        for session in &mut sessions {
            if session.status.stage != Stage::Reading {
                continue;
            }
            if session.ours {
                session.status = status;
                session.behind = self.storage.as_mut().and_then(|storage| storage.is_behind().ok());
            } else if up_to_date {
                session.behind = Some(session.status.seen != status.seen);
            }
        }
        sessions
    }

    /// See what other processes have saved, without that counting as the
    /// open transaction having looked at the database. Does nothing in a
    /// transaction that has: it must go on seeing what it saw.
    pub fn peek(&mut self) -> Result<()> {
        if !self.transaction.is_some_and(|transaction| transaction.reading) {
            self.catch_up()?;
        }
        Ok(())
    }

    /// Take back, newest first, every change the transaction made in memory.
    fn undo_changes(&mut self) {
        while let Some(undo) = self.undo.pop() {
            fn table(tables: &mut [Table], id: u64) -> &mut Table {
                tables.iter_mut().find(|t| t.id == id).expect("table changed in this transaction")
            }
            match undo {
                Undo::Inserted { table: id, rowid } => {
                    table(&mut self.tables, id).remove_row(rowid);
                }
                Undo::Deleted { table: id, rowid, row } => {
                    table(&mut self.tables, id).insert_row(rowid, row);
                }
                Undo::Moved { table: id, old_rowid, new_rowid, old_row } => {
                    let table = table(&mut self.tables, id);
                    table.remove_row(new_rowid);
                    table.insert_row(old_rowid, old_row);
                }
                Undo::Cleared { table: id, rows } => table(&mut self.tables, id).restore_rows(*rows),
                Undo::Highest { table: id, value } => table(&mut self.tables, id).highest_rowid = value,
                Undo::CreatedTable { id } => self.tables.retain(|t| t.id != id),
                Undo::DroppedTable { position, table } => self.tables.insert(position, *table),
                Undo::CreatedIndex { table: id, id: index } => {
                    let table = table(&mut self.tables, id);
                    let position = table.indexes.iter().position(|i| i.id == index);
                    table.remove_index(position.expect("index made in this transaction"));
                }
                Undo::DroppedIndex { table: id, position, index } => {
                    table(&mut self.tables, id).restore_index(position, *index);
                }
                Undo::NextId(next_id) => self.next_id = next_id,
            }
        }
    }

    /// Force every change made so far onto the disk itself, so that it
    /// survives even a power cut. Call this before telling anyone that a
    /// statement has been done.
    pub fn sync(&mut self) -> Result<()> {
        match &mut self.storage {
            Some(storage) => storage.sync().map_err(|e| write_error(&self.file_name, e)),
            None => Ok(()),
        }
    }

    /// Finish with the database: force everything to disk and mark the file
    /// as complete. Call once, when the program is about to end normally.
    /// A transaction still open is abandoned: none of it was ever saved.
    pub fn close(&mut self) -> Result<()> {
        self.transaction = None;
        self.unlock();
        self.registry = None;
        match &mut self.storage {
            Some(storage) => storage.seal().map_err(|e| write_error(&self.file_name, e)),
            None => Ok(()),
        }
    }

    /// After a statement could not be saved: are the statements before it
    /// safely on disk, so that their results may still be shown?
    pub fn earlier_work_is_safe(&mut self) -> bool {
        self.storage.as_mut().is_none_or(Storage::secure_earlier_writes)
    }

    /// Write the recorded changes to the file. The write lock must be held
    /// if there are any.
    fn save(&mut self) -> Result<()> {
        let Some(storage) = &self.storage else { return Ok(()) };
        if self.journal.is_empty() {
            return Ok(());
        }
        // A database's first change makes its file. And when adding these
        // changes would leave the file with too long a log, the file is
        // written afresh instead, as memory now has it: that saves them
        // along with everything else, and all at once.
        let must = storage.is_new();
        if must || self.is_wasteful(self.journal.size() as u64) {
            match self.rewrite()? {
                Ok(()) => {
                    self.journal.clear();
                    self.rewrite_after = 0;
                    return Ok(());
                }
                Err(e) if must => return Err(write_error(&self.file_name, e)),
                Err(e) => self.put_off_rewriting(e),
            }
        }
        // If this fails, memory holds a change the file does not, and the
        // only safe thing left to do is stop: hence a fatal error.
        let Some(storage) = &mut self.storage else { return Ok(()) };
        storage.commit(&self.journal).map_err(|e| write_error(&self.file_name, e))?;
        self.journal.clear();
        Ok(())
    }

    /// For the tests: see `testing`.
    fn check(&mut self) -> Result<()> {
        if testing::setting("MINIDB_CHECK").is_some_and(testing::turn) {
            for table in &self.tables {
                table.check().map_err(|e| Error::fatal(format!("table {}: {e}", table.name)))?;
            }
        }
        Ok(())
    }

    /// Would the file, with `more` bytes added to it, be worth writing
    /// afresh?
    ///
    /// Changes are added to the end of the file: its log. The log only
    /// grows, a row changed twice being in it twice, and all of it is read
    /// whenever the database is opened. So it is kept short: once it would
    /// pass a quarter of the size of what the file held when it was last
    /// written, the file is written again, holding just the rows as they
    /// now are.
    ///
    /// The larger the database, the longer that takes. So for a large one
    /// the log may reach eight megabytes even where that is more than the
    /// quarter, and beyond that a sixteenth of the database's size. A
    /// small one is left alone until there is at least a little to gain.
    ///
    /// Deleting rows adds little to the log, but leaves the rows in the
    /// file, unused. Once a quarter of what the file held is unused, that
    /// too is reason to write it again.
    fn is_wasteful(&self, more: u64) -> bool {
        let Some(storage) = &self.storage else { return false };
        let log = storage.log_len() + more;
        if storage.is_new() || log < self.rewrite_after {
            return false;
        }
        const LEAST: u64 = 64 << 10;
        let settled = storage.settled_len();
        let allowed = (settled / 4).clamp(LEAST, (8 << 20).max(settled / 16));
        let allowed = testing::setting("MINIDB_LOG_LIMIT").unwrap_or(allowed);
        let unused = || settled.saturating_sub(self.tables.iter().map(Table::settled_in_use).sum());
        storage.is_old_form() || log > allowed || unused() > (settled / 4).max(LEAST)
    }

    /// Write the file afresh, outside of saving a change. The write lock
    /// must be held.
    fn tidy(&mut self) -> Result<()> {
        match self.rewrite()? {
            Ok(()) => self.rewrite_after = 0,
            Err(e) => self.put_off_rewriting(e),
        }
        Ok(())
    }

    /// A rewrite of the file has failed. The old file is still complete,
    /// so this is not an emergency. Say so once, and leave it for a good
    /// while.
    fn put_off_rewriting(&mut self, e: io::Error) {
        let first_failure = self.rewrite_after == 0;
        let log = self.storage.as_ref().map_or(0, Storage::log_len) + self.journal.size() as u64;
        self.rewrite_after = log.saturating_mul(2).max(1);
        if first_failure {
            self.warnings.push(format!(
                "could not tidy up \"{}\" ({e}); it is intact but larger than it needs to be",
                self.file_name
            ));
        }
    }

    /// Replace the file with one that holds the tables and rows as they
    /// are now in memory, and from then on read rows from that file.
    ///
    /// The inner result is an error that left the old file in place and
    /// nothing changed. The outer one is an error there is no carrying on
    /// from.
    fn rewrite(&mut self) -> Result<io::Result<()>> {
        let Some(mut storage) = self.storage.take() else { return Ok(Ok(())) };
        let (tables, damage) = (&self.tables, &self.damage);
        let written = storage.rewrite(&mut |file| {
            let mut catalog = Catalog::default();
            for table in tables {
                table.write(file, &mut catalog)?;
            }
            // If part of the old file could not be read, the new one would
            // be missing what was there: the old one stays.
            match damage.borrow().as_ref() {
                Some(problem) => Err(io::Error::other(problem.clone())),
                None => Ok(catalog),
            }
        });
        if let Err(e) = written {
            self.storage = Some(storage);
            return Ok(Err(e));
        }
        // The rows are now in the new file, laid out afresh. Nothing in
        // memory says where: make the tables again from what it says.
        self.tables.clear();
        let loaded = storage.reload(&mut |loaded| self.apply(loaded));
        self.storage = Some(storage);
        loaded.map_err(|e| Error::fatal(format!("cannot read \"{}\": {e}", self.file_name)))?;
        Ok(Ok(()))
    }

    /// Take in something read from the file: when opening it, and
    /// afterwards for each change another process has saved.
    fn apply(&mut self, loaded: Loaded) -> std::result::Result<(), String> {
        match loaded {
            Loaded::Table(table) => self.attach(table),
            Loaded::Change(change) => self.repeat(change),
        }
    }

    /// Make a table as the file describes it, its rows left in the file.
    fn attach(&mut self, entry: TableEntry) -> std::result::Result<(), String> {
        self.repeat(Change::CreateTable { id: entry.id, sql: entry.sql })?;
        for (position, index) in entry.indexes.into_iter().enumerate() {
            let table = self.tables.last_mut().expect("the table just made");
            match index.sql {
                Some(sql) => {
                    let table = table.id;
                    self.repeat(Change::CreateIndex { table, id: index.id, sql })?;
                }
                // One the table's own definition calls for, which the
                // table therefore already has.
                None if table.indexes.get(position).is_some_and(|index| index.sql.is_none()) => {}
                None => return Err(format!("table {} has an index it should not", table.name)),
            }
            let table = self.tables.last_mut().expect("the table just made");
            match table.indexes.get_mut(position) {
                Some(made) => made.attach(index.entries),
                None => return Err(format!("the indexes of table {} are out of order", table.name)),
            }
        }
        let table = self.tables.last_mut().expect("the table just made");
        table.highest_rowid = entry.highest_rowid;
        table.attach(entry.rows);
        Ok(())
    }

    /// Repeat a change read from the file.
    fn repeat(&mut self, change: Change) -> std::result::Result<(), String> {
        let position = |tables: &[Table], id: u64| {
            tables.iter().position(|t| t.id == id).ok_or(format!("change to unknown table {id}"))
        };
        let new = matches!(change, Change::Insert { .. });
        match change {
            Change::CreateTable { id, sql } => {
                let Ok(Some(Stmt::CreateTable(definition))) = Parser::new(&sql).next_statement()
                else {
                    return Err(format!("unreadable table definition: {sql}"));
                };
                if self.tables.iter().any(|t| t.id == id)
                    || self.table_position(&definition.name.text).is_some()
                {
                    return Err(format!("table {} is defined twice", definition.name.text));
                }
                self.tables.push(build_table(&definition, id).map_err(|e| e.message)?);
                self.next_id = self.next_id.max(id.saturating_add(1));
            }
            Change::CreateIndex { table, id, sql } => {
                let Ok(Some(Stmt::CreateIndex(definition))) = Parser::new(&sql).next_statement()
                else {
                    return Err(format!("unreadable index definition: {sql}"));
                };
                let i = position(&self.tables, table)?;
                if self.name_in_use(&definition.name.text).is_some() {
                    return Err(format!("index {} is defined twice", definition.name.text));
                }
                // No check that existing rows satisfy a UNIQUE index: they
                // did when the index was made, and every change since was
                // checked against it.
                let index = build_index(&self.tables[i], &definition, id).map_err(|e| e.message)?;
                self.tables[i].indexes.push(index);
                self.next_id = self.next_id.max(id.saturating_add(1));
            }
            Change::DropIndex { table, id } => {
                let i = position(&self.tables, table)?;
                let Some(index) = self.tables[i].indexes.iter().position(|x| x.id == id) else {
                    return Err(format!("change to unknown index {id}"));
                };
                self.tables[i].remove_index(index);
            }
            Change::DropTable { id } => {
                let i = position(&self.tables, id)?;
                self.tables.remove(i);
            }
            Change::Put { table, rowid, row } | Change::Insert { table, rowid, row } => {
                let i = position(&self.tables, table)?;
                let table = &mut self.tables[i];
                if row.len() != table.columns.len() {
                    return Err(format!("row with the wrong number of values for {}", table.name));
                }
                table.put_row(rowid, row, new);
            }
            Change::Delete { table, rowid } => {
                let i = position(&self.tables, table)?;
                self.tables[i].delete_row(rowid);
            }
            Change::ClearTable { table } => {
                let i = position(&self.tables, table)?;
                self.tables[i].clear();
            }
            Change::Sequence { table, value } => {
                let i = position(&self.tables, table)?;
                let table = &mut self.tables[i];
                table.highest_rowid = table.highest_rowid.max(value);
            }
        }
        Ok(())
    }

    fn table_position(&self, name: &str) -> Option<usize> {
        self.tables.iter().position(|t| t.name.eq_ignore_ascii_case(name))
    }

    fn table_index(&self, name: &Name) -> Result<usize> {
        self.table_position(&name.text)
            .ok_or_else(|| Error::parse(format!("no such table: {}", name.text)))
    }

    fn table(&self, name: &Name) -> Result<&Table> {
        Ok(&self.tables[self.table_index(name)?])
    }

    // ----- CREATE TABLE / DROP TABLE --------------------------------------

    /// What already has this name: tables and indexes may not share one.
    fn name_in_use(&self, name: &str) -> Option<&'static str> {
        if self.table_position(name).is_some() {
            return Some("table");
        }
        self.tables.iter().any(|t| t.index_named(name).is_some()).then_some("index")
    }

    fn create_table(&mut self, ct: &CreateTable) -> Result<()> {
        let table_name = &ct.name.text;
        match self.name_in_use(table_name) {
            Some("table") if ct.if_not_exists => return Ok(()),
            Some("table") => {
                return Err(Error::parse_at(
                    format!("table {table_name} already exists"),
                    ct.name.offset,
                ));
            }
            Some(_) => {
                return Err(Error::parse(format!("there is already an index named {table_name}")));
            }
            None => {}
        }
        let table = build_table(ct, self.next_id)?;
        if self.transaction.is_some() {
            self.undo.push(Undo::NextId(self.next_id));
            self.undo.push(Undo::CreatedTable { id: table.id });
        }
        self.next_id += 1;
        self.journal.create_table(table.id, &table.sql);
        self.tables.push(table);
        Ok(())
    }

    fn drop_table(&mut self, dt: &DropTable) -> Result<()> {
        match self.table_position(&dt.name.text) {
            Some(i) => {
                let table = self.tables.remove(i);
                self.journal.drop_table(table.id);
                if self.transaction.is_some() {
                    self.undo.push(Undo::DroppedTable { position: i, table: Box::new(table) });
                }
                Ok(())
            }
            None if dt.if_exists => Ok(()),
            None => Err(Error::parse(format!("no such table: {}", dt.name.text))),
        }
    }

    // ----- CREATE INDEX / DROP INDEX ----------------------------------------

    fn create_index(&mut self, ci: &CreateIndex) -> Result<()> {
        let name = &ci.name.text;
        let Some(position) = self.table_position(&ci.table.text) else {
            return Err(Error::parse(format!("no such table: main.{}", ci.table.text)));
        };
        match self.name_in_use(name) {
            Some("index") if ci.if_not_exists => return Ok(()),
            Some("index") => return Err(Error::parse(format!("index {name} already exists"))),
            Some(_) => return Err(Error::parse(format!("there is already a table named {name}"))),
            None => {}
        }
        let table = &mut self.tables[position];
        let index = build_index(table, ci, self.next_id)?;
        table.add_index(index)?;
        self.journal.create_index(table.id, self.next_id, &ci.sql);
        if self.transaction.is_some() {
            self.undo.push(Undo::NextId(self.next_id));
            self.undo.push(Undo::CreatedIndex { table: table.id, id: self.next_id });
        }
        self.next_id += 1;
        Ok(())
    }

    fn drop_index(&mut self, di: &DropIndex) -> Result<()> {
        let name = &di.name.text;
        let found = self
            .tables
            .iter_mut()
            .find_map(|table| table.index_named(name).map(|position| (table, position)));
        let Some((table, position)) = found else {
            if di.if_exists {
                return Ok(());
            }
            return Err(Error::parse(format!("no such index: {name}")));
        };
        if table.indexes[position].sql.is_none() {
            return Err(Error::parse(
                "index associated with UNIQUE or PRIMARY KEY constraint cannot be dropped",
            ));
        }
        let index = table.remove_index(position);
        self.journal.drop_index(table.id, index.id);
        if self.transaction.is_some() {
            self.undo.push(Undo::DroppedIndex { table: table.id, position, index: Box::new(index) });
        }
        Ok(())
    }

    // ----- INSERT ----------------------------------------------------------

    fn insert(&mut self, ins: &Insert) -> Result<()> {
        let position = self.table_index(&ins.table)?;
        let (table, journal) = (&mut self.tables[position], &mut self.journal);
        // Inside a transaction, how to take each change back is noted too.
        let mut undo = self.transaction.is_some().then_some(&mut self.undo);

        // Which column each supplied value goes to.
        let targets: Vec<usize> = match &ins.columns {
            None => (0..table.columns.len()).collect(),
            Some(names) => names
                .iter()
                .map(|n| {
                    table.column_index(&n.text).ok_or_else(|| {
                        Error::parse(format!(
                            "table {} has no column named {}",
                            ins.table.text, n.text
                        ))
                    })
                })
                .collect::<Result<_>>()?,
        };

        let rows: Vec<Vec<BoundExpr>> = match &ins.source {
            InsertSource::DefaultValues => vec![Vec::new()],
            InsertSource::Values(rows) => {
                let width = rows[0].len();
                if rows.iter().any(|r| r.len() != width) {
                    return Err(Error::parse("all VALUES must have the same number of terms"));
                }
                if width != targets.len() {
                    return Err(Error::parse(if ins.columns.is_some() {
                        format!("{} values for {} columns", width, targets.len())
                    } else {
                        format!(
                            "table {} has {} columns but {} values were supplied",
                            ins.table.text,
                            targets.len(),
                            width
                        )
                    }));
                }
                let scope = Scope::empty();
                rows.iter()
                    .map(|row| row.iter().map(|e| bind(e, &scope)).collect::<Result<Vec<_>>>())
                    .collect::<Result<_>>()?
            }
        };

        // Insert row by row. If any row fails, take back the ones already
        // inserted so the statement changes either everything or nothing.
        let highest_before = table.highest_rowid;
        let mut inserted: Vec<i64> = Vec::new();
        let mut insert_one = |table: &mut Table, exprs: &[BoundExpr]| -> Result<()> {
            let mut values: Vec<Value> = table.columns.iter().map(|c| c.default.clone()).collect();
            for (&target, expr) in targets.iter().zip(exprs) {
                values[target] = expr.eval(Row::EMPTY)?;
            }
            for (value, column) in values.iter_mut().zip(&table.columns) {
                *value = std::mem::replace(value, Value::Null).apply_affinity(column.affinity);
            }
            let rowid = match table.rowid_alias {
                Some(alias) => {
                    let rowid = match &values[alias] {
                        Value::Null => table.next_rowid()?,
                        Value::Integer(i) => *i,
                        _ => return Err(Error::runtime_code("datatype mismatch", MISMATCH)),
                    };
                    values[alias] = Value::Integer(rowid);
                    rowid
                }
                None => table.next_rowid()?,
            };
            table.check_row(rowid, &values, None)?;
            table.insert_row(rowid, values);
            inserted.push(rowid);
            Ok(())
        };
        let result = rows.iter().try_for_each(|exprs| insert_one(table, exprs));
        if result.is_ok() {
            if let Some(undo) = &mut undo {
                undo.push(Undo::Highest { table: table.id, value: highest_before });
            }
            for rowid in inserted {
                journal.insert(table.id, rowid, table.row(rowid).expect("row just inserted"));
                if let Some(undo) = &mut undo {
                    undo.push(Undo::Inserted { table: table.id, rowid });
                }
            }
        } else {
            for rowid in inserted.into_iter().rev() {
                table.remove_row(rowid);
            }
            table.highest_rowid = highest_before;
        }
        result
    }

    // ----- UPDATE ----------------------------------------------------------

    fn update(&mut self, up: &Update) -> Result<()> {
        let position = self.table_index(&up.table)?;
        let (table, journal) = (&mut self.tables[position], &mut self.journal);
        let mut log = self.transaction.is_some().then_some(&mut self.undo);
        let sources = [scope_source(table, &table.name)];
        let scope = Scope { sources: &sources, aliases: &[], aggregates: Aggregates::ForbidNested };
        let assignments: Vec<(usize, BoundExpr)> = up
            .assignments
            .iter()
            .map(|(name, expr)| {
                let column = table
                    .column_index(&name.text)
                    .ok_or_else(|| Error::parse(format!("no such column: {}", name.text)))?;
                Ok((column, bind(expr, &scope)?))
            })
            .collect::<Result<_>>()?;

        // First find the rows to change, then change them one at a time,
        // checking constraints as each row lands. If one fails, put back
        // every row already changed so the statement leaves no trace.
        let changed = |column: &usize| assignments.iter().any(|(c, _)| c == column);
        let change = match table.rowid_alias.as_ref().is_some_and(changed) {
            true => RowChange::Moved,
            false => RowChange::InPlace,
        };
        let query = single_table(table, up.filter.as_ref(), change)?;
        let plan = plan::plan(&query);
        let mut targets = exec::matching_rowids(&query, &plan)?;
        // The order matters when a row's new values clash with a row not
        // yet changed. Rows are changed in the order they were found,
        // unless the update moves them within what they were found
        // through (it changes the rowid, or a column of the index used):
        // then, as in SQLite, lowest rowid first.
        let moves_rows = change == RowChange::Moved
            || plan.levels.iter().any(|level| match &level.access {
                plan::Access::Index { index, .. } => table.indexes[*index].columns.iter().any(changed),
                _ => false,
            });
        if moves_rows {
            targets.sort_unstable();
        }
        let highest_before = table.highest_rowid;
        let mut undo: Vec<Moved> = Vec::new();
        let mut result = Ok(());
        for rowid in targets {
            match update_row(table, rowid, &assignments) {
                Ok(moved) => undo.push(moved),
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        if result.is_ok() {
            // Record the changes in the order they were made.
            if let Some(log) = &mut log {
                log.push(Undo::Highest { table: table.id, value: highest_before });
            }
            for moved in undo {
                let row = table.row(moved.new_rowid).expect("row just updated");
                if moved.old_rowid == moved.new_rowid {
                    journal.put(table.id, moved.new_rowid, row);
                } else {
                    journal.delete(table.id, moved.old_rowid);
                    journal.insert(table.id, moved.new_rowid, row);
                }
                if let Some(log) = &mut log {
                    log.push(Undo::Moved {
                        table: table.id,
                        old_rowid: moved.old_rowid,
                        new_rowid: moved.new_rowid,
                        old_row: moved.old_row,
                    });
                }
            }
        } else {
            for moved in undo.into_iter().rev() {
                table.remove_row(moved.new_rowid);
                table.insert_row(moved.old_rowid, moved.old_row);
            }
            table.highest_rowid = highest_before;
        }
        result
    }

    // ----- DELETE ----------------------------------------------------------

    fn delete(&mut self, del: &Delete) -> Result<()> {
        let position = self.table_index(&del.table)?;
        let (table, journal) = (&mut self.tables[position], &mut self.journal);
        let mut undo = self.transaction.is_some().then_some(&mut self.undo);
        if del.filter.is_none() {
            if table.len() > 0 {
                let rows = table.take_rows();
                journal.clear_table(table.id);
                if let Some(undo) = &mut undo {
                    undo.push(Undo::Cleared { table: table.id, rows: Box::new(rows) });
                }
            }
            return Ok(());
        }
        let query = single_table(table, del.filter.as_ref(), RowChange::InPlace)?;
        let doomed = exec::matching_rowids(&query, &plan::plan(&query))?;
        for rowid in doomed {
            let row = table.remove_row(rowid);
            journal.delete(table.id, rowid);
            if let (Some(undo), Some(row)) = (&mut undo, row) {
                undo.push(Undo::Deleted { table: table.id, rowid, row });
            }
        }
        Ok(())
    }

    // ----- SELECT ----------------------------------------------------------

    fn select(&self, sel: &Select) -> Result<Outcome> {
        let query = bind_select(&self.tables, sel)?;
        let rows = exec::select(&query, &plan::plan(&query))?;
        Ok(Outcome::Rows { columns: query.headers, rows })
    }

    // ----- EXPLAIN ---------------------------------------------------------

    /// How the statement would be run, without running it.
    fn explain(&self, stmt: &Stmt) -> Result<Outcome> {
        let describe = |query: Query| Outcome::Plan(plan::plan(&query).describe(&query));
        Ok(match stmt {
            Stmt::Select(sel) => describe(bind_select(&self.tables, sel)?),
            Stmt::Update(Update { table, filter, assignments }) => {
                let table = self.table(table)?;
                let moved = assignments.iter().any(|(name, _)| {
                    table.rowid_alias.is_some() && table.column_index(&name.text) == table.rowid_alias
                });
                let change = if moved { RowChange::Moved } else { RowChange::InPlace };
                describe(single_table(table, filter.as_ref(), change)?)
            }
            // Emptying a table searches for nothing.
            Stmt::Delete(Delete { table, filter: None }) => {
                self.table(table)?;
                Outcome::Plan(Vec::new())
            }
            Stmt::Delete(Delete { table, filter }) => {
                describe(single_table(self.table(table)?, filter.as_ref(), RowChange::InPlace)?)
            }
            // Nothing is searched for, so there is no plan to show.
            _ => Outcome::Plan(Vec::new()),
        })
    }
}

/// The error for a failed write to the database file.
fn write_error(file_name: &str, e: io::Error) -> Error {
    Error::fatal(format!("cannot save to \"{file_name}\": {e}"))
}

/// Work out a table from its CREATE TABLE statement: its columns, its
/// key, and which sets of columns must be unique.
fn build_table(ct: &CreateTable, id: u64) -> Result<Table> {
    let table_name = &ct.name.text;
    let mut columns: Vec<Column> = Vec::new();
    for def in &ct.columns {
        if columns.iter().any(|c| c.name.eq_ignore_ascii_case(&def.name.text)) {
            return Err(Error::parse(format!("duplicate column name: {}", def.name.text)));
        }
        let default = match &def.default {
            None => Value::Null,
            Some(expr) => bind(expr, &Scope::empty())
                .map_err(|_| {
                    Error::parse(format!(
                        "default value of column [{}] is not constant",
                        def.name.text
                    ))
                })?
                .eval(Row::EMPTY)?,
        };
        columns.push(Column {
            name: def.name.text.clone(),
            affinity: Affinity::from_type_name(def.type_name.as_deref()),
            not_null: def.not_null,
            default,
            width: Affinity::width_of_type_name(def.type_name.as_deref()),
        });
    }
    let column_positions = |names: &[Name]| -> Result<Vec<usize>> {
        names
            .iter()
            .map(|n| {
                columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(&n.text))
                    .ok_or_else(|| Error::parse_at(format!("no such column: {}", n.text), n.offset))
            })
            .collect()
    };

    // Find the primary key, declared on a column or as a table constraint.
    let mut primary_key: Option<Vec<usize>> = None;
    let mut key_descending = false;
    let mut autoincrement = false;
    let mut declare_key = |cols: Vec<usize>| -> Result<()> {
        if primary_key.is_some() {
            return Err(Error::parse(format!(
                "table \"{table_name}\" has more than one primary key"
            )));
        }
        primary_key = Some(cols);
        Ok(())
    };
    for (i, def) in ct.columns.iter().enumerate() {
        if let Some(pk) = def.primary_key {
            declare_key(vec![i])?;
            key_descending = pk.descending;
            autoincrement = pk.autoincrement;
        }
    }
    for constraint in &ct.constraints {
        if let TableConstraint::PrimaryKey(names) = constraint {
            declare_key(column_positions(names)?)?;
        }
    }

    // A single-column key declared exactly INTEGER is the rowid itself.
    let rowid_alias = match primary_key.as_deref() {
        Some(&[i]) if !key_descending => {
            let declared = ct.columns[i].type_name.as_deref().unwrap_or("");
            declared.eq_ignore_ascii_case("INTEGER").then_some(i)
        }
        _ => None,
    };
    if autoincrement && rowid_alias.is_none() {
        return Err(Error::parse("AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY"));
    }

    // Every other key or UNIQUE constraint is enforced with an index.
    let mut unique_sets: Vec<Vec<usize>> = Vec::new();
    let mut add_unique = |cols: Vec<usize>| {
        if !unique_sets.contains(&cols) {
            unique_sets.push(cols);
        }
    };
    for (i, def) in ct.columns.iter().enumerate() {
        if def.primary_key.is_some() && rowid_alias.is_none() {
            add_unique(vec![i]);
        }
        if def.unique {
            add_unique(vec![i]);
        }
    }
    for constraint in &ct.constraints {
        match constraint {
            TableConstraint::PrimaryKey(names) => {
                if rowid_alias.is_none() {
                    add_unique(column_positions(names)?);
                }
            }
            TableConstraint::Unique(names) => add_unique(column_positions(names)?),
        }
    }

    Ok(Table::new(id, table_name.clone(), ct.sql.clone(), columns, rowid_alias, autoincrement, unique_sets))
}

/// Work out an index from its CREATE INDEX statement.
fn build_index(table: &Table, ci: &CreateIndex, id: u64) -> Result<Index> {
    let columns = ci
        .columns
        .iter()
        .map(|name| {
            table
                .column_index(&name.text)
                .ok_or_else(|| Error::parse_at(format!("no such column: {}", name.text), name.offset))
        })
        .collect::<Result<_>>()?;
    Ok(Index::new(id, ci.name.text.clone(), Some(ci.sql.clone()), columns, ci.unique))
}

/// What an UPDATE did to one row, kept so it can be undone.
struct Moved {
    old_rowid: i64,
    new_rowid: i64,
    old_row: Vec<Value>,
}

/// Apply an UPDATE's assignments to the row stored under `rowid`.
fn update_row(table: &mut Table, rowid: i64, assignments: &[(usize, BoundExpr)]) -> Result<Moved> {
    let values = table.row(rowid).expect("row to update exists");
    let current = [Source { rowid, values: Some(values) }];
    let row = Row::of(&current);
    // Every assignment reads the row as it was before the update.
    let mut new_row = values.to_vec();
    for (column, expr) in assignments {
        new_row[*column] = expr.eval(row)?.apply_affinity(table.columns[*column].affinity);
    }
    // Assigning to the INTEGER PRIMARY KEY moves the row to a new rowid.
    let new_rowid = match table.rowid_alias {
        Some(alias) => match &new_row[alias] {
            Value::Integer(i) => *i,
            _ => return Err(Error::runtime_code("datatype mismatch", MISMATCH)),
        },
        None => rowid,
    };
    table.check_row(new_rowid, &new_row, Some(rowid))?;
    let old_row = table.remove_row(rowid).expect("row to update exists");
    table.insert_row(new_rowid, new_row);
    Ok(Moved { old_rowid: rowid, new_rowid, old_row })
}
