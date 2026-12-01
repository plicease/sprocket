// SPDX-License-Identifier: MIT
//! Questions on the user's terminal for interactive commands (`sprocket
//! image --ask`): a choice among values stepped through with the Left and
//! Right arrow keys, one shown at a time and redrawn in place, and a line
//! of text. Keys come from a [`Transport`] (the terminal in raw mode, see
//! [`crate::terminal`]) and text goes to a writer, so both are tested with
//! scripted keys.
//!
//! Esc, Ctrl-C and Ctrl-D cancel a question; the caller decides what that
//! means, and restores the terminal by dropping it. Nothing clears the
//! screen or moves the cursor off its line, so earlier output and the
//! scrollback are kept.

use std::io::{self, Write};
use std::time::Duration;

use crate::transport::Transport;

/// How long to wait after ESC for the rest of an arrow key's sequence
/// before taking it as Esc on its own.
const ESCAPE_WAIT: Duration = Duration::from_millis(100);
/// Longest line of text accepted.
const MAX_TEXT: usize = 120;
/// Terminal width assumed when the real one is not known.
pub const DEFAULT_WIDTH: usize = 80;
/// Fewest characters of a choice shown, however narrow the terminal.
const MIN_SHOWN: usize = 8;

/// A key, as far as the questions care.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Left,
    Right,
    Enter,
    Backspace,
    /// Esc, Ctrl-C or Ctrl-D.
    Cancel,
    Char(char),
    /// Anything else, ignored.
    Other,
}

/// Asks questions, reading keys from `keys` and writing to `out`.
pub struct Prompter<'a> {
    keys: &'a mut dyn Transport,
    out: &'a mut dyn Write,
    /// Columns of the terminal: a choice is redrawn in place only while it
    /// stays on one line.
    width: usize,
}

impl<'a> Prompter<'a> {
    /// A prompter for a terminal [`DEFAULT_WIDTH`] columns wide.
    pub fn new(keys: &'a mut dyn Transport, out: &'a mut dyn Write) -> Self {
        Self {
            keys,
            out,
            width: DEFAULT_WIDTH,
        }
    }

    /// The same, for a terminal `width` columns wide.
    pub fn with_width(mut self, width: usize) -> Self {
        self.width = width;
        self
    }

    fn byte(&mut self, timeout: Duration) -> io::Result<Option<u8>> {
        match self.keys.read_byte(timeout) {
            // The end of input cancels, like Ctrl-D.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(Some(0x04)),
            other => other,
        }
    }

    /// The next key, waiting as long as it takes.
    pub fn key(&mut self) -> io::Result<Key> {
        let byte = loop {
            if let Some(b) = self.byte(Duration::from_secs(3600))? {
                break b;
            }
        };
        Ok(match byte {
            0x1b => match self.byte(ESCAPE_WAIT)? {
                None => Key::Cancel,
                // ESC [ D or ESC O D (Left), C (Right); others are skipped
                // through their final byte.
                Some(b'[' | b'O') => loop {
                    match self.byte(ESCAPE_WAIT)? {
                        Some(b'D') => break Key::Left,
                        Some(b'C') => break Key::Right,
                        Some(b'0'..=b'9' | b';') => continue,
                        _ => break Key::Other,
                    }
                },
                Some(_) => Key::Other,
            },
            b'\r' | b'\n' => Key::Enter,
            0x08 | 0x7f => Key::Backspace,
            0x03 | 0x04 => Key::Cancel,
            0x20..=0x7e => Key::Char(char::from(byte)),
            _ => Key::Other,
        })
    }

    fn write(&mut self, text: &str) -> io::Result<()> {
        self.out.write_all(text.as_bytes())?;
        self.out.flush()
    }

    /// Print a line of text, ending it with CR LF (the terminal is in raw
    /// mode while questions are asked).
    pub fn say(&mut self, text: &str) -> io::Result<()> {
        self.write(&format!("{}\r\n", text.replace('\n', "\r\n")))
    }

