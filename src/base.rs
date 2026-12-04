//! The settled part of the database file: every table's rows and every
//! index's entries as they stood when the file was last written afresh.
//!
//! Nothing here is read when the database is opened. Rows and entries are
//! stored in order, in *blocks* of a few thousand bytes, and each run of
//! blocks has a *directory* saying where every block is and what it starts
//! with. Finding a row means looking in the directory and reading one
//! block. Once written, none of it ever changes: what happens to the rows
//! afterwards is recorded in the log that follows (see `storage`), and
//! kept in memory by the table (see `table`).
//!
//! ```text
//! block       payload length, checksum, payload
//! row block   payload: number of items, then for each its rowid and values
//! directory   payload: number of blocks, then for each its length and the
//!             key of its first item
//! catalog     payload: every table and index, and where their runs are
//! ```
//!
//! An index entry is stored exactly like a row: the rowid it leads to and
//! the values of the indexed columns. The two differ only in their order,
//! rows by rowid and entries by values.

use std::cell::{Cell, OnceCell, RefCell};
use std::fs::File;
use std::io;
use std::marker::PhantomData;
use std::ops::Bound;
use std::rc::Rc;

use crate::storage::{Crc, NewFile, Reader, put_bytes, put_signed, put_value, put_varint};
use crate::table::{Entry, Slot};
use crate::value::{Key, Value};

pub const BLOCK_HEADER_LEN: u64 = 8;

/// A block is closed once it holds this many bytes.
const BLOCK_SIZE: usize = 4096;

fn block_size() -> usize {
    crate::testing::setting("MINIDB_BLOCK_SIZE").map_or(BLOCK_SIZE, |size| size as usize)
}

/// Where the first thing found wrong with the file, while reading rows
/// from it, is left for whoever runs statements to find. Reading a row
/// cannot fail in the ordinary way: it happens deep inside a query.
pub type Damage = Rc<RefCell<Option<String>>>;

/// The database file, for reading blocks from.
pub struct BaseFile {
    file: File,
    damage: Damage,
}

#[cfg(unix)]
fn read_at(file: &File, bytes: &mut [u8], at: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, bytes, at)
}

#[cfg(not(unix))]
fn read_at(file: &File, bytes: &mut [u8], at: u64) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    // The handle is shared with whoever reads the log: leave it where it was.
    let mut file = file;
    let before = file.stream_position()?;
    let read = file.seek(SeekFrom::Start(at)).and_then(|_| file.read_exact(bytes));
    file.seek(SeekFrom::Start(before))?;
    read
}

impl BaseFile {
    pub fn new(file: File, damage: Damage) -> Rc<BaseFile> {
        Rc::new(BaseFile { file, damage })
    }

    /// The payload of the block at `at`, which is `len` bytes long.
    pub fn block(&self, at: u64, len: u64) -> Result<Vec<u8>, String> {
        let damaged = || format!("database file is damaged at byte {at}");
        let size = usize::try_from(BLOCK_HEADER_LEN + len).map_err(|_| damaged())?;
        let mut bytes = vec![0u8; size];
        read_at(&self.file, &mut bytes, at).map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof => damaged(),
            _ => e.to_string(),
        })?;
        let stored_len = u32::from_le_bytes(bytes[..4].try_into().unwrap());
        let checksum = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        if u64::from(stored_len) != len || Crc::new().update(&bytes[8..]).finish() != checksum {
            return Err(damaged());
        }
        bytes.drain(..8);
        Ok(bytes)
    }

    fn report(&self, problem: String) {
        self.damage.borrow_mut().get_or_insert(problem);
    }
}

/// The eight bytes that go before a block's payload.
pub fn block_header(parts: &[&[u8]]) -> io::Result<[u8; BLOCK_HEADER_LEN as usize]> {
    let len: usize = parts.iter().map(|part| part.len()).sum();
    let len = u32::try_from(len).map_err(|_| io::Error::other("a row is too large to store"))?;
    let checksum = parts.iter().fold(Crc::new(), |crc, part| crc.update(part)).finish();
    let mut header = [0u8; BLOCK_HEADER_LEN as usize];
    header[..4].copy_from_slice(&len.to_le_bytes());
    header[4..].copy_from_slice(&checksum.to_le_bytes());
    Ok(header)
}

