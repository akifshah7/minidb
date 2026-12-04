//! Tables: their rows and their indexes.
//!
//! Rows are kept in order of *rowid*, a hidden integer key every row has.
//! Scanning a table goes through them in that order. A column declared
//! `INTEGER PRIMARY KEY` is the rowid itself, which is why looking a row
//! up by such a column is immediate.
//!
//! An *index* is a second ordering, by the values of chosen columns, that
//! leads to the rowids of the rows holding them. It makes finding rows by
//! those columns quick, and it is how UNIQUE is enforced.
//!
//! # Where the rows are
//!
//! A table's rows are in two places. Its *settled* rows are in the
//! database file, as they stood when the file was last written afresh,
//! and are read from it only when wanted (see `base`). Its *recent* rows
//! are in memory: every row changed since then, with a note for each row
//! deleted. A recent row hides the settled row with the same rowid.
//!
//! An index is split the same way. Its settled entries are in the file;
//! entries for the recent rows are kept in memory. A settled entry counts
//! only while its row is not among the recent ones.
//!
//! A table in an in-memory database, and one read from a file in the old
//! form, has no settled rows: everything is recent.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::iter::Peekable;
use std::ops::Bound;

use crate::base::{self, BaseEntries, BaseRows, Catalog, Place, RunWriter};
use crate::error::{CONSTRAINT, Error, FULL, Result};
use crate::storage::{NewFile, put_signed};
use crate::value::{Affinity, Key, Value};

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub affinity: Affinity,
    pub not_null: bool,
    pub default: Value,
    /// A guess at its size from its declared type; see
    /// [`Affinity::width_of_type_name`].
    pub width: u32,
}

/// One position in an index key. Real entries only ever hold `Value`;
/// `Max` exists so a search can say "everything that starts with these
/// values" by asking for the range up to those values followed by `Max`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Slot {
    Value(Key),
    Max,
}

/// An index entry: the values of the indexed columns, then the rowid.
pub type Entry = (Vec<Slot>, i64);

#[derive(Debug)]
pub struct Index {
    /// Indexes and tables are numbered in the order they were created.
    pub id: u64,
    pub name: String,
    /// The CREATE INDEX statement. `None` for an index that exists only to
    /// enforce a UNIQUE or PRIMARY KEY constraint of the table.
    pub sql: Option<String>,
    pub columns: Vec<usize>,
    pub unique: bool,
    /// The entries for the table's settled rows, in the file. `None` if
    /// there are none there: the index is newer than the file's last
    /// rewrite, or the table has no settled rows.
    settled: Option<BaseEntries>,
    /// The entries for the table's recent rows or, when there are no
    /// settled entries, for all of its rows. They are worked out from the
    /// rows the first time the index is needed, so that opening a database
    /// does not pay for indexes it never uses.
    entries: OnceCell<BTreeSet<Entry>>,
}

impl Index {
    pub fn new(id: u64, name: String, sql: Option<String>, columns: Vec<usize>, unique: bool) -> Index {
        Index { id, name, sql, columns, unique, settled: None, entries: OnceCell::new() }
    }

    /// Say where the file keeps the entries for the table's settled rows.
    pub fn attach(&mut self, settled: Option<BaseEntries>) {
        self.settled = settled;
        self.entries = OnceCell::new();
    }

    fn key(&self, row: &[Value]) -> Vec<Slot> {
        self.columns.iter().map(|&c| Slot::Value(Key(row[c].clone()))).collect()
    }
}

/// The part of an index (or of the rowids) a search should read: values
/// from `lower` to `upper`. Built by [`key_range`].
pub type EntryRange = (Bound<Entry>, Bound<Entry>);

