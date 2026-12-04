//! Settings for the tests. They are read by debug builds only; a release
//! build takes no notice of them.
//!
//! * `MINIDB_LOG_LIMIT=n` has the file written afresh whenever its log
//!   would pass `n` bytes, so that small tests see many rewrites.
//! * `MINIDB_BLOCK_SIZE=n` closes a block of rows once it holds `n` bytes,
//!   so that small tables are spread over many blocks.
//! * `MINIDB_CHECK=n` checks, after every `n`th statement, that each
//!   table's rows and indexes agree with one another.
//!
//! (`MINIDB_CRASH_AT`, which makes minidb die at a chosen point, is
//! described in `storage`.)

#[cfg(debug_assertions)]
pub fn setting(name: &str) -> Option<u64> {
    use std::sync::OnceLock;
    const NAMES: [&str; 3] = ["MINIDB_LOG_LIMIT", "MINIDB_BLOCK_SIZE", "MINIDB_CHECK"];
    static SETTINGS: OnceLock<[Option<u64>; 3]> = OnceLock::new();
    let settings = SETTINGS.get_or_init(|| NAMES.map(|name| std::env::var(name).ok()?.parse().ok()));
    settings[NAMES.iter().position(|n| *n == name)?]
}

#[cfg(not(debug_assertions))]
pub fn setting(_name: &str) -> Option<u64> {
    None
}

/// True once in every `every` calls.
pub fn turn(every: u64) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CALLS: AtomicU64 = AtomicU64::new(0);
    CALLS.fetch_add(1, Ordering::Relaxed).is_multiple_of(every.max(1))
}