// ----- items ----------------------------------------------------------------

/// Encode a rowid with some values: a row, or an index entry.
pub fn put_item<'a>(
    out: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
    rowid: i64,
    values: impl ExactSizeIterator<Item = &'a Value>,
) {
    scratch.clear();
    put_varint(scratch, values.len() as u64);
    for value in values {
        put_value(scratch, value);
    }
    put_signed(out, rowid);
    put_bytes(out, scratch);
}

fn item(reader: &mut Reader) -> Result<(i64, Vec<Value>), String> {
    let rowid = reader.signed()?;
    let mut body = Reader { bytes: reader.sized_bytes()? };
    Ok((rowid, body.row()?))
}

/// The items of a block as they are stored, undecoded: the rowid of each
/// and all of its bytes.
pub fn raw_items(payload: &[u8]) -> Result<Vec<(i64, &[u8])>, String> {
    let mut reader = Reader { bytes: payload };
    let count = reader.varint()?;
    let mut items = Vec::with_capacity(count.min(payload.len() as u64) as usize);
    for _ in 0..count {
        let before = reader.bytes;
        let rowid = reader.signed()?;
        reader.sized_bytes()?;
        items.push((rowid, &before[..before.len() - reader.bytes.len()]));
    }
    Ok(items)
}

/// Decode a block of index entries.
pub fn decode_entries(payload: &[u8]) -> Result<Box<[Entry]>, String> {
    Run::<Entries>::decode_block(payload)
}

/// What a run holds: rows in rowid order, or index entries in their order.
pub trait Kind {
    /// What the items are in order of.
    type Key: Ord;
    type Item;
    fn decode(rowid: i64, values: Vec<Value>) -> Self::Item;
    fn key_of(item: &Self::Item) -> &Self::Key;
    /// Read a key as the directory stores it.
    fn key(reader: &mut Reader) -> Result<Self::Key, String>;
}

pub struct Rows;

impl Kind for Rows {
    type Key = i64;
    type Item = (i64, Vec<Value>);

    fn decode(rowid: i64, values: Vec<Value>) -> Self::Item {
        (rowid, values)
    }

    fn key_of(item: &Self::Item) -> &i64 {
        &item.0
    }

    fn key(reader: &mut Reader) -> Result<i64, String> {
        reader.signed()
    }
}

pub struct Entries;

impl Kind for Entries {
    type Key = Entry;
    type Item = Entry;

    fn decode(rowid: i64, values: Vec<Value>) -> Entry {
        (values.into_iter().map(|value| Slot::Value(Key(value))).collect(), rowid)
    }

    fn key_of(item: &Entry) -> &Entry {
        item
    }

    fn key(reader: &mut Reader) -> Result<Entry, String> {
        let (rowid, values) = item(reader)?;
        Ok(Self::decode(rowid, values))
    }
}

// ----- reading ----------------------------------------------------------------

/// Where a run of blocks is in the file.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Place {
    /// Where its first block starts. The others follow one another.
    pub start: u64,
    pub directory_at: u64,
    pub directory_len: u64,
    /// How many items the run holds.
    pub count: u64,
}

/// A run of blocks in the file, read block by block as its items are
/// asked for. Blocks that have been read are kept, decoded, until `trim`.
pub struct Run<K: Kind> {
    file: Rc<BaseFile>,
    place: Place,
    directory: OnceCell<Directory<K>>,
    /// How many bytes of the file the blocks kept in memory came from.
    kept: Cell<u64>,
    kind: PhantomData<K>,
}

pub type BaseRows = Run<Rows>;
pub type BaseEntries = Run<Entries>;

struct Directory<K: Kind> {
    /// The key of the first item of each block.
    first: Vec<K::Key>,
    at: Vec<u64>,
    len: Vec<u64>,
    blocks: Vec<OnceCell<Box<[K::Item]>>>,
}

impl<K: Kind> std::fmt::Debug for Run<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Run({:?})", self.place)
    }
}