    /// Choose one of `items`, starting at `initial`. One choice is shown at
    /// a time, after `question`; Left and Right step through them (wrapping
    /// around), and Enter takes the one shown. `None` if cancelled.
    pub fn choose(
        &mut self,
        question: &str,
        items: &[String],
        initial: usize,
    ) -> io::Result<Option<usize>> {
        if items.is_empty() {
            return Ok(None);
        }
        let mut at = initial.min(items.len() - 1);
        loop {
            let line = selector_line(question, &items[at], at, items.len(), self.width);
            // Back to the start of the line, then erase it: the line never
            // reaches the last column, so it never wraps onto another.
            self.write(&format!("\r\x1b[K{line}"))?;
            match self.key()? {
                Key::Left => at = (at + items.len() - 1) % items.len(),
                Key::Right | Key::Char(' ') => at = (at + 1) % items.len(),
                Key::Enter => {
                    // The whole choice, however long, once it is final.
                    self.write(&format!("\r\x1b[K{question} {}\r\n", items[at]))?;
                    return Ok(Some(at));
                }
                Key::Cancel => {
                    self.write(&format!("\r\x1b[K{question} (cancelled)\r\n"))?;
                    return Ok(None);
                }
                _ => {}
            }
        }
    }

    /// Read a line of printable ASCII after `question`, with Backspace;
    /// `None` if cancelled. Leading and trailing spaces are removed.
    pub fn text(&mut self, question: &str) -> io::Result<Option<String>> {
        self.write(&format!("{question} "))?;
        let mut line = String::new();
        loop {
            match self.key()? {
                Key::Enter => {
                    self.write("\r\n")?;
                    return Ok(Some(line.trim().to_string()));
                }
                Key::Cancel => {
                    self.write(" (cancelled)\r\n")?;
                    return Ok(None);
                }
                Key::Backspace => {
                    if line.pop().is_some() {
                        self.write("\x08 \x08")?;
                    }
                }
                Key::Char(c) if line.len() < MAX_TEXT => {
                    line.push(c);
                    self.write(c.encode_utf8(&mut [0; 4]))?;
                }
                _ => {}
            }
        }
    }

    /// Ask a yes or no question; no unless the answer is y or yes. `None`
    /// if cancelled.
    pub fn yes(&mut self, question: &str) -> io::Result<Option<bool>> {
        Ok(self
            .text(&format!("{question} [y/N]"))?
            .map(|a| matches!(a.to_ascii_lowercase().as_str(), "y" | "yes")))
    }
}

/// The line showing choice `at` of `count`, `item`, after `question`, in
/// fewer than `width` columns. Parts are given up as space runs out: first
/// the keys to press, then the middle of the choice (its start and end are
/// what usually tell choices apart, such as a file name's description),
/// and last the end of the question. The position (`[2/3]`) is kept.
pub fn selector_line(question: &str, item: &str, at: usize, count: usize, width: usize) -> String {
    let budget = width.saturating_sub(1);
    let len = |s: &str| s.chars().count();
    let hint = if count > 1 {
        "  (Left/Right, Enter)"
    } else {
        "  (Enter)"
    };
    let position = if count > 1 {
        format!(" [{}/{count}]", at + 1)
    } else {
        String::new()
    };
    // " < " and " >" around the choice. The position stays whatever the
    // width, so that choices shortened alike are still told apart.
    let frame = len(question) + 5;
    let hint = if frame + len(item) + len(&position) + hint.len() <= budget {
        hint
    } else {
        ""
    };
    let room = budget.saturating_sub(frame + len(&position));
    let (question, room) = if room >= MIN_SHOWN.min(len(item)) {
        (question.to_string(), room)
    } else {
        // Too narrow even for that: shorten the question too.
        let keep = budget.saturating_sub(5 + len(&position) + MIN_SHOWN + 3);
        let q: String = question.chars().take(keep).collect();
        (format!("{q}..."), MIN_SHOWN)
    };
    format!(
        "{question} < {} >{position}{hint}",
        middle(item, room.max(1))
    )
}

