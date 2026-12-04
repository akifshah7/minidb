//! Keeping the database in a file, so that it survives the program ending,
//! crashing, or the machine losing power.
//!
//! # The file
//!
//! The file has two parts. First come the rows of every table, as they
//! were when the file was written, laid out so that any of them can be
//! found without reading the rest: the *settled* part, described in
//! `base`. Then comes a log of what has changed since. The log is a
//! sequence of *frames*; each frame holds every change made by one
//! statement, or by one transaction. Frames are only ever added at the
//! end, and nothing before them is ever altered:
//!
//! ```text
//! header (56 bytes)   "minidb format 2\n", salt, length of the settled
//!                     part, where its catalog is, checksum
//! settled part        blocks of rows and of index entries; the catalog
//! frame               marker, payload length, durable mark, checksum, payload
//! frame
//! ...
//! ```
//!
//! Opening the database reads the header, the catalog (the list of tables)
//! and the log, repeating the log's changes in memory. The settled rows
//! are left where they are until a statement wants them. So how long
//! opening takes depends on the length of the log, not on the size of the
//! database; and the log is kept short. When it has grown to a fraction of
//! the size of the rest, the whole file is replaced by a fresh one in
//! which every row is settled and the log is empty.
//!
//! Earlier versions of minidb wrote a file that was a log from start to
//! finish ("minidb format 1"). Such a file is still read, by reading all
//! of it, and is replaced by one in the present form the first time this
//! process holds the write lock: usually as soon as it is opened.
//!
//! # Why nothing is lost
//!
//! * A frame carries a checksum, so a frame that was only partly written
//!   when the program died is recognised and dropped. A statement is
//!   therefore saved completely or not at all.
//! * Every frame is handed to the operating system as soon as its statement
//!   finishes, so killing minidb loses nothing.
//! * [`Storage::sync`] forces the frames onto the disk itself, which is what
//!   protects against power loss. The shell calls it before it shows any
//!   output and before it waits for more input, so anything minidb has
//!   reported, and anything it did before going idle, is safely on disk.
//! * Replacing the file is done by writing a complete new file next to it
//!   and renaming it into place, which the file system does in one step.
//! * Every block of the settled part carries a checksum too, checked when
//!   the block is read.
//!
//! # Sharing the file
//!
//! Any number of processes may have the database open. Each keeps its own
//! copy of the data in memory and brings it up to date, before each
//! statement, by reading the frames others have added since it last looked.
//!
//! * Reading takes no lock. A reader that meets a frame still being
//!   written sees a bad checksum, takes the file to end before it, and
//!   finds the frame whole the next time. The settled part never changes
//!   while the file exists, so it can be read at any time.
//! * Writing takes the file's write lock (see [`Storage::lock`]). Only its
//!   holder adds frames, cuts off an unfinished one left by a writer that
//!   died, or replaces the file. So frames never interleave, and the holder
//!   has always read everything before it adds to it.
//! * A transaction is one frame, written when it commits: other processes
//!   see all of it or none of it.
//! * The lock belongs to the file, not its name. When a rewrite puts a new
//!   file under the name, a process still holding the old one notices that
//!   the name leads elsewhere, and reads the new file from the start. Until
//!   it does (a transaction that has begun reading does not look), it goes
//!   on reading the old file, which stays whole for as long as anyone has
//!   it open.
//!
//! # Telling an unfinished write from real damage
//!
//! After a power cut the end of the file may hold frames that never fully
//! reached the disk. That is expected and they are cut off. A bad frame
//! *followed by good data that was written after a successful sync* cannot
//! be explained that way: the disk has damaged the file. Each frame records
//! how much of the file was known to be on disk when it was written (its
//! durable mark), which is what lets the two cases be told apart. Damage is
//! reported and the file is left untouched rather than cut short.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::base::{self, BLOCK_HEADER_LEN, BaseFile, Catalog, Damage, TableEntry};
use crate::value::Value;

const MAGIC: &[u8; 16] = b"minidb format 2\n";
const HEADER_LEN: u64 = 56;
/// Files made by earlier versions of minidb: see [`Format::Log`].
const OLD_MAGIC: &[u8; 16] = b"minidb format 1\n";
const OLD_HEADER_LEN: u64 = 40;
const FRAME_MARKER: [u8; 4] = [0xD1, b'm', b'd', b'b'];
const FRAME_HEADER_LEN: u64 = 24;

// ----- changes -------------------------------------------------------------

/// One change to the database, as stored in the file.
#[derive(Debug, PartialEq)]
pub enum Change {
    CreateTable { id: u64, sql: String },
    DropTable { id: u64 },
    /// Store this row under this rowid, replacing any row already there.
    Put { table: u64, rowid: i64, row: Vec<Value> },
    /// Store a row under a rowid that has no row. Knowing that much lets
    /// a table keep count of its rows without looking the rowid up.
    Insert { table: u64, rowid: i64, row: Vec<Value> },
    Delete { table: u64, rowid: i64 },
    /// Remove every row of the table.
    ClearTable { table: u64 },
    /// The largest rowid an AUTOINCREMENT table has ever used.
    Sequence { table: u64, value: i64 },
    /// Only the definition of an index is stored. Its contents are worked
    /// out from the table's rows when it is first used.
    CreateIndex { table: u64, id: u64, sql: String },
    DropIndex { table: u64, id: u64 },
}

const OP_CREATE_TABLE: u8 = 1;
const OP_DROP_TABLE: u8 = 2;
const OP_PUT: u8 = 3;
const OP_DELETE: u8 = 4;
const OP_CLEAR_TABLE: u8 = 5;
const OP_SEQUENCE: u8 = 6;
const OP_CREATE_INDEX: u8 = 7;
const OP_DROP_INDEX: u8 = 8;
const OP_INSERT: u8 = 9;

const VALUE_NULL: u8 = 0;
const VALUE_INTEGER: u8 = 1;
const VALUE_REAL: u8 = 2;
const VALUE_TEXT: u8 = 3;
const VALUE_BLOB: u8 = 4;

/// The changes made by one statement, encoded ready to be written as the
/// payload of a frame.
#[derive(Default)]
pub struct Journal {
    /// False for an in-memory database, where nothing needs recording.
    recording: bool,
    bytes: Vec<u8>,
    changes: u64,
}

