//! Who has the database open, and what transaction each of them has going.
//!
//! A minidb process cannot see inside another one, so each says what it is
//! doing where the others can read it. While it has the database `NAME`
//! open, a process keeps one small file, named after its process id, in
//! the directory `NAME-minidb-sessions`, and rewrites it when it begins or
//! ends a transaction. Listing the directory shows everybody.
//!
//! A process holds a lock on its own file for as long as it lives. The
//! operating system lets go of the lock when the process dies, however it
//! dies, so a file whose lock can be taken belongs to nobody: it is
//! removed by whoever notices. The directory goes when the last process
//! leaves.
//!
//! None of this affects the data. If the directory cannot be made (the
//! place is read-only, say) the process simply goes unlisted.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How far a transaction has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Stage {
    /// No transaction.
    #[default]
    None,
    /// Begun, but it has not looked at the database yet.
    Begun,
    /// It has read: from now on it sees the database as it was then.
    Reading,
    /// It holds the write lock, and keeps it until it ends.
    Writing,
}

/// What one process is doing with the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Status {
    pub stage: Stage,
    /// When the transaction began (milliseconds since 1970).
    pub since: u64,
    /// Since when it has been waiting for another process to finish
    /// writing; 0 if it is not waiting.
    pub waiting: u64,
    /// How much of the database it has seen: see `Storage::position`.
    pub seen: (u64, u64),
}

/// One process that has the database open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub pid: u32,
    /// When it opened the database (milliseconds since 1970).
    pub opened: u64,
    pub status: Status,
    /// True for the process that is asking.
    pub ours: bool,
    /// For a transaction that is reading: whether the database has changed
    /// since it first looked, so that it sees old data and would be refused
    /// if it tried to write. `None` if that cannot be told from here.
    pub behind: Option<bool>,
}

/// This process's entry among those that have the database open.
pub struct Registry {
    directory: PathBuf,
    path: PathBuf,
    /// Our own file, locked for as long as we live.
    file: File,
    opened: u64,
    status: Status,
}

/// Every entry is written as one line of exactly this many bytes, so that
/// writing it is a single small write and reading it never sees half.
const RECORD_LEN: usize = 200;

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn directory_for(database: &Path) -> PathBuf {
    // Whatever name the file was opened by (a link, a relative path),
    // everyone using it must arrive at the same directory.
    let database = fs::canonicalize(database).unwrap_or_else(|_| database.to_path_buf());
    let mut name = database.into_os_string();
    name.push("-minidb-sessions");
    PathBuf::from(name)
}

impl Registry {
    /// Add this process to those that have `database` open. `None` if it
    /// cannot be done, which is not an error.
    pub fn join(database: &Path) -> Option<Registry> {
        let directory = directory_for(database);
        let path = directory.join(std::process::id().to_string());
        for _ in 0..20 {
            match fs::create_dir(&directory) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return None,
            }
            let mut options = OpenOptions::new();
            // The directory may vanish between making it and this, if the
            // last other process is just leaving: then go round again.
            let Ok(file) = options.read(true).write(true).create(true).truncate(false).open(&path) else {
                continue;
            };
            match file.try_lock() {
                Ok(()) => {}
                // Someone is checking whether the file is abandoned (it was
                // until a moment ago, or it is left over from a process
                // that had our number). They will find it is and remove it.
                Err(TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(TryLockError::Error(_)) => return None,
            }
            // ... or they removed it just before we locked it.
            if !still_listed(&file) {
                continue;
            }
            let mut registry =
                Registry { directory, path, file, opened: now(), status: Status::default() };
            registry.write();
            return Some(registry);
        }
        None
    }

    /// Say what this process is now doing.
    pub fn set(&mut self, status: Status) {
        if status != self.status {
            self.status = status;
            self.write();
        }
    }

    fn write(&mut self) {
        let Status { stage, since, waiting, seen } = self.status;
        let stage = match stage {
            Stage::None => "none",
            Stage::Begun => "begun",
            Stage::Reading => "reading",
            Stage::Writing => "writing",
        };
        let mut record = format!(
            "minidb-session pid={} opened={} stage={stage} since={since} waiting={waiting} file={} seen={}",
            std::process::id(),
            self.opened,
            seen.0,
            seen.1,
        );
        debug_assert!(record.len() < RECORD_LEN);
        record.truncate(RECORD_LEN - 1);
        while record.len() < RECORD_LEN - 1 {
            record.push(' ');
        }
        record.push('\n');
        // If it cannot be written, others see what was there before:
        // out of date, but that is all.
        let _ = self.file.seek(SeekFrom::Start(0)).and_then(|_| self.file.write_all(record.as_bytes()));
    }