/// The range of index entries whose first columns equal `prefix` and whose
/// next column lies between `lower` and `upper` (each with whether the
/// bound itself is included). A missing lower bound still leaves out NULLs
/// when there is an upper one, because `x < 5` is not true of NULL.
pub fn key_range(
    prefix: &[Value],
    lower: Option<(Value, bool)>,
    upper: Option<(Value, bool)>,
) -> EntryRange {
    let key = |extra: &[Slot]| -> Vec<Slot> {
        prefix.iter().map(|v| Slot::Value(Key(v.clone()))).chain(extra.iter().cloned()).collect()
    };
    let value = |v: Value| Slot::Value(Key(v));
    let start = match lower {
        Some((v, true)) => Bound::Included((key(&[value(v)]), i64::MIN)),
        Some((v, false)) => Bound::Excluded((key(&[value(v), Slot::Max]), i64::MAX)),
        None if upper.is_some() => {
            Bound::Excluded((key(&[value(Value::Null), Slot::Max]), i64::MAX))
        }
        None => Bound::Included((key(&[]), i64::MIN)),
    };
    let end = match upper {
        Some((v, true)) => Bound::Included((key(&[value(v), Slot::Max]), i64::MAX)),
        Some((v, false)) => Bound::Excluded((key(&[value(v)]), i64::MIN)),
        None => Bound::Included((key(&[Slot::Max]), i64::MAX)),
    };
    (start, end)
}

/// `BTreeSet::range` and `BTreeMap::range` panic when asked for a range
/// that ends before it starts. Such a range is simply empty.
fn is_empty_range<T: Ord>(start: &Bound<T>, end: &Bound<T>) -> bool {
    match (start, end) {
        (Bound::Included(a), Bound::Included(b)) => a > b,
        (Bound::Included(a), Bound::Excluded(b))
        | (Bound::Excluded(a), Bound::Included(b))
        | (Bound::Excluded(a), Bound::Excluded(b)) => a >= b,
        _ => false,
    }
}

#[derive(Debug)]
pub struct Table {
    /// The number the database file knows this table by. Unlike the name it
    /// is never reused, even after the table is dropped.
    pub id: u64,
    pub name: String,
    /// The CREATE TABLE statement, for `.schema`.
    pub sql: String,
    pub columns: Vec<Column>,
    /// Position of the INTEGER PRIMARY KEY column, if the table has one.
    pub rowid_alias: Option<usize>,
    /// AUTOINCREMENT: never hand out a rowid at or below one used before.
    autoincrement: bool,
    /// Largest rowid ever used (only tracked for AUTOINCREMENT tables).
    pub highest_rowid: i64,
    /// The rows in the file, as they were when it was last written afresh.
    settled: Option<BaseRows>,
    /// What has happened to rows since: the row a rowid now has, or `None`
    /// if its row was deleted. A table with no settled rows keeps no such
    /// notes: then this simply holds its rows.
    recent: BTreeMap<i64, Option<Vec<Value>>>,
    /// How many rows the table has.
    count: u64,
    /// How many of the settled rows are hidden by recent ones: rows that
    /// take up room in the file to no purpose.
    hidden: u64,
    /// Oldest first: those for the table's own constraints, then the ones
    /// made with CREATE INDEX.
    pub indexes: Vec<Index>,
}

