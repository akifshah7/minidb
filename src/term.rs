//! The terminal, as the full-screen interface uses it: keys read one at a
//! time as they are pressed, and a grid of characters drawn all at once.
//!
//! Nothing here knows about databases. [`Screen`] is a plain grid that can
//! be filled in and looked at without any terminal, which is how the
//! interface is tested; [`Terminal`] is the real thing.

use std::io::{self, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

// ----- keys -------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Tab,
    BackTab,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    /// Ctrl or Alt with the left and right arrows.
    WordLeft,
    WordRight,
    Home,
    End,
    PageUp,
    PageDown,
    Esc,
    /// Ctrl with a letter, given in lower case.
    Ctrl(char),
    Alt(char),
    F(u8),
    /// Text pasted in one go, line ends as `\n`.
    Paste(String),
    /// Something the keyboard sent that means nothing here.
    Unknown,
}

/// Pasted text arrives between `ESC [ 200 ~` and this.
const PASTE_END: &[u8] = b"\x1b[201~";

/// Turns the bytes a terminal sends into keys.
#[derive(Default)]
pub struct Decoder {
    pending: Vec<u8>,
    pasting: bool,
}

impl Decoder {
    pub fn feed(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    /// The next key, if a whole one has arrived. `idle` says that nothing
    /// more is on its way just now, which is how the Esc key (one byte) is
    /// told from the start of an arrow key (that byte and more).
    pub fn next(&mut self, idle: bool) -> Option<Key> {
        if self.pasting {
            let end = find(&self.pending, PASTE_END)?;
            let text = String::from_utf8_lossy(&self.pending[..end]).replace("\r\n", "\n").replace('\r', "\n");
            self.pending.drain(..end + PASTE_END.len());
            self.pasting = false;
            return Some(Key::Paste(text));
        }
        let (key, used) = decode(&self.pending, idle)?;
        self.pending.drain(..used);
        if key == Key::Paste(String::new()) {
            self.pasting = true;
            return self.next(idle);
        }
        Some(key)
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// The key at the start of `bytes` and how many bytes it takes up. `None`
/// if more bytes are needed to tell.
fn decode(bytes: &[u8], idle: bool) -> Option<(Key, usize)> {
    let first = *bytes.first()?;
    Some(match first {
        0x1b => return decode_escape(bytes, idle),
        b'\r' => (Key::Enter, 1),
        b'\t' => (Key::Tab, 1),
        0x7f | 0x08 => (Key::Backspace, 1),
        1..=26 => (Key::Ctrl((b'a' + first - 1) as char), 1),
        0 | 28..=31 => (Key::Unknown, 1),
        _ => {
            let len = match first {
                0x00..=0x7f => 1,
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => return Some((Key::Unknown, 1)),
            };
            if bytes.len() < len {
                return if idle { Some((Key::Unknown, bytes.len())) } else { None };
            }
            match std::str::from_utf8(&bytes[..len]).ok().and_then(|s| s.chars().next()) {
                Some(c) => (Key::Char(c), len),
                None => (Key::Unknown, 1),
            }
        }
    })
}

fn decode_escape(bytes: &[u8], idle: bool) -> Option<(Key, usize)> {
    let Some(&second) = bytes.get(1) else {
        return idle.then_some((Key::Esc, 1));
    };
    match second {
        b'[' => {
            // ESC [ numbers-and-semicolons letter
            let Some(end) = bytes[2..].iter().position(|b| (0x40..=0x7e).contains(b)) else {
                // Not finished. Give up on it only if it is absurdly long.
                return (idle || bytes.len() > 40).then_some((Key::Unknown, bytes.len()));
            };
            let end = end + 2;
            let numbers: Vec<u32> = std::str::from_utf8(&bytes[2..end])
                .unwrap_or("")
                .split(';')
                .map(|n| n.parse().unwrap_or(0))
                .collect();
            let number = numbers.first().copied().unwrap_or(0);
            // A second number says which of Shift, Alt and Ctrl are held.
            let held = numbers.get(1).copied().unwrap_or(1).saturating_sub(1);
            let with_ctrl_or_alt = held & 0b110 != 0;
            let key = match bytes[end] {
                b'A' => Key::Up,
                b'B' => Key::Down,
                b'C' if with_ctrl_or_alt => Key::WordRight,
                b'D' if with_ctrl_or_alt => Key::WordLeft,
                b'C' => Key::Right,
                b'D' => Key::Left,
                b'H' => Key::Home,
                b'F' => Key::End,
                b'Z' => Key::BackTab,
                b'~' => match number {
                    1 | 7 => Key::Home,
                    3 => Key::Delete,
                    4 | 8 => Key::End,
                    5 => Key::PageUp,
                    6 => Key::PageDown,
                    11..=15 => Key::F((number - 10) as u8),
                    17..=21 => Key::F((number - 11) as u8),
                    23 | 24 => Key::F((number - 12) as u8),
                    // Not a key: what follows was pasted.
                    200 => Key::Paste(String::new()),
                    _ => Key::Unknown,
                },
                _ => Key::Unknown,
            };
            Some((key, end + 1))
        }
        b'O' => {
            let Some(&third) = bytes.get(2) else {
                return idle.then_some((Key::Alt('O'), 2));
            };
            let key = match third {
                b'A' => Key::Up,
                b'B' => Key::Down,
                b'C' => Key::Right,
                b'D' => Key::Left,
                b'H' => Key::Home,
                b'F' => Key::End,
                b'P'..=b'S' => Key::F(third - b'P' + 1),
                _ => Key::Unknown,
            };
            Some((key, 3))
        }
        0x1b => Some((Key::Esc, 1)),
        // Alt with a key arrives as ESC and then the key.
        _ => match decode(&bytes[1..], idle)? {
            (Key::Char('b'), used) => Some((Key::WordLeft, used + 1)),
            (Key::Char('f'), used) => Some((Key::WordRight, used + 1)),
            (Key::Char(c), used) => Some((Key::Alt(c), used + 1)),
            (Key::Enter, used) => Some((Key::Alt('\n'), used + 1)),
            (Key::Backspace, used) => Some((Key::Ctrl('w'), used + 1)),
            (_, used) => Some((Key::Unknown, used + 1)),
        },
    }
}

// ----- the grid ---------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    #[default]
    Plain,
    Red,
    Yellow,
    Cyan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub color: Color,
    pub bold: bool,
    pub dim: bool,
    pub reverse: bool,
    pub underline: bool,
}

impl Style {
    pub const PLAIN: Style =
        Style { color: Color::Plain, bold: false, dim: false, reverse: false, underline: false };
    pub const BOLD: Style = Style { bold: true, ..Style::PLAIN };
    pub const DIM: Style = Style { dim: true, ..Style::PLAIN };
    pub const REVERSE: Style = Style { reverse: true, ..Style::PLAIN };

    pub const fn color(color: Color) -> Style {
        Style { color, ..Style::PLAIN }
    }

    pub const fn bold(self) -> Style {
        Style { bold: true, ..self }
    }

    pub const fn reverse(self) -> Style {
        Style { reverse: true, ..self }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Cell {
    /// `'\0'` for the right half of a character two columns wide.
    ch: char,
    style: Style,
}

const BLANK: Cell = Cell { ch: ' ', style: Style::PLAIN };

/// How many columns a character takes up on the screen: two for Chinese,
/// Japanese and Korean characters and for most emoji, none for marks that
/// attach to the character before.
pub fn char_width(c: char) -> usize {
    let c = c as u32;
    let within = |ranges: &[(u32, u32)]| ranges.iter().any(|&(low, high)| (low..=high).contains(&c));
    if c < 0x300 {
        1
    } else if within(&[
        (0x300, 0x36f),
        (0x483, 0x489),
        (0x591, 0x5bd),
        (0x610, 0x61a),
        (0x64b, 0x65f),
        (0x1ab0, 0x1aff),
        (0x1dc0, 0x1dff),
        (0x200b, 0x200f),
        (0x2028, 0x202e),
        (0x2060, 0x2064),
        (0x20d0, 0x20ff),
        (0xfe00, 0xfe0f),
        (0xfe20, 0xfe2f),
        (0xfeff, 0xfeff),
        (0xe0100, 0xe01ef),
    ]) {
        0
    } else if within(&[
        (0x1100, 0x115f),
        (0x2e80, 0x303e),
        (0x3041, 0x33ff),
        (0x3400, 0x4dbf),
        (0x4e00, 0x9fff),
        (0xa000, 0xa4cf),
        (0xac00, 0xd7a3),
        (0xf900, 0xfaff),
        (0xfe30, 0xfe4f),
        (0xff00, 0xff60),
        (0xffe0, 0xffe6),
        (0x1f300, 0x1f64f),
        (0x1f680, 0x1f6ff),
        (0x1f900, 0x1f9ff),
        (0x20000, 0x3fffd),
    ]) {
        2
    } else {
        1
    }
}

/// A character as it is shown. Characters that would move the cursor or
/// otherwise instruct the terminal never reach it, whatever a database
/// holds: a line end is shown as `↵`, a tab as `→`, the rest as `·`.
pub fn shown(c: char) -> char {
    match c {
        '\n' => '↵',
        '\t' => '→',
        c if c.is_control() => '·',
        c => c,
    }
}

/// How many columns `text` takes up.
pub fn text_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// A screenful of characters. (0, 0) is the top left corner.
#[derive(Clone, PartialEq)]
pub struct Screen {
    pub width: usize,
    pub height: usize,
    cells: Vec<Cell>,
    /// Where the blinking cursor goes; `None` hides it.
    pub cursor: Option<(usize, usize)>,
}

impl Screen {
    pub fn new(width: usize, height: usize) -> Screen {
        Screen { width, height, cells: vec![BLANK; width * height], cursor: None }
    }

    /// Write `text` starting at column `x` of row `y`, in at most `room`
    /// columns; if it does not fit, it is cut short and ends in `…`.
    /// Returns how many columns were used. Anything outside the screen is
    /// left out.
    pub fn put(&mut self, x: usize, y: usize, room: usize, text: &str, style: Style) -> usize {
        if y >= self.height || x >= self.width {
            return 0;
        }
        let room = room.min(self.width - x);
        let fits = text_width(text) <= room;
        let mut used = 0;
        for c in text.chars().map(shown) {
            let width = char_width(c);
            if width == 0 {
                continue;
            }
            // Keep the last column for the `…` unless everything fits.
            if used + width > room - usize::from(!fits).min(room) {
                break;
            }
            let at = y * self.width + x + used;
            self.cells[at] = Cell { ch: c, style };
            if width == 2 {
                self.cells[at + 1] = Cell { ch: '\0', style };
            }
            used += width;
        }
        if !fits && used < room {
            self.cells[y * self.width + x + used] = Cell { ch: '…', style };
            used += 1;
        }
        used
    }

    /// Fill `count` columns from (x, y) with one character.
    pub fn fill(&mut self, x: usize, y: usize, count: usize, ch: char, style: Style) {
        if y >= self.height {
            return;
        }
        for column in x..(x + count).min(self.width) {
            self.cells[y * self.width + column] = Cell { ch, style };
        }
    }

    /// Change the style of `count` columns from (x, y), keeping the text.
    pub fn restyle(&mut self, x: usize, y: usize, count: usize, change: impl Fn(Style) -> Style) {
        if y >= self.height {
            return;
        }
        for column in x..(x + count).min(self.width) {
            let cell = &mut self.cells[y * self.width + column];
            cell.style = change(cell.style);
        }
    }

    /// The character at (x, y); a space outside the screen.
    pub fn char_at(&self, x: usize, y: usize) -> char {
        if x < self.width && y < self.height { self.cells[y * self.width + x].ch } else { ' ' }
    }

    /// The characters of row `y`, without the styles.
    #[cfg(test)]
    pub fn row(&self, y: usize) -> String {
        self.cells[y * self.width..(y + 1) * self.width].iter().map(|c| c.ch).filter(|c| *c != '\0').collect()
    }

    /// The whole screen as text, one line per row, trailing spaces removed.
    #[cfg(test)]
    pub fn text(&self) -> String {
        (0..self.height).map(|y| format!("{}\n", self.row(y).trim_end())).collect()
    }

    /// The style at (x, y).
    #[cfg(test)]
    pub fn style_at(&self, x: usize, y: usize) -> Style {
        self.cells[y * self.width + x].style
    }

    /// The bytes that turn a terminal showing `before` into one showing
    /// this. Only the rows that differ are sent.
    fn paint(&self, before: Option<&Screen>, colors: bool, out: &mut Vec<u8>) {
        let same_size = before.is_some_and(|b| b.width == self.width && b.height == self.height);
        out.extend_from_slice(b"\x1b[?25l");
        if !same_size {
            out.extend_from_slice(b"\x1b[0m\x1b[2J");
        }
        for y in 0..self.height {
            let row = &self.cells[y * self.width..(y + 1) * self.width];
            if same_size && before.is_some_and(|b| b.cells[y * self.width..(y + 1) * self.width] == *row) {
                continue;
            }
            out.extend_from_slice(format!("\x1b[{};1H", y + 1).as_bytes());
            let mut style = Style::PLAIN;
            out.extend_from_slice(b"\x1b[0m");
            for (i, cell) in row.iter().enumerate() {
                // A wide character and the cell it spills into go
                // together. Should later writing have split a pair, a
                // space stands in for the half that is left.
                let mut ch = cell.ch;
                if ch == '\0' {
                    if i > 0 && char_width(row[i - 1].ch) == 2 {
                        continue;
                    }
                    ch = ' ';
                } else if char_width(ch) == 2 && row.get(i + 1).is_none_or(|next| next.ch != '\0') {
                    ch = ' ';
                }
                if cell.style != style {
                    style = cell.style;
                    out.extend_from_slice(b"\x1b[0");
                    for (on, code) in
                        [(style.bold, ";1"), (style.dim, ";2"), (style.underline, ";4"), (style.reverse, ";7")]
                    {
                        if on {
                            out.extend_from_slice(code.as_bytes());
                        }
                    }
                    let color = match style.color {
                        _ if !colors => "",
                        Color::Plain => "",
                        Color::Red => ";31",
                        Color::Yellow => ";33",
                        Color::Cyan => ";36",
                    };
                    out.extend_from_slice(color.as_bytes());
                    out.push(b'm');
                }
                let mut utf8 = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut utf8).as_bytes());
            }
            out.extend_from_slice(b"\x1b[0m");
        }
        if let Some((x, y)) = self.cursor
            && x < self.width
            && y < self.height
        {
            out.extend_from_slice(format!("\x1b[{};{}H\x1b[?25h", y + 1, x + 1).as_bytes());
        }
    }
}

// ----- the real terminal ------------------------------------------------------

/// Set when the program is asked to end (the window is closed, `kill`).
static ASKED_TO_END: AtomicBool = AtomicBool::new(false);

/// The terminal's settings as they were found, to put back at the end.
static FOUND: Mutex<Option<sys::Settings>> = Mutex::new(None);

/// Full screen on its own page; pasted text marked as such.
const ENTER: &[u8] = b"\x1b[?1049h\x1b[?2004h\x1b[0m\x1b[2J";
const LEAVE: &[u8] = b"\x1b[0m\x1b[?2004l\x1b[?25h\x1b[?1049l";

pub struct Terminal {
    decoder: Decoder,
    shown: Option<Screen>,
    colors: bool,
}

impl Terminal {
    /// Take over the terminal. It is given back when the `Terminal` is
    /// dropped, and also if the program panics.
    pub fn start() -> io::Result<Terminal> {
        let found = sys::raw_mode()?;
        *FOUND.lock().unwrap_or_else(|e| e.into_inner()) = Some(found);
        sys::notice_requests_to_end(&ASKED_TO_END);
        let usual = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            usual(info);
        }));
        let mut stdout = io::stdout().lock();
        stdout.write_all(ENTER)?;
        stdout.flush()?;
        // NO_COLOR is the usual way to ask programs for no colours.
        let colors = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
        Ok(Terminal { decoder: Decoder::default(), shown: None, colors })
    }

    /// (columns, rows).
    pub fn size(&self) -> (usize, usize) {
        sys::size().unwrap_or((80, 24))
    }

    /// The next key. Waits a tenth of a second for one; `None` if none came.
    pub fn key(&mut self) -> Option<Key> {
        if let Some(key) = self.decoder.next(false) {
            return Some(key);
        }
        let mut bytes = [0u8; 4096];
        let count = sys::read(&mut bytes);
        self.decoder.feed(&bytes[..count]);
        self.decoder.next(count == 0)
    }

    /// True once the program has been asked to end from outside.
    pub fn asked_to_end(&self) -> bool {
        ASKED_TO_END.load(Ordering::Relaxed)
    }

    pub fn draw(&mut self, screen: &Screen) -> io::Result<()> {
        if self.shown.as_ref() == Some(screen) {
            return Ok(());
        }
        // The terminal is asked to show the new picture in one go.
        let mut out = b"\x1b[?2026h".to_vec();
        screen.paint(self.shown.as_ref(), self.colors, &mut out);
        out.extend_from_slice(b"\x1b[?2026l");
        let mut stdout = io::stdout().lock();
        stdout.write_all(&out)?;
        stdout.flush()?;
        self.shown = Some(screen.clone());
        Ok(())
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        restore();
    }
}