impl Journal {
    pub fn new(recording: bool) -> Journal {
        Journal { recording, bytes: Vec::new(), changes: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.changes == 0
    }

    /// Size of the encoded changes in bytes.
    pub fn size(&self) -> usize {
        self.bytes.len()
    }

    pub fn clear(&mut self) {
        self.bytes.clear();
        self.changes = 0;
    }

    /// A note of how much has been recorded, for `rewind`.
    pub fn mark(&self) -> (usize, u64) {
        (self.bytes.len(), self.changes)
    }

    /// Forget what has been recorded since `mark` was taken.
    pub fn rewind(&mut self, mark: (usize, u64)) {
        self.bytes.truncate(mark.0);
        self.changes = mark.1;
    }

    fn begin(&mut self, op: u8, table: u64) -> bool {
        if self.recording {
            self.changes += 1;
            self.bytes.push(op);
            put_varint(&mut self.bytes, table);
        }
        self.recording
    }

    pub fn create_table(&mut self, id: u64, sql: &str) {
        if self.begin(OP_CREATE_TABLE, id) {
            put_bytes(&mut self.bytes, sql.as_bytes());
        }
    }

    pub fn drop_table(&mut self, id: u64) {
        self.begin(OP_DROP_TABLE, id);
    }

    /// A row that takes the place of the one its rowid had.
    pub fn put(&mut self, table: u64, rowid: i64, row: &[Value]) {
        self.row(OP_PUT, table, rowid, row);
    }

    /// A row under a rowid that had none.
    pub fn insert(&mut self, table: u64, rowid: i64, row: &[Value]) {
        self.row(OP_INSERT, table, rowid, row);
    }

    fn row(&mut self, op: u8, table: u64, rowid: i64, row: &[Value]) {
        if !self.begin(op, table) {
            return;
        }
        put_signed(&mut self.bytes, rowid);
        put_varint(&mut self.bytes, row.len() as u64);
        for value in row {
            put_value(&mut self.bytes, value);
        }
    }

    pub fn delete(&mut self, table: u64, rowid: i64) {
        if self.begin(OP_DELETE, table) {
            put_signed(&mut self.bytes, rowid);
        }
    }

    pub fn clear_table(&mut self, table: u64) {
        self.begin(OP_CLEAR_TABLE, table);
    }

    /// Only files in the old form hold these: the file now says what an
    /// AUTOINCREMENT table has reached where it lists the table.
    #[cfg(test)]
    pub fn sequence(&mut self, table: u64, value: i64) {
        if self.begin(OP_SEQUENCE, table) {
            put_signed(&mut self.bytes, value);
        }
    }

    pub fn create_index(&mut self, table: u64, id: u64, sql: &str) {
        if self.begin(OP_CREATE_INDEX, table) {
            put_varint(&mut self.bytes, id);
            put_bytes(&mut self.bytes, sql.as_bytes());
        }
    }

    pub fn drop_index(&mut self, table: u64, id: u64) {
        if self.begin(OP_DROP_INDEX, table) {
            put_varint(&mut self.bytes, id);
        }
    }
}

pub(crate) fn put_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.push(VALUE_NULL),
        Value::Integer(i) => {
            out.push(VALUE_INTEGER);
            put_signed(out, *i);
        }
        Value::Real(r) => {
            out.push(VALUE_REAL);
            out.extend_from_slice(&r.to_bits().to_le_bytes());
        }
        Value::Text(s) => {
            out.push(VALUE_TEXT);
            put_bytes(out, s.as_bytes());
        }
        Value::Blob(b) => {
            out.push(VALUE_BLOB);
            put_bytes(out, b);
        }
    }
}

/// Numbers are stored in as few bytes as they need: seven bits per byte,
/// low bits first, with the top bit set on every byte but the last.
pub(crate) fn put_varint(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// Signed numbers are folded so that small negatives stay small:
/// 0, -1, 1, -2, ... become 0, 1, 2, 3, ...
pub(crate) fn put_signed(out: &mut Vec<u8>, n: i64) {
    put_varint(out, ((n << 1) ^ (n >> 63)) as u64);
}

pub(crate) fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// Reads back what `Journal` wrote. Every read is bounds-checked: the
/// payload comes from a file and must never be able to crash the program.
pub(crate) struct Reader<'a> {
    pub bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn byte(&mut self) -> Result<u8, String> {
        let (&first, rest) = self.bytes.split_first().ok_or("a record is cut short")?;
        self.bytes = rest;
        Ok(first)
    }

    pub fn varint(&mut self) -> Result<u64, String> {
        let mut n = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            let bits = (b & 0x7f) as u64;
            if shift == 63 && bits > 1 {
                break;
            }
            n |= bits << shift;
            if b & 0x80 == 0 {
                return Ok(n);
            }
        }
        Err("a number is too long".to_string())
    }

    pub fn signed(&mut self) -> Result<i64, String> {
        let n = self.varint()?;
        Ok((n >> 1) as i64 ^ -((n & 1) as i64))
    }

    fn take(&mut self, len: u64) -> Result<&'a [u8], String> {
        if len > self.bytes.len() as u64 {
            return Err("a record is cut short".to_string());
        }
        let (taken, rest) = self.bytes.split_at(len as usize);
        self.bytes = rest;
        Ok(taken)
    }

    pub fn sized_bytes(&mut self) -> Result<&'a [u8], String> {
        let len = self.varint()?;
        self.take(len)
    }

    pub fn text(&mut self) -> Result<String, String> {
        let bytes = self.sized_bytes()?;
        String::from_utf8(bytes.to_vec()).map_err(|_| "text is not valid UTF-8".to_string())
    }

    fn value(&mut self) -> Result<Value, String> {
        Ok(match self.byte()? {
            VALUE_NULL => Value::Null,
            VALUE_INTEGER => Value::Integer(self.signed()?),
            VALUE_REAL => {
                let bits = self.take(8)?.try_into().unwrap();
                Value::Real(f64::from_bits(u64::from_le_bytes(bits)))
            }
            VALUE_TEXT => Value::Text(self.text()?),
            VALUE_BLOB => Value::Blob(self.sized_bytes()?.to_vec()),
            other => return Err(format!("unknown value type {other}")),
        })
    }

    /// The values of a row: how many, then each.
    pub fn row(&mut self) -> Result<Vec<Value>, String> {
        let width = self.varint()?;
        // Every value takes at least a byte, so a width larger than what
        // is left is nonsense; refuse before allocating for it.
        if width > self.bytes.len() as u64 {
            return Err("a record is cut short".to_string());
        }
        (0..width).map(|_| self.value()).collect()
    }

    fn change(&mut self) -> Result<Change, String> {
        let op = self.byte()?;
        let table = self.varint()?;
        Ok(match op {
            OP_CREATE_TABLE => Change::CreateTable { id: table, sql: self.text()? },
            OP_DROP_TABLE => Change::DropTable { id: table },
            OP_PUT => Change::Put { table, rowid: self.signed()?, row: self.row()? },
            OP_INSERT => Change::Insert { table, rowid: self.signed()?, row: self.row()? },
            OP_DELETE => Change::Delete { table, rowid: self.signed()? },
            OP_CLEAR_TABLE => Change::ClearTable { table },
            OP_SEQUENCE => Change::Sequence { table, value: self.signed()? },
            OP_CREATE_INDEX => Change::CreateIndex { table, id: self.varint()?, sql: self.text()? },
            OP_DROP_INDEX => Change::DropIndex { table, id: self.varint()? },
            other => return Err(format!("unknown record type {other}")),
        })
    }
}

