//! In-modal pseudo-terminal (PTY) runner and lightweight VT100/ANSI screen
//! buffer for Morpheus's walled-garden `/auth` and `/login` experience.
//!
//! Instead of tearing down the alternate screen and handing the user's raw
//! terminal to external CLIs (`agy acp --login`, `claude auth login`,
//! `codex login`, `pi auth login`, `opencode auth login`, `reasonix login`),
//! Morpheus spawns the login command inside a managed PTY on a background
//! thread, renders its terminal output inside a themed Ratatui pane, extracts
//! OAuth URLs and device codes for one-click open/copy, forwards keystrokes
//! and pasted auth codes directly to the child, and cancels cleanly on `Esc`
//! or `Ctrl+C` without ever sending `SIGINT` to Morpheus itself.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Single terminal cell in [`MiniTerminal`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct Cell {
    ch: char,
    fg: Option<Color>,
    bg: Option<Color>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    reverse: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            fg: None,
            bg: None,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            reverse: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseState {
    Ground,
    Esc,
    EscCharset,
    Csi,
    Osc,
    OscEsc,
}

/// Lightweight VT100/ANSI terminal emulator sized to fit inside Morpheus's
/// `/auth` modal.
pub struct MiniTerminal {
    rows: usize,
    cols: usize,
    grid: Vec<Vec<Cell>>,
    alt_grid: Option<Vec<Vec<Cell>>>,
    alt_cursor: Option<(usize, usize)>,
    row: usize,
    col: usize,
    pending_wrap: bool,
    cursor_visible: bool,
    saved_cursor: (usize, usize),
    cur_fg: Option<Color>,
    cur_bg: Option<Color>,
    cur_bold: bool,
    cur_dim: bool,
    cur_italic: bool,
    cur_underline: bool,
    cur_reverse: bool,
    state: ParseState,
    csi_buf: String,
    osc_buf: String,
    utf8_buf: Vec<u8>,
    osc_urls: Vec<String>,
    /// Recent scrollback lines so URLs that scrolled off top of a short modal
    /// remain discoverable for `[Ctrl+O] Open` and `[Ctrl+Y] Copy`.
    scrollback: VecDeque<String>,
}

impl MiniTerminal {
    pub fn new(rows: u16, cols: u16) -> Self {
        let rows = (rows as usize).max(4);
        let cols = (cols as usize).max(20);
        Self {
            rows,
            cols,
            grid: vec![vec![Cell::default(); cols]; rows],
            alt_grid: None,
            alt_cursor: None,
            row: 0,
            col: 0,
            pending_wrap: false,
            cursor_visible: true,
            saved_cursor: (0, 0),
            cur_fg: None,
            cur_bg: None,
            cur_bold: false,
            cur_dim: false,
            cur_italic: false,
            cur_underline: false,
            cur_reverse: false,
            state: ParseState::Ground,
            csi_buf: String::new(),
            osc_buf: String::new(),
            utf8_buf: Vec::new(),
            osc_urls: Vec::new(),
            scrollback: VecDeque::new(),
        }
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let new_rows = (rows as usize).max(4);
        let new_cols = (cols as usize).max(20);
        if new_rows == self.rows && new_cols == self.cols {
            return;
        }
        let mut next = vec![vec![Cell::default(); new_cols]; new_rows];
        let copy_rows = self.rows.min(new_rows);
        let copy_cols = self.cols.min(new_cols);
        for r in 0..copy_rows {
            next[r][..copy_cols].clone_from_slice(&self.grid[r][..copy_cols]);
        }
        self.grid = next;
        self.rows = new_rows;
        self.cols = new_cols;
        self.row = self.row.min(new_rows - 1);
        self.col = self.col.min(new_cols - 1);
        self.pending_wrap = false;
    }