impl Table {
    pub fn new(
        id: u64,
        name: String,
        sql: String,
        columns: Vec<Column>,
        rowid_alias: Option<usize>,
        autoincrement: bool,
        unique_column_sets: Vec<Vec<usize>>,
    ) -> Table {
        let indexes = unique_column_sets
            .into_iter()
            .enumerate()
            .map(|(n, columns)| {
                // The name SQLite gives such an index.
                Index::new(0, format!("sqlite_autoindex_{}_{}", name, n + 1), None, columns, true)
            })
            .collect();
        Table {
            id,
            name,
            sql,
            columns,
            rowid_alias,
            autoincrement,
            highest_rowid: 0,
            settled: None,
            recent: BTreeMap::new(),
            count: 0,
            hidden: 0,
            indexes,
        }
    }

    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name))
    }

    /// Say where the file keeps the rows the table had when the file was
    /// written. For a table that has just been made from the file.
    pub fn attach(&mut self, settled: Option<BaseRows>) {
        self.count = settled.as_ref().map_or(0, BaseRows::count);
        self.settled = settled;
    }

    /// All rows in rowid order.
    pub fn rows(&self) -> Rows<'_> {
        self.rows_between((Bound::Unbounded, Bound::Unbounded), false)
    }

    pub fn len(&self) -> usize {
        self.count as usize
    }

    pub fn row(&self, rowid: i64) -> Option<&[Value]> {
        match self.recent.get(&rowid) {
            Some(row) => row.as_deref(),
            None => self.settled.as_ref()?.get(&rowid).map(|(_, row)| row.as_slice()),
        }
    }

    /// The rows whose rowid lies in a range, in rowid order, or backwards.
    pub fn rows_between(&self, range: (Bound<i64>, Bound<i64>), reverse: bool) -> Rows<'_> {
        if is_empty_range(&range.0, &range.1) {
            return Box::new(std::iter::empty());
        }
        let recent = self.recent.range(range);
        let Some(settled) = &self.settled else {
            let rows = recent.filter_map(|(rowid, row)| Some((*rowid, row.as_deref()?)));
            return if reverse { Box::new(rows.rev()) } else { Box::new(rows) };
        };
        let settled = settled.range(range.0.as_ref(), range.1.as_ref());
        match reverse {
            false => Box::new(Current { settled: settled.peekable(), recent: recent.peekable(), reverse }),
            true => Box::new(Current {
                settled: settled.rev().peekable(),
                recent: recent.rev().peekable(),
                reverse,
            }),
        }
    }

    /// The largest rowid in the table.
    fn last_rowid(&self) -> Option<i64> {
        let recent = self.recent.iter().rev().find(|(_, row)| row.is_some()).map(|(rowid, _)| *rowid);
        if self.settled.is_none() {
            return recent;
        }
        self.rows_between((recent.map_or(Bound::Unbounded, Bound::Excluded), Bound::Unbounded), true)
            .next()
            .map(|(rowid, _)| rowid)
            .or(recent)
    }

    /// The entries an index keeps in memory, worked out from the rows if
    /// this is the first time the index is used since the database was
    /// opened.
    fn entries(&self, index: usize) -> &BTreeSet<Entry> {
        let index = &self.indexes[index];
        index.entries.get_or_init(|| {
            let mut entries: Vec<Entry> = match index.settled {
                Some(_) => self
                    .recent
                    .iter()
                    .filter_map(|(rowid, row)| Some((index.key(row.as_deref()?), *rowid)))
                    .collect(),
                None => self.rows().map(|(rowid, row)| (index.key(row), rowid)).collect(),
            };
            // Building the set from sorted entries is much quicker than
            // adding them one by one.
            entries.sort_unstable();
            entries.into_iter().collect()
        })
    }

    /// The rows an index leads to for a range of its entries, in index
    /// order, or backwards.
    pub fn index_rows(&self, index: usize, range: &EntryRange, reverse: bool) -> Rows<'_> {
        if is_empty_range(&range.0, &range.1) {
            return Box::new(std::iter::empty());
        }
        let bounds = (range.0.as_ref(), range.1.as_ref());
        let recent = self.entries(index).range::<Entry, _>(bounds);
        // (If part of the file cannot be read a row may be missing. That
        // is reported where it is found: see `base::Damage`.)
        let row = move |entry: &Entry| Some((entry.1, self.row(entry.1)?));
        let Some(settled) = &self.indexes[index].settled else {
            return if reverse { Box::new(recent.rev().filter_map(row)) } else { Box::new(recent.filter_map(row)) };
        };
        // A settled entry stands only while its row has not changed.
        let settled = settled.range(bounds.0, bounds.1).filter(|entry| !self.recent.contains_key(&entry.1));
        match reverse {
            false => Box::new(
                Both { a: settled.peekable(), b: recent.peekable(), reverse }.filter_map(row),
            ),
            true => Box::new(
                Both { a: settled.rev().peekable(), b: recent.rev().peekable(), reverse }
                    .filter_map(row),
            ),
        }
    }

    /// A guess at the size of a row, from the declared types.
    pub fn row_width(&self) -> u32 {
        let columns: u32 = self.columns.iter().map(|c| c.width).sum();
        columns + u32::from(self.rowid_alias.is_none())
    }

    /// The same for an entry of an index: its columns and the rowid.
    pub fn index_width(&self, index: usize) -> u32 {
        self.indexes[index].columns.iter().map(|&c| self.columns[c].width).sum::<u32>() + 1
    }

    pub fn index_named(&self, name: &str) -> Option<usize> {
        self.indexes.iter().position(|i| i.name.eq_ignore_ascii_case(name))
    }

    /// Add an index. For a UNIQUE index the rows already in the table must
    /// satisfy it, so it is built and checked at once.
    pub fn add_index(&mut self, index: Index) -> Result<()> {
        self.indexes.push(index);
        let position = self.indexes.len() - 1;
        if self.indexes[position].unique {
            let has_null =
                |key: &[Slot]| key.iter().any(|slot| matches!(slot, Slot::Value(Key(Value::Null))));
            // Entries are in order, so equal keys sit next to each other.
            let mut entries = self.entries(position).iter().peekable();
            let mut duplicate = false;
            while let (Some(entry), Some(next)) = (entries.next(), entries.peek()) {
                if entry.0 == next.0 && !has_null(&entry.0) {
                    duplicate = true;
                    break;
                }
            }
            if duplicate {
                let index = self.indexes.pop().unwrap();
                return Err(self.unique_error(&index.columns));
            }
        }
        Ok(())
    }

    pub fn remove_index(&mut self, position: usize) -> Index {
        self.indexes.remove(position)
    }

    /// Put back an index that `remove_index` took out, the table's rows
    /// being what they were then.
    pub fn restore_index(&mut self, position: usize, mut index: Index) {
        // The rows are the same, but which of them count as recent may
        // not be: have it work out its entries for those again.
        index.entries = OnceCell::new();
        self.indexes.insert(position, index);
    }

    /// The rowid a new row gets when none is given: one more than the
    /// largest in the table, or 1 if the table is empty.
    pub fn next_rowid(&self) -> Result<i64> {
        let mut largest = self.last_rowid();
        if self.autoincrement {
            largest = Some(largest.unwrap_or(0).max(self.highest_rowid));
        }
        match largest {
            None => Ok(1),
            Some(n) => {
                n.checked_add(1).ok_or_else(|| Error::runtime_code("database or disk is full", FULL))
            }
        }
    }

    /// Check that `row` may be stored under `rowid`. `replacing` is the
    /// rowid of the row this one takes the place of (for UPDATE), which
    /// must not count as a conflict with itself.
    pub fn check_row(&self, rowid: i64, row: &[Value], replacing: Option<i64>) -> Result<()> {
        for (column, value) in self.columns.iter().zip(row) {
            if column.not_null && value.is_null() {
                return Err(self.constraint_error("NOT NULL", &[column.name.as_str()]));
            }
        }
        if replacing != Some(rowid) && self.row(rowid).is_some() {
            let name = self.rowid_alias.map_or("rowid", |i| self.columns[i].name.as_str());
            return Err(self.constraint_error("UNIQUE", &[name]));
        }
        // Newest index first: the order SQLite reports violations in.
        for (position, index) in self.indexes.iter().enumerate().rev() {
            // Rows with a NULL in a unique column never count as duplicates.
            if !index.unique || index.columns.iter().any(|&c| row[c].is_null()) {
                continue;
            }
            let key: Vec<Value> = index.columns.iter().map(|&c| row[c].clone()).collect();
            let range = key_range(&key, None, None);
            if self.index_rows(position, &range, false).any(|(owner, _)| replacing != Some(owner)) {
                return Err(self.unique_error(&index.columns));
            }
        }
        Ok(())
    }

    fn unique_error(&self, columns: &[usize]) -> Error {
        let names: Vec<&str> = columns.iter().map(|&c| self.columns[c].name.as_str()).collect();
        self.constraint_error("UNIQUE", &names)
    }

    fn constraint_error(&self, kind: &str, columns: &[&str]) -> Error {
        let list: Vec<String> = columns.iter().map(|c| format!("{}.{}", self.name, c)).collect();
        Error::runtime_code(format!("{kind} constraint failed: {}", list.join(", ")), CONSTRAINT)
    }

    /// Store a row under a rowid that has none. The caller must have run
    /// `check_row` first.
    pub fn insert_row(&mut self, rowid: i64, row: Vec<Value>) {
        // Only indexes already built need keeping up to date; the others
        // will read this row when they are built.
        for index in &mut self.indexes {
            if index.entries.get().is_some() {
                let key = index.key(&row);
                index.entries.get_mut().unwrap().insert((key, rowid));
            }
        }
        if self.autoincrement {
            self.highest_rowid = self.highest_rowid.max(rowid);
        }
        self.recent.insert(rowid, Some(row));
        self.count += 1;
    }

    pub fn remove_row(&mut self, rowid: i64) -> Option<Vec<Value>> {
        let row = match self.recent.get_mut(&rowid) {
            Some(recent) => {
                let row = recent.take()?;
                if self.settled.is_none() {
                    self.recent.remove(&rowid);
                }
                for index in &mut self.indexes {
                    if index.entries.get().is_some() {
                        let key = index.key(&row);
                        index.entries.get_mut().unwrap().remove(&(key, rowid));
                    }
                }
                row
            }
            None => {
                let row = self.settled.as_ref()?.get(&rowid)?.1.clone();
                self.recent.insert(rowid, None);
                self.hidden += 1;
                // Its settled entries no longer stand, now that the rowid
                // is among the recent ones. Only an index that keeps all
                // of its entries in memory has one to take out.
                for index in &mut self.indexes {
                    if index.settled.is_none() && index.entries.get().is_some() {
                        let key = index.key(&row);
                        index.entries.get_mut().unwrap().remove(&(key, rowid));
                    }
                }
                row
            }
        };
        self.count -= 1;
        Some(row)
    }

    /// Repeat a change read from the database file: store a row, whether
    /// or not its rowid has one already. No checks are needed. `new` is
    /// true if the file says the rowid had no row.
    ///
    /// What the file says is believed only about settled rows, to save
    /// reading them. Whether a row is among the recent ones is seen here.
    pub fn put_row(&mut self, rowid: i64, row: Vec<Value>, new: bool) {
        if self.indexes.iter().any(|index| index.entries.get().is_some()) {
            // The entries of the row being replaced go. (For a settled
            // row, only an index with everything in memory has any.)
            let (old, settled) = match self.recent.get(&rowid) {
                Some(recent) => (recent.as_deref(), false),
                None if new => (None, true),
                None => (self.settled.as_ref().and_then(|s| s.get(&rowid)).map(|r| r.1.as_slice()), true),
            };
            for index in &mut self.indexes {
                if index.entries.get().is_none() {
                    continue;
                }
                if let Some(old) = old.filter(|_| !settled || index.settled.is_none()) {
                    let key = index.key(old);
                    index.entries.get_mut().unwrap().remove(&(key, rowid));
                }
                let key = index.key(&row);
                index.entries.get_mut().unwrap().insert((key, rowid));
            }
        }
        if self.autoincrement {
            self.highest_rowid = self.highest_rowid.max(rowid);
        }
        match self.recent.insert(rowid, Some(row)) {
            Some(Some(_)) => {}
            // It takes the place of a settled row.
            None if self.settled.is_some() && !new => self.hidden += 1,
            _ => self.count += 1,
        }
    }

    /// Repeat a change read from the database file: a row was deleted.
    pub fn delete_row(&mut self, rowid: i64) {
        let whole_index =
            |index: &Index| index.settled.is_none() && index.entries.get().is_some();
        if self.settled.is_none()
            || self.recent.contains_key(&rowid)
            || self.indexes.iter().any(whole_index)
        {
            self.remove_row(rowid);
            return;
        }
        // A settled row, and nothing needs to know what it held: it is
        // left unread.
        self.recent.insert(rowid, None);
        self.hidden += 1;
        self.count = self.count.saturating_sub(1);
    }

    pub fn clear(&mut self) {
        self.take_rows();
    }

    /// Remove every row, handing them back so that they can be restored.
    pub fn take_rows(&mut self) -> Contents {
        let indexes = self.indexes.iter_mut().map(|index| index.settled.take()).collect();
        self.forget_entries();
        Contents {
            settled: self.settled.take(),
            recent: std::mem::take(&mut self.recent),
            count: std::mem::take(&mut self.count),
            hidden: std::mem::take(&mut self.hidden),
            indexes,
        }
    }

    /// Put back the rows `take_rows` removed from what is now an empty table.
    pub fn restore_rows(&mut self, contents: Contents) {
        self.settled = contents.settled;
        self.recent = contents.recent;
        self.count = contents.count;
        self.hidden = contents.hidden;
        for (index, settled) in self.indexes.iter_mut().zip(contents.indexes) {
            index.settled = settled;
        }
        self.forget_entries();
    }

    /// Have the indexes work their entries out again when next used.
    fn forget_entries(&mut self) {
        for index in &mut self.indexes {
            index.entries = OnceCell::new();
        }
    }

    /// How many bytes of the file hold settled rows of this table that
    /// are still its rows, and their index entries. A guess: it takes
    /// rows to be all of a size.
    pub fn settled_in_use(&self) -> u64 {
        let Some(settled) = &self.settled else { return 0 };
        let entries = self.indexes.iter().filter_map(|index| index.settled.as_ref());
        let bytes = settled.bytes() + entries.map(BaseEntries::bytes).sum::<u64>();
        let rows = settled.count().max(1);
        (bytes as u128 * rows.saturating_sub(self.hidden) as u128 / rows as u128) as u64
    }

    /// How much of the file this table is keeping in memory, decoded.
    pub fn kept(&self) -> u64 {
        let rows = self.settled.as_ref().map_or(0, BaseRows::kept);
        let entries = self.indexes.iter().filter_map(|index| index.settled.as_ref());
        rows + entries.map(BaseEntries::kept).sum::<u64>()
    }

    /// Let go of it. It is read again as it is wanted.
    pub fn trim(&mut self) {
        if let Some(settled) = &mut self.settled {
            settled.trim();
        }
        for index in &mut self.indexes {
            if let Some(settled) = &mut index.settled {
                settled.trim();
            }
        }
    }
}