/// What reading the database file yields, in the order it must be taken
/// in: first the tables as they stood when the file was last written
/// afresh, then each change made since.
pub enum Loaded {
    Table(TableEntry),
    Change(Change),
}

/// Decode a frame's payload, passing each change to `apply`. Returns how
/// many changes there were.
fn decode(payload: &[u8], apply: &mut dyn FnMut(Change) -> Result<(), String>) -> Result<u64, String> {
    let mut reader = Reader { bytes: payload };
    let mut count = 0;
    while !reader.bytes.is_empty() {
        apply(reader.change()?)?;
        count += 1;
    }
    Ok(count)
}

// ----- checksums, header, frames --------------------------------------------

/// CRC-32, the checksum used by zip and PNG.
pub(crate) struct Crc(u32);

/// `CRC_TABLES[0]` is the usual table: what taking in one byte does to the
/// checksum. `CRC_TABLES[k]` is the same for a byte followed by `k` more
/// bytes, which lets eight bytes be taken in at once: opening a database
/// checks every byte of the file, so this is worth making quick.
const CRC_TABLES: [[u32; 256]; 8] = {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            bit += 1;
        }
        tables[0][i] = c;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let before = tables[k - 1][i];
            tables[k][i] = tables[0][(before & 0xff) as usize] ^ (before >> 8);
            i += 1;
        }
        k += 1;
    }
    tables
};

impl Crc {
    pub fn new() -> Crc {
        Crc(!0)
    }

    pub fn update(mut self, bytes: &[u8]) -> Crc {
        let t = &CRC_TABLES;
        let (chunks, rest) = bytes.as_chunks::<8>();
        for chunk in chunks {
            let low = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) ^ self.0;
            self.0 = t[7][(low & 0xff) as usize]
                ^ t[6][(low >> 8 & 0xff) as usize]
                ^ t[5][(low >> 16 & 0xff) as usize]
                ^ t[4][(low >> 24) as usize]
                ^ t[3][chunk[4] as usize]
                ^ t[2][chunk[5] as usize]
                ^ t[1][chunk[6] as usize]
                ^ t[0][chunk[7] as usize];
        }
        for &b in rest {
            self.0 = t[0][((self.0 ^ b as u32) & 0xff) as usize] ^ (self.0 >> 8);
        }
        self
    }

    pub fn finish(self) -> u32 {
        !self.0
    }
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// How a database file is laid out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    /// As earlier versions of minidb wrote it: a log from start to finish,
    /// which has to be read through to know what any table holds. Such a
    /// file is still read, and the first chance there is it is written
    /// afresh in the other form.
    Log,
    /// The rows first, laid out so that they can be found without reading
    /// them all (see `base`), then the log of what has changed since.
    Settled,
}

/// What the start of the file says about the rest.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Header {
    format: Format,
    salt: u64,
    /// How long the file was when it was created by a rewrite. Everything
    /// below that point was on disk before the file came into use.
    snapshot_len: u64,
    /// Where the catalog block is, and how long its payload.
    catalog: (u64, u64),
}

fn encode_header(salt: u64, snapshot_len: u64, catalog: (u64, u64)) -> [u8; HEADER_LEN as usize] {
    let mut header = [0u8; HEADER_LEN as usize];
    header[..16].copy_from_slice(MAGIC);
    header[16..24].copy_from_slice(&salt.to_le_bytes());
    header[24..32].copy_from_slice(&snapshot_len.to_le_bytes());
    header[32..40].copy_from_slice(&catalog.0.to_le_bytes());
    header[40..48].copy_from_slice(&catalog.1.to_le_bytes());
    let checksum = Crc::new().update(&header[..48]).finish();
    header[48..52].copy_from_slice(&checksum.to_le_bytes());
    header
}

fn parse_header(header: &[u8]) -> Result<Header, String> {
    let damaged = || "database file is damaged (bad header)".to_string();
    let checked = |covered: usize| {
        if header.len() < covered + 4 {
            return Err("file is not a minidb database".to_string());
        }
        if Crc::new().update(&header[..covered]).finish() != u32_at(header, covered) {
            return Err(damaged());
        }
        Ok((u64_at(header, 16), u64_at(header, 24)))
    };
    if header.starts_with(OLD_MAGIC) {
        let (salt, snapshot_len) = checked(32)?;
        return Ok(Header { format: Format::Log, salt, snapshot_len, catalog: (0, 0) });
    }
    if header.starts_with(MAGIC) {
        let (salt, snapshot_len) = checked(48)?;
        let catalog = (u64_at(header, 32), u64_at(header, 40));
        // The catalog is the last thing before the log.
        let end = catalog.0.checked_add(BLOCK_HEADER_LEN).and_then(|end| end.checked_add(catalog.1));
        if catalog.0 < HEADER_LEN || end != Some(snapshot_len) {
            return Err(damaged());
        }
        return Ok(Header { format: Format::Settled, salt, snapshot_len, catalog });
    }
    Err("file is not a minidb database".to_string())
}

/// A frame's checksum covers its payload and also the file's salt and the
/// frame's own position. So a frame is only valid in the file, and at the
/// place, it was written: stale bytes left over from another database file
/// can never be mistaken for one.
fn frame_checksum(salt: u64, offset: u64, len: u64, durable: u64, payload: &[u8]) -> u32 {
    Crc::new()
        .update(&salt.to_le_bytes())
        .update(&offset.to_le_bytes())
        .update(&len.to_le_bytes())
        .update(&durable.to_le_bytes())
        .update(payload)
        .finish()
}

