//! What you type while kuri waits for you, at the prompt or answering a
//! question. kuri draws the line itself instead of letting the terminal
//! echo it, so a command can be styled as it's typed and a line is kept
//! free under the prompt, even at the bottom of the window. The terminal is
//! in raw mode only meanwhile: during a turn it's back to its own line
//! editing, and a line typed then is queued as before.

use super::terminal::{Stream, Style};
use std::collections::HashSet;

pub enum Action {
    Submit(String),
    Interrupt,
    EndOfInput,
}

/// What comes before the text: `text` to measure, `styled` to draw.
#[derive(Clone, Default)]
pub struct Prompt {
    pub text: String,
    pub styled: String,
}

/// How wide a tab is drawn: pasted code can hold them.
const TAB_WIDTH: usize = 4;

pub struct LineEditor {
    stream: &'static Stream,
    /// The names that light up as commands while typed.
    commands: HashSet<String>,

    text: Vec<char>,
    cursor: usize,
    pub is_active: bool,
    hidden: bool,
    prompt: Prompt,
    style_commands: bool,
    uses_history: bool,
    /// The cursor's row, counted from the prompt's: where erasing starts.
    cursor_row: usize,
    /// How the output ended before the prompt, for when it's hidden.
    trailing_newlines: usize,

    history: Vec<String>,
    history_index: usize,
    draft: Vec<char>,

    /// Bytes of a key that hasn't fully arrived.
    partial: Vec<u8>,
    /// Keys typed after Return in the same burst, or while kuri wasn't
    /// listening: they start the next line.
    typeahead: Vec<u8>,
    /// Between the terminal's paste markers: Return is text, not a send.
    pasting: bool,
    after_carriage_return: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Left,
    Right,
    WordLeft,
    WordRight,
    Home,
    End,
    Up,
    Down,
    Delete,
    DeleteWordBack,
    Newline,
    PasteStart,
    PasteEnd,
    Ignored,
}

unsafe extern "C" {
    /// glibc's; the `libc` crate doesn't bind it.
    fn wcwidth(character: libc::wchar_t) -> libc::c_int;
}

impl LineEditor {
    pub fn new(stream: &'static Stream, commands: HashSet<String>) -> LineEditor {
        // wcwidth gives East Asian and emoji widths only under a UTF-8 locale.
        unsafe {
            if libc::setlocale(libc::LC_CTYPE, c"".as_ptr()).is_null() {
                libc::setlocale(libc::LC_CTYPE, c"C.UTF-8".as_ptr());
            }
        }
        LineEditor {
            stream,
            commands,
            text: Vec::new(),
            cursor: 0,
            is_active: false,
            hidden: false,
            prompt: Prompt::default(),
            style_commands: false,
            uses_history: false,
            cursor_row: 0,
            trailing_newlines: 1,
            history: Vec::new(),
            history_index: 0,
            draft: Vec::new(),
            partial: Vec::new(),
            typeahead: Vec::new(),
            pasting: false,
            after_carriage_return: false,
        }
    }

    // Showing

    /// Starts a line after `prompt`, at the start of the current line.
    pub fn begin(&mut self, prompt: Prompt, commands: bool) {
        self.prompt = prompt;
        self.style_commands = commands;
        self.uses_history = commands;
        self.text.clear();
        self.cursor = 0;
        self.cursor_row = 0;
        self.history_index = self.history.len();
        self.pasting = false;
        self.is_active = true;
        self.hidden = false;
        self.trailing_newlines = self.stream.trailing_newlines();
        // Bracketed paste: the terminal marks pasted text, so a pasted
        // newline doesn't send the message half-written.
        self.stream.write_control("\x1b[?2004h");
        self.render(false);
    }

    /// Takes the prompt off the screen so output can be written where it was.
    pub fn hide(&mut self) {
        if !self.is_active || self.hidden {
            return;
        }
        self.stream.write_control(&self.erase());
        self.cursor_row = 0;
        self.hidden = true;
        self.stream.restore_trailing_newlines(self.trailing_newlines);
    }

    /// Draws the prompt again under whatever was written meanwhile.
    pub fn show(&mut self) {
        if !self.is_active || !self.hidden {
            return;
        }
        self.hidden = false;
        // As far from the output as it was when it began.
        if self.trailing_newlines >= 2 {
            self.stream.blank_line();
        } else {
            self.stream.end_line();
        }
        self.trailing_newlines = self.stream.trailing_newlines();
        self.render(false);
    }