/// What `Table::take_rows` took.
pub struct Contents {
    settled: Option<BaseRows>,
    recent: BTreeMap<i64, Option<Vec<Value>>>,
    count: u64,
    hidden: u64,
    /// The settled entries of each index.
    indexes: Vec<Option<BaseEntries>>,
}

pub type Rows<'a> = Box<dyn Iterator<Item = (i64, &'a [Value])> + 'a>;

/// A table's rows as they now are: the settled rows and the recent ones
/// taken together in rowid order, a recent row (or the note that a row
/// was deleted) hiding the settled row of the same rowid.
struct Current<'a, S, R>
where
    S: Iterator<Item = &'a (i64, Vec<Value>)>,
    R: Iterator<Item = (&'a i64, &'a Option<Vec<Value>>)>,
{
    settled: Peekable<S>,
    recent: Peekable<R>,
    /// True if both run from the highest rowid down.
    reverse: bool,
}

impl<'a, S, R> Iterator for Current<'a, S, R>
where
    S: Iterator<Item = &'a (i64, Vec<Value>)>,
    R: Iterator<Item = (&'a i64, &'a Option<Vec<Value>>)>,
{
    type Item = (i64, &'a [Value]);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let recent_first = match (self.settled.peek(), self.recent.peek()) {
                (None, None) => return None,
                (Some(_), None) => false,
                (None, Some(_)) => true,
                (Some((settled, _)), Some((recent, _))) => {
                    if settled == *recent {
                        self.settled.next();
                        true
                    } else {
                        (*recent < settled) != self.reverse
                    }
                }
            };
            if !recent_first {
                return self.settled.next().map(|(rowid, row)| (*rowid, row.as_slice()));
            }
            if let Some((rowid, Some(row))) = self.recent.next() {
                return Some((*rowid, row));
            }
        }
    }
}