fn encode_frame(salt: u64, offset: u64, durable: u64, payload: &[u8]) -> Vec<u8> {
    let len = payload.len() as u64;
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN as usize + payload.len());
    frame.extend_from_slice(&FRAME_MARKER);
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(&durable.to_le_bytes());
    frame.extend_from_slice(&frame_checksum(salt, offset, len, durable, payload).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

struct FrameHeader {
    len: u64,
    durable: u64,
    checksum: u32,
}

/// `None` if the bytes do not start with the frame marker.
fn parse_frame_header(bytes: &[u8]) -> Option<FrameHeader> {
    if bytes.len() < FRAME_HEADER_LEN as usize || bytes[..4] != FRAME_MARKER {
        return None;
    }
    Some(FrameHeader { len: u64_at(bytes, 4), durable: u64_at(bytes, 12), checksum: u32_at(bytes, 20) })
}

/// Read the frame at `offset` into `payload` and return its durable mark.
/// `Ok(None)` if there is no valid frame there.
fn read_frame(
    reader: &mut impl Read,
    salt: u64,
    offset: u64,
    file_len: u64,
    payload: &mut Vec<u8>,
) -> io::Result<Option<u64>> {
    let remaining = file_len - offset;
    if remaining < FRAME_HEADER_LEN {
        return Ok(None);
    }
    // Another process may cut an unfinished frame off the end of the file
    // while it is being read here: running out of file is not an error,
    // there is just no frame.
    let or_none = |read: io::Result<()>| match read {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        other => other.map(|()| true),
    };
    let mut head = [0u8; FRAME_HEADER_LEN as usize];
    if !or_none(reader.read_exact(&mut head))? {
        return Ok(None);
    }
    let Some(header) = parse_frame_header(&head) else { return Ok(None) };
    // A length that runs past the end of the file is garbage (or a frame cut
    // short). Checking it first also keeps us from allocating for it.
    if header.len > remaining - FRAME_HEADER_LEN {
        return Ok(None);
    }
    payload.resize(header.len as usize, 0);
    if !or_none(reader.read_exact(payload))? {
        return Ok(None);
    }
    let valid = frame_checksum(salt, offset, header.len, header.durable, payload) == header.checksum;
    Ok(valid.then_some(header.durable))
}

/// `tail` is the rest of the file starting at a bad frame at `offset`. Is
/// there, anywhere after it, a valid frame that was written when the bad
/// frame's bytes were already known to be on disk? If so the bad frame is
/// not an unfinished write: the file has been damaged.
fn synced_frame_follows(tail: &[u8], salt: u64, offset: u64) -> bool {
    let head_len = FRAME_HEADER_LEN as usize;
    for at in 1..tail.len().saturating_sub(head_len - 1) {
        let Some(header) = parse_frame_header(&tail[at..]) else { continue };
        let start = at + head_len;
        if header.len > (tail.len() - start) as u64 {
            continue;
        }
        let payload = &tail[start..start + header.len as usize];
        let position = offset + at as u64;
        if frame_checksum(salt, position, header.len, header.durable, payload) == header.checksum
            && header.durable > offset
        {
            return true;
        }
    }
    false
}

// ----- the file --------------------------------------------------------------

pub struct Storage {
    path: PathBuf,
    /// The open database file.
    file: File,
    /// True while this process holds the file's write lock.
    locked: bool,
    /// False while the file is still empty: no header has been written.
    has_header: bool,
    format: Format,
    salt: u64,
    /// Where the catalog is: see `base`.
    catalog: (u64, u64),
    /// Where trouble reading rows from the file is reported.
    damage: Damage,
    /// How long the file was when a rewrite created it. That much of it
    /// was on disk before the file came into use.
    snapshot_len: u64,
    /// How much of the file has been read and found good: the end of its
    /// last valid frame, which is also where the next frame goes.
    len: u64,
    /// How much of the file is known to be on the disk itself.
    durable: u64,
    /// The end of the last frame that holds changes. Up to here the file
    /// must be on disk before anything read from it is shown.
    data_end: u64,
    /// True when the last frame is proof that all before it reached the
    /// disk: see `seal`.
    sealed: bool,
    /// True once a temporary file left by a rewrite that died has been
    /// looked for.
    tidied: bool,
    /// Set when a write fails. The file may then end in half a frame and its
    /// real length is unknown, so nothing more may be written to it.
    failed: bool,
    /// False once a sync has failed: after that there is no telling which
    /// of the earlier writes reached the disk.
    earlier_writes_intact: bool,
}

fn text(e: io::Error) -> String {
    e.to_string()
}

const DAMAGED: &str = "it has been left as it is so that nothing more is lost";

impl Storage {
    /// Open the database file, creating it (empty) if it does not exist,
    /// and pass every change it holds to `apply`, oldest first.
    ///
    /// Opening only reads. Other processes may have the same file open and
    /// be adding to it: see the module's notes on sharing.
    pub fn open(
        path: &Path,
        damage: &Damage,
        apply: &mut dyn FnMut(Loaded) -> Result<(), String>,
    ) -> Result<Storage, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(text)?;
        // If the name is a link to the real file, work with the real file's
        // name: a rewrite must replace the file itself, not the link to it.
        let path = fs::canonicalize(path).map_err(text)?;
        let mut storage = Storage {
            path,
            file,
            locked: false,
            has_header: false,
            format: Format::Settled,
            salt: 0,
            catalog: (0, 0),
            damage: Damage::clone(damage),
            snapshot_len: 0,
            len: 0,
            durable: 0,
            data_end: 0,
            sealed: true,
            tidied: false,
            failed: false,
            earlier_writes_intact: true,
        };
        storage.read_new_frames(apply)?;
        Ok(storage)
    }

    /// The file's length, or `None` if the database's name no longer leads
    /// to this file: another process has replaced it with a rewritten one.
    fn look(&self) -> io::Result<Option<u64>> {
        let ours = self.file.metadata()?;
        Ok(is_file_at(&ours, &self.path).then_some(ours.len()))
    }

    /// Pass to `apply` the changes other processes have added to the file
    /// since it was last read. Returns true, having done nothing, if the
    /// file has been replaced: it must then be opened afresh.
    pub fn refresh(
        &mut self,
        apply: &mut dyn FnMut(Loaded) -> Result<(), String>,
    ) -> Result<bool, String> {
        match self.look().map_err(text)? {
            None => Ok(true),
            // The usual case, kept quick: nothing new.
            Some(file_len) if file_len == self.len && (self.tidied || !self.locked) => Ok(false),
            Some(_) => {
                self.read_new_frames(apply)?;
                if self.locked && !self.tidied {
                    // With the lock on the database nobody is rewriting it:
                    // a temporary file can only be left from a rewrite that
                    // died.
                    let _ = fs::remove_file(temp_path(&self.path));
                    self.tidied = true;
                }
                Ok(false)
            }
        }
    }

    /// Has anything in the database changed since this process last read
    /// it? (The mark another process leaves when it closes the file is a
    /// frame too, but one that changes nothing.)
    pub fn is_behind(&mut self) -> io::Result<bool> {
        let Some(file_len) = self.look()? else { return Ok(true) };
        if !self.has_header {
            return Ok(file_len > 0);
        }
        let mut at = self.len;
        let mut payload = Vec::new();
        while at < file_len {
            self.file.seek(SeekFrom::Start(at))?;
            if read_frame(&mut &self.file, self.salt, at, file_len, &mut payload)?.is_none() {
                break;
            }
            if !payload.is_empty() {
                return Ok(true);
            }
            at += FRAME_HEADER_LEN;
        }
        Ok(false)
    }

    /// Where this process has read the database up to, for telling whether
    /// another process has seen as much: which file (a rewrite makes a new
    /// one) and the end of the last change in it.
    pub fn position(&self) -> (u64, u64) {
        (self.salt, self.data_end)
    }

    /// Read the frames from `self.len` to the end of the file, repeating
    /// their changes. Stops at the end or at the first frame that is not
    /// valid.
    fn read_new_frames(
        &mut self,
        apply: &mut dyn FnMut(Loaded) -> Result<(), String>,
    ) -> Result<(), String> {
        for attempt in 0.. {
            let file_len = self.file.metadata().map_err(text)?.len();
            if !self.has_header {
                if file_len == 0 {
                    // A new database. It gets its header with its first change.
                    return Ok(());
                }
                // A database file comes into being complete, so there is
                // always a whole header to read.
                let mut bytes = Vec::new();
                self.file.seek(SeekFrom::Start(0)).map_err(text)?;
                (&self.file).take(HEADER_LEN).read_to_end(&mut bytes).map_err(text)?;
                let header = parse_header(&bytes)?;
                // Where the log starts. In the old form the rows the file
                // was created with are themselves the start of the log.
                let log_start = match header.format {
                    Format::Log => OLD_HEADER_LEN,
                    Format::Settled => header.snapshot_len,
                };
                if header.snapshot_len < log_start || header.snapshot_len > file_len {
                    return Err("database file is damaged (part of it is missing)".to_string());
                }
                self.has_header = true;
                self.format = header.format;
                self.salt = header.salt;
                self.catalog = header.catalog;
                self.snapshot_len = header.snapshot_len;
                self.len = log_start;
                self.durable = header.snapshot_len;
                self.data_end = log_start;
                if header.format == Format::Settled {
                    self.load_tables(apply)?;
                }
            }
            if file_len < self.len {
                return Err(format!("database file has been cut short; {DAMAGED}"));
            }

            self.file.seek(SeekFrom::Start(self.len)).map_err(text)?;
            let mut payload = Vec::new();
            let mut reader = BufReader::with_capacity(1 << 20, &self.file);
            while self.len < file_len {
                let end = self.len;
                let Some(mark) =
                    read_frame(&mut reader, self.salt, end, file_len, &mut payload).map_err(text)?
                else {
                    break;
                };
                decode(&payload, &mut |change| apply(Loaded::Change(change)))
                    .map_err(|e| format!("database file is damaged at byte {end}: {e}"))?;
                self.len = end + FRAME_HEADER_LEN + payload.len() as u64;
                // Whoever wrote the frame knew this much to be on disk.
                self.durable = self.durable.max(mark);
                self.sealed = payload.is_empty() && mark == end;
                if !payload.is_empty() {
                    self.data_end = self.len;
                }
            }
            drop(reader);
            if self.len == file_len {
                return Ok(());
            }

            // The rest is not a valid frame. It is a write that never
            // completed, a write still being made by another process, or
            // damage.
            let end = self.len;
            let mut tail = Vec::new();
            self.file.seek(SeekFrom::Start(end)).map_err(text)?;
            self.file.read_to_end(&mut tail).map_err(text)?;
            if end >= self.snapshot_len && !synced_frame_follows(&tail, self.salt, end) {
                if self.locked {
                    // Nobody else is writing, so its writer died: cut it off.
                    self.file.set_len(end).map_err(text)?;
                }
                return Ok(());
            }
            // Without the lock we may have read a frame while it was being
            // written, and its successors once they were complete. Look
            // again before believing it.
            if self.locked || attempt >= 3 {
                return Err(format!("database file is damaged at byte {end}; {DAMAGED}"));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        unreachable!()
    }

    /// Take the file's write lock, waiting for up to `timeout` if another
    /// process holds it. Returns false if it still does.
    ///
    /// The lock is on the file, not the name, so afterwards `refresh` must
    /// confirm that this is still the database's file. The operating
    /// system drops the lock when the process ends, however it ends.
    pub fn lock(&mut self, timeout: Duration) -> io::Result<bool> {
        if self.locked {
            return Ok(true);
        }
        let started = Instant::now();
        let mut pause = Duration::from_micros(50);
        loop {
            match self.file.try_lock() {
                Ok(()) => {
                    self.locked = true;
                    return Ok(true);
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) => return Err(e),
            }
            let waited = started.elapsed();
            if waited >= timeout {
                return Ok(false);
            }
            std::thread::sleep(pause.min(timeout - waited));
            pause = (pause * 2).min(Duration::from_millis(2));
        }
    }

    pub fn unlock(&mut self) {
        if self.locked {
            let _ = self.file.unlock();
            self.locked = false;
        }
    }

    /// Record in the file that everything in it has reached the disk.
    /// Called when a process finishes with the database.
    ///
    /// A frame can only vouch for the frames before it. So after the last
    /// statement nothing vouches for the final frames, and if one of them
    /// were damaged later it would look like an unfinished write and be
    /// dropped quietly. The seal is an empty frame, written after a
    /// successful sync, whose durable mark covers all that precedes it;
    /// with it in place such damage is reported instead.
    ///
    /// If another process is writing, the seal is left to that process.
    pub fn seal(&mut self) -> io::Result<()> {
        self.sync()?;
        if !self.has_header || !self.lock(Duration::ZERO)? {
            return Ok(());
        }
        let result = self.seal_locked();
        self.unlock();
        result
    }

    fn seal_locked(&mut self) -> io::Result<()> {
        if self.refresh(&mut |_| Ok(())).map_err(io::Error::other)? || self.sealed {
            return Ok(());
        }
        self.force_sync()?;
        let seal = encode_frame(self.salt, self.len, self.len, &[]);
        self.write_at_end(&seal)?;
        self.sealed = true;
        self.force_sync()
    }

    /// True until the database's first change: there is no file yet, only
    /// an empty one holding the name. `rewrite` makes it.
    pub fn is_new(&self) -> bool {
        !self.has_header
    }

    /// True for a file in the form earlier versions of minidb wrote.
    pub fn is_old_form(&self) -> bool {
        self.has_header && self.format == Format::Log
    }

    /// How long the file was when it was last written afresh: the size of
    /// what it holds, give or take.
    pub fn settled_len(&self) -> u64 {
        self.snapshot_len
    }

    /// How much has been added to the file since then. All of this is
    /// read through whenever the database is opened.
    pub fn log_len(&self) -> u64 {
        self.len.saturating_sub(self.snapshot_len)
    }

    /// Pass to `apply` the tables the file was created with: what they
    /// are, and where their rows are to be found.
    fn load_tables(
        &mut self,
        apply: &mut dyn FnMut(Loaded) -> Result<(), String>,
    ) -> Result<(), String> {
        let file = BaseFile::new(self.file.try_clone().map_err(text)?, Damage::clone(&self.damage));
        let catalog = file.block(self.catalog.0, self.catalog.1)?;
        let tables = Catalog::read(&file, &catalog)
            .map_err(|e| format!("database file is damaged at byte {}: {e}", self.catalog.0))?;
        tables.into_iter().try_for_each(|table| apply(Loaded::Table(table)))
    }

    /// After `rewrite`: pass to `apply` the tables of the file it made, as
    /// opening that file would.
    pub fn reload(
        &mut self,
        apply: &mut dyn FnMut(Loaded) -> Result<(), String>,
    ) -> Result<(), String> {
        self.load_tables(apply)
    }

    fn check_usable(&self) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other("an earlier write to the database file failed"));
        }
        Ok(())
    }

    /// Add `frame` at the end of the file. Only with the write lock held.
    fn write_at_end(&mut self, frame: &[u8]) -> io::Result<()> {
        assert!(self.locked, "writing to the database file without its lock");
        let written = self.file.seek(SeekFrom::Start(self.len)).and_then(|_| self.file.write_all(frame));
        if let Err(e) = written {
            self.failed = true;
            return Err(e);
        }
        self.len += frame.len() as u64;
        Ok(())
    }

    /// Add one statement's or one transaction's changes to the file. On
    /// return they are with the operating system, so they survive minidb
    /// being killed; `sync` makes them survive power loss.
    ///
    /// The write lock must be held, and the file read to its end.
    /// If this fails the file must not be used again: see `failed`.
    pub fn commit(&mut self, journal: &Journal) -> io::Result<()> {
        self.check_usable()?;
        if !self.has_header {
            return Err(io::Error::other("the database file has not been made yet"));
        }
        let frame = encode_frame(self.salt, self.len, self.durable, &journal.bytes);
        if crash::at("commit:torn") {
            let _ = self.file.seek(SeekFrom::Start(self.len));
            let _ = self.file.write_all(&frame[..frame.len() / 2]);
            crash::now();
        }
        self.write_at_end(&frame)?;
        self.data_end = self.len;
        self.sealed = false;
        if crash::at("commit:written") {
            crash::now();
        }
        Ok(())
    }

    /// Force onto the disk everything in the file that this process has
    /// written or read. Until then it may not be shown to anyone: after a
    /// power cut it might turn out never to have happened.
    pub fn sync(&mut self) -> io::Result<()> {
        self.check_usable()?;
        if self.durable < self.data_end {
            self.force_sync()?;
        }
        Ok(())
    }

    fn force_sync(&mut self) -> io::Result<()> {
        // Only what has been read and found whole counts as on disk
        // afterwards, not whatever else the file may hold by then.
        let reached = self.len;
        if let Err(e) = self.file.sync_data() {
            // After a failed sync there is no telling what reached the disk.
            self.failed = true;
            self.earlier_writes_intact = false;
            return Err(e);
        }
        self.durable = self.durable.max(reached);
        Ok(())
    }

    /// Replace the file with a new one. `fill` writes the rows to it and
    /// returns its catalog (see `base`). The write lock must be held; it
    /// carries over to the new file.
    ///
    /// The new file is written in full beside the old one, forced to disk,
    /// and only then renamed over it. A crash at any point leaves either the
    /// old file or the new one, both complete. If this returns an error
    /// before that rename, the old file is still in place and still good.
    ///
    /// Other processes that have the old file open find, the next time
    /// they look, that the name leads elsewhere, and read the new file.
    pub fn rewrite(
        &mut self,
        fill: &mut dyn FnMut(&mut NewFile) -> io::Result<Catalog>,
    ) -> io::Result<()> {
        self.check_usable()?;
        assert!(self.locked, "replacing the database file without its lock");
        let temp = temp_path(&self.path);
        let built = (|| {
            let mut new = NewFile::create(&temp, &self.file)?;
            let catalog = fill(&mut new)?.finish();
            let catalog = (new.len, new.block(&[&catalog])?);
            // The header goes in last, once it is known where things are.
            let mut file = new.file.into_inner().map_err(io::IntoInnerError::into_error)?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&encode_header(new.salt, new.len, catalog))?;
            file.sync_all()?;
            if crash::at("rewrite:written") {
                crash::now();
            }
            fs::rename(&temp, &self.path)?;
            if crash::at("rewrite:renamed") {
                crash::now();
            }
            Ok((file, new.salt, new.len, catalog))
        })();
        let (file, salt, len, catalog) = match built {
            Ok(new) => new,
            Err(e) => {
                let _ = fs::remove_file(&temp);
                return Err(e);
            }
        };

        // From here on the new file is the database. Dropping the old handle
        // releases the old file's lock; we already hold the new file's.
        self.file = file;
        self.has_header = true;
        self.format = Format::Settled;
        self.salt = salt;
        self.catalog = catalog;
        self.snapshot_len = len;
        self.len = len;
        self.durable = len;
        self.data_end = len;
        self.sealed = true; // the header vouches for a freshly written file
        // Make the rename itself permanent. Until this succeeds a power cut
        // could bring the old file back, so failing here is not survivable.
        if let Err(e) = sync_directory(&self.path) {
            self.failed = true;
            self.earlier_writes_intact = false;
            return Err(e);
        }
        Ok(())
    }

    /// After a commit has failed: try to force the statements that were
    /// written before it onto disk. True if they are now safely there, so
    /// that their results may still be shown.
    pub fn secure_earlier_writes(&mut self) -> bool {
        if self.earlier_writes_intact && self.durable < self.data_end {
            self.earlier_writes_intact = self.file.sync_data().is_ok();
        }
        self.earlier_writes_intact
    }
}