    /// Bytes that arrived while kuri wasn't listening.
    pub fn take_typeahead(&mut self) -> Option<Vec<u8>> {
        let typeahead = std::mem::take(&mut self.typeahead);
        (!typeahead.is_empty()).then_some(typeahead)
    }

    // Keys

    /// Applies typed bytes; an action ends the line. Keys after it wait for
    /// the next one.
    pub fn feed(&mut self, bytes: &[u8]) -> Option<Action> {
        if !self.is_active {
            self.typeahead.extend_from_slice(bytes);
            return None;
        }
        let mut all = std::mem::take(&mut self.partial);
        all.extend_from_slice(bytes);
        let bytes = all;
        let mut index = 0;
        let mut action = None;
        while index < bytes.len() && action.is_none() {
            let byte = bytes[index];
            if byte == 0x1b {
                let Some((length, key)) = escape(&bytes, index) else {
                    self.partial = bytes[index..].to_vec();
                    index = bytes.len();
                    break;
                };
                index += length;
                action = self.apply(key);
            } else if byte < 0x20 || byte == 0x7f {
                index += 1;
                action = self.control(byte);
            } else {
                // Printable text, up to the next control byte. A character
                // cut off at the end of what arrived waits for its other bytes.
                let mut end = index;
                while end < bytes.len() && bytes[end] >= 0x20 && bytes[end] != 0x7f {
                    end += 1;
                }
                let mut run = &bytes[index..end];
                if end == bytes.len() {
                    let cut = incomplete_character_length(run);
                    self.partial = run[run.len() - cut..].to_vec();
                    run = &run[..run.len() - cut];
                }
                self.insert(&String::from_utf8_lossy(run));
                self.after_carriage_return = false;
                index = end;
            }
        }
        if action.is_some() {
            let mut rest = bytes[index..].to_vec();
            rest.append(&mut self.partial);
            self.typeahead = rest;
            self.finish();
        } else {
            self.render(false);
        }
        action
    }

    /// Leaves the line on screen as typed and moves under it.
    pub fn finish(&mut self) {
        if !self.is_active {
            return;
        }
        self.render(true);
        self.stream.write_control("\x1b[?2004l");
        self.stream.input_ended();
        self.is_active = false;
        self.hidden = false;
    }