/// Two runs of index entries, each in order, as one. No entry is in both.
struct Both<'a, A: Iterator<Item = &'a Entry>, B: Iterator<Item = &'a Entry>> {
    a: Peekable<A>,
    b: Peekable<B>,
    reverse: bool,
}

impl<'a, A: Iterator<Item = &'a Entry>, B: Iterator<Item = &'a Entry>> Iterator for Both<'a, A, B> {
    type Item = &'a Entry;

    fn next(&mut self) -> Option<&'a Entry> {
        match (self.a.peek(), self.b.peek()) {
            (Some(a), Some(b)) if (a < b) != self.reverse => self.a.next(),
            (Some(_), None) => self.a.next(),
            _ => self.b.next(),
        }
    }
}

impl Table {
    /// Check that the table agrees with itself: that its rows come out
    /// the same forwards, backwards and one by one, that it has as many
    /// as it says, and that every index leads to exactly its rows, in
    /// order. For the tests; it reads the whole table.
    pub fn check(&self) -> std::result::Result<(), String> {
        let everything = (Bound::Unbounded, Bound::Unbounded);
        let rows: Vec<(i64, &[Value])> = self.rows().collect();
        if rows.len() != self.len() {
            return Err(format!("{} rows, but it says {}", rows.len(), self.len()));
        }
        if !rows.windows(2).all(|pair| pair[0].0 < pair[1].0) {
            return Err("rows out of order".to_string());
        }
        let mut backwards: Vec<(i64, &[Value])> = self.rows_between(everything, true).collect();
        backwards.reverse();
        if backwards != rows {
            return Err("rows differ read backwards".to_string());
        }
        if let Some(missing) = rows.iter().find(|(rowid, row)| self.row(*rowid) != Some(*row)) {
            return Err(format!("row {} is not found by its rowid", missing.0));
        }
        if self.last_rowid() != rows.last().map(|row| row.0) {
            return Err("wrong last rowid".to_string());
        }
        for (position, index) in self.indexes.iter().enumerate() {
            let mut expected: Vec<(Vec<Slot>, i64)> =
                rows.iter().map(|(rowid, row)| (index.key(row), *rowid)).collect();
            expected.sort_unstable();
            let range = key_range(&[], None, None);
            let found: Vec<i64> = self.index_rows(position, &range, false).map(|row| row.0).collect();
            let mut reversed: Vec<i64> = self.index_rows(position, &range, true).map(|row| row.0).collect();
            reversed.reverse();
            let expected: Vec<i64> = expected.into_iter().map(|entry| entry.1).collect();
            if found != expected || reversed != expected {
                return Err(format!("index {} does not match the rows", index.name));
            }
        }
        Ok(())
    }
}

