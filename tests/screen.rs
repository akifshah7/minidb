//! The full-screen interface (`minidb -ui`), run for real: on a
//! pseudo-terminal, which to minidb is a terminal like any other, with
//! this test at the other end pressing the keys and reading what is drawn.
//!
//! What each key does and how the screen is laid out is tested inside the
//! program (`src/ui.rs`); this checks that it all works on a terminal.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::ffi::{CStr, c_char, c_int, c_ulong};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::process::{Child, Command};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn posix_openpt(flags: c_int) -> c_int;
    fn grantpt(fd: c_int) -> c_int;
    fn unlockpt(fd: c_int) -> c_int;
    fn ptsname(fd: c_int) -> *const c_char;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

/// `TIOCSWINSZ`: tell the terminal how big it is.
#[cfg(target_os = "macos")]
const SET_SIZE: c_ulong = 0x8008_7467;
#[cfg(target_os = "linux")]
const SET_SIZE: c_ulong = 0x5414;

/// minidb running on a pseudo-terminal of 100 columns by 30 rows.
struct Screen {
    child: Child,
    keyboard: File,
    drawn: Receiver<Vec<u8>>,
    /// Everything drawn so far, as the bytes sent to the terminal.
    seen: String,
}

impl Screen {
    fn open(db: &std::path::Path) -> Screen {
        const READ_WRITE: c_int = 2;
        // SAFETY: plain C calls; the name `ptsname` returns is copied
        // before anything else can change it, and the descriptor is owned
        // by the `File` from then on.
        let (master, terminal) = unsafe {
            let fd = posix_openpt(READ_WRITE);
            assert!(fd >= 0 && grantpt(fd) == 0 && unlockpt(fd) == 0, "no pseudo-terminal");
            let name = CStr::from_ptr(ptsname(fd)).to_str().unwrap().to_string();
            (File::from_raw_fd(fd), name)
        };
        let end = || OpenOptions::new().read(true).write(true).open(&terminal).unwrap();
        // rows, columns, and two sizes in pixels that nobody uses
        let size: [u16; 4] = [30, 100, 0, 0];
        // SAFETY: TIOCSWINSZ reads a `struct winsize`, which is four u16s.
        let sized = unsafe { ioctl(end().as_raw_fd(), SET_SIZE, &size as *const [u16; 4]) };
        assert_eq!(sized, 0, "cannot set the terminal's size");
        let child = Command::new(env!("CARGO_BIN_EXE_minidb"))
            .arg("-ui")
            .arg(db)
            .env_remove("MINIDB_CRASH_AT")
            .stdin(end())
            .stdout(end())
            .stderr(end())
            .spawn()
            .expect("minidb starts");
        let mut reader = master.try_clone().unwrap();
        let (sender, drawn) = channel();
        std::thread::spawn(move || {
            let mut bytes = [0u8; 65536];
            while let Ok(count) = reader.read(&mut bytes) {
                if count == 0 || sender.send(bytes[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        Screen { child, keyboard: master, drawn, seen: String::new() }
    }

    fn press(&mut self, keys: &str) {
        self.keyboard.write_all(keys.as_bytes()).unwrap();
    }

    /// Wait until `text` has been drawn (since the last call).
    fn expect(&mut self, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut recent = Vec::new();
        loop {
            let so_far = String::from_utf8_lossy(&recent);
            if so_far.contains(text) {
                self.seen.push_str(&so_far);
                return;
            }
            let wait = deadline.saturating_duration_since(Instant::now());
            match self.drawn.recv_timeout(wait) {
                Ok(bytes) => recent.extend_from_slice(&bytes),
                Err(_) => panic!("{text:?} never appeared; drawn instead:\n{so_far:?}"),
            }
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_full_screen_interface_works_on_a_terminal() {
    let dir = std::env::temp_dir().join(format!("minidb-screen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("db");

    let mut screen = Screen::open(&db);
    // It takes over the whole terminal and draws itself.
    screen.expect("\x1b[?1049h");
    screen.expect("Tables (0)");
    screen.press("create table fruit(name text, price int);\r");
    screen.expect("Tables (1)");
    screen.press("insert into fruit values ('quince', 40 + 2);\r");
    screen.expect("1 statement");
    // An arrow key (several bytes) recalls the last query; Ctrl-U clears it.
    screen.press("\x1b[A");
    screen.expect("insert into fruit");
    screen.press("\x15select name, price * 10 from fruit;\r");
    screen.expect("420");
    // Shift-Tab to the tables, Enter to see the rows of the one there.
    screen.press("\x1b[Z\r");
    screen.expect("select * from \"fruit\" limit 1000;");
    // A transaction left open is asked about before quitting.
    screen.press("begin;\r");
    screen.expect("TRANSACTION OPEN");
    screen.press("\x11");
    screen.expect("Quit?");
    screen.press("n");
    screen.press("delete from fruit;\r");
    screen.expect("1 change not saved");
    screen.press("\x11");
    screen.expect("Quit?");
    screen.press("y");
    // It gives the terminal back and ends normally.
    screen.expect("\x1b[?1049l");
    assert!(screen.child.wait().unwrap().success());

    // What was committed is in the file; the abandoned transaction is not.
    let saved = Command::new(env!("CARGO_BIN_EXE_minidb"))
        .arg(&db)
        .arg("select * from fruit;")
        .env_remove("MINIDB_CRASH_AT")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&saved.stdout), "quince|42\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn full_screen_needs_a_terminal() {
    let output = Command::new(env!("CARGO_BIN_EXE_minidb"))
        .args(["-ui", ":memory:"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "minidb: the full-screen interface needs a terminal to draw on\n"
    );
}
