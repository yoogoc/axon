//! Byte-at-a-time editing for the ash console. Only printable ASCII enters the
//! line, so cursor columns are also valid byte offsets into the string.
use alloc::{collections::VecDeque, string::String};
use core::{fmt, mem};

const MAX_LINE: usize = 512;
const MAX_HISTORY: usize = 16;

#[derive(Default)]
enum Escape {
    #[default]
    Idle,
    Esc,
    Csi,
    Delete,
    Skip,
}

#[derive(Default)]
pub struct Editor {
    line: String,
    cursor: usize,
    escape: Escape,
    after_cr: bool,
    history: VecDeque<String>,
    // Depth zero is the live draft; depth one is the most recent command.
    depth: usize,
    draft: (String, usize),
}

impl Editor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn input_batch(
        &mut self,
        input: &mut &[u8],
        output: &mut impl fmt::Write,
    ) -> Result<Option<String>, fmt::Error> {
        while let Some((&byte, rest)) = input.split_first() {
            if matches!(self.escape, Escape::Idle) && self.cursor == self.line.len() {
                let count = input
                    .iter()
                    .take(MAX_LINE - self.cursor)
                    .take_while(|&&value| matches!(value, b' '..=b'~'))
                    .count();
                if count > 0 {
                    let text = core::str::from_utf8(&input[..count]).map_err(|_| fmt::Error)?;
                    self.after_cr = false;
                    self.line.push_str(text);
                    self.cursor += count;
                    *input = &input[count..];
                    output.write_str(text)?;
                    continue;
                }
            }
            *input = rest;
            if let Some(line) = self.input(byte, output)? {
                return Ok(Some(line));
            }
        }
        Ok(None)
    }

    /// The caller prints the initial prompt and a new prompt after each submission.
    pub fn input(
        &mut self,
        byte: u8,
        output: &mut impl fmt::Write,
    ) -> Result<Option<String>, fmt::Error> {
        let after_cr = mem::take(&mut self.after_cr);
        if after_cr && byte == b'\n' {
            return Ok(None);
        }
        use Escape::*;
        match (mem::take(&mut self.escape), byte) {
            (_, b'\r' | b'\n') => {
                output.write_str("\r\n")?;
                self.after_cr = byte == b'\r';
                self.cursor = 0;
                self.depth = 0;
                self.draft = Default::default();
                let line = mem::take(&mut self.line);
                if !line.trim().is_empty() && self.history.back() != Some(&line) {
                    if self.history.len() == MAX_HISTORY {
                        self.history.pop_front();
                    }
                    self.history.push_back(line.clone());
                }
                return Ok(Some(line));
            }
            (_, 0x1b) => self.escape = Esc,
            (Esc, b'[' | b'O') => self.escape = Csi,
            (Csi, b'3') => self.escape = Delete,
            (Delete, b'~') if self.cursor < self.line.len() => {
                self.line.remove(self.cursor);
                self.redraw(output)?;
            }
            // Consume unsupported CSI parameters through the final byte without buffering.
            (Csi | Delete | Skip, 0x20..=0x3f) => self.escape = Skip,
            (Csi, b'A') if self.depth < self.history.len() => {
                self.recall(self.depth + 1);
                self.redraw(output)?;
            }
            (Csi, b'B') if self.depth > 0 => {
                self.recall(self.depth - 1);
                self.redraw(output)?;
            }
            (Csi, b'D') if self.cursor > 0 => {
                self.cursor -= 1;
                output.write_str("\x1b[D")?;
            }
            (Csi, b'C') if self.cursor < self.line.len() => {
                self.cursor += 1;
                output.write_str("\x1b[C")?;
            }
            (Csi, b'H') | (Idle, 0x01) => {
                self.cursor = 0;
                self.redraw(output)?;
            }
            (Csi, b'F') | (Idle, 0x05) => {
                self.cursor = self.line.len();
                self.redraw(output)?;
            }
            (Idle, 0x08 | 0x7f) if self.cursor > 0 => {
                self.cursor -= 1;
                self.line.remove(self.cursor);
                self.redraw(output)?;
            }
            (Idle, b' '..=b'~') => {
                if self.line.len() == MAX_LINE {
                    output.write_char('\x07')?;
                    return Ok(None);
                }
                self.line.insert(self.cursor, byte as char);
                self.cursor += 1;
                if self.cursor == self.line.len() {
                    output.write_char(byte as char)?;
                } else {
                    self.redraw(output)?;
                }
            }
            _ => {}
        }
        Ok(None)
    }

    fn recall(&mut self, depth: usize) {
        if self.depth == 0 {
            self.draft = (mem::take(&mut self.line), self.cursor);
        }
        self.depth = depth;
        if depth == 0 {
            (self.line, self.cursor) = mem::take(&mut self.draft);
        } else {
            self.line
                .clone_from(&self.history[self.history.len() - depth]);
            self.cursor = self.line.len();
        }
    }

    fn redraw(&self, output: &mut impl fmt::Write) -> fmt::Result {
        write!(output, "\rash> {}\x1b[K", self.line)?;
        let back = self.line.len() - self.cursor;
        if back != 0 {
            write!(output, "\x1b[{back}D")?;
        }
        Ok(())
    }
}