    fn control(&mut self, byte: u8) -> Option<Action> {
        if self.pasting {
            match byte {
                0x0d => self.insert("\n"),
                0x0a if !self.after_carriage_return => self.insert("\n"),
                0x09 => self.insert("\t"),
                _ => {}
            }
            self.after_carriage_return = byte == 0x0d;
            return None;
        }
        self.after_carriage_return = false;
        match byte {
            0x0d => {
                // Return
                let line: String = self.text.iter().collect();
                if self.uses_history && !line.trim().is_empty() && self.history.last() != Some(&line) {
                    self.history.push(line.clone());
                }
                return Some(Action::Submit(line));
            }
            0x0a => self.insert("\n"), // Ctrl-J: a new line in the message
            0x03 => {
                // Ctrl-C: clears what's typed; with nothing typed, it's the session's
                if self.text.is_empty() {
                    return Some(Action::Interrupt);
                }
                self.text.clear();
                self.cursor = 0;
            }
            0x04 => {
                // Ctrl-D: quits on an empty line, as at a shell
                if self.text.is_empty() {
                    return Some(Action::EndOfInput);
                }
                if self.cursor < self.text.len() {
                    self.text.remove(self.cursor);
                }
            }
            0x7f | 0x08 => {
                // Backspace
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.text.remove(self.cursor);
                }
            }
            0x01 => self.cursor = self.line_start(),
            0x05 => self.cursor = self.line_end(),
            0x02 => self.cursor = self.cursor.saturating_sub(1),
            0x06 => self.cursor = (self.cursor + 1).min(self.text.len()),
            0x0b => {
                let end = self.line_end();
                self.text.drain(self.cursor..end);
            }
            0x15 => {
                let start = self.line_start();
                self.text.drain(start..self.cursor);
                self.cursor = start;
            }
            0x17 => self.delete_word_back(),
            _ => {}
        }
        None
    }

    fn apply(&mut self, key: Key) -> Option<Action> {
        if self.pasting {
            if key == Key::PasteEnd {
                self.pasting = false;
            }
            return None;
        }
        match key {
            Key::Left => self.cursor = self.cursor.saturating_sub(1),
            Key::Right => self.cursor = (self.cursor + 1).min(self.text.len()),
            Key::WordLeft => self.cursor = self.word_start(self.cursor),
            Key::WordRight => {
                while self.cursor < self.text.len() && !is_word(self.text[self.cursor]) {
                    self.cursor += 1;
                }
                while self.cursor < self.text.len() && is_word(self.text[self.cursor]) {
                    self.cursor += 1;
                }
            }
            Key::Home => self.cursor = self.line_start(),
            Key::End => self.cursor = self.line_end(),
            Key::Up => self.move_vertically(-1),
            Key::Down => self.move_vertically(1),
            Key::Delete => {
                if self.cursor < self.text.len() {
                    self.text.remove(self.cursor);
                }
            }
            Key::DeleteWordBack => self.delete_word_back(),
            Key::Newline => self.insert("\n"),
            Key::PasteStart => self.pasting = true,
            Key::PasteEnd | Key::Ignored => {}
        }
        None
    }

    fn insert(&mut self, string: &str) {
        let characters: Vec<char> = string.chars().collect();
        let count = characters.len();
        self.text.splice(self.cursor..self.cursor, characters);
        self.cursor += count;
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].iter().rposition(|c| *c == '\n').map_or(0, |index| index + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..].iter().position(|c| *c == '\n').map_or(self.text.len(), |index| self.cursor + index)
    }

    fn word_start(&self, position: usize) -> usize {
        let mut start = position;
        while start > 0 && !is_word(self.text[start - 1]) {
            start -= 1;
        }
        while start > 0 && is_word(self.text[start - 1]) {
            start -= 1;
        }
        start
    }

    fn delete_word_back(&mut self) {
        let start = self.word_start(self.cursor);
        self.text.drain(start..self.cursor);
        self.cursor = start;
    }

    /// Up and Down move between the lines of a message, and past its first
    /// or last line through what was sent before.
    fn move_vertically(&mut self, step: i32) {
        let start = self.line_start();
        let end = self.line_end();
        if step < 0 && start > 0 {
            let previous_start = self.text[..start - 1].iter().rposition(|c| *c == '\n').map_or(0, |index| index + 1);
            self.cursor = (previous_start + (self.cursor - start)).min(start - 1);
        } else if step > 0 && end < self.text.len() {
            let next_start = end + 1;
            let next_end = self.text[next_start..].iter().position(|c| *c == '\n').map_or(self.text.len(), |index| next_start + index);
            self.cursor = (next_start + (self.cursor - start)).min(next_end);
        } else if self.uses_history {
            let target = self.history_index as i64 + step as i64;
            if target < 0 || target > self.history.len() as i64 {
                return;
            }
            if self.history_index == self.history.len() {
                self.draft = self.text.clone();
            }
            self.history_index = target as usize;
            self.text = if self.history_index == self.history.len() {
                self.draft.clone()
            } else {
                self.history[self.history_index].chars().collect()
            };
            self.cursor = self.text.len();
        }
    }

    // Drawing

    /// Erases what was drawn: from the prompt's first row down.
    fn erase(&self) -> String {
        let up = if self.cursor_row > 0 { format!("\x1b[{}A", self.cursor_row) } else { String::new() };
        format!("\r{up}\x1b[J")
    }

    /// Draws the prompt and the text, wrapped as the terminal wraps it, then
    /// one empty row below, and puts the cursor back where it belongs. With
    /// `last`, the cursor stays on that empty row: the line is done.
    fn render(&mut self, last: bool) {
        if !self.is_active || self.hidden {
            return;
        }
        let columns = self.stream.columns();
        let indent = " ".repeat(width_of(&self.prompt.text));
        let mut output = self.erase();
        let mut row = 0;
        let mut position = 0;
        let mut cursor_at = (0, 0);
        for (number, line) in self.text.split(|c| *c == '\n').enumerate() {
            output += if number == 0 { &self.prompt.styled } else { &indent };
            let mut width = width_of(if number == 0 { &self.prompt.text } else { &indent });
            for (offset, character) in line.iter().enumerate() {
                if position + offset == self.cursor {
                    cursor_at = (row + width / columns, width % columns);
                }
                width += character_width(*character);
            }
            if position + line.len() == self.cursor {
                cursor_at = (row + width / columns, width % columns);
            }
            output += &self.styled(line, number == 0);
            // A row filled to the last column leaves the cursor waiting at
            // its end; the text's end, and the cursor, belong on the next.
            if width.is_multiple_of(columns) {
                output += "\r\n";
            }
            output += "\r\n";
            row += width / columns + 1;
            position += line.len() + 1;
        }
        if last {
            self.cursor_row = 0;
        } else {
            output += &format!("\x1b[{}A\r", row - cursor_at.0);
            if cursor_at.1 > 0 {
                output += &format!("\x1b[{}C", cursor_at.1);
            }
            self.cursor_row = cursor_at.0;
        }
        self.stream.write_control(&output);
    }

    /// A line as drawn: tabs as spaces, and a command, at the start of the
    /// message, in bold as soon as it starts and in the accent once it's
    /// one kuri knows.
    fn styled(&self, line: &[char], first: bool) -> String {
        let drawn: String = line.iter().collect::<String>().replace('\t', &" ".repeat(TAB_WIDTH));
        if first && self.style_commands && drawn.starts_with('/') {
            let name: String = drawn.chars().take_while(|c| *c != ' ').collect();
            let rest = &drawn[name.len()..];
            let styles: &[Style] = if self.commands.contains(&name) { &[Style::Bold, Style::Accent] } else { &[Style::Bold] };
            return self.stream.style(&name, styles) + rest;
        }
        drawn
    }
}

