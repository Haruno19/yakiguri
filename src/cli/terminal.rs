//! The terminal: output streams and their styles, the hero, typed input on
//! a thread of its own, raw mode, commands run in the foreground, and the
//! controlling terminal for `-p`'s questions.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

/// stdout or stderr. Styles reach only a terminal, and never with
/// `NO_COLOR` set (no-color.org), so piped output stays plain text.
pub struct Stream {
    fd: i32,
    pub is_terminal: bool,
    pub styled: bool,
    /// How many newlines the output ends with, so blocks can be kept one
    /// blank line apart without counting what came before. Nothing written
    /// yet counts as a blank line: no block starts with an empty one.
    trailing: AtomicUsize,
}

static OUT: LazyLock<Stream> = LazyLock::new(|| Stream::new(libc::STDOUT_FILENO));
static ERR: LazyLock<Stream> = LazyLock::new(|| Stream::new(libc::STDERR_FILENO));

pub fn out() -> &'static Stream {
    &OUT
}

pub fn err() -> &'static Stream {
    &ERR
}

pub fn stdin_is_terminal() -> bool {
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 }
}

impl Stream {
    fn new(fd: i32) -> Stream {
        let is_terminal = unsafe { libc::isatty(fd) == 1 };
        let styled = is_terminal && std::env::var("NO_COLOR").unwrap_or_default().is_empty();
        Stream { fd, is_terminal, styled, trailing: AtomicUsize::new(2) }
    }

    pub fn write(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let bytes = text.as_bytes();
        let mut offset = 0;
        while offset < bytes.len() {
            let written = unsafe { libc::write(self.fd, bytes[offset..].as_ptr().cast(), bytes.len() - offset) };
            if written <= 0 {
                break;
            }
            offset += written as usize;
        }
        // Carriage returns move nowhere new: only newlines count.
        let tail: Vec<char> = text.chars().rev().take_while(|c| *c == '\n' || *c == '\r').collect();
        let newlines = tail.iter().filter(|c| **c == '\n').count();
        let all = tail.len() == text.chars().count();
        let before = self.trailing_newlines();
        self.trailing.store(if all { before + newlines } else { newlines }, Ordering::Relaxed);
    }

    pub fn trailing_newlines(&self) -> usize {
        self.trailing.load(Ordering::Relaxed)
    }

    /// Ends the current line, if one is open.
    pub fn end_line(&self) {
        if self.trailing_newlines() == 0 {
            self.write("\n");
        }
    }

    /// Leaves exactly one empty line before what comes next.
    pub fn blank_line(&self) {
        let trailing = self.trailing_newlines();
        if trailing < 2 {
            self.write(&"\n".repeat(2 - trailing));
        }
    }

    /// The terminal echoed the Return that ended a typed line, so the
    /// cursor is at the start of a line we didn't write.
    pub fn input_ended(&self) {
        self.trailing.store(1, Ordering::Relaxed);
    }

    /// The terminal echoed a control key (`^C`) after the cursor.
    pub fn control_echoed(&self) {
        self.trailing.store(0, Ordering::Relaxed);
    }

    /// Writes cursor movements and other control sequences, which leave
    /// the count of trailing newlines as it was.
    pub fn write_control(&self, text: &str) {
        let kept = self.trailing_newlines();
        self.write(text);
        self.trailing.store(kept, Ordering::Relaxed);
    }

    /// Something drawn and then erased (the prompt, hidden to write output
    /// above it) left the output ending as it did before.
    pub fn restore_trailing_newlines(&self, count: usize) {
        self.trailing.store(count, Ordering::Relaxed);
    }

    /// Something else wrote to the terminal (a `/shell` command): assume it
    /// ended its line, as commands do.
    pub fn others_wrote(&self) {
        self.trailing.store(1, Ordering::Relaxed);
    }