impl<K: Kind> Run<K> {
    pub fn new(file: &Rc<BaseFile>, place: Place) -> Run<K> {
        Run {
            file: Rc::clone(file),
            place,
            directory: OnceCell::new(),
            kept: Cell::new(0),
            kind: PhantomData,
        }
    }

    pub fn count(&self) -> u64 {
        self.place.count
    }

    /// How much of the file the run takes up.
    pub fn bytes(&self) -> u64 {
        (self.place.directory_at + BLOCK_HEADER_LEN + self.place.directory_len)
            .saturating_sub(self.place.start)
    }

    fn read_directory(&self) -> Result<Directory<K>, String> {
        let payload = self.file.block(self.place.directory_at, self.place.directory_len)?;
        let mut reader = Reader { bytes: &payload };
        let count = reader.varint()?;
        let room = count.min(payload.len() as u64) as usize;
        let mut directory = Directory {
            first: Vec::with_capacity(room),
            at: Vec::with_capacity(room),
            len: Vec::with_capacity(room),
            blocks: Vec::new(),
        };
        let mut at = self.place.start;
        for _ in 0..count {
            let len = reader.varint()?;
            directory.first.push(K::key(&mut reader)?);
            directory.at.push(at);
            directory.len.push(len);
            at = at
                .checked_add(BLOCK_HEADER_LEN)
                .and_then(|at| at.checked_add(len))
                .ok_or("a block is too long")?;
        }
        directory.blocks.resize_with(directory.first.len(), OnceCell::new);
        Ok(directory)
    }

    fn directory(&self) -> &Directory<K> {
        self.directory.get_or_init(|| {
            self.read_directory().unwrap_or_else(|problem| {
                self.file.report(problem);
                Directory { first: Vec::new(), at: Vec::new(), len: Vec::new(), blocks: Vec::new() }
            })
        })
    }

    fn decode_block(payload: &[u8]) -> Result<Box<[K::Item]>, String> {
        let mut reader = Reader { bytes: payload };
        let count = reader.varint()?;
        let mut items = Vec::with_capacity(count.min(payload.len() as u64) as usize);
        for _ in 0..count {
            let (rowid, values) = item(&mut reader)?;
            items.push(K::decode(rowid, values));
        }
        Ok(items.into_boxed_slice())
    }

    /// The items of one block. If it cannot be read there are none, and
    /// the problem is reported.
    fn block(&self, number: usize) -> &[K::Item] {
        let directory = self.directory();
        directory.blocks[number].get_or_init(|| {
            let (at, len) = (directory.at[number], directory.len[number]);
            let items = self.file.block(at, len).and_then(|payload| Self::decode_block(&payload));
            match items {
                Ok(items) => {
                    self.kept.set(self.kept.get() + len);
                    items
                }
                Err(problem) => {
                    self.file.report(problem);
                    Box::new([])
                }
            }
        })
    }

    /// The block an item with this key would be in: the last one that
    /// starts at or before it.
    fn block_of(directory: &Directory<K>, key: &K::Key) -> usize {
        directory.first.partition_point(|first| first <= key).saturating_sub(1)
    }

    pub fn get(&self, key: &K::Key) -> Option<&K::Item> {
        let directory = self.directory();
        if directory.first.is_empty() {
            return None;
        }
        let items = self.block(Self::block_of(directory, key));
        let found = items.binary_search_by(|item| K::key_of(item).cmp(key)).ok()?;
        Some(&items[found])
    }