    /// Feed raw bytes from the PTY master into the terminal state machine.
    pub fn feed(&mut self, bytes: &[u8]) {
        let mut buf = std::mem::take(&mut self.utf8_buf);
        buf.extend_from_slice(bytes);
        let mut i = 0usize;
        while i < buf.len() {
            let slice = &buf[i..];
            match std::str::from_utf8(slice) {
                Ok(valid) => {
                    for ch in valid.chars() {
                        self.process_char(ch);
                    }
                    i = buf.len();
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        if let Ok(valid) = std::str::from_utf8(&slice[..valid_up_to]) {
                            for ch in valid.chars() {
                                self.process_char(ch);
                            }
                        }
                        i += valid_up_to;
                    }
                    if let Some(err_len) = err.error_len() {
                        self.process_char('\u{FFFD}');
                        i += err_len;
                    } else {
                        // Incomplete multi-byte UTF-8 sequence at tail; wait for more bytes.
                        break;
                    }
                }
            }
        }
        if i > 0 {
            buf.drain(..i);
        }
        self.utf8_buf = buf;
    }

    fn process_char(&mut self, ch: char) {
        match self.state {
            ParseState::Ground => match ch {
                '\x1b' => self.state = ParseState::Esc,
                '\r' => {
                    self.col = 0;
                    self.pending_wrap = false;
                }
                '\n' | '\x0b' | '\x0c' => {
                    self.line_feed();
                }
                '\x08' => {
                    self.pending_wrap = false;
                    self.col = self.col.saturating_sub(1);
                }
                '\t' => {
                    self.pending_wrap = false;
                    let next_tab = ((self.col / 8) + 1) * 8;
                    self.col = next_tab.min(self.cols - 1);
                }
                '\x07' | '\x00' => {}
                c if c.is_control() => {}
                c => self.put_char(c),
            },
            ParseState::Esc => match ch {
                '[' => {
                    self.csi_buf.clear();
                    self.state = ParseState::Csi;
                }
                ']' => {
                    self.osc_buf.clear();
                    self.state = ParseState::Osc;
                }
                '(' | ')' | '*' | '+' => {
                    self.state = ParseState::EscCharset;
                }
                '7' => {
                    self.saved_cursor = (self.row, self.col);
                    self.state = ParseState::Ground;
                }
                '8' => {
                    self.row = self.saved_cursor.0.min(self.rows - 1);
                    self.col = self.saved_cursor.1.min(self.cols - 1);
                    self.pending_wrap = false;
                    self.state = ParseState::Ground;
                }
                'M' => {
                    if self.row == 0 {
                        self.scroll_down(1);
                    } else {
                        self.row -= 1;
                    }
                    self.state = ParseState::Ground;
                }
                'c' => {
                    self.reset();
                }
                _ => {
                    self.state = ParseState::Ground;
                }
            },
            ParseState::EscCharset => {
                self.state = ParseState::Ground;
            }
            ParseState::Csi => {
                let b = ch as u32;
                if (0x40..=0x7E).contains(&b) {
                    let params = std::mem::take(&mut self.csi_buf);
                    self.state = ParseState::Ground;
                    self.dispatch_csi(&params, ch);
                } else {
                    if self.csi_buf.len() < 128 {
                        self.csi_buf.push(ch);
                    }
                }
            }
            ParseState::Osc => match ch {
                '\x07' => {
                    let payload = std::mem::take(&mut self.osc_buf);
                    self.state = ParseState::Ground;
                    self.dispatch_osc(&payload);
                }
                '\x1b' => {
                    self.state = ParseState::OscEsc;
                }
                c => {
                    if self.osc_buf.len() < 2048 {
                        self.osc_buf.push(c);
                    }
                }
            },
            ParseState::OscEsc => {
                if ch == '\\' {
                    let payload = std::mem::take(&mut self.osc_buf);
                    self.state = ParseState::Ground;
                    self.dispatch_osc(&payload);
                } else {
                    self.state = ParseState::Ground;
                }
            }
        }
    }

    fn reset(&mut self) {
        self.grid = vec![vec![Cell::default(); self.cols]; self.rows];
        self.alt_grid = None;
        self.alt_cursor = None;
        self.row = 0;
        self.col = 0;
        self.pending_wrap = false;
        self.cursor_visible = true;
        self.reset_sgr();
        self.state = ParseState::Ground;
    }

    fn reset_sgr(&mut self) {
        self.cur_fg = None;
        self.cur_bg = None;
        self.cur_bold = false;
        self.cur_dim = false;
        self.cur_italic = false;
        self.cur_underline = false;
        self.cur_reverse = false;
    }

    fn put_char(&mut self, ch: char) {
        if self.pending_wrap {
            self.pending_wrap = false;
            self.col = 0;
            self.line_feed();
        }
        if self.row < self.rows && self.col < self.cols {
            self.grid[self.row][self.col] = Cell {
                ch,
                fg: self.cur_fg,
                bg: self.cur_bg,
                bold: self.cur_bold,
                dim: self.cur_dim,
                italic: self.cur_italic,
                underline: self.cur_underline,
                reverse: self.cur_reverse,
            };
        }
        if self.col + 1 >= self.cols {
            self.pending_wrap = true;
        } else {
            self.col += 1;
        }
    }

    fn line_feed(&mut self) {
        self.pending_wrap = false;
        if self.row + 1 >= self.rows {
            self.scroll_up(1);
        } else {
            self.row += 1;
        }
    }

    fn scroll_up(&mut self, count: usize) {
        let n = count.min(self.rows);
        for _ in 0..n {
            if !self.grid.is_empty() {
                let top = self.grid.remove(0);
                let line: String = top.iter().map(|c| c.ch).collect();
                let trimmed = line.trim_end().to_string();
                if !trimmed.is_empty() {
                    self.scrollback.push_back(trimmed);
                    while self.scrollback.len() > 200 {
                        self.scrollback.pop_front();
                    }
                }
                self.grid.push(vec![Cell::default(); self.cols]);
            }
        }
    }

    fn scroll_down(&mut self, count: usize) {
        let n = count.min(self.rows);
        for _ in 0..n {
            if !self.grid.is_empty() {
                self.grid.pop();
                self.grid.insert(0, vec![Cell::default(); self.cols]);
            }
        }
    }

    fn dispatch_osc(&mut self, payload: &str) {
        // OSC 8 ; params ; uri
        if let Some(rest) = payload.strip_prefix("8;") {
            if let Some((_, uri)) = rest.split_once(';') {
                let uri = uri.trim();
                if (uri.starts_with("https://") || uri.starts_with("http://"))
                    && !self.osc_urls.iter().any(|u| u == uri)
                {
                    self.osc_urls.push(uri.to_string());
                }
            }
        }
    }

    fn dispatch_csi(&mut self, params: &str, final_ch: char) {
        let is_private = params.starts_with('?');
        let clean = params.trim_start_matches(['?', '>', '!']);
        let nums: Vec<usize> = if clean.is_empty() {
            Vec::new()
        } else {
            clean
                .split(';')
                .map(|part| part.parse::<usize>().unwrap_or(0))
                .collect()
        };
        let p0 = nums.first().copied().unwrap_or(0);
        let p1 = nums.get(1).copied().unwrap_or(0);

        if is_private {
            match final_ch {
                'h' => {
                    for &mode in &nums {
                        match mode {
                            25 => self.cursor_visible = true,
                            47 | 1047 | 1049 if self.alt_grid.is_none() => {
                                self.alt_grid = Some(std::mem::replace(
                                    &mut self.grid,
                                    vec![vec![Cell::default(); self.cols]; self.rows],
                                ));
                                self.alt_cursor = Some((self.row, self.col));
                                self.row = 0;
                                self.col = 0;
                                self.pending_wrap = false;
                            }
                            _ => {}
                        }
                    }
                }
                'l' => {
                    for &mode in &nums {
                        match mode {
                            25 => self.cursor_visible = false,
                            47 | 1047 | 1049 => {
                                if let Some(prev) = self.alt_grid.take() {
                                    self.grid = prev;
                                    if let Some((r, c)) = self.alt_cursor.take() {
                                        self.row = r.min(self.rows - 1);
                                        self.col = c.min(self.cols - 1);
                                    }
                                    self.pending_wrap = false;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        match final_ch {
            'A' => {
                self.pending_wrap = false;
                self.row = self.row.saturating_sub(p0.max(1));
            }
            'B' => {
                self.pending_wrap = false;
                self.row = (self.row + p0.max(1)).min(self.rows - 1);
            }
            'C' => {
                self.pending_wrap = false;
                self.col = (self.col + p0.max(1)).min(self.cols - 1);
            }
            'D' => {
                self.pending_wrap = false;
                self.col = self.col.saturating_sub(p0.max(1));
            }
            'E' => {
                self.pending_wrap = false;
                self.row = (self.row + p0.max(1)).min(self.rows - 1);
                self.col = 0;
            }
            'F' => {
                self.pending_wrap = false;
                self.row = self.row.saturating_sub(p0.max(1));
                self.col = 0;
            }
            'G' => {
                self.pending_wrap = false;
                self.col = p0.max(1).saturating_sub(1).min(self.cols - 1);
            }
            'H' | 'f' => {
                self.pending_wrap = false;
                self.row = p0.max(1).saturating_sub(1).min(self.rows - 1);
                self.col = p1.max(1).saturating_sub(1).min(self.cols - 1);
            }
            'J' => {
                self.pending_wrap = false;
                match p0 {
                    0 => {
                        for c in self.col..self.cols {
                            self.grid[self.row][c] = Cell::default();
                        }
                        for r in (self.row + 1)..self.rows {
                            self.grid[r].fill(Cell::default());
                        }
                    }
                    1 => {
                        for r in 0..self.row {
                            self.grid[r].fill(Cell::default());
                        }
                        for c in 0..=self.col.min(self.cols - 1) {
                            self.grid[self.row][c] = Cell::default();
                        }
                    }
                    2 | 3 => {
                        for r in 0..self.rows {
                            self.grid[r].fill(Cell::default());
                        }
                    }
                    _ => {}
                }
            }
            'K' => {
                self.pending_wrap = false;
                match p0 {
                    0 => {
                        for c in self.col..self.cols {
                            self.grid[self.row][c] = Cell::default();
                        }
                    }
                    1 => {
                        for c in 0..=self.col.min(self.cols - 1) {
                            self.grid[self.row][c] = Cell::default();
                        }
                    }
                    2 => {
                        self.grid[self.row].fill(Cell::default());
                    }
                    _ => {}
                }
            }
            'L' => {
                let n = p0.max(1).min(self.rows - self.row);
                for _ in 0..n {
                    self.grid.pop();
                    self.grid.insert(self.row, vec![Cell::default(); self.cols]);
                }
            }
            'M' => {
                let n = p0.max(1).min(self.rows - self.row);
                for _ in 0..n {
                    self.grid.remove(self.row);
                    self.grid.push(vec![Cell::default(); self.cols]);
                }
            }
            'P' => {
                let n = p0.max(1).min(self.cols - self.col);
                let row = &mut self.grid[self.row];
                row.drain(self.col..(self.col + n));
                row.resize(self.cols, Cell::default());
            }
            '@' => {
                let n = p0.max(1).min(self.cols - self.col);
                let row = &mut self.grid[self.row];
                for _ in 0..n {
                    row.insert(self.col, Cell::default());
                    row.pop();
                }
            }
            'S' => self.scroll_up(p0.max(1)),
            'T' => self.scroll_down(p0.max(1)),
            's' => self.saved_cursor = (self.row, self.col),
            'u' => {
                self.row = self.saved_cursor.0.min(self.rows - 1);
                self.col = self.saved_cursor.1.min(self.cols - 1);
                self.pending_wrap = false;
            }
            'm' => self.apply_sgr(&nums),
            _ => {}
        }
    }

    fn apply_sgr(&mut self, nums: &[usize]) {
        if nums.is_empty() {
            self.reset_sgr();
            return;
        }
        let mut i = 0usize;
        while i < nums.len() {
            match nums[i] {
                0 => self.reset_sgr(),
                1 => self.cur_bold = true,
                2 => self.cur_dim = true,
                3 => self.cur_italic = true,
                4 => self.cur_underline = true,
                7 => self.cur_reverse = true,
                22 => {
                    self.cur_bold = false;
                    self.cur_dim = false;
                }
                23 => self.cur_italic = false,
                24 => self.cur_underline = false,
                27 => self.cur_reverse = false,
                30..=37 => self.cur_fg = Some(ansi_basic_color(nums[i] - 30, false)),
                39 => self.cur_fg = None,
                40..=47 => self.cur_bg = Some(ansi_basic_color(nums[i] - 40, false)),
                49 => self.cur_bg = None,
                90..=97 => self.cur_fg = Some(ansi_basic_color(nums[i] - 90, true)),
                100..=107 => self.cur_bg = Some(ansi_basic_color(nums[i] - 100, true)),
                38 | 48 => {
                    let is_fg = nums[i] == 38;
                    if i + 2 < nums.len() && nums[i + 1] == 5 {
                        let c = Color::Indexed(nums[i + 2].min(255) as u8);
                        if is_fg {
                            self.cur_fg = Some(c);
                        } else {
                            self.cur_bg = Some(c);
                        }
                        i += 2;
                    } else if i + 4 < nums.len() && nums[i + 1] == 2 {
                        let c = Color::Rgb(
                            nums[i + 2].min(255) as u8,
                            nums[i + 3].min(255) as u8,
                            nums[i + 4].min(255) as u8,
                        );
                        if is_fg {
                            self.cur_fg = Some(c);
                        } else {
                            self.cur_bg = Some(c);
                        }
                        i += 4;
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    pub fn cursor(&self) -> (u16, u16, bool) {
        (self.row as u16, self.col as u16, self.cursor_visible)
    }

    /// Plain text lines of the visible screen (trimmed on the right).
    pub fn plain_lines(&self) -> Vec<String> {
        self.grid
            .iter()
            .map(|row| {
                let s: String = row.iter().map(|c| c.ch).collect();
                s.trim_end().to_string()
            })
            .collect()
    }

    /// Render the visible screen into Ratatui `Line`s using Morpheus's default
    /// foreground and surface background colors.
    pub fn render_lines(&self, default_fg: Color, default_bg: Color) -> Vec<Line<'static>> {
        self.grid
            .iter()
            .map(|row| {
                let mut spans: Vec<Span<'static>> = Vec::new();
                let mut buf = String::new();
                let mut active_style: Option<Style> = None;

                for cell in row {
                    let (mut fg, mut bg) = (
                        cell.fg.unwrap_or(default_fg),
                        cell.bg.unwrap_or(default_bg),
                    );
                    if cell.reverse {
                        std::mem::swap(&mut fg, &mut bg);
                    }
                    let mut style = Style::default().fg(fg).bg(bg);
                    if cell.bold {
                        style = style.add_modifier(Modifier::BOLD);
                    }
                    if cell.dim {
                        style = style.add_modifier(Modifier::DIM);
                    }
                    if cell.italic {
                        style = style.add_modifier(Modifier::ITALIC);
                    }
                    if cell.underline {
                        style = style.add_modifier(Modifier::UNDERLINED);
                    }
                    if active_style == Some(style) {
                        buf.push(cell.ch);
                    } else {
                        if !buf.is_empty() {
                            if let Some(st) = active_style {
                                spans.push(Span::styled(std::mem::take(&mut buf), st));
                            }
                        }
                        active_style = Some(style);
                        buf.push(cell.ch);
                    }
                }
                if !buf.is_empty() {
                    if let Some(st) = active_style {
                        spans.push(Span::styled(buf, st));
                    }
                }
                Line::from(spans)
            })
            .collect()
    }

    /// Extract OAuth / login URLs from OSC-8 links and rendered text, joining
    /// URLs that wrapped across the terminal's right margin.
    pub fn detected_urls(&self) -> Vec<String> {
        let mut urls = self.osc_urls.clone();
        let mut all_lines: Vec<String> = self.scrollback.iter().cloned().collect();
        for row in &self.grid {
            let raw: String = row.iter().map(|c| c.ch).collect();
            all_lines.push(raw.trim_end().to_string());
        }
        for url in extract_urls_from_lines(&all_lines, self.cols) {
            if !urls.iter().any(|u| u == &url) {
                urls.push(url);
            }
        }
        urls
    }

    /// Detect a short OAuth device-auth code (e.g. `ABCD-1234`) when the CLI
    /// asks the user to enter a verification code.
    pub fn detected_device_code(&self) -> Option<String> {
        let mut all_lines: Vec<String> = self.scrollback.iter().cloned().collect();
        all_lines.extend(self.plain_lines());
        extract_device_code(&all_lines)
    }
}

fn ansi_basic_color(idx: usize, bright: bool) -> Color {
    match (idx, bright) {
        (0, false) => Color::Black,
        (1, false) => Color::Red,
        (2, false) => Color::Green,
        (3, false) => Color::Yellow,
        (4, false) => Color::Blue,
        (5, false) => Color::Magenta,
        (6, false) => Color::Cyan,
        (7, false) => Color::Gray,
        (0, true) => Color::DarkGray,
        (1, true) => Color::LightRed,
        (2, true) => Color::LightGreen,
        (3, true) => Color::LightYellow,
        (4, true) => Color::LightBlue,
        (5, true) => Color::LightMagenta,
        (6, true) => Color::LightCyan,
        (7, true) => Color::White,
        _ => Color::Reset,
    }
}

fn is_url_char(ch: char) -> bool {
    ch.is_ascii_graphic() && !matches!(ch, '"' | '\'' | '<' | '>' | '`' | '{' | '}' | '|')
}

fn trim_url_trailing_punct(url: &str) -> &str {
    url.trim_end_matches(['.', ',', ';', ':', ')', ']', '!', '?'])
}

/// Extract URLs from terminal lines, stitching together URLs that wrapped at
/// the right margin (`cols`) without whitespace.
pub fn extract_urls_from_lines(lines: &[String], cols: usize) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = &lines[i];
        let mut search_from = 0usize;
        while search_from < line.len() {
            let rest = &line[search_from..];
            let next_https = rest.find("https://");
            let next_http = rest.find("http://");
            let offset = match (next_https, next_http) {
                (Some(a), Some(b)) => a.min(b),
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => break,
            };
            let start = search_from + offset;
            let tail = &line[start..];
            let end_rel = tail
                .find(|c: char| !is_url_char(c))
                .unwrap_or(tail.len());
            let mut url = tail[..end_rel].to_string();
            let hit_eol = start + end_rel == line.len();
            search_from = start + end_rel;

            // If the URL ran all the way to the right margin (or within 2 cols
            // of `cols` for wide-char / soft-wrap boundaries), continue onto
            // subsequent non-indented lines until whitespace or a short line.
            if hit_eol && line.chars().count() >= cols.saturating_sub(2) {
                let mut next_i = i + 1;
                while next_i < lines.len() {
                    let cont = &lines[next_i];
                    if cont.is_empty()
                        || cont.starts_with(char::is_whitespace)
                        || cont.starts_with("http://")
                        || cont.starts_with("https://")
                    {
                        break;
                    }
                    let cont_end = cont
                        .find(|c: char| !is_url_char(c))
                        .unwrap_or(cont.len());
                    if cont_end == 0 {
                        break;
                    }
                    url.push_str(&cont[..cont_end]);
                    let cont_hit_eol = cont_end == cont.len();
                    next_i += 1;
                    if !cont_hit_eol || cont.chars().count() < cols.saturating_sub(2) {
                        break;
                    }
                }
            }

            let cleaned = trim_url_trailing_punct(&url);
            if cleaned.len() > 10 && !found.iter().any(|u| u == cleaned) {
                found.push(cleaned.to_string());
            }
        }
        i += 1;
    }
    found
}

/// Extract an OAuth device-flow user code (like `ABCD-1234` or `WXYZ-9876`)
/// when nearby lines mention entering a code.
pub fn extract_device_code(lines: &[String]) -> Option<String> {
    let joined = lines.join("\n");
    let lower = joined.to_ascii_lowercase();
    if !(lower.contains("code") || lower.contains("device") || lower.contains("verify")) {
        return None;
    }
    for line in lines.iter().rev() {
        for raw_tok in line.split_whitespace() {
            let tok = raw_tok.trim_matches(|c: char| {
                !c.is_ascii_alphanumeric() && c != '-'
            });
            if let Some((left, right)) = tok.split_once('-') {
                let valid_part = |s: &str| {
                    (3..=5).contains(&s.len())
                        && s.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                };
                if valid_part(left)
                    && valid_part(right)
                    && tok.chars().any(|c| c.is_ascii_uppercase())
                {
                    return Some(tok.to_string());
                }
            }
        }
    }
    None
}

/// Encode a crossterm `KeyEvent` into VT/xterm input bytes for the child PTY.
pub fn encode_key_for_pty(key: KeyEvent) -> Option<Vec<u8>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if ctrl {
        if let KeyCode::Char(c) = key.code {
            let lower = c.to_ascii_lowercase();
            if lower.is_ascii_lowercase() {
                let byte = (lower as u8) - b'a' + 1;
                return Some(vec![byte]);
            }
        }
    }
    let bytes = match key.code {
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::Char(c) => {
            let mut out = Vec::new();
            if alt {
                out.push(0x1b);
            }
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            out
        }
        _ => return None,
    };
    Some(bytes)
}

/// Snapshot of the embedded PTY terminal for a single Ratatui frame.
pub struct PtySnapshot {
    pub lines: Vec<Line<'static>>,
    pub cursor: (u16, u16, bool),
    pub urls: Vec<String>,
    pub device_code: Option<String>,
    pub plain_tail: String,
}

/// Status returned by [`PtyLoginSession::poll`].
pub struct PtyPollOutcome {
    pub dirty: bool,
    /// `Some(Some(code))` for normal exit, `Some(None)` for signal exit.
    pub exited: Option<Option<i32>>,
}

/// A live login CLI running inside a managed POSIX PTY.
pub struct PtyLoginSession {
    child: Child,
    master_writer: File,
    #[cfg(unix)]
    master_raw_fd: libc::c_int,
    term: Arc<Mutex<MiniTerminal>>,
    dirty: Arc<AtomicBool>,
    rows: u16,
    cols: u16,
    exited: Option<Option<i32>>,
    started_at: Instant,
}

impl PtyLoginSession {
    #[cfg(unix)]
    pub fn spawn(
        program: &str,
        args: &[String],
        cwd: &Path,
        rows: u16,
        cols: u16,
    ) -> io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::process::CommandExt;

        let rows = rows.max(6);
        let cols = cols.max(30);

        // Open POSIX PTY master.
        let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        if master_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // Wrap in File early so any error path automatically closes it.
        let master_file = unsafe { File::from_raw_fd(master_fd) };

        if unsafe { libc::grantpt(master_file.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::unlockpt(master_file.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }

        let slave_name = pty_slave_name(master_file.as_raw_fd())?;
        let slave_cstr = std::ffi::CString::new(slave_name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid pty slave path"))?;
        let slave_fd = unsafe {
            libc::open(
                slave_cstr.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if slave_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let slave_file = unsafe { File::from_raw_fd(slave_fd) };

        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            libc::ioctl(master_file.as_raw_fd(), libc::TIOCSWINSZ, &ws);
        }

        let slave_raw = slave_file.as_raw_fd();
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(cwd)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env("COLUMNS", cols.to_string())
            .env("LINES", rows.to_string());

        // SAFETY: only async-signal-safe syscalls are called inside `pre_exec`.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                let _ = libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0);
                if libc::dup2(slave_raw, 0) == -1
                    || libc::dup2(slave_raw, 1) == -1
                    || libc::dup2(slave_raw, 2) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                if slave_raw > 2 {
                    libc::close(slave_raw);
                }
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                Ok(())
            });
        }

        let child = cmd.spawn()?;
        // Close parent's copy of the slave end so EOF/EIO arrives as soon as
        // the child exits.
        drop(slave_file);

        let master_raw_fd = master_file.as_raw_fd();
        let mut master_reader = master_file.try_clone()?;
        let term = Arc::new(Mutex::new(MiniTerminal::new(rows, cols)));
        let dirty = Arc::new(AtomicBool::new(true));
        let term_bg = Arc::clone(&term);
        let dirty_bg = Arc::clone(&dirty);

        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match master_reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut guard) = term_bg.lock() {
                            guard.feed(&buf[..n]);
                        }
                        dirty_bg.store(true, Ordering::Release);
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            dirty_bg.store(true, Ordering::Release);
        });

        Ok(Self {
            child,
            master_writer: master_file,
            master_raw_fd,
            term,
            dirty,
            rows,
            cols,
            exited: None,
            started_at: Instant::now(),
        })
    }

    #[cfg(not(unix))]
    pub fn spawn(
        _program: &str,
        _args: &[String],
        _cwd: &Path,
        _rows: u16,
        _cols: u16,
    ) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "in-modal PTY login requires a Unix platform",
        ))
    }

    pub fn elapsed_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let rows = rows.max(6);
        let cols = cols.max(30);
        if rows == self.rows && cols == self.cols {
            return;
        }
        self.rows = rows;
        self.cols = cols;
        if let Ok(mut guard) = self.term.lock() {
            guard.resize(rows, cols);
        }
        #[cfg(unix)]
        {
            let ws = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            unsafe {
                libc::ioctl(self.master_raw_fd, libc::TIOCSWINSZ, &ws);
            }
        }
        self.dirty.store(true, Ordering::Release);
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) {
        if self.exited.is_some() || bytes.is_empty() {
            return;
        }
        let _ = self.master_writer.write_all(bytes);
        let _ = self.master_writer.flush();
    }

    pub fn write_key(&mut self, key: KeyEvent) {
        if let Some(bytes) = encode_key_for_pty(key) {
            self.write_bytes(&bytes);
        }
    }

    pub fn poll(&mut self) -> PtyPollOutcome {
        let mut dirty = self.dirty.swap(false, Ordering::AcqRel);
        if self.exited.is_none() {
            if let Ok(Some(status)) = self.child.try_wait() {
                self.exited = Some(status.code());
                dirty = true;
            }
        }
        PtyPollOutcome {
            dirty,
            exited: self.exited,
        }
    }

    pub fn snapshot(&self, default_fg: Color, default_bg: Color) -> PtySnapshot {
        let guard = self.term.lock().unwrap_or_else(|e| e.into_inner());
        let lines = guard.render_lines(default_fg, default_bg);
        let cursor = guard.cursor();
        let urls = guard.detected_urls();
        let device_code = guard.detected_device_code();
        let plain_tail = guard
            .plain_lines()
            .into_iter()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or_default();
        PtySnapshot {
            lines,
            cursor,
            urls,
            device_code,
            plain_tail,
        }
    }

    /// Terminate the login child process group cleanly without affecting
    /// Morpheus.
    pub fn cancel(&mut self) {
        if self.exited.is_some() {
            return;
        }
        #[cfg(unix)]
        {
            let pid = self.child.id() as libc::pid_t;
            if pid > 0 {
                // Send SIGTERM to the child's entire session/process group first.
                unsafe {
                    libc::kill(-pid, libc::SIGTERM);
                }
                for _ in 0..10 {
                    if let Ok(Some(st)) = self.child.try_wait() {
                        self.exited = Some(st.code());
                        return;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
        }
        let _ = self.child.kill();
        if let Ok(st) = self.child.wait() {
            self.exited = Some(st.code());
        } else {
            self.exited = Some(None);
        }
    }
}

impl Drop for PtyLoginSession {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(all(unix, target_os = "linux"))]
fn pty_slave_name(master_fd: libc::c_int) -> io::Result<String> {
    let mut buf = [0 as libc::c_char; 256];
    let rc = unsafe { libc::ptsname_r(master_fd, buf.as_mut_ptr(), buf.len()) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    let cstr = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
    Ok(cstr.to_string_lossy().into_owned())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn pty_slave_name(master_fd: libc::c_int) -> io::Result<String> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ptr = unsafe { libc::ptsname(master_fd) };
    if ptr.is_null() {
        return Err(io::Error::last_os_error());
    }
    let cstr = unsafe { std::ffi::CStr::from_ptr(ptr) };
    Ok(cstr.to_string_lossy().into_owned())
}

/// Open a URL in the system's default browser without blocking the TUI.
pub fn open_url_in_browser(url: &str) -> Result<&'static str, String> {
    #[cfg(target_os = "macos")]
    let candidates: &[&str] = &["open"];
    #[cfg(not(target_os = "macos"))]
    let candidates: &[&str] = &["xdg-open", "gio"];

    for &prog in candidates {
        let mut cmd = Command::new(prog);
        if prog == "gio" {
            cmd.arg("open");
        }
        cmd.arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if cmd.spawn().is_ok() {
            return Ok(prog);
        }
    }
    Err("no browser launcher found (install xdg-open)".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mini_terminal_handles_ansi_cursor_colors_and_erase() {
        let mut term = MiniTerminal::new(6, 40);
        term.feed(b"\x1b[1;32mSign in\x1b[0m\r\nLine 2\r\n");
        let lines = term.plain_lines();
        assert_eq!(lines[0], "Sign in");
        assert_eq!(lines[1], "Line 2");

        // Overwrite line 2 using cursor-up + clear-line.
        term.feed(b"\x1b[1A\x1b[2KUpdated line 2");
        let lines = term.plain_lines();
        assert_eq!(lines[1], "Updated line 2");
    }

    #[test]
    fn url_extraction_stitches_wrapped_oauth_urls_and_osc8() {
        let mut term = MiniTerminal::new(8, 40);
        // 65-char URL wrapped across 40-col width.
        term.feed(b"Open:\r\nhttps://accounts.google.com/o/oauth2/v2/auth?client_id=abc123&scope=xyz\r\n");
        let urls = term.detected_urls();
        assert_eq!(
            urls,
            vec!["https://accounts.google.com/o/oauth2/v2/auth?client_id=abc123&scope=xyz"]
        );

        // OSC-8 hyperlink extraction.
        term.feed(b"\x1b]8;;https://claude.ai/oauth/authorize?code=1\x07Click here\x1b]8;;\x07\r\n");
        let urls = term.detected_urls();
        assert!(urls
            .iter()
            .any(|u| u == "https://claude.ai/oauth/authorize?code=1"));
    }

    #[test]
    fn device_code_extraction_finds_verification_code() {
        let lines = vec![
            "To sign in, visit https://auth.openai.com/codex/device".to_string(),
            "and enter the code: WXYZ-4829".to_string(),
        ];
        assert_eq!(extract_device_code(&lines).as_deref(), Some("WXYZ-4829"));
    }

    #[cfg(unix)]
    #[test]
    fn pty_login_session_runs_interactive_command_and_cancels_cleanly() {
        let dir = std::env::temp_dir();
        let args = vec![
            "-c".to_string(),
            "printf 'Visit https://example.com/login\\nEnter token: '; read tok; echo GOT:$tok"
                .to_string(),
        ];
        let mut sess = PtyLoginSession::spawn("sh", &args, &dir, 10, 60).unwrap();

        // Wait until prompt arrives and URL is detected.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_url = false;
        while Instant::now() < deadline {
            sess.poll();
            let snap = sess.snapshot(Color::White, Color::Black);
            if snap.urls.iter().any(|u| u == "https://example.com/login") {
                saw_url = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_url, "PTY should stream output and detect login URL");

        // Send interactive input + Enter and verify exit 0.
        sess.write_bytes(b"secret42\r");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut exit_code = None;
        while Instant::now() < deadline {
            let outcome = sess.poll();
            if let Some(code) = outcome.exited {
                exit_code = Some(code);
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(exit_code, Some(Some(0)));
        let snap = sess.snapshot(Color::White, Color::Black);
        assert!(
            snap.plain_tail.contains("GOT:secret42"),
            "unexpected tail: {}",
            snap.plain_tail
        );

        // Verify cancel terminates a long-running login without killing parent.
        let sleep_args = vec!["-c".to_string(), "sleep 30".to_string()];
        let mut sleeper = PtyLoginSession::spawn("sh", &sleep_args, &dir, 8, 40).unwrap();
        sleeper.cancel();
        assert!(sleeper.poll().exited.is_some());
    }
}
