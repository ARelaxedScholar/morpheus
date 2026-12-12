//! A small VT100/xterm screen model used to assert what the *rendered*
//! terminal actually shows.
//!
//! This is deliberately not a full terminal emulator: it understands the
//! subset Ratatui and crossterm emit (cursor addressing, erases, scrolling,
//! deferred wrap, OSC strings, SGR). Attributes are ignored — tests assert on
//! text, never on color.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Esc,
    EscSkip,
    Csi,
    Osc,
    OscEsc,
}

#[derive(Debug, Clone)]
pub struct Screen {
    rows: usize,
    cols: usize,
    grid: Vec<Vec<char>>,
    row: usize,
    col: usize,
    pending_wrap: bool,
    saved: (usize, usize),
    state: State,
    params: String,
    utf8: Vec<u8>,
    /// Set when malformed UTF-8 was replaced; the tests treat that as a
    /// rendering bug rather than silently ignoring it.
    pub invalid_utf8: bool,
}

impl Screen {
    pub fn new(rows: u16, cols: u16) -> Self {
        let rows = (rows as usize).max(2);
        let cols = (cols as usize).max(2);
        Self {
            rows,
            cols,
            grid: vec![vec![' '; cols]; rows],
            row: 0,
            col: 0,
            pending_wrap: false,
            saved: (0, 0),
            state: State::Ground,
            params: String::new(),
            utf8: Vec::new(),
            invalid_utf8: false,
        }
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let rows = (rows as usize).max(2);
        let cols = (cols as usize).max(2);
        if rows == self.rows && cols == self.cols {
            return;
        }
        let mut next = vec![vec![' '; cols]; rows];
        for (r, line) in next.iter_mut().enumerate().take(rows.min(self.rows)) {
            let copy = cols.min(self.cols);
            line[..copy].clone_from_slice(&self.grid[r][..copy]);
        }
        self.grid = next;
        self.rows = rows;
        self.cols = cols;
        self.row = self.row.min(rows - 1);
        self.col = self.col.min(cols - 1);
        self.pending_wrap = false;
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        let mut buf = std::mem::take(&mut self.utf8);
        buf.extend_from_slice(bytes);
        let mut i = 0usize;
        while i < buf.len() {
            match std::str::from_utf8(&buf[i..]) {
                Ok(text) => {
                    for ch in text.chars() {
                        self.process_char(ch);
                    }
                    i = buf.len();
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0 {
                        if let Ok(text) = std::str::from_utf8(&buf[i..i + valid]) {
                            for ch in text.chars() {
                                self.process_char(ch);
                            }
                        }
                        i += valid;
                    }
                    match error.error_len() {
                        Some(len) => {
                            self.invalid_utf8 = true;
                            self.process_char('\u{FFFD}');
                            i += len;
                        }
                        None => break,
                    }
                }
            }
        }
        self.utf8 = buf.split_off(i.min(buf.len()));
    }

    fn blank(&self) -> Vec<char> {
        vec![' '; self.cols]
    }