    /// Everybody who has the database open, this process included, in the
    /// order they opened it. Entries left by processes that have died are
    /// cleared away. `behind` is not filled in.
    pub fn list(&self) -> Vec<Session> {
        let own = Session {
            pid: std::process::id(),
            opened: self.opened,
            status: self.status,
            ours: true,
            behind: None,
        };
        let mut sessions = vec![own];
        let Ok(entries) = fs::read_dir(&self.directory) else { return sessions };
        for entry in entries.flatten() {
            let path = entry.path();
            if path == self.path {
                continue;
            }
            let Ok(mut file) = File::open(&path) else { continue };
            match file.try_lock() {
                // Nobody holds it: whoever made it is gone.
                Ok(()) => {
                    let _ = fs::remove_file(&path);
                }
                Err(TryLockError::WouldBlock) => {
                    let mut record = String::new();
                    if (&mut file).take(RECORD_LEN as u64).read_to_string(&mut record).is_ok()
                        && let Some(session) = parse(&record)
                    {
                        sessions.push(session);
                    }
                }
                Err(TryLockError::Error(_)) => {}
            }
        }
        sessions.sort_by_key(|s| (s.opened, s.pid));
        sessions
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        // Fails, as it should, if others are still there...
        if fs::remove_dir(&self.directory).is_err() {
            // ... or if what is there was left by processes that died.
            self.list();
            let _ = fs::remove_dir(&self.directory);
        }
    }
}

/// Is the open file still in its directory? (False once it is removed.)
#[cfg(unix)]
fn still_listed(file: &File) -> bool {
    use std::os::unix::fs::MetadataExt;
    file.metadata().is_ok_and(|m| m.nlink() > 0)
}

#[cfg(not(unix))]
fn still_listed(_file: &File) -> bool {
    true
}

fn parse(record: &str) -> Option<Session> {
    let mut words = record.split_ascii_whitespace();
    if words.next() != Some("minidb-session") {
        return None;
    }
    let mut session =
        Session { pid: 0, opened: 0, status: Status::default(), ours: false, behind: None };
    let mut found = 0;
    for word in words {
        let (name, value) = word.split_once('=')?;
        let number = || value.parse::<u64>().ok();
        match name {
            "pid" => session.pid = number()? as u32,
            "opened" => session.opened = number()?,
            "stage" => {
                session.status.stage = match value {
                    "none" => Stage::None,
                    "begun" => Stage::Begun,
                    "reading" => Stage::Reading,
                    "writing" => Stage::Writing,
                    _ => return None,
                }
            }
            "since" => session.status.since = number()?,
            "waiting" => session.status.waiting = number()?,
            "file" => session.status.seen.0 = number()?,
            "seen" => session.status.seen.1 = number()?,
            // Something a later version added.
            _ => continue,
        }
        found += 1;
    }
    (found == 7).then_some(session)
}

/// "5s", "3m 20s", "2h 5m": how long ago `since` was.
pub fn age(since: u64, now: u64) -> String {
    let seconds = now.saturating_sub(since) / 1000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {}s", seconds / 60, seconds % 60),
        _ => format!("{}h {}m", seconds / 3600, seconds % 3600 / 60),
    }
}

impl Session {
    /// What the session is doing, in words.
    pub fn describe(&self, now: u64) -> String {
        let status = &self.status;
        let mut text = match status.stage {
            Stage::None => "no transaction".to_string(),
            Stage::Begun => format!("transaction open {}, nothing read yet", age(status.since, now)),
            Stage::Reading => format!("transaction open {}, reading", age(status.since, now)),
            Stage::Writing => format!("transaction open {}, writing", age(status.since, now)),
        };
        if status.stage == Stage::Reading && self.behind == Some(true) {
            text.push_str(" (sees older data; it cannot write until it starts again)");
        }
        if status.stage == Stage::Writing {
            text.push_str(" (others cannot write until it ends)");
        }
        if status.waiting != 0 {
            text.push_str(&format!("; waiting {} for its turn to write", age(status.waiting, now)));
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_listed_and_cleared_away() {
        let database = std::env::temp_dir().join(format!("minidb-sessions-test-{}", std::process::id()));
        let directory = directory_for(&database);
        let _ = fs::remove_dir_all(&directory);

        let mut registry = Registry::join(&database).expect("joins");
        let status = Status { stage: Stage::Reading, since: 5, waiting: 7, seen: (11, 13) };
        registry.set(status);
        // What others would read of us.
        let record = fs::read_to_string(&registry.path).unwrap();
        assert_eq!(record.len(), RECORD_LEN);
        let read = parse(&record).unwrap();
        assert_eq!((read.pid, read.status), (std::process::id(), status));

        // An entry nobody holds a lock on is from a process that died.
        fs::write(directory.join("999999999"), &record).unwrap();
        let sessions = registry.list();
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].ours);
        assert!(!directory.join("999999999").exists());

        drop(registry);
        assert!(!directory.exists());
    }

    #[test]
    fn descriptions() {
        let session = |stage, waiting, behind| Session {
            pid: 1,
            opened: 0,
            status: Status { stage, since: 1000, waiting, seen: (0, 0) },
            ours: false,
            behind,
        };
        assert_eq!(session(Stage::None, 0, None).describe(9000), "no transaction");
        assert_eq!(
            session(Stage::Begun, 0, None).describe(9000),
            "transaction open 8s, nothing read yet"
        );
        assert_eq!(
            session(Stage::Reading, 0, Some(true)).describe(200_000),
            "transaction open 3m 19s, reading (sees older data; it cannot write until it starts again)"
        );
        assert_eq!(
            session(Stage::None, 4000, None).describe(9000),
            "no transaction; waiting 5s for its turn to write"
        );
        assert_eq!(age(0, 7_500_000), "2h 5m");
    }
}