fn is_word(character: char) -> bool {
    !character.is_whitespace() && !character.is_ascii_punctuation()
}

/// The key an escape sequence stands for and how many bytes it takes;
/// `None` when it hasn't fully arrived yet.
fn escape(bytes: &[u8], start: usize) -> Option<(usize, Key)> {
    let next = *bytes.get(start + 1)?;
    match next {
        b'[' => {
            // CSI: parameters, then a final byte.
            let mut end = start + 2;
            while end < bytes.len() && (0x20..=0x3f).contains(&bytes[end]) {
                end += 1;
            }
            let last = *bytes.get(end)?;
            let parameters = std::str::from_utf8(&bytes[start + 2..end]).unwrap_or("");
            let modified = parameters.contains(';');
            let key = match last {
                b'A' => Key::Up,
                b'B' => Key::Down,
                b'C' if modified => Key::WordRight,
                b'C' => Key::Right,
                b'D' if modified => Key::WordLeft,
                b'D' => Key::Left,
                b'H' => Key::Home,
                b'F' => Key::End,
                b'~' => match parameters {
                    "1" | "7" => Key::Home,
                    "4" | "8" => Key::End,
                    "3" => Key::Delete,
                    "200" => Key::PasteStart,
                    "201" => Key::PasteEnd,
                    _ => Key::Ignored,
                },
                _ => Key::Ignored,
            };
            Some((end - start + 1, key))
        }
        b'O' => {
            let key = match *bytes.get(start + 2)? {
                b'A' => Key::Up,
                b'B' => Key::Down,
                b'C' => Key::Right,
                b'D' => Key::Left,
                b'H' => Key::Home,
                b'F' => Key::End,
                _ => Key::Ignored,
            };
            Some((3, key))
        }
        // Alt as Meta: Alt-arrows send these, Alt-Return a new line.
        b'b' => Some((2, Key::WordLeft)),
        b'f' => Some((2, Key::WordRight)),
        0x0d => Some((2, Key::Newline)),
        0x7f => Some((2, Key::DeleteWordBack)),
        // Escape on its own: dropped, and the key after it read as usual.
        _ => Some((1, Key::Ignored)),
    }
}

/// How many bytes at the end of `bytes` start a UTF-8 character that isn't
/// complete yet.
fn incomplete_character_length(bytes: &[u8]) -> usize {
    for back in 1..=bytes.len().min(3) {
        let byte = bytes[bytes.len() - back];
        if byte & 0xc0 != 0x80 {
            let length = if byte >= 0xf0 { 4 } else if byte >= 0xe0 { 3 } else if byte >= 0xc0 { 2 } else { 1 };
            return if length > back { back } else { 0 };
        }
    }
    0
}

pub fn width_of(string: &str) -> usize {
    string.chars().map(character_width).sum()
}

/// Columns a character takes in the terminal: two for wide and emoji
/// characters, none for a combining mark.
fn character_width(character: char) -> usize {
    match character {
        '\t' => TAB_WIDTH,
        // U+FE0F asks for the emoji presentation, two columns wide: one
        // more than the character before it.
        '\u{fe0f}' => 1,
        _ => unsafe { wcwidth(character as libc::wchar_t) }.max(0) as usize,
    }
}