    /// The items whose keys lie between two bounds, in order.
    pub fn range(
        &self,
        lower: Bound<&K::Key>,
        upper: Bound<&K::Key>,
    ) -> impl DoubleEndedIterator<Item = &K::Item> + use<'_, K> {
        let directory = self.directory();
        let blocks = directory.first.len();
        // The first and last blocks to read, where to start in the first,
        // and where to stop in the last.
        let mut span = (1, 0, 0, usize::MAX);
        if blocks > 0 {
            let from = |key: &K::Key, inclusive: bool| {
                let number = Self::block_of(directory, key);
                let before = |item: &K::Item| match inclusive {
                    true => K::key_of(item) < key,
                    false => K::key_of(item) <= key,
                };
                (number, self.block(number).partition_point(before))
            };
            let (first, start) = match lower {
                Bound::Unbounded => (0, 0),
                Bound::Included(key) => from(key, true),
                Bound::Excluded(key) => from(key, false),
            };
            // Stopping where a start just after the key would be.
            let (last, end) = match upper {
                Bound::Unbounded => (blocks - 1, usize::MAX),
                Bound::Included(key) => from(key, false),
                Bound::Excluded(key) => from(key, true),
            };
            span = (first, last, start, end);
        }
        let (first, last, start, end) = span;
        (first..=last).flat_map(move |number| {
            let items = self.block(number);
            let end = if number == last { end.min(items.len()) } else { items.len() };
            let start = if number == first { start.min(end) } else { 0 };
            items[start..end].iter()
        })
    }

    /// How much of the file is being kept in memory, decoded.
    pub fn kept(&self) -> u64 {
        self.kept.get()
    }

    /// Let go of the blocks kept in memory. They are read again if wanted.
    pub fn trim(&mut self) {
        if let Some(directory) = self.directory.get_mut() {
            for block in &mut directory.blocks {
                block.take();
            }
        }
        self.kept.set(0);
    }

    // For writing the file afresh: the blocks as they are stored. Nothing
    // read this way is kept in memory.

    /// The key each block starts with.
    pub fn firsts(&self) -> io::Result<&[K::Key]> {
        if self.directory.get().is_none() {
            // Not through `directory`: a failure belongs to the rewrite.
            let directory = self.read_directory().map_err(io::Error::other)?;
            let _ = self.directory.set(directory);
        }
        Ok(&self.directory().first)
    }

    /// The payload of a block.
    pub fn stored(&self, number: usize) -> io::Result<Vec<u8>> {
        let directory = self.directory();
        self.file.block(directory.at[number], directory.len[number]).map_err(io::Error::other)
    }
}

// ----- writing ----------------------------------------------------------------

/// Writes a run of blocks, and then its directory, to a new database file.
pub struct RunWriter {
    start: u64,
    /// The items of the block being filled.
    block: Vec<u8>,
    items: u64,
    /// The key of that block's first item.
    first: Vec<u8>,
    directory: Vec<u8>,
    blocks: u64,
    count: u64,
}

impl RunWriter {
    pub fn new(out: &NewFile) -> RunWriter {
        RunWriter {
            start: out.len(),
            block: Vec::new(),
            items: 0,
            first: Vec::new(),
            directory: Vec::new(),
            blocks: 0,
            count: 0,
        }
    }

    /// Add an item, already encoded. Items must be added in order. `key`
    /// is what the directory will say of it if it starts a block.
    pub fn add(&mut self, out: &mut NewFile, key: &[u8], item: &[u8]) -> io::Result<()> {
        if self.items == 0 {
            self.first.clear();
            self.first.extend_from_slice(key);
        }
        self.block.extend_from_slice(item);
        self.items += 1;
        self.count += 1;
        if self.block.len() >= block_size() {
            self.flush(out)?;
        }
        Ok(())
    }

    fn flush(&mut self, out: &mut NewFile) -> io::Result<()> {
        if self.items == 0 {
            return Ok(());
        }
        let mut count = Vec::new();
        put_varint(&mut count, self.items);
        let len = out.block(&[&count, &self.block])?;
        put_varint(&mut self.directory, len);
        self.directory.extend_from_slice(&self.first);
        self.blocks += 1;
        self.block.clear();
        self.items = 0;
        Ok(())
    }

    /// Can a block that needs no change be copied whole (`copy`)? Not if
    /// that would leave a nearly empty block before it: then its items
    /// are better added one by one, to fill that block up.
    pub fn takes_whole_blocks(&self) -> bool {
        self.items == 0 || self.block.len() >= block_size() / 2
    }