    fn line_feed(&mut self) {
        self.pending_wrap = false;
        if self.row + 1 >= self.rows {
            self.grid.remove(0);
            let blank = self.blank();
            self.grid.push(blank);
        } else {
            self.row += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.pending_wrap = false;
        if self.row == 0 {
            let blank = self.blank();
            self.grid.insert(0, blank);
            self.grid.truncate(self.rows);
        } else {
            self.row -= 1;
        }
    }

    fn clear_line(&mut self, mode: u64) {
        match mode {
            1 => {
                for c in 0..=self.col.min(self.cols - 1) {
                    self.grid[self.row][c] = ' ';
                }
            }
            2 => {
                for c in 0..self.cols {
                    self.grid[self.row][c] = ' ';
                }
            }
            _ => {
                for c in self.col..self.cols {
                    self.grid[self.row][c] = ' ';
                }
            }
        }
        self.pending_wrap = false;
    }

    fn clear_display(&mut self, mode: u64) {
        match mode {
            1 => {
                for r in 0..self.row {
                    for c in 0..self.cols {
                        self.grid[r][c] = ' ';
                    }
                }
                self.clear_line(1);
            }
            2 | 3 => {
                for r in 0..self.rows {
                    for c in 0..self.cols {
                        self.grid[r][c] = ' ';
                    }
                }
            }
            _ => {
                self.clear_line(0);
                for r in (self.row + 1)..self.rows {
                    for c in 0..self.cols {
                        self.grid[r][c] = ' ';
                    }
                }
            }
        }
        self.pending_wrap = false;
    }

    fn scroll_up(&mut self, n: usize) {
        for _ in 0..n.max(1) {
            self.grid.remove(0);
            let blank = self.blank();
            self.grid.push(blank);
        }
        self.pending_wrap = false;
    }

    fn scroll_down(&mut self, n: usize) {
        for _ in 0..n.max(1) {
            let blank = self.blank();
            self.grid.insert(0, blank);
            self.grid.truncate(self.rows);
        }
        self.pending_wrap = false;
    }

    fn put(&mut self, ch: char) {
        if self.pending_wrap {
            self.col = 0;
            self.line_feed();
            self.pending_wrap = false;
        }
        let width = unicode_width(ch);
        if width == 0 {
            return;
        }
        if self.col >= self.cols {
            self.col = self.cols - 1;
        }
        self.grid[self.row][self.col] = ch;
        if width == 2 && self.col + 1 < self.cols {
            self.grid[self.row][self.col + 1] = ' ';
        }
        let next = self.col + width;
        if next >= self.cols {
            self.col = self.cols - 1;
            self.pending_wrap = true;
        } else {
            self.col = next;
        }
    }

    fn process_char(&mut self, ch: char) {
        match self.state {
            State::Ground => match ch {
                '\x1b' => self.state = State::Esc,
                '\r' => {
                    self.col = 0;
                    self.pending_wrap = false;
                }
                '\n' | '\x0b' | '\x0c' => self.line_feed(),
                '\x08' => {
                    self.pending_wrap = false;
                    self.col = self.col.saturating_sub(1);
                }
                '\t' => {
                    self.pending_wrap = false;
                    let next = (self.col / 8 + 1) * 8;
                    self.col = next.min(self.cols - 1);
                }
                '\x07' => {}
                ch if (ch as u32) < 0x20 || ch == '\x7f' => {}
                ch => self.put(ch),
            },
            State::Esc => match ch {
                '[' => {
                    self.params.clear();
                    self.state = State::Csi;
                }
                ']' => {
                    self.state = State::Osc;
                }
                '(' | ')' | '*' | '+' | '-' | '.' | '/' => {
                    self.state = State::EscSkip;
                }
                '7' => {
                    self.saved = (self.row, self.col);
                    self.state = State::Ground;
                }
                '8' => {
                    self.row = self.saved.0.min(self.rows - 1);
                    self.col = self.saved.1.min(self.cols - 1);
                    self.state = State::Ground;
                }
                'D' => {
                    self.line_feed();
                    self.state = State::Ground;
                }
                'E' => {
                    self.col = 0;
                    self.line_feed();
                    self.state = State::Ground;
                }
                'M' => {
                    self.reverse_index();
                    self.state = State::Ground;
                }
                '=' | '>' | 'c' | '\\' => self.state = State::Ground,
                _ => self.state = State::Ground,
            },
            State::EscSkip => self.state = State::Ground,
            State::Osc => match ch {
                '\x07' => self.state = State::Ground,
                '\x1b' => self.state = State::OscEsc,
                _ => {}
            },
            State::OscEsc => match ch {
                '\\' => self.state = State::Ground,
                '\x1b' => {}
                _ => self.state = State::Osc,
            },
            State::Csi => {
                if (ch as u32) < 0x20 {
                    return;
                }
                if ('\x40'..='\x7e').contains(&ch) {
                    self.execute_csi(ch);
                    self.state = State::Ground;
                } else {
                    self.params.push(ch);
                }
            }
        }
    }

    fn execute_csi(&mut self, final_byte: char) {
        // Private markers (? > !) are kept in `params`; strip them and parse
        // numeric arguments, treating blank arguments as their ECMA defaults.
        let raw = self.params.trim_start_matches(['?', '>', '!', '=']);
        let private = self.params.len() != raw.len();
        let numbers: Vec<Option<u64>> = if raw.is_empty() {
            Vec::new()
        } else {
            raw.split(';')
                .map(|part| {
                    let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if digits.is_empty() {
                        None
                    } else {
                        digits.parse().ok()
                    }
                })
                .collect()
        };
        let arg = |index: usize, default: u64| -> u64 {
            numbers
                .get(index)
                .copied()
                .flatten()
                .filter(|value| *value != 0)
                .unwrap_or(default)
        };
        match final_byte {
            'H' | 'f' => {
                self.row = (arg(0, 1) as usize - 1).min(self.rows - 1);
                self.col = (arg(1, 1) as usize - 1).min(self.cols - 1);
                self.pending_wrap = false;
            }
            'A' => {
                self.row = self.row.saturating_sub(arg(0, 1) as usize);
                self.pending_wrap = false;
            }
            'B' => {
                self.row = (self.row + arg(0, 1) as usize).min(self.rows - 1);
                self.pending_wrap = false;
            }
            'C' => {
                self.col = (self.col + arg(0, 1) as usize).min(self.cols - 1);
                self.pending_wrap = false;
            }
            'D' => {
                self.col = self.col.saturating_sub(arg(0, 1) as usize);
                self.pending_wrap = false;
            }
            'E' => {
                self.row = (self.row + arg(0, 1) as usize).min(self.rows - 1);
                self.col = 0;
                self.pending_wrap = false;
            }
            'F' => {
                self.row = self.row.saturating_sub(arg(0, 1) as usize);
                self.col = 0;
                self.pending_wrap = false;
            }
            'G' => {
                self.col = (arg(0, 1) as usize - 1).min(self.cols - 1);
                self.pending_wrap = false;
            }
            'd' => {
                self.row = (arg(0, 1) as usize - 1).min(self.rows - 1);
                self.pending_wrap = false;
            }
            'J' => self.clear_display(numbers.first().copied().flatten().unwrap_or(0)),
            'K' => self.clear_line(numbers.first().copied().flatten().unwrap_or(0)),
            'S' => self.scroll_up(arg(0, 1) as usize),
            'T' => self.scroll_down(arg(0, 1) as usize),
            'M' => {
                for _ in 0..arg(0, 1) {
                    self.grid.remove(self.row);
                    let blank = self.blank();
                    self.grid.insert(self.row, blank);
                }
            }
            'L' => {
                for _ in 0..arg(0, 1) {
                    let blank = self.blank();
                    self.grid.insert(self.row, blank);
                    self.grid.truncate(self.rows);
                }
            }
            'P' => {
                let count = (arg(0, 1) as usize).min(self.cols - self.col);
                for _ in 0..count {
                    self.grid[self.row].remove(self.col);
                    self.grid[self.row].push(' ');
                }
            }
            '@' => {
                let count = (arg(0, 1) as usize).min(self.cols - self.col);
                for _ in 0..count {
                    self.grid[self.row].insert(self.col, ' ');
                    self.grid[self.row].truncate(self.cols);
                }
            }
            'X' => {
                let count = (arg(0, 1) as usize).min(self.cols - self.col);
                for c in self.col..self.col + count {
                    self.grid[self.row][c] = ' ';
                }
                self.pending_wrap = false;
            }
            // SGR (m), modes (h/l), scrolling regions (r), queries (n), window
            // ops (t), cursor style (q) and other decoration carry no text.
            _ => {
                let _ = private;
            }
        }
    }

    /// Every row, right-trimmed. This is what the operator sees.
    pub fn text(&self) -> String {
        self.grid
            .iter()
            .map(|row| {
                let line: String = row.iter().collect();
                line.trim_end().to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Match whitespace-insensitively so a marker split across a wrap (or a
    /// layout that inserts padding) still matches exactly once.
    pub fn contains(&self, needle: &str) -> bool {
        let hay = strip_ws(&self.text());
        hay.contains(&strip_ws(needle))
    }

    pub fn cursor(&self) -> (usize, usize) {
        (self.row, self.col)
    }
}

fn strip_ws(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_whitespace()).collect()
}

/// Approximate display width for the characters Ratatui emits here.
fn unicode_width(ch: char) -> usize {
    match ch as u32 {
        0x1100..=0x115F
        | 0x2E80..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1FAFF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_erases_and_wraps_like_a_terminal() {
        let mut screen = Screen::new(4, 20);
        screen.feed(b"hello\r\nworld");
        assert!(screen.text().starts_with("hello\nworld"));
        // Cursor addressing overwrites in place.
        screen.feed(b"\x1b[1;1HHELLO");
        assert!(screen.text().starts_with("HELLO"));
        // Erase line, then write.
        screen.feed(b"\x1b[2K\x1b[2;1Hzero");
        let text = screen.text();
        assert!(text.contains("zero"));
        // Long line wraps and is still visible.
        let mut narrow = Screen::new(3, 10);
        narrow.feed(b"0123456789abcde");
        assert!(narrow.text().starts_with("0123456789\nabcde"));
        // OSC title sequences vanish.
        let mut osc = Screen::new(2, 20);
        osc.feed(b"\x1b]0;title\x07ok");
        assert!(osc.text().starts_with("ok"));
        assert!(!osc.text().contains("title"));
        // Scrolling keeps the newest line.
        let mut scroll = Screen::new(2, 20);
        scroll.feed(b"one\ntwo\nthree");
        let text = scroll.text();
        assert!(text.contains("two"));
        assert!(text.contains("three"));
        assert!(!text.contains("one"));
    }

    #[test]
    fn ansi_color_and_private_modes_are_transparent() {
        let mut screen = Screen::new(3, 30);
        screen.feed(b"\x1b[?1049h\x1b[1;38;5;208mred\x1b[0m plain");
        let text = screen.text();
        assert!(text.starts_with("red plain"), "{text:?}");
    }
}