/// A replacement database file being written by [`Storage::rewrite`].
pub struct NewFile {
    file: BufWriter<File>,
    salt: u64,
    len: u64,
}

impl NewFile {
    /// `replacing` is the file this one will take the place of.
    fn create(temp: &Path, replacing: &File) -> io::Result<NewFile> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        // Private until it is given the same permissions as the file it
        // replaces: a database its owner has made private must stay private.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(temp)?;
        // Lock the new file before it gets its real name: the rewrite is
        // made with the write lock held, and must come out of it still
        // holding the lock on what is then the database.
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(io::Error::other("database is locked")),
            Err(TryLockError::Error(e)) => return Err(e),
        }
        file.set_permissions(replacing.metadata()?.permissions())?;
        file.set_len(0)?;
        file.write_all(&[0u8; HEADER_LEN as usize])?;
        Ok(NewFile { file: BufWriter::with_capacity(1 << 18, file), salt: new_salt(), len: HEADER_LEN })
    }

    /// How long the file is so far: where the next block will go.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Add a block whose payload is `parts` put together. Returns the
    /// payload's length.
    pub fn block(&mut self, parts: &[&[u8]]) -> io::Result<u64> {
        let header = base::block_header(parts)?;
        if crash::at("rewrite:torn") {
            let _ = self.file.write_all(&header);
            let _ = self.file.write_all(&parts[0][..parts[0].len() / 2]);
            let _ = self.file.flush();
            crash::now();
        }
        self.file.write_all(&header)?;
        let mut len = 0;
        for part in parts {
            self.file.write_all(part)?;
            len += part.len() as u64;
        }
        self.len += BLOCK_HEADER_LEN + len;
        Ok(len)
    }
}

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-minidb-tmp");
    PathBuf::from(name)
}