// ----- writing a table to a new database file --------------------------------

impl Table {
    /// Write the table as it now is to a new database file: its rows and
    /// the entries of its indexes, all of them settled there.
    ///
    /// Blocks of the old file that nothing has happened to are copied as
    /// they are, without being decoded.
    pub fn write(&self, out: &mut NewFile, catalog: &mut Catalog) -> io::Result<()> {
        let rows = self.write_rows(out)?;
        catalog.table(self.id, &self.sql, self.highest_rowid, &rows, self.indexes.len());
        for (position, index) in self.indexes.iter().enumerate() {
            let entries = self.write_entries(position, out)?;
            catalog.index(index.id, index.sql.as_deref(), &entries);
        }
        Ok(())
    }

    fn write_rows(&self, out: &mut NewFile) -> io::Result<Place> {
        let mut run = RunWriter::new(out);
        let (mut item, mut key, mut scratch) = (Vec::new(), Vec::new(), Vec::new());
        let mut recent = self.recent.iter().peekable();
        // Add a recent row, unless it is the note of a deletion.
        let mut add = |run: &mut RunWriter, out: &mut NewFile, rowid: i64, row: &Option<Vec<Value>>| {
            let Some(row) = row else { return Ok(()) };
            item.clear();
            base::put_item(&mut item, &mut scratch, rowid, row.iter());
            key.clear();
            put_signed(&mut key, rowid);
            run.add(out, &key, &item)
        };
        if let Some(settled) = &self.settled {
            let firsts = settled.firsts()?;
            for (number, &first) in firsts.iter().enumerate() {
                // Recent rows that come before this block.
                while let Some((rowid, row)) = recent.next_if(|(rowid, _)| **rowid < first) {
                    add(&mut run, out, *rowid, row)?;
                }
                let payload = settled.stored(number)?;
                let end = firsts.get(number + 1);
                let touched = recent.peek().is_some_and(|(rowid, _)| end.is_none_or(|end| *rowid < end));
                if !touched && run.takes_whole_blocks() {
                    let mut key = Vec::new();
                    put_signed(&mut key, first);
                    run.copy(out, &key, &payload)?;
                    continue;
                }
                for (rowid, stored) in base::raw_items(&payload).map_err(io::Error::other)? {
                    while let Some((recent, row)) = recent.next_if(|(recent, _)| **recent < rowid) {
                        add(&mut run, out, *recent, row)?;
                    }
                    if let Some((recent, row)) = recent.next_if(|(recent, _)| **recent == rowid) {
                        // Changed or deleted since.
                        add(&mut run, out, *recent, row)?;
                        continue;
                    }
                    let mut key = Vec::new();
                    put_signed(&mut key, rowid);
                    run.add(out, &key, stored)?;
                }
            }
        }
        for (rowid, row) in recent {
            add(&mut run, out, *rowid, row)?;
        }
        run.finish(out)
    }