    /// The terminal's width; 80 when it can't tell.
    pub fn columns(&self) -> usize {
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        if self.is_terminal && unsafe { libc::ioctl(self.fd, libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_col > 0 {
            size.ws_col as usize
        } else {
            80
        }
    }

    pub fn line(&self, text: &str) {
        self.end_line();
        self.write(&format!("{text}\n"));
    }

    pub fn style(&self, text: &str, styles: &[Style]) -> String {
        if !self.styled || styles.is_empty() || text.is_empty() {
            return text.into();
        }
        let codes: Vec<String> = styles.iter().map(|style| style.code()).collect();
        format!("\x1b[{}m{text}\x1b[0m", codes.join(";"))
    }

    /// Clears the screen and the scrollback, as `clear` does: the session
    /// starts on a blank terminal, and `/clear` goes back to one. `ESC [ 3 J`
    /// empties the scrollback; after `ESC [ 2 J`, since some terminals keep
    /// what that erases there.
    pub fn clear_screen(&self) {
        if self.is_terminal {
            self.write("\x1b[H\x1b[2J\x1b[3J");
            self.trailing.store(2, Ordering::Relaxed);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Bold,
    Dim,
    Italic,
    Red,
    Yellow,
    /// Grey that reads on dark and light backgrounds alike.
    Grey,
    /// Kuri's chestnut, for commands.
    Accent,
    /// Its lighter tone, for messages in `/context`.
    AccentLight,
}

impl Style {
    fn code(self) -> String {
        match self {
            Style::Bold => "1".into(),
            Style::Dim => "2".into(),
            Style::Italic => "3".into(),
            Style::Red => "31".into(),
            Style::Yellow => "33".into(),
            Style::Grey => "38;5;245".into(),
            // Between Kuri's light and dark accents, since a terminal's
            // background may be either.
            Style::Accent => colour((0xB2, 0x77, 0x48, 137), 38),
            Style::AccentLight => colour((0xCB, 0x95, 0x65, 173), 38),
        }
    }
}

static TRUECOLOR: LazyLock<bool> = LazyLock::new(|| {
    matches!(std::env::var("COLORTERM").as_deref(), Ok("truecolor") | Ok("24bit"))
});

/// A colour as 24-bit, or the nearest of the 256 for terminals without it;
/// `layer` is 38 for the foreground, 48 for the background.
fn colour((red, green, blue, fallback): (u8, u8, u8, u8), layer: u8) -> String {
    if *TRUECOLOR { format!("{layer};2;{red};{green};{blue}") } else { format!("{layer};5;{fallback}") }
}

/// The session's opening lines: the hero on the left, three lines of text
/// level with its middle.
pub mod header {
    use super::{Stream, colour};

    /// Kuri's chestnut burr split open, the nut rising out of it, here with
    /// a roasted burr: red and orange where Kuri's is the meadow's green.
    /// One letter a pixel, `.` for none; drawn in half blocks, two pixels
    /// to a cell, one above the other, so they come out about square.
    pub const HERO: [&str; 10] = [
        ".....hN.....",
        "...ghNNng...",
        "..GNNNNNng..",
        ".GGnNNNNngg.",
        "..GGccccgg..",
        ".GGGGGggggg.",
        "..GGGggggg..",
        ".G.GGgggg.g.",
        "....G..g....",
        "............",
    ];

    /// Each pixel's colour, and the nearest of the 256 for terminals
    /// without 24-bit colour.
    fn colour_of(pixel: u8) -> Option<(u8, u8, u8, u8)> {
        match pixel {
            b'G' => Some((0xE0, 0x5A, 0x2B, 166)), // burr, light: orange
            b'g' => Some((0xA8, 0x2E, 0x22, 124)), // burr, dark: red
            b'N' => Some((0xB0, 0x70, 0x3F, 131)), // nut
            b'n' => Some((0x8A, 0x4F, 0x2A, 94)),  // nut, in shadow
            b'h' => Some((0xD9, 0xA0, 0x6F, 179)), // nut, lit
            b'c' => Some((0xE6, 0xD3, 0xA3, 187)), // the nut's pale base
            _ => None,
        }
    }

    /// Space around the header: lines above it, columns before it.
    const TOP_MARGIN: usize = 1;
    const LEFT_MARGIN: usize = 2;
    const GAP: &str = "   ";

    fn width() -> usize {
        HERO.iter().map(|row| row.len()).max().unwrap_or(0)
    }

    /// Where the text starts: past the margin, the hero and the gap.
    pub fn indent() -> usize {
        LEFT_MARGIN + width() + GAP.len()
    }

    /// The hero as rows of text. In colour where styles reach; otherwise
    /// its silhouette, in the terminal's own colour.
    fn drawing(stream: &Stream) -> Vec<String> {
        let width = width();
        let pixel = |row: usize, x: usize| HERO.get(row).and_then(|line| line.as_bytes().get(x)).copied().unwrap_or(b'.');
        (0..HERO.len())
            .step_by(2)
            .map(|row| (0..width).map(|x| cell(colour_of(pixel(row, x)), colour_of(pixel(row + 1, x)), stream.styled)).collect())
            .collect()
    }

    fn cell(top: Option<(u8, u8, u8, u8)>, bottom: Option<(u8, u8, u8, u8)>, styled: bool) -> String {
        if !styled {
            return match (top, bottom) {
                (None, None) => " ",
                (Some(_), None) => "▀",
                (None, Some(_)) => "▄",
                (Some(_), Some(_)) => "█",
            }
            .into();
        }
        match (top, bottom) {
            (None, None) => " ".into(),
            (Some(top), None) => format!("\x1b[{}m▀\x1b[0m", colour(top, 38)),
            (None, Some(bottom)) => format!("\x1b[{}m▄\x1b[0m", colour(bottom, 38)),
            (Some(top), Some(bottom)) => format!("\x1b[{};{}m▀\x1b[0m", colour(top, 38), colour(bottom, 48)),
        }
    }

    /// The header as text to write, margins included.
    pub fn text(lines: &[String], stream: &Stream) -> String {
        let drawing = drawing(stream);
        let rows = drawing.len().max(lines.len());
        let text_top = (rows - lines.len()) / 2;
        let margin = " ".repeat(LEFT_MARGIN);
        let body: Vec<String> = (0..rows)
            .map(|row| {
                let art = drawing.get(row).cloned().unwrap_or_else(|| " ".repeat(width()));
                let words = row.checked_sub(text_top).and_then(|line| lines.get(line)).map_or("", |line| line.as_str());
                if words.is_empty() { format!("{margin}{art}") } else { format!("{margin}{art}{GAP}{words}") }
            })
            .collect();
        format!("{}{}\n", "\n".repeat(TOP_MARGIN), body.join("\n"))
    }
}

/// What's typed, read on a thread of its own: a read blocks until a key or
/// line arrives, and the session has events to handle meanwhile. Lines, as
/// the terminal edits and echoes them, while kuri isn't waiting for input;
/// keys, for the line editor, while it is (the terminal in raw mode); or
/// nothing, while a `/shell` command has the terminal's input to itself
/// instead of racing this thread for every key.
pub struct InputReader {
    /// The mode, and a count of switches, so a read never mixes two modes.
    state: Arc<Mutex<(Mode, u64)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Lines,
    Keys,
    Paused,
}

pub enum Typed {
    Line(String),
    Keys(Vec<u8>),
    End,
}

/// How often a paused or idle reader looks again, in milliseconds.
const POLL_INTERVAL: i32 = 50;

impl InputReader {
    /// Starts reading; `send` returns false once nobody listens.
    pub fn start(send: impl Fn(Typed) -> bool + Send + 'static) -> InputReader {
        let state = Arc::new(Mutex::new((Mode::Lines, 0)));
        let shared = state.clone();
        std::thread::spawn(move || read(&shared, send));
        InputReader { state }
    }

    /// Switches mode, running `apply` (the terminal's settings) while no
    /// read is under way: what's read next is read in the new mode.
    pub fn switch_to(&self, mode: Mode, apply: impl FnOnce()) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.0 != mode {
            *state = (mode, state.1 + 1);
            apply();
        }
    }
}

fn read(state: &Mutex<(Mode, u64)>, send: impl Fn(Typed) -> bool) {
    let lock = || state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut pending: Vec<u8> = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let (mode, switches) = *lock();
        if mode == Mode::Paused {
            std::thread::sleep(std::time::Duration::from_millis(POLL_INTERVAL as u64));
            continue;
        }
        let mut descriptor = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
        let ready = unsafe { libc::poll(&mut descriptor, 1, POLL_INTERVAL) };
        if ready < 0 && errno() != libc::EINTR {
            break;
        }
        if ready <= 0 {
            continue;
        }
        // Read under the lock, and only if the mode hasn't changed since the
        // poll: a line read now can't block on a terminal that was meanwhile
        // put back into line mode.
        let count = {
            let state = lock();
            if state.1 != switches {
                continue;
            }
            unsafe { libc::read(libc::STDIN_FILENO, buffer.as_mut_ptr().cast(), buffer.len()) }
        };
        if count < 0 && errno() == libc::EINTR {
            continue;
        }
        if count <= 0 {
            break;
        }
        pending.extend_from_slice(&buffer[..count as usize]);
        if mode == Mode::Keys {
            if !send(Typed::Keys(std::mem::take(&mut pending))) {
                return;
            }
            continue;
        }
        while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
            let line = String::from_utf8_lossy(&pending[..end]).into_owned();
            pending.drain(..=end);
            if !send(Typed::Line(line)) {
                return;
            }
        }
    }
    if !pending.is_empty() {
        send(Typed::Line(String::from_utf8_lossy(&pending).into_owned()));
    }
    send(Typed::End);
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// A line from stdin before the session starts reading it (`-r`'s choice),
/// a byte at a time, so nothing typed after it is taken from the reader.
pub fn read_line() -> Option<String> {
    let mut line = Vec::new();
    let mut byte = 0u8;
    loop {
        let count = unsafe { libc::read(libc::STDIN_FILENO, (&mut byte as *mut u8).cast(), 1) };
        if count < 0 && errno() == libc::EINTR {
            continue;
        }
        if count <= 0 {
            return if line.is_empty() { None } else { Some(String::from_utf8_lossy(&line).into_owned()) };
        }
        if byte == b'\n' {
            return Some(String::from_utf8_lossy(&line).into_owned());
        }
        line.push(byte);
    }
}

/// The terminal's input settings: as kuri found them, or raw for the line
/// editor. Read before anything changes them.
static ORIGINAL: LazyLock<Option<libc::termios>> = LazyLock::new(|| {
    let mut settings: libc::termios = unsafe { std::mem::zeroed() };
    (unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut settings) } == 0).then_some(settings)
});