/// A number that differs for every database file ever created.
fn new_salt() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    // `RandomState` is seeded from the operating system's random source.
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    if let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        hasher.write_u128(now.as_nanos());
    }
    hasher.finish()
}

/// Is the file with this metadata the one that `path` names?
#[cfg(unix)]
fn is_file_at(ours: &fs::Metadata, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match ours.nlink() {
        // No name leads to it any more: it has been replaced or deleted.
        0 => false,
        // It has one name. (Checked on every statement, so the look at
        // the directory is saved for the unusual cases.)
        1 => true,
        // It has several names (hard links): see whether ours is one.
        _ => fs::metadata(path).is_ok_and(|named| ours.dev() == named.dev() && ours.ino() == named.ino()),
    }
}

#[cfg(not(unix))]
fn is_file_at(_ours: &fs::Metadata, _path: &Path) -> bool {
    true
}

/// Force a directory's list of files onto disk, making a rename in it permanent.
#[cfg(unix)]
fn sync_directory(file_in_it: &Path) -> io::Result<()> {
    let parent = match file_in_it.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    File::open(parent)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory(_file_in_it: &Path) -> io::Result<()> {
    Ok(())
}

/// Crash on demand, for the tests that check nothing is lost in a crash.
///
/// Running a debug build with `MINIDB_CRASH_AT=commit:torn:3` kills the
/// process, as abruptly as `kill -9`, the third time that point in the code
/// is reached. Release builds contain none of this.
mod crash {
    #[cfg(debug_assertions)]
    pub fn at(point: &str) -> bool {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::OnceLock;
        static PLAN: OnceLock<Option<(String, u64)>> = OnceLock::new();
        static REACHED: AtomicU64 = AtomicU64::new(0);
        let plan = PLAN.get_or_init(|| {
            let setting = std::env::var("MINIDB_CRASH_AT").ok()?;
            let (name, count) = setting.rsplit_once(':')?;
            Some((name.to_string(), count.parse().ok()?))
        });
        match plan {
            Some((name, count)) if name == point => REACHED.fetch_add(1, Ordering::Relaxed) + 1 == *count,
            _ => false,
        }
    }

    #[cfg(not(debug_assertions))]
    pub fn at(_point: &str) -> bool {
        false
    }

    /// Die without any cleanup: no buffers flushed, no destructors run.
    pub fn now() -> ! {
        let pid = std::process::id().to_string();
        let _ = std::process::Command::new("kill").args(["-9", &pid]).status();
        std::process::abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_matches_the_standard() {
        assert_eq!(Crc::new().update(b"123456789").finish(), 0xCBF4_3926);
        assert_eq!(Crc::new().update(b"1234").update(b"56789").finish(), 0xCBF4_3926);
        // Eight bytes at a time must agree with one at a time, wherever
        // the data is split.
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 + i / 3) as u8).collect();
        let one_at_a_time = data.iter().fold(Crc::new(), |crc, b| crc.update(&[*b])).finish();
        for split in [0, 1, 7, 8, 9, 500, 999, 1000] {
            let (a, b) = data.split_at(split);
            assert_eq!(Crc::new().update(a).update(b).finish(), one_at_a_time, "split at {split}");
        }
    }

    fn sample_changes() -> Vec<Change> {
        vec![
            Change::CreateTable { id: 7, sql: "CREATE TABLE t(a, b)".into() },
            Change::Put {
                table: 7,
                rowid: -3,
                row: vec![
                    Value::Null,
                    Value::Integer(i64::MIN),
                    Value::Integer(i64::MAX),
                    Value::Real(-0.0),
                    Value::Real(f64::INFINITY),
                    Value::Text("héllo".into()),
                    Value::Text(String::new()),
                    Value::Blob(vec![0, 255, 1]),
                ],
            },
            Change::Put { table: u64::MAX, rowid: i64::MAX, row: vec![] },
            Change::Insert { table: 7, rowid: 4, row: vec![Value::Integer(1), Value::Text("x".into())] },
            Change::Delete { table: 7, rowid: i64::MIN },
            Change::Sequence { table: 7, value: 12345 },
            Change::CreateIndex { table: 7, id: 9, sql: "CREATE INDEX i ON t(a)".into() },
            Change::DropIndex { table: 7, id: 9 },
            Change::ClearTable { table: 7 },
            Change::DropTable { id: 7 },
        ]
    }

    fn encode(changes: &[Change]) -> Journal {
        let mut journal = Journal::new(true);
        for change in changes {
            match change {
                Change::CreateTable { id, sql } => journal.create_table(*id, sql),
                Change::DropTable { id } => journal.drop_table(*id),
                Change::Put { table, rowid, row } => journal.put(*table, *rowid, row),
                Change::Insert { table, rowid, row } => journal.insert(*table, *rowid, row),
                Change::Delete { table, rowid } => journal.delete(*table, *rowid),
                Change::ClearTable { table } => journal.clear_table(*table),
                Change::Sequence { table, value } => journal.sequence(*table, *value),
                Change::CreateIndex { table, id, sql } => journal.create_index(*table, *id, sql),
                Change::DropIndex { table, id } => journal.drop_index(*table, *id),
            }
        }
        journal
    }

    #[test]
    fn changes_survive_encoding() {
        let journal = encode(&sample_changes());
        let mut decoded = Vec::new();
        let count = decode(&journal.bytes, &mut |c| {
            decoded.push(c);
            Ok(())
        });
        assert_eq!(count, Ok(10));
        // -0.0 == 0.0, so compare the bits of the reals too.
        assert_eq!(format!("{decoded:?}"), format!("{:?}", sample_changes()));
    }

    #[test]
    fn a_journal_that_is_not_recording_stays_empty() {
        let mut journal = Journal::new(false);
        journal.put(1, 1, &[Value::Integer(1)]);
        journal.clear_table(1);
        assert!(journal.is_empty() && journal.size() == 0);
    }

    #[test]
    fn damaged_payloads_are_rejected_not_trusted() {
        let bytes = encode(&sample_changes()).bytes;
        let mut ignore = |_| Ok(());
        // Cut short anywhere: either an error, or fewer whole changes. Never a panic.
        for cut in 0..bytes.len() {
            let _ = decode(&bytes[..cut], &mut ignore);
        }
        // Every single-byte change: likewise.
        for i in 0..bytes.len() {
            for flip in [0x01, 0x80, 0xff] {
                let mut copy = bytes.clone();
                copy[i] ^= flip;
                let _ = decode(&copy, &mut ignore);
            }
        }
        // A row claiming to have a huge number of values must not be believed.
        let mut huge = vec![OP_PUT, 1, 2];
        put_varint(&mut huge, u64::MAX);
        assert!(decode(&huge, &mut ignore).is_err());
        assert!(decode(&[OP_PUT, 1, 2, 1, 99], &mut ignore).is_err());
        assert!(decode(&[42, 0], &mut ignore).is_err());
    }

    #[test]
    fn frames_are_tied_to_their_file_and_place() {
        let frame = encode_frame(11, 40, 40, b"payload");
        let check = |salt, offset| {
            let mut payload = Vec::new();
            read_frame(&mut &frame[..], salt, offset, offset + frame.len() as u64, &mut payload)
                .unwrap()
                .is_some()
        };
        assert!(check(11, 40));
        assert!(!check(12, 40), "another file's frame");
        assert!(!check(11, 41), "a frame in the wrong place");
        // Cut short, or with any byte changed, it is not a frame.
        for cut in 0..frame.len() {
            let mut payload = Vec::new();
            let ok = read_frame(&mut &frame[..cut], 11, 40, 40 + cut as u64, &mut payload);
            assert!(ok.unwrap_or(None).is_none());
        }
        for i in 0..frame.len() {
            let mut copy = frame.clone();
            copy[i] ^= 0x10;
            let mut payload = Vec::new();
            let ok = read_frame(&mut &copy[..], 11, 40, 40 + copy.len() as u64, &mut payload);
            assert!(ok.unwrap_or(None).is_none(), "byte {i} changed");
        }
    }

    #[test]
    fn header_round_trip() {
        let header = encode_header(99, 1234, (1000, 226));
        let parsed = parse_header(&header).unwrap();
        assert_eq!(parsed, Header { format: Format::Settled, salt: 99, snapshot_len: 1234, catalog: (1000, 226) });
        assert!(parse_header(b"SQLite format 3\0 and more bytes to fill the fifty-six needed..").is_err());
        assert!(parse_header(&header[..20]).is_err());
        for byte in 0..52 {
            let mut bad = header;
            bad[byte] ^= 1;
            assert!(parse_header(&bad).is_err(), "byte {byte} changed");
        }
        // The catalog must end where the log starts.
        assert!(parse_header(&encode_header(99, 1234, (1000, 225))).unwrap_err().contains("damaged"));
    }

    #[test]
    fn headers_of_the_old_form_are_still_read() {
        // As minidb wrote them before rows were laid out for finding.
        let mut header = [0u8; 40];
        header[..16].copy_from_slice(b"minidb format 1\n");
        header[16..24].copy_from_slice(&99u64.to_le_bytes());
        header[24..32].copy_from_slice(&1234u64.to_le_bytes());
        let checksum = Crc::new().update(&header[..32]).finish();
        header[32..36].copy_from_slice(&checksum.to_le_bytes());
        let parsed = parse_header(&header).unwrap();
        assert_eq!((parsed.format, parsed.salt, parsed.snapshot_len), (Format::Log, 99, 1234));
        header[20] ^= 1;
        assert!(parse_header(&header).unwrap_err().contains("damaged"));
    }

    #[test]
    fn unfinished_writes_are_told_apart_from_damage() {
        // Three frames after a file that was synced up to byte 100.
        let (salt, base) = (5, 100);
        let first = encode_frame(salt, base, base, b"one");
        let second_at = base + first.len() as u64;
        let second = encode_frame(salt, second_at, base, b"two");
        let third_at = second_at + second.len() as u64;

        // All three written before any sync: if the first is bad, the others
        // may simply not have reached the disk in order. An unfinished write.
        let third_unsynced = encode_frame(salt, third_at, base, b"three");
        let mut tail = [first.clone(), second.clone(), third_unsynced].concat();
        tail[5] ^= 0xff;
        assert!(!synced_frame_follows(&tail, salt, base));

        // The third written after a sync that covered the first two: a bad
        // first frame can then only be damage.
        let third_synced = encode_frame(salt, third_at, third_at, b"three");
        let mut tail = [first, second, third_synced].concat();
        tail[5] ^= 0xff;
        assert!(synced_frame_follows(&tail, salt, base));

        // Garbage and zeros hold no frames at all.
        assert!(!synced_frame_follows(&[0u8; 500], salt, base));
        assert!(!synced_frame_follows(&[], salt, base));
    }
}