/// Give the terminal back as it was found. Harmless to do twice.
fn restore() {
    let found = FOUND.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(found) = found {
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(LEAVE).and_then(|_| stdout.flush());
        sys::restore(&found);
    }
}

/// The few operating-system calls a full-screen program needs and the
/// standard library does not offer. Their layouts and numbers are those of
/// macOS and Linux; elsewhere the full-screen interface is not available.
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod sys {
    use std::ffi::{c_int, c_ulong, c_void};
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[cfg(target_os = "macos")]
    mod layout {
        pub type Flags = std::ffi::c_ulong;
        pub type Speed = std::ffi::c_ulong;
        pub const CONTROL_CHARACTERS: usize = 20;
        pub const ICRNL: Flags = 0x100;
        pub const IXON: Flags = 0x200;
        pub const OPOST: Flags = 0x1;
        pub const ECHO: Flags = 0x8;
        pub const ICANON: Flags = 0x100;
        pub const ISIG: Flags = 0x80;
        pub const IEXTEN: Flags = 0x400;
        pub const VMIN: usize = 16;
        pub const VTIME: usize = 17;
        pub const TIOCGWINSZ: std::ffi::c_ulong = 0x4008_7468;
    }

    #[cfg(target_os = "linux")]
    mod layout {
        pub type Flags = std::ffi::c_uint;
        pub type Speed = std::ffi::c_uint;
        pub const CONTROL_CHARACTERS: usize = 32;
        pub const ICRNL: Flags = 0o400;
        pub const IXON: Flags = 0o2000;
        pub const OPOST: Flags = 0o1;
        pub const ECHO: Flags = 0o10;
        pub const ICANON: Flags = 0o2;
        pub const ISIG: Flags = 0o1;
        pub const IEXTEN: Flags = 0o100000;
        pub const VMIN: usize = 6;
        pub const VTIME: usize = 5;
        pub const TIOCGWINSZ: std::ffi::c_ulong = 0x5413;
    }

    use layout::*;

    /// `struct termios`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Settings {
        input: Flags,
        output: Flags,
        control: Flags,
        local: Flags,
        #[cfg(target_os = "linux")]
        line: u8,
        characters: [u8; CONTROL_CHARACTERS],
        input_speed: Speed,
        output_speed: Speed,
        /// Room to spare, should the system's structure be larger.
        spare: [u64; 8],
    }

    /// `struct winsize`.
    #[repr(C)]
    struct WindowSize {
        rows: u16,
        columns: u16,
        x_pixels: u16,
        y_pixels: u16,
    }

    const STDIN: c_int = 0;
    const STDOUT: c_int = 1;
    /// `TCSAFLUSH`: apply once output has drained, discarding unread input.
    const AFTER_OUTPUT: c_int = 2;
    const SIGHUP: c_int = 1;
    const SIGINT: c_int = 2;
    const SIGTERM: c_int = 15;

    unsafe extern "C" {
        fn tcgetattr(fd: c_int, settings: *mut Settings) -> c_int;
        fn tcsetattr(fd: c_int, when: c_int, settings: *const Settings) -> c_int;
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
        #[link_name = "read"]
        fn read_bytes(fd: c_int, buffer: *mut c_void, count: usize) -> isize;
        fn signal(signal: c_int, handler: extern "C" fn(c_int)) -> usize;
    }

    /// Have keys delivered as they are pressed, unechoed and unaltered.
    /// Returns the settings as they were.
    pub fn raw_mode() -> io::Result<Settings> {
        // SAFETY: `Settings` is laid out as the system's `struct termios`
        // (and is no smaller), all-zero bytes are a valid value of it, and
        // the pointers are to a live value for the length of each call.
        unsafe {
            let mut found: Settings = std::mem::zeroed();
            if tcgetattr(STDIN, &mut found) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut raw = found;
            raw.input &= !(ICRNL | IXON);
            raw.output &= !OPOST;
            raw.local &= !(ECHO | ICANON | ISIG | IEXTEN);
            // A read returns as soon as there is a byte, or empty-handed
            // after a tenth of a second.
            raw.characters[VMIN] = 0;
            raw.characters[VTIME] = 1;
            if tcsetattr(STDIN, AFTER_OUTPUT, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(found)
        }
    }

    pub fn restore(found: &Settings) {
        // SAFETY: as in `raw_mode`.
        unsafe {
            tcsetattr(STDIN, AFTER_OUTPUT, found);
        }
    }

    /// (columns, rows) of the terminal, if it will say.
    pub fn size() -> Option<(usize, usize)> {
        let mut size = WindowSize { rows: 0, columns: 0, x_pixels: 0, y_pixels: 0 };
        // SAFETY: TIOCGWINSZ fills in a `struct winsize`, which `WindowSize`
        // is; the pointer is to a live value.
        let answered = unsafe { ioctl(STDOUT, TIOCGWINSZ, &mut size as *mut WindowSize) } == 0;
        (answered && size.columns > 0 && size.rows > 0).then_some((size.columns as usize, size.rows as usize))
    }

    /// Read what has been typed; 0 if nothing came within the wait set by
    /// `raw_mode`.
    pub fn read(buffer: &mut [u8]) -> usize {
        // SAFETY: the pointer and length describe `buffer`, which is ours.
        let count = unsafe { read_bytes(STDIN, buffer.as_mut_ptr().cast(), buffer.len()) };
        count.max(0) as usize
    }

    static REQUESTED: std::sync::atomic::AtomicPtr<AtomicBool> =
        std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

    extern "C" fn on_signal(_signal: c_int) {
        let flag = REQUESTED.load(Ordering::Relaxed);
        if !flag.is_null() {
            // SAFETY: the pointer came from a `&'static AtomicBool`.
            unsafe { (*flag).store(true, Ordering::Relaxed) };
        }
    }

    /// From now on, being asked to end sets `flag` instead of killing the
    /// program at once, so that the terminal can be given back first.
    pub fn notice_requests_to_end(flag: &'static AtomicBool) {
        REQUESTED.store(flag as *const AtomicBool as *mut AtomicBool, Ordering::Relaxed);
        for which in [SIGHUP, SIGINT, SIGTERM] {
            // SAFETY: the handler only stores to an atomic, which is allowed
            // in a signal handler.
            unsafe {
                signal(which, on_signal);
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod sys {
    use std::io;
    use std::sync::atomic::AtomicBool;

    #[derive(Clone, Copy)]
    pub struct Settings;

    pub fn raw_mode() -> io::Result<Settings> {
        Err(io::Error::other("the full-screen interface is not available on this system"))
    }

    pub fn restore(_found: &Settings) {}

    pub fn size() -> Option<(usize, usize)> {
        None
    }

    pub fn read(_buffer: &mut [u8]) -> usize {
        0
    }

    pub fn notice_requests_to_end(_flag: &'static AtomicBool) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(bytes: &[u8]) -> Vec<Key> {
        let mut decoder = Decoder::default();
        // One byte at a time, as a slow connection would deliver them.
        let mut keys = Vec::new();
        for byte in bytes {
            decoder.feed(&[*byte]);
            while let Some(key) = decoder.next(false) {
                keys.push(key);
            }
        }
        while let Some(key) = decoder.next(true) {
            keys.push(key);
        }
        keys
    }

    #[test]
    fn keys_are_recognised() {
        use Key::*;
        assert_eq!(keys(b"a\r\t"), [Char('a'), Enter, Tab]);
        assert_eq!(keys("é😀".as_bytes()), [Char('é'), Char('😀')]);
        assert_eq!(keys(b"\x1b[A\x1b[B\x1b[C\x1b[D"), [Up, Down, Right, Left]);
        assert_eq!(keys(b"\x1bOA\x1bOP\x1b[15~\x1b[Z"), [Up, F(1), F(5), BackTab]);
        assert_eq!(keys(b"\x1b[H\x1b[F\x1b[1~\x1b[4~\x1b[3~"), [Home, End, Home, End, Delete]);
        assert_eq!(keys(b"\x1b[5~\x1b[6~"), [PageUp, PageDown]);
        assert_eq!(keys(b"\x1b[1;5C\x1b[1;3D\x1bb\x1bf"), [WordRight, WordLeft, WordLeft, WordRight]);
        assert_eq!(keys(b"\x01\x11\x7f\x0a"), [Ctrl('a'), Ctrl('q'), Backspace, Ctrl('j')]);
        assert_eq!(keys(b"\x1b"), [Esc]);
        assert_eq!(keys(b"\x1bx\x1b\r"), [Alt('x'), Alt('\n')]);
        // Something unheard of is one unknown key, not a spray of letters.
        assert_eq!(keys(b"\x1b[99;99;99xa"), [Unknown, Char('a')]);
        // Bad bytes do not jam the works.
        assert_eq!(keys(b"\xff\xc3a"), [Unknown, Unknown, Char('a')]);
    }

    #[test]
    fn pasted_text_arrives_whole() {
        let pasted = keys(b"x\x1b[200~select 1;\r\nselect 2;\x1b[A\x1b[201~y");
        assert_eq!(
            pasted,
            [Key::Char('x'), Key::Paste("select 1;\nselect 2;\x1b[A".to_string()), Key::Char('y')]
        );
    }

    #[test]
    fn text_is_placed_and_cut_to_fit() {
        let mut screen = Screen::new(10, 2);
        assert_eq!(screen.put(0, 0, 10, "hello", Style::PLAIN), 5);
        assert_eq!(screen.put(6, 0, 10, "wonderful", Style::BOLD), 4);
        assert_eq!(screen.row(0), "hello won…");
        assert!(screen.style_at(6, 0).bold && !screen.style_at(0, 0).bold);
        // Wide characters take two columns and are never cut in half.
        assert_eq!(screen.put(0, 1, 5, "日本語", Style::PLAIN), 5);
        assert_eq!(screen.row(1), "日本…     ");
        // Nothing written off the screen, nothing a terminal would obey.
        assert_eq!(screen.put(20, 0, 5, "x", Style::PLAIN), 0);
        assert_eq!(screen.put(0, 5, 5, "x", Style::PLAIN), 0);
        screen.put(0, 1, 10, "a\x1b[2J\nb\tc", Style::PLAIN);
        assert_eq!(screen.row(1), "a·[2J↵b→c ");
        screen.fill(8, 1, 10, '-', Style::PLAIN);
        assert_eq!(screen.row(1), "a·[2J↵b→--");
    }

    #[test]
    fn only_what_changed_is_sent() {
        let mut before = Screen::new(4, 2);
        before.put(0, 0, 4, "abcd", Style::PLAIN);
        let mut after = before.clone();
        let mut out = Vec::new();
        after.paint(Some(&before), true, &mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "\x1b[?25l");

        after.put(0, 1, 4, "xy", Style::color(Color::Red).bold());
        after.cursor = Some((2, 1));
        let mut out = Vec::new();
        after.paint(Some(&before), true, &mut out);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b[?25l\x1b[2;1H\x1b[0m\x1b[0;1;31mxy\x1b[0m  \x1b[0m\x1b[2;3H\x1b[?25h"
        );
        let mut out = Vec::new();
        after.paint(Some(&before), false, &mut out);
        assert!(String::from_utf8(out).unwrap().contains("\x1b[0;1mxy"));
    }
}