/// Remembers the terminal's settings as they are now.
pub fn save_terminal() {
    LazyLock::force(&ORIGINAL);
}

/// Every key as it's typed, unechoed: Ctrl-C and Ctrl-D become keys like
/// the others, and Return stays a carriage return, apart from Ctrl-J's
/// newline.
pub fn raw_keys() {
    let Some(mut settings) = *ORIGINAL else { return };
    settings.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
    settings.c_iflag &= !(libc::ICRNL | libc::IXON);
    settings.c_cc[libc::VMIN] = 1;
    settings.c_cc[libc::VTIME] = 0;
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &settings) };
}

/// The terminal back to its own line editing, as kuri found it.
pub fn lines() {
    if let Some(settings) = *ORIGINAL {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &settings) };
    }
}

pub enum Ending {
    Exited(i32),
    Signalled(i32),
}

/// Runs `shell -c command` on the terminal itself, as a shell runs a
/// foreground job: in this process's group, so its reads aren't stopped as
/// a background job's and Ctrl-C reaches it. kuri's own signal handlers
/// don't survive exec, so it gets the defaults. `None` if it couldn't start.
pub async fn run_in_foreground(shell: &str, command: &str, directory: &std::path::Path) -> Option<Ending> {
    use std::os::unix::process::ExitStatusExt;
    let status = tokio::process::Command::new(shell).arg("-c").arg(command).current_dir(directory).status().await.ok()?;
    Some(match status.signal() {
        Some(signal) => Ending::Signalled(signal),
        None => Ending::Exited(status.code().unwrap_or(0)),
    })
}

/// The controlling terminal, for questions when stdin and stdout are
/// taken: `kuri -p` asks its approvals here.
pub mod tty {
    use std::io::{BufRead, BufReader, Write};

    pub fn is_available() -> bool {
        std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty").is_ok()
    }

    /// Writes `prompt` to the terminal and waits for a line; `None` without
    /// a terminal, or at end of file. Blocks: call it off the runtime.
    pub fn ask(prompt: &str) -> Option<String> {
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty").ok()?;
        file.write_all(prompt.as_bytes()).ok()?;
        let mut line = String::new();
        (BufReader::new(file).read_line(&mut line).ok()? > 0).then(|| line.trim_end_matches(['\n', '\r']).to_string())
    }
}