    fn write_entries(&self, position: usize, out: &mut NewFile) -> io::Result<Place> {
        let mut run = RunWriter::new(out);
        let (mut item, mut scratch) = (Vec::new(), Vec::new());
        let mut recent = self.entries(position).iter().peekable();
        let mut add = |run: &mut RunWriter, out: &mut NewFile, entry: &Entry| {
            let values = entry.0.iter().map(|slot| match slot {
                Slot::Value(Key(value)) => value,
                Slot::Max => unreachable!("an index entry holds values"),
            });
            item.clear();
            base::put_item(&mut item, &mut scratch, entry.1, values);
            // The directory knows an entry by the whole of it.
            run.add(out, &item, &item)
        };
        if let Some(settled) = &self.indexes[position].settled {
            let firsts = settled.firsts()?;
            for number in 0..firsts.len() {
                let payload = settled.stored(number)?;
                let end = firsts.get(number + 1);
                let stored = base::raw_items(&payload).map_err(io::Error::other)?;
                // Do any recent entries belong among this block's?
                if !recent.peek().is_some_and(|entry| end.is_none_or(|end| *entry < end)) {
                    if self.recent.is_empty() && run.takes_whole_blocks() {
                        run.copy(out, stored.first().map_or(&[][..], |first| first.1), &payload)?;
                        continue;
                    }
                    // None: its entries need not even be decoded, only
                    // those left out whose rows have changed.
                    for (rowid, stored) in stored {
                        if !self.recent.contains_key(&rowid) {
                            run.add(out, stored, stored)?;
                        }
                    }
                    continue;
                }
                let decoded = base::decode_entries(&payload).map_err(io::Error::other)?;
                for (entry, (rowid, stored)) in decoded.iter().zip(stored) {
                    while let Some(recent) = recent.next_if(|recent| *recent < entry) {
                        add(&mut run, out, recent)?;
                    }
                    if !self.recent.contains_key(&rowid) {
                        run.add(out, stored, stored)?;
                    }
                }
                while let Some(recent) = recent.next_if(|recent| end.is_none_or(|end| *recent < end)) {
                    add(&mut run, out, recent)?;
                }
            }
        }
        for entry in recent {
            add(&mut run, out, entry)?;
        }
        run.finish(out)
    }
}