    /// Add a whole block as it was stored in the old file.
    pub fn copy(&mut self, out: &mut NewFile, key: &[u8], payload: &[u8]) -> io::Result<()> {
        self.flush(out)?;
        let items = Reader { bytes: payload }.varint().map_err(io::Error::other)?;
        let len = out.block(&[payload])?;
        put_varint(&mut self.directory, len);
        self.directory.extend_from_slice(key);
        self.blocks += 1;
        self.count += items;
        Ok(())
    }

    pub fn finish(mut self, out: &mut NewFile) -> io::Result<Place> {
        self.flush(out)?;
        let mut count = Vec::new();
        put_varint(&mut count, self.blocks);
        let directory_at = out.len();
        let directory_len = out.block(&[&count, &self.directory])?;
        Ok(Place { start: self.start, directory_at, directory_len, count: self.count })
    }
}

// ----- the catalog --------------------------------------------------------------

/// What the file says of one table.
pub struct TableEntry {
    pub id: u64,
    pub sql: String,
    pub highest_rowid: i64,
    /// `None` if it had no rows.
    pub rows: Option<BaseRows>,
    /// Every index of the table, in the table's own order.
    pub indexes: Vec<IndexEntry>,
}

pub struct IndexEntry {
    pub id: u64,
    /// `None` for an index the table's own definition calls for.
    pub sql: Option<String>,
    pub entries: Option<BaseEntries>,
}

/// The list of tables and indexes that ends the settled part of a file.
#[derive(Default)]
pub struct Catalog {
    bytes: Vec<u8>,
    tables: u64,
}

fn put_place(out: &mut Vec<u8>, place: &Place) {
    for number in [place.start, place.directory_at, place.directory_len, place.count] {
        put_varint(out, number);
    }
}

fn place(reader: &mut Reader) -> Result<Place, String> {
    Ok(Place {
        start: reader.varint()?,
        directory_at: reader.varint()?,
        directory_len: reader.varint()?,
        count: reader.varint()?,
    })
}

impl Catalog {
    /// Add a table. Its indexes must follow, each with `index`.
    pub fn table(&mut self, id: u64, sql: &str, highest_rowid: i64, rows: &Place, indexes: usize) {
        self.tables += 1;
        put_varint(&mut self.bytes, id);
        put_bytes(&mut self.bytes, sql.as_bytes());
        put_signed(&mut self.bytes, highest_rowid);
        put_place(&mut self.bytes, rows);
        put_varint(&mut self.bytes, indexes as u64);
    }

    pub fn index(&mut self, id: u64, sql: Option<&str>, entries: &Place) {
        put_varint(&mut self.bytes, id);
        self.bytes.push(u8::from(sql.is_some()));
        if let Some(sql) = sql {
            put_bytes(&mut self.bytes, sql.as_bytes());
        }
        put_place(&mut self.bytes, entries);
    }

    pub fn finish(self) -> Vec<u8> {
        let mut payload = Vec::with_capacity(self.bytes.len() + 10);
        put_varint(&mut payload, self.tables);
        payload.extend_from_slice(&self.bytes);
        payload
    }

    /// Read a catalog back. `file` is where the runs it lists are.
    pub fn read(file: &Rc<BaseFile>, payload: &[u8]) -> Result<Vec<TableEntry>, String> {
        let mut reader = Reader { bytes: payload };
        fn run<K: Kind>(file: &Rc<BaseFile>, place: Place) -> Option<Run<K>> {
            (place.count > 0).then(|| Run::new(file, place))
        }
        let mut tables = Vec::new();
        for _ in 0..reader.varint()? {
            let id = reader.varint()?;
            let sql = reader.text()?;
            let highest_rowid = reader.signed()?;
            let rows = run(file, place(&mut reader)?);
            let mut indexes = Vec::new();
            for _ in 0..reader.varint()? {
                let id = reader.varint()?;
                let sql = match reader.byte()? {
                    0 => None,
                    _ => Some(reader.text()?),
                };
                indexes.push(IndexEntry { id, sql, entries: run(file, place(&mut reader)?) });
            }
            tables.push(TableEntry { id, sql, highest_rowid, rows, indexes });
        }
        if !reader.bytes.is_empty() {
            return Err("the list of tables is longer than it should be".to_string());
        }
        Ok(tables)
    }
}
