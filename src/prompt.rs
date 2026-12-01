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
/// Longest choice shown, so that it stays on one line of the terminal.
const MAX_SHOWN: usize = 64;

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
}

impl<'a> Prompter<'a> {
    pub fn new(keys: &'a mut dyn Transport, out: &'a mut dyn Write) -> Self {
        Self { keys, out }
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
        let hint = if items.len() > 1 {
            "  (Left/Right, Enter)"
        } else {
            "  (Enter)"
        };
        loop {
            let shown = shorten(&items[at]);
            let position = if items.len() > 1 {
                format!(" [{}/{}]", at + 1, items.len())
            } else {
                String::new()
            };
            // Back to the start of the line, then erase it.
            self.write(&format!("\r\x1b[K{question} < {shown} >{position}{hint}"))?;
            match self.key()? {
                Key::Left => at = (at + items.len() - 1) % items.len(),
                Key::Right | Key::Char(' ') => at = (at + 1) % items.len(),
                Key::Enter => {
                    self.write(&format!("\r\x1b[K{question} {shown}\r\n"))?;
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

/// A choice cut to fit one line.
fn shorten(text: &str) -> String {
    if text.chars().count() <= MAX_SHOWN {
        return text.to_string();
    }
    let mut short: String = text.chars().take(MAX_SHOWN - 3).collect();
    short.push_str("...");
    short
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
    fn long_choices_are_shortened() {
        let long = items(&[&"x".repeat(100)]);
        let (_, out) = typed(b"\r", |p| p.choose("Disk:", &long, 0));
        assert!(out.contains(&format!("< {}... >  (Enter)", "x".repeat(61))));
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