/// `text` in at most `room` characters, its middle replaced by `...`.
fn middle(text: &str, room: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= room {
        return text.to_string();
    }
    if room <= 3 {
        return chars[..room].iter().collect();
    }
    let tail = (room - 3) / 2;
    let head = room - 3 - tail;
    let mut out: String = chars[..head].iter().collect();
    out.push_str("...");
    out.extend(&chars[chars.len() - tail..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::memory_pair;

    /// Run `f` with these keys typed, returning its result and the output.
    fn typed<T>(keys: &[u8], f: impl FnOnce(&mut Prompter) -> io::Result<T>) -> (T, String) {
        let (mut user, mut terminal) = memory_pair();
        user.write_all(keys).unwrap();
        drop(user);
        let mut out = Vec::new();
        let result = f(&mut Prompter::new(&mut terminal, &mut out)).unwrap();
        (result, String::from_utf8(out).unwrap())
    }

    fn items(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn arrows_step_and_enter_chooses() {
        let ports = items(&["/dev/ttyS0 (COM1)", "/dev/ttyS1 (COM2)", "/dev/ttyUSB0"]);
        // Right, Right, Left (both encodings), then Enter.
        let (chosen, out) = typed(b"\x1b[C\x1b[C\x1bOD\r", |p| p.choose("Port:", &ports, 0));
        assert_eq!(chosen, Some(1));
        // One choice per draw, each redrawn over the last on the same line.
        assert!(out.starts_with("\r\x1b[KPort: < /dev/ttyS0 (COM1) > [1/3]"));
        assert!(out.contains("\r\x1b[KPort: < /dev/ttyUSB0 > [3/3]"));
        assert!(out.ends_with("\r\x1b[KPort: /dev/ttyS1 (COM2)\r\n"));
        assert_eq!(out.matches('\n').count(), 1);
        assert!(!out.contains("\x1b[2J") && !out.contains("\x1b[H"));
    }

    #[test]
    fn choices_wrap_and_start_where_asked() {
        let bauds = items(&["9600", "19200", "38400"]);
        let (chosen, _) = typed(b"\x1b[D\r", |p| p.choose("Baud:", &bauds, 0));
        assert_eq!(chosen, Some(2));
        let (chosen, _) = typed(b"\x1b[C\r", |p| p.choose("Baud:", &bauds, 2));
        assert_eq!(chosen, Some(0));
        let (chosen, _) = typed(b"\r", |p| p.choose("Baud:", &bauds, 1));
        assert_eq!(chosen, Some(1));
        // Other keys and unknown sequences are ignored.
        let (chosen, _) = typed(b"x\x1b[1;5A\x1b[A\r", |p| p.choose("Baud:", &bauds, 1));
        assert_eq!(chosen, Some(1));
    }

    #[test]
    fn esc_ctrl_c_and_the_end_of_input_cancel() {
        let bauds = items(&["9600", "19200"]);
        for keys in [&b"\x1b"[..], b"\x1b[C\x03", b"\x04", b""] {
            let (chosen, out) = typed(keys, |p| p.choose("Baud:", &bauds, 0));
            assert_eq!(chosen, None, "{keys:?}");
            assert!(out.ends_with("Baud: (cancelled)\r\n"));
        }
        let (chosen, _) = typed(b"\r", |p| p.choose("Nothing:", &[], 0));
        assert_eq!(chosen, None);
    }

    #[test]
    fn long_choices_are_shortened_in_the_middle() {
        let long = format!("start{}end", "x".repeat(100));
        let items = items(&[&long, "short"]);
        let (_, out) = typed(b"\r", |p| p.choose("Disk:", &items, 0));
        // At 80 columns: no hint, the position, and both ends of the choice.
        let drawn = out.split("\r\x1b[K").nth(1).unwrap();
        assert_eq!(drawn.chars().count(), 79);
        assert!(drawn.starts_with("Disk: < startxxx") && drawn.ends_with("xxxend > [1/2]"));
        assert!(drawn.contains("..."));
        // The final line has the whole choice.
        assert!(out.ends_with(&format!("Disk: {long}\r\n")));
    }

    #[test]
    fn every_line_fits_however_narrow() {
        let names = [
            "miles-disc-1440k-1A2B-3C4D-disk-1-of-3-the-long-description.img",
            "miles-disc-1440k-1A2B-3C4D-disk-2-of-3-the-long-description.img",
            "x",
        ];
        for width in [10, 20, 30, 40, 60, 80, 132] {
            for (at, name) in names.iter().enumerate() {
                for question in [
                    "Image:",
                    "A question that is rather long for a narrow terminal:",
                ] {
                    let line = selector_line(question, name, at, names.len(), width);
                    assert!(
                        line.chars().count() < width.max(MIN_SHOWN + 18),
                        "{width}: {line:?}"
                    );
                    assert!(line.contains(" < ") && line.contains(" >"), "{line:?}");
                }
            }
            // Two names that differ only near their end stay apart.
            let a = selector_line("Image:", names[0], 0, 3, width);
            let b = selector_line("Image:", names[1], 1, 3, width);
            assert_ne!(a, b, "{width}");
            assert!(a.contains("[1/3]") && b.contains("[2/3]"), "{a:?} {b:?}");
        }
        // Wide enough: everything.
        assert_eq!(
            selector_line("Baud rate:", "9600", 4, 9, 80),
            "Baud rate: < 9600 > [5/9]  (Left/Right, Enter)"
        );
        // Narrower: the keys go first, then the position.
        assert_eq!(
            selector_line("Baud rate:", "9600", 4, 9, 40),
            "Baud rate: < 9600 > [5/9]"
        );
        assert_eq!(middle("abcdefghij", 7), "ab...ij");
    }

    #[test]
    fn redrawn_lines_fit_the_terminal() {
        let names = items(&[&"y".repeat(50), &"z".repeat(50)]);
        let (mut user, mut terminal) = memory_pair();
        user.write_all(b"\x1b[C\r").unwrap();
        drop(user);
        let mut out = Vec::new();
        let chosen = Prompter::new(&mut terminal, &mut out)
            .with_width(40)
            .choose("Pick:", &names, 0)
            .unwrap();
        assert_eq!(chosen, Some(1));
        let out = String::from_utf8(out).unwrap();
        let drawn: Vec<&str> = out.split("\r\x1b[K").filter(|l| !l.is_empty()).collect();
        // Two redraws, each under 40 columns, then the whole choice.
        assert!(
            drawn[..2].iter().all(|l| l.chars().count() < 40),
            "{drawn:?}"
        );
        assert_eq!(drawn[2], format!("Pick: {}\r\n", "z".repeat(50)));
    }

    #[test]
    fn text_is_edited_and_trimmed() {
        let (line, out) = typed(b"  milez\x7fs \r", |p| p.text("Machine name:"));
        assert_eq!(line.as_deref(), Some("miles"));
        assert!(out.starts_with("Machine name:   milez\x08 \x08s"));
        let (line, _) = typed(b"abc\x1b", |p| p.text("Description:"));
        assert_eq!(line, None);
        let (line, _) = typed(b"\r", |p| p.text("Description:"));
        assert_eq!(line.as_deref(), Some(""));
        let (answer, _) = typed(b"Yes\r", |p| p.yes("Start?"));
        assert_eq!(answer, Some(true));
        let (answer, _) = typed(b"\r", |p| p.yes("Start?"));
        assert_eq!(answer, Some(false));
        let (answer, _) = typed(b"\x03", |p| p.yes("Start?"));
        assert_eq!(answer, None);
    }
}
