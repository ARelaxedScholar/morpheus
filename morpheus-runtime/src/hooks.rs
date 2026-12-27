//! 6-event lifecycle hooks engine for Morpheus.
//!
//! Discovers lifecycle hook definitions from:
//! - User configs (always active):
//!   - `~/.config/morpheus/hooks.json` (or `$XDG_CONFIG_HOME/morpheus/hooks.json`)
//!   - `~/.gemini/config/hooks.json`
//!   - `~/.claude/settings.json` (`hooks` section, read-only absorbed)
//! - Workspace configs (strictly gated on [`crate::trust::is_workspace_trusted`]):
//!   - `<workspace>/.agents/hooks.json`
//!   - `<workspace>/.morpheus/hooks.json`
//!   - `<workspace>/.claude/settings.json` (`hooks` section, read-only absorbed)
//!
//! Discovery is cached by a fast metadata/mtime FNV-1a fingerprint so repeated
//! checks cost microseconds, and firing an event with zero matching hooks
//! spawns ZERO subprocesses.
//!
//! Child hook processes receive JSON on stdin, write JSON on stdout, run with
//! provider API keys and common credential env vars stripped, and are bounded
//! by a strict wall-clock timeout (default 5 s). User hooks fail open; policy
//! hooks (`"policy": true` or `"fail_closed": true`) fail closed.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Default per-hook wall-clock timeout (5 seconds).
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 5_000;
/// Hard upper bound on a single hook's wall-clock timeout (60 seconds).
pub const MAX_HOOK_TIMEOUT_MS: u64 = 60_000;
/// Maximum byte size accepted for a single hooks config file.
pub const MAX_HOOKS_CONFIG_BYTES: u64 = 512 * 1024;
/// Maximum stdout/stderr bytes buffered from a hook process.
const MAX_HOOK_OUTPUT_BYTES: usize = 256 * 1024;
/// Maximum compiled NFA states allowed for a single tool matcher regex.
const MAX_REGEX_STATES: usize = 2048;
/// Maximum compiler traversal steps allowed when lowering an AST to an NFA.
/// Prevents exponential compile-time hangs on zero-state nested quantifiers
/// such as `(){64}{64}{64}{64}{64}{64}`.
const MAX_REGEX_COMPILE_STEPS: usize = 8_192;

// ---------------------------------------------------------------------------
// Zero-dependency linear-time Thompson NFA Regex
// ---------------------------------------------------------------------------

/// A compiled linear-time NFA regular expression used for hook tool matchers.
///
/// Supports literals, `.`, character classes (`[a-z]`, `[^0-9]`), shorthand
/// classes (`\d`, `\D`, `\w`, `\W`, `\s`, `\S`), escapes, groups `(...)` /
/// `(?:...)`, inline `(?i)` case-insensitive mode, alternation `|`, quantifiers
/// (`*`, `+`, `?`, `{n}`, `{n,}`, `{n,m}` and lazy forms), anchors (`^`, `$`),
/// and word boundaries (`\b`, `\B`). Guaranteed `O(len(text) * states)` with
/// zero backtracking.
#[derive(Debug, Clone)]
pub struct Regex {
    pattern: String,
    states: Vec<NfaState>,
    start: usize,
}

impl PartialEq for Regex {
    fn eq(&self, other: &Self) -> bool {
        self.pattern == other.pattern
    }
}

impl Eq for Regex {}

#[derive(Debug, Clone)]
enum CharMatcher {
    AnyExceptNewline,
    Literal {
        ch: char,
        ci: bool,
    },
    Class {
        ranges: Vec<ClassItem>,
        negated: bool,
        ci: bool,
    },
}

#[derive(Debug, Clone, Copy)]
enum ClassItem {
    Single(char),
    Range(char, char),
    Digit,
    NonDigit,
    Word,
    NonWord,
    Space,
    NonSpace,
}

impl CharMatcher {
    fn matches(&self, c: char) -> bool {
        match self {
            CharMatcher::AnyExceptNewline => c != '\n',
            CharMatcher::Literal { ch, ci } => {
                if *ci {
                    c.eq_ignore_ascii_case(ch) || c.to_lowercase().eq(ch.to_lowercase())
                } else {
                    c == *ch
                }
            }
            CharMatcher::Class {
                ranges,
                negated,
                ci,
            } => {
                let hit = ranges.iter().any(|item| match *item {
                    ClassItem::Single(t) => {
                        if *ci {
                            c == t
                                || c.eq_ignore_ascii_case(&t)
                                || c.to_lowercase().eq(t.to_lowercase())
                                || c.to_uppercase().eq(t.to_uppercase())
                        } else {
                            c == t
                        }
                    }
                    ClassItem::Range(lo, hi) => {
                        if *ci {
                            let in_range = |ch: char| ch >= lo && ch <= hi;
                            if in_range(c)
                                || in_range(c.to_ascii_lowercase())
                                || in_range(c.to_ascii_uppercase())
                            {
                                true
                            } else {
                                let mut lower = c.to_lowercase();
                                let lower_hit = lower
                                    .next()
                                    .is_some_and(|ch| lower.next().is_none() && in_range(ch));
                                if lower_hit {
                                    true
                                } else {
                                    let mut upper = c.to_uppercase();
                                    upper
                                        .next()
                                        .is_some_and(|ch| upper.next().is_none() && in_range(ch))
                                }
                            }
                        } else {
                            c >= lo && c <= hi
                        }
                    }
                    ClassItem::Digit => c.is_ascii_digit(),
                    ClassItem::NonDigit => !c.is_ascii_digit(),
                    ClassItem::Word => is_word_char(c),
                    ClassItem::NonWord => !is_word_char(c),
                    ClassItem::Space => c.is_whitespace(),
                    ClassItem::NonSpace => !c.is_whitespace(),
                });
                if *negated {
                    !hit
                } else {
                    hit
                }
            }
        }
    }
}

#[inline]
fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

#[derive(Debug, Clone)]
enum NfaState {
    Char { matcher: CharMatcher, next: usize },
    Split { a: usize, b: usize },
    Jump { next: usize },
    StartAnchor { next: usize },
    EndAnchor { next: usize },
    WordBoundary { negated: bool, next: usize },
    Match,
}

#[derive(Debug, Clone)]
enum Ast {
    Empty,
    Matcher(CharMatcher),
    StartAnchor,
    EndAnchor,
    WordBoundary(bool),
    Concat(Vec<Ast>),
    Alt(Vec<Ast>),
    Repeat {
        inner: Box<Ast>,
        min: usize,
        max: Option<usize>,
    },
}

const MAX_REGEX_PATTERN_BYTES: usize = 16_384;
const MAX_REGEX_NESTING_DEPTH: usize = 64;
const MAX_REGEX_AST_NODES: usize = 2_048;

struct RegexParser {
    chars: Vec<char>,
    pos: usize,
    ci: bool,
    depth: usize,
    ast_nodes: usize,
}

impl RegexParser {
    fn new(pattern: &str) -> Self {
        Self {
            chars: pattern.chars().collect(),
            pos: 0,
            ci: false,
            depth: 0,
            ast_nodes: 0,
        }
    }

    fn bump_node(&mut self) -> std::result::Result<(), String> {
        self.ast_nodes += 1;
        if self.ast_nodes > MAX_REGEX_AST_NODES {
            return Err(format!(
                "regex AST exceeds maximum node limit ({MAX_REGEX_AST_NODES})"
            ));
        }
        Ok(())
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn parse_alt(&mut self) -> std::result::Result<Ast, String> {
        let mut branches = vec![self.parse_concat()?];
        while self.peek() == Some('|') {
            self.next();
            branches.push(self.parse_concat()?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().unwrap_or(Ast::Empty))
        } else {
            self.bump_node()?;
            Ok(Ast::Alt(branches))
        }
    }

    fn parse_concat(&mut self) -> std::result::Result<Ast, String> {
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            let atom = self.parse_atom()?;
            let quantified = self.parse_quantifiers(atom)?;
            items.push(quantified);
        }
        match items.len() {
            0 => Ok(Ast::Empty),
            1 => Ok(items.pop().unwrap_or(Ast::Empty)),
            _ => {
                self.bump_node()?;
                Ok(Ast::Concat(items))
            }
        }
    }

    fn parse_atom(&mut self) -> std::result::Result<Ast, String> {
        let Some(c) = self.next() else {
            return Ok(Ast::Empty);
        };
        match c {
            '^' => {
                self.bump_node()?;
                Ok(Ast::StartAnchor)
            }
            '$' => {
                self.bump_node()?;
                Ok(Ast::EndAnchor)
            }
            '.' => {
                self.bump_node()?;
                Ok(Ast::Matcher(CharMatcher::AnyExceptNewline))
            }
            '\\' => {
                self.bump_node()?;
                self.parse_escape()
            }
            '[' => {
                self.bump_node()?;
                self.parse_char_class()
            }
            '(' => self.parse_group(),
            '*' | '+' | '?' => Err(format!(
                "unexpected quantifier '{c}' at position {}",
                self.pos
            )),
            other => {
                self.bump_node()?;
                Ok(Ast::Matcher(CharMatcher::Literal {
                    ch: other,
                    ci: self.ci,
                }))
            }
        }
    }

    fn parse_escape(&mut self) -> std::result::Result<Ast, String> {
        let Some(esc) = self.next() else {
            return Err("trailing backslash in regex".into());
        };
        let item = match esc {
            'd' => ClassItem::Digit,
            'D' => ClassItem::NonDigit,
            'w' => ClassItem::Word,
            'W' => ClassItem::NonWord,
            's' => ClassItem::Space,
            'S' => ClassItem::NonSpace,
            'b' => return Ok(Ast::WordBoundary(false)),
            'B' => return Ok(Ast::WordBoundary(true)),
            'n' => {
                return Ok(Ast::Matcher(CharMatcher::Literal {
                    ch: '\n',
                    ci: false,
                }))
            }
            'r' => {
                return Ok(Ast::Matcher(CharMatcher::Literal {
                    ch: '\r',
                    ci: false,
                }))
            }
            't' => {
                return Ok(Ast::Matcher(CharMatcher::Literal {
                    ch: '\t',
                    ci: false,
                }))
            }
            other => {
                return Ok(Ast::Matcher(CharMatcher::Literal {
                    ch: other,
                    ci: self.ci,
                }))
            }
        };
        Ok(Ast::Matcher(CharMatcher::Class {
            ranges: vec![item],
            negated: false,
            ci: self.ci,
        }))
    }

    fn parse_group(&mut self) -> std::result::Result<Ast, String> {
        self.depth += 1;
        if self.depth > MAX_REGEX_NESTING_DEPTH {
            self.depth -= 1;
            return Err(format!(
                "regex nesting depth exceeds limit ({MAX_REGEX_NESTING_DEPTH})"
            ));
        }
        let result = self.parse_group_inner();
        self.depth -= 1;
        result
    }

    fn parse_group_inner(&mut self) -> std::result::Result<Ast, String> {
        let saved_ci = self.ci;
        if self.peek() == Some('?') {
            self.next();
            let mut flag_ci = self.ci;
            let mut saw_flag = false;
            let mut neg = false;
            while let Some(c) = self.peek() {
                match c {
                    'i' => {
                        self.next();
                        flag_ci = !neg;
                        saw_flag = true;
                    }
                    '-' => {
                        self.next();
                        neg = true;
                    }
                    ':' => {
                        self.next();
                        self.ci = flag_ci;
                        let inner = self.parse_alt()?;
                        self.ci = saved_ci;
                        if self.next() != Some(')') {
                            return Err("unclosed group '('".into());
                        }
                        return Ok(inner);
                    }
                    ')' if saw_flag => {
                        self.next();
                        // Inline mode modifier like `(?i)` applies to the rest of this scope.
                        self.ci = flag_ci;
                        return Ok(Ast::Empty);
                    }
                    _ => {
                        return Err(format!("unsupported group modifier '(?{c}'"));
                    }
                }
            }
            return Err("unclosed group '(?'".into());
        }
        let inner = self.parse_alt()?;
        self.ci = saved_ci;
        if self.next() != Some(')') {
            return Err("unclosed group '('".into());
        }
        Ok(inner)
    }

    fn parse_char_class(&mut self) -> std::result::Result<Ast, String> {
        let negated = if self.peek() == Some('^') {
            self.next();
            true
        } else {
            false
        };
        let mut ranges = Vec::new();
        let mut first = true;
        while let Some(c) = self.next() {
            if c == ']' && !first {
                return Ok(Ast::Matcher(CharMatcher::Class {
                    ranges,
                    negated,
                    ci: self.ci,
                }));
            }
            first = false;
            let item = if c == '\\' {
                self.parse_class_escape()?
            } else {
                ClassItem::Single(c)
            };
            if let ClassItem::Single(lo) = item {
                if self.peek() == Some('-') && self.chars.get(self.pos + 1).copied() != Some(']') {
                    self.next(); // consume '-'
                    let Some(hi_raw) = self.next() else {
                        return Err("unclosed character class '['".into());
                    };
                    let hi = if hi_raw == '\\' {
                        match self.parse_class_escape()? {
                            ClassItem::Single(ch) => ch,
                            _ => return Err("invalid range end in character class".into()),
                        }
                    } else {
                        hi_raw
                    };
                    if lo > hi {
                        return Err(format!("invalid character range '{lo}-{hi}'"));
                    }
                    ranges.push(ClassItem::Range(lo, hi));
                    continue;
                }
            }
            ranges.push(item);
        }
        Err("unclosed character class '['".into())
    }

    fn parse_class_escape(&mut self) -> std::result::Result<ClassItem, String> {
        let Some(esc) = self.next() else {
            return Err("trailing backslash in character class".into());
        };
        Ok(match esc {
            'd' => ClassItem::Digit,
            'D' => ClassItem::NonDigit,
            'w' => ClassItem::Word,
            'W' => ClassItem::NonWord,
            's' => ClassItem::Space,
            'S' => ClassItem::NonSpace,
            'n' => ClassItem::Single('\n'),
            'r' => ClassItem::Single('\r'),
            't' => ClassItem::Single('\t'),
            other => ClassItem::Single(other),
        })
    }

    fn parse_quantifiers(&mut self, mut atom: Ast) -> std::result::Result<Ast, String> {
        let mut quant_depth = 0usize;
        loop {
            match self.peek() {
                Some('*') => {
                    quant_depth += 1;
                    if self.depth + quant_depth > MAX_REGEX_NESTING_DEPTH {
                        return Err(format!(
                            "regex quantifier nesting depth exceeds limit ({MAX_REGEX_NESTING_DEPTH})"
                        ));
                    }
                    self.bump_node()?;
                    self.next();
                    if self.peek() == Some('?') {
                        self.next();
                    }
                    atom = Ast::Repeat {
                        inner: Box::new(atom),
                        min: 0,
                        max: None,
                    };
                }
                Some('+') => {
                    quant_depth += 1;
                    if self.depth + quant_depth > MAX_REGEX_NESTING_DEPTH {
                        return Err(format!(
                            "regex quantifier nesting depth exceeds limit ({MAX_REGEX_NESTING_DEPTH})"
                        ));
                    }
                    self.bump_node()?;
                    self.next();
                    if self.peek() == Some('?') {
                        self.next();
                    }
                    atom = Ast::Repeat {
                        inner: Box::new(atom),
                        min: 1,
                        max: None,
                    };
                }
                Some('?') => {
                    quant_depth += 1;
                    if self.depth + quant_depth > MAX_REGEX_NESTING_DEPTH {
                        return Err(format!(
                            "regex quantifier nesting depth exceeds limit ({MAX_REGEX_NESTING_DEPTH})"
                        ));
                    }
                    self.bump_node()?;
                    self.next();
                    if self.peek() == Some('?') {
                        self.next();
                    }
                    atom = Ast::Repeat {
                        inner: Box::new(atom),
                        min: 0,
                        max: Some(1),
                    };
                }
                Some('{') => {
                    let saved = self.pos;
                    if let Some((min, max)) = self.try_parse_brace_quantifier()? {
                        quant_depth += 1;
                        if self.depth + quant_depth > MAX_REGEX_NESTING_DEPTH {
                            return Err(format!(
                                "regex quantifier nesting depth exceeds limit ({MAX_REGEX_NESTING_DEPTH})"
                            ));
                        }
                        self.bump_node()?;
                        if self.peek() == Some('?') {
                            self.next();
                        }
                        atom = Ast::Repeat {
                            inner: Box::new(atom),
                            min,
                            max,
                        };
                    } else {
                        self.pos = saved;
                        break;
                    }
                }
                _ => break,
            }
        }
        Ok(atom)
    }

    fn try_parse_brace_quantifier(
        &mut self,
    ) -> std::result::Result<Option<(usize, Option<usize>)>, String> {
        if self.next() != Some('{') {
            return Ok(None);
        }
        let min_start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.next();
        }
        if self.pos == min_start {
            return Ok(None);
        }
        let min_str: String = self.chars[min_start..self.pos].iter().collect();
        let min = min_str
            .parse::<usize>()
            .map_err(|_| "quantifier count overflow".to_string())?;
        if min > 64 {
            return Err("quantifier minimum exceeds limit (64)".into());
        }
        match self.peek() {
            Some('}') => {
                self.next();
                Ok(Some((min, Some(min))))
            }
            Some(',') => {
                self.next();
                if self.peek() == Some('}') {
                    self.next();
                    return Ok(Some((min, None)));
                }
                let max_start = self.pos;
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.next();
                }
                if self.pos == max_start || self.peek() != Some('}') {
                    return Ok(None);
                }
                let max_str: String = self.chars[max_start..self.pos].iter().collect();
                let max = max_str
                    .parse::<usize>()
                    .map_err(|_| "quantifier max overflow".to_string())?;
                self.next(); // consume '}'
                if max < min {
                    return Err(format!("invalid quantifier range {{{min},{max}}}"));
                }
                if max > 64 {
                    return Err("quantifier maximum exceeds limit (64)".into());
                }
                Ok(Some((min, Some(max))))
            }
            _ => Ok(None),
        }
    }
}

struct NfaCompiler {
    states: Vec<NfaState>,
    steps: usize,
}

impl NfaCompiler {
    fn new() -> Self {
        Self {
            states: Vec::new(),
            steps: 0,
        }
    }

    fn bump_step(&mut self) -> std::result::Result<(), String> {
        self.steps = self.steps.saturating_add(1);
        if self.steps > MAX_REGEX_COMPILE_STEPS {
            return Err("regex exceeds maximum compile complexity limit".into());
        }
        Ok(())
    }

    fn push(&mut self, state: NfaState) -> std::result::Result<usize, String> {
        if self.states.len() >= MAX_REGEX_STATES {
            return Err("regex exceeds maximum compiled NFA state limit".into());
        }
        let idx = self.states.len();
        self.states.push(state);
        Ok(idx)
    }

    /// Compile `ast` so that its exit jumps to `target`, returning the entry state index.
    fn compile(&mut self, ast: &Ast, target: usize) -> std::result::Result<usize, String> {
        self.bump_step()?;
        match ast {
            Ast::Empty => Ok(target),
            Ast::Matcher(m) => self.push(NfaState::Char {
                matcher: m.clone(),
                next: target,
            }),
            Ast::StartAnchor => self.push(NfaState::StartAnchor { next: target }),
            Ast::EndAnchor => self.push(NfaState::EndAnchor { next: target }),
            Ast::WordBoundary(negated) => self.push(NfaState::WordBoundary {
                negated: *negated,
                next: target,
            }),
            Ast::Concat(items) => {
                let mut next = target;
                for item in items.iter().rev() {
                    next = self.compile(item, next)?;
                }
                Ok(next)
            }
            Ast::Alt(branches) => {
                let mut iter = branches.iter().rev();
                let Some(last) = iter.next() else {
                    return Ok(target);
                };
                let mut acc = self.compile(last, target)?;
                for branch in iter {
                    let b_start = self.compile(branch, target)?;
                    acc = self.push(NfaState::Split { a: b_start, b: acc })?;
                }
                Ok(acc)
            }
            Ast::Repeat { inner, min, max } => {
                // Build tail first: either unbounded loop (`*`) or optional copies (`?`).
                let mut next = match max {
                    None => {
                        let split_idx = self.push(NfaState::Jump { next: target })?;
                        let body_start = self.compile(inner, split_idx)?;
                        self.states[split_idx] = NfaState::Split {
                            a: body_start,
                            b: target,
                        };
                        split_idx
                    }
                    Some(max_count) => {
                        let mut opt_next = target;
                        for _ in *min..*max_count {
                            self.bump_step()?;
                            let body_start = self.compile(inner, opt_next)?;
                            opt_next = self.push(NfaState::Split {
                                a: body_start,
                                b: opt_next,
                            })?;
                        }
                        opt_next
                    }
                };
                for _ in 0..*min {
                    self.bump_step()?;
                    next = self.compile(inner, next)?;
                }
                Ok(next)
            }
        }
    }
}

/// Reusable scratch buffers for zero-allocation [`Regex`] matching across many lines.
#[derive(Debug, Clone)]
pub struct RegexScratch {
    chars: Vec<char>,
    current_mark: Vec<u32>,
    next_mark: Vec<u32>,
    current_list: Vec<usize>,
    next_list: Vec<usize>,
    stack: Vec<usize>,
    generation: u32,
}

impl RegexScratch {
    fn with_states(num_states: usize) -> Self {
        Self {
            chars: Vec::with_capacity(128),
            current_mark: vec![0; num_states],
            next_mark: vec![0; num_states],
            current_list: Vec::with_capacity(num_states.min(64)),
            next_list: Vec::with_capacity(num_states.min(64)),
            stack: Vec::with_capacity(num_states.min(64)),
            generation: 0,
        }
    }

    #[inline]
    fn next_generation(&mut self, num_states: usize) -> u32 {
        if self.current_mark.len() < num_states {
            self.current_mark.resize(num_states, 0);
            self.next_mark.resize(num_states, 0);
        }
        let next_gen = self.generation.wrapping_add(1);
        if next_gen == 0 {
            self.current_mark.fill(0);
            self.next_mark.fill(0);
            self.generation = 1;
            1
        } else {
            self.generation = next_gen;
            next_gen
        }
    }
}

impl Regex {
    /// Compile a regular expression pattern into a linear-time NFA.
    pub fn new(pattern: &str) -> std::result::Result<Self, String> {
        if pattern.len() > MAX_REGEX_PATTERN_BYTES {
            return Err(format!(
                "regex pattern exceeds maximum length ({MAX_REGEX_PATTERN_BYTES} bytes)"
            ));
        }
        let mut parser = RegexParser::new(pattern);
        let ast = parser.parse_alt()?;
        if parser.pos < parser.chars.len() {
            return Err(format!(
                "unexpected trailing token '{}' at position {}",
                parser.chars[parser.pos], parser.pos
            ));
        }
        let mut compiler = NfaCompiler::new();
        let match_state = compiler.push(NfaState::Match)?;
        let start = compiler.compile(&ast, match_state)?;
        Ok(Self {
            pattern: pattern.to_string(),
            states: compiler.states,
            start,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.pattern
    }

    /// Allocate reusable scratch state sized for this compiled regex so callers
    /// scanning many lines incur zero inner-loop heap allocations.
    pub fn new_scratch(&self) -> RegexScratch {
        RegexScratch::with_states(self.states.len())
    }

    /// True when the pattern matches anywhere inside `text` (standard unanchored
    /// regex semantics; use `^` and `$` to anchor).
    pub fn is_match(&self, text: &str) -> bool {
        let mut scratch = self.new_scratch();
        self.is_match_with_scratch(text, &mut scratch)
    }

    /// Like [`Self::is_match`], reusing caller-provided scratch buffers for
    /// zero-allocation inner-loop line scanning.
    pub fn is_match_with_scratch(&self, text: &str, scratch: &mut RegexScratch) -> bool {
        scratch.chars.clear();
        scratch.chars.extend(text.chars());
        let n = self.states.len();
        let len = scratch.chars.len();
        scratch.next_list.clear();

        for pos in 0..=len {
            let stamp = scratch.next_generation(n);
            scratch.current_list.clear();
            scratch.stack.clear();
            // Unanchored search: allow a fresh match to begin at every position.
            // `StartAnchor` only advances when `pos == 0`, so anchored patterns
            // still strictly require matching from index 0.
            scratch.stack.push(self.start);
            scratch.stack.extend(scratch.next_list.iter().copied());

            while let Some(idx) = scratch.stack.pop() {
                if scratch.current_mark[idx] == stamp {
                    continue;
                }
                scratch.current_mark[idx] = stamp;
                match &self.states[idx] {
                    NfaState::Match => return true,
                    NfaState::Char { .. } => {
                        scratch.current_list.push(idx);
                    }
                    NfaState::Split { a, b } => {
                        if scratch.current_mark[*a] != stamp {
                            scratch.stack.push(*a);
                        }
                        if scratch.current_mark[*b] != stamp {
                            scratch.stack.push(*b);
                        }
                    }
                    NfaState::Jump { next } => {
                        if scratch.current_mark[*next] != stamp {
                            scratch.stack.push(*next);
                        }
                    }
                    NfaState::StartAnchor { next } => {
                        if pos == 0 && scratch.current_mark[*next] != stamp {
                            scratch.stack.push(*next);
                        }
                    }
                    NfaState::EndAnchor { next } => {
                        if pos == len && scratch.current_mark[*next] != stamp {
                            scratch.stack.push(*next);
                        }
                    }
                    NfaState::WordBoundary { negated, next } => {
                        let prev_word = pos > 0 && is_word_char(scratch.chars[pos - 1]);
                        let next_word = pos < len && is_word_char(scratch.chars[pos]);
                        let is_boundary = prev_word != next_word;
                        let ok = if *negated { !is_boundary } else { is_boundary };
                        if ok && scratch.current_mark[*next] != stamp {
                            scratch.stack.push(*next);
                        }
                    }
                }
            }

            if pos == len {
                break;
            }
            let ch = scratch.chars[pos];
            scratch.next_list.clear();
            for &idx in &scratch.current_list {
                if let NfaState::Char { matcher, next: dst } = &self.states[idx] {
                    if matcher.matches(ch) && scratch.next_mark[*dst] != stamp {
                        scratch.next_mark[*dst] = stamp;
                        scratch.next_list.push(*dst);
                    }
                }
            }
        }
        false
    }
}

// ---------------------------------------------------------------------------
// 6-Event Lifecycle Hook Types & Discovery
// ---------------------------------------------------------------------------

/// The 6 lifecycle events in Morpheus's hooks contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum HookEvent {
    SessionStart,
    PreToolUse,
    PostToolUse,
    PreInvocation,
    PostInvocation,
    Stop,
}

impl HookEvent {
    pub const ALL: [HookEvent; 6] = [
        HookEvent::SessionStart,
        HookEvent::PreToolUse,
        HookEvent::PostToolUse,
        HookEvent::PreInvocation,
        HookEvent::PostInvocation,
        HookEvent::Stop,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            HookEvent::SessionStart => "SessionStart",
            HookEvent::PreToolUse => "PreToolUse",
            HookEvent::PostToolUse => "PostToolUse",
            HookEvent::PreInvocation => "PreInvocation",
            HookEvent::PostInvocation => "PostInvocation",
            HookEvent::Stop => "Stop",
        }
    }

    pub fn parse_name(raw: &str) -> Option<Self> {
        match raw.trim() {
            "SessionStart" | "session_start" | "sessionStart" => Some(HookEvent::SessionStart),
            "PreToolUse" | "pre_tool_use" | "preToolUse" => Some(HookEvent::PreToolUse),
            "PostToolUse" | "post_tool_use" | "postToolUse" => Some(HookEvent::PostToolUse),
            "PreInvocation" | "pre_invocation" | "preInvocation" => Some(HookEvent::PreInvocation),
            "PostInvocation" | "post_invocation" | "postInvocation" => {
                Some(HookEvent::PostInvocation)
            }
            "Stop" | "stop" => Some(HookEvent::Stop),
            _ => None,
        }
    }
}

impl std::fmt::Display for HookEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Origin of a discovered hook configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookSource {
    MorpheusUser,
    GeminiUser,
    ClaudeUser,
    AgentsWorkspace,
    MorpheusWorkspace,
    ClaudeWorkspace,
}

impl HookSource {
    pub fn is_workspace(&self) -> bool {
        matches!(
            self,
            HookSource::AgentsWorkspace
                | HookSource::MorpheusWorkspace
                | HookSource::ClaudeWorkspace
        )
    }

    pub fn is_claude(&self) -> bool {
        matches!(self, HookSource::ClaudeUser | HookSource::ClaudeWorkspace)
    }

    pub fn label(&self) -> &'static str {
        match self {
            HookSource::MorpheusUser => "~/.config/morpheus/hooks.json",
            HookSource::GeminiUser => "~/.gemini/config/hooks.json",
            HookSource::ClaudeUser => "~/.claude/settings.json",
            HookSource::AgentsWorkspace => ".agents/hooks.json",
            HookSource::MorpheusWorkspace => ".morpheus/hooks.json",
            HookSource::ClaudeWorkspace => ".claude/settings.json",
        }
    }
}

impl std::fmt::Display for HookSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Read-only inspection summary for `/hooks` and `morpheus hooks [--json]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub event: HookEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    pub timeout_ms: u64,
    pub fail_closed: bool,
    pub source: HookSource,
    pub source_path: PathBuf,
    pub workspace_trusted: bool,
}

/// One compiled lifecycle hook definition.
#[derive(Debug, Clone)]
pub struct HookDefinition {
    pub name: Option<String>,
    pub event: HookEvent,
    pub matcher_raw: Option<String>,
    pub matcher: Option<Regex>,
    pub command: String,
    pub args: Vec<String>,
    pub timeout_ms: u64,
    pub fail_closed: bool,
    pub source: HookSource,
    pub source_path: PathBuf,
}

impl HookDefinition {
    /// Construct a hook definition programmatically (useful in tests and embedders).
    pub fn new(
        event: HookEvent,
        matcher: Option<&str>,
        command: impl Into<String>,
        source: HookSource,
        source_path: impl Into<PathBuf>,
    ) -> std::result::Result<Self, String> {
        let (matcher_raw, compiled) = compile_matcher(matcher)?;
        Ok(Self {
            name: None,
            event,
            matcher_raw,
            matcher: compiled,
            command: command.into(),
            args: Vec::new(),
            timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
            fail_closed: false,
            source,
            source_path: source_path.into(),
        })
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn with_args(mut self, args: Vec<String>) -> Self {
        self.args = args;
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms.clamp(1, MAX_HOOK_TIMEOUT_MS);
        self
    }

    pub fn with_fail_closed(mut self, fail_closed: bool) -> Self {
        self.fail_closed = fail_closed;
        self
    }

    pub fn effective_timeout_ms(&self) -> u64 {
        self.timeout_ms.clamp(1, MAX_HOOK_TIMEOUT_MS)
    }

    /// True when this hook's compiled matcher applies to `target` (tool name or
    /// session trigger). An absent / `*` / `.*` matcher matches everything.
    pub fn matches_target(&self, target: Option<&str>) -> bool {
        let Some(regex) = self.matcher.as_ref() else {
            return true;
        };
        let Some(target) = target else {
            return true;
        };
        if regex.is_match(target) {
            return true;
        }
        // Absorbed Claude Code hooks frequently use PascalCase tool names
        // (`Bash`, `Read`, `Write`, `Edit`, `Grep`, `Glob`, `WebFetch`).
        if self.source.is_claude() {
            for alias in claude_tool_aliases(target) {
                if regex.is_match(alias) {
                    return true;
                }
            }
        }
        false
    }

    pub fn to_info(&self, workspace_trusted: bool) -> HookInfo {
        HookInfo {
            name: self.name.clone(),
            event: self.event,
            matcher: self.matcher_raw.clone(),
            command: self.command.clone(),
            args: self.args.clone(),
            timeout_ms: self.effective_timeout_ms(),
            fail_closed: self.fail_closed,
            source: self.source,
            source_path: self.source_path.clone(),
            workspace_trusted,
        }
    }
}

fn claude_tool_aliases(morpheus_tool: &str) -> &'static [&'static str] {
    match morpheus_tool {
        "bash" => &["Bash"],
        "read" => &["Read"],
        "write" => &["Write"],
        "edit" => &["Edit", "MultiEdit"],
        "search" => &["Grep", "Glob"],
        "webfetch" => &["WebFetch"],
        "dispatch" => &["Task", "Agent"],
        _ => &[],
    }
}

fn compile_matcher(
    raw: Option<&str>,
) -> std::result::Result<(Option<String>, Option<Regex>), String> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((None, None));
    };
    if trimmed == "*" || trimmed == ".*" {
        return Ok((Some(trimmed.to_string()), None));
    }
    let compiled = Regex::new(trimmed)?;
    Ok((Some(trimmed.to_string()), Some(compiled)))
}

/// Discovered, compiled lifecycle hooks for one workspace.
#[derive(Debug, Clone, Default)]
pub struct HookRegistry {
    hooks: Vec<HookDefinition>,
    workspace_trusted: bool,
    skipped_workspace_sources: Vec<PathBuf>,
}

type CacheKey = (PathBuf, Option<PathBuf>, bool);
type CacheValue = (u64, HookRegistry);

fn hook_cache() -> &'static RwLock<HashMap<CacheKey, CacheValue>> {
    static CACHE: OnceLock<RwLock<HashMap<CacheKey, CacheValue>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

impl HookRegistry {
    /// Empty registry (executes zero hooks, spawns zero subprocesses).
    pub fn empty(workspace_trusted: bool) -> Self {
        Self {
            hooks: Vec::new(),
            workspace_trusted,
            skipped_workspace_sources: Vec::new(),
        }
    }

    /// Build a registry directly from explicit hook definitions (tests/embedders).
    pub fn from_hooks(hooks: Vec<HookDefinition>, workspace_trusted: bool) -> Self {
        Self {
            hooks,
            workspace_trusted,
            skipped_workspace_sources: Vec::new(),
        }
    }

    /// Discover hooks for `workspace`, gating workspace-scoped files on
    /// [`crate::trust::is_workspace_trusted`]. Results are cached by fast mtime
    /// fingerprint.
    pub fn discover(workspace: &Path) -> Self {
        let trusted = crate::trust::is_workspace_trusted(workspace);
        Self::discover_for(workspace, trusted)
    }

    /// Discover hooks for `workspace` with an explicit `trusted` decision.
    /// Cached by fast metadata/mtime fingerprint across all candidate hook
    /// files so unchanged configs are never re-parsed.
    pub fn discover_for(workspace: &Path, trusted: bool) -> Self {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let xdg = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::discover_cached(workspace, home.as_deref(), xdg.as_deref(), trusted)
    }

    /// Deterministic discovery helper with explicit `home` directory (and no
    /// ambient `$XDG_CONFIG_HOME`), primarily for hermetic tests.
    pub fn discover_with_home(workspace: &Path, home: Option<&Path>, trusted: bool) -> Self {
        Self::discover_uncached(workspace, home, None, trusted)
    }

    fn discover_cached(
        workspace: &Path,
        home: Option<&Path>,
        xdg: Option<&Path>,
        trusted: bool,
    ) -> Self {
        let fp = Self::fingerprint_inner(Some(workspace), home, xdg, trusted);
        let key = (
            workspace.to_path_buf(),
            home.map(Path::to_path_buf),
            trusted,
        );
        if let Ok(guard) = hook_cache().read() {
            if let Some((cached_fp, registry)) = guard.get(&key) {
                if *cached_fp == fp {
                    return registry.clone();
                }
            }
        }
        let fresh = Self::discover_uncached(workspace, home, xdg, trusted);
        if let Ok(mut guard) = hook_cache().write() {
            if guard.len() > 64 {
                guard.clear();
            }
            guard.insert(key, (fp, fresh.clone()));
        }
        fresh
    }

    /// Compute a fast metadata/mtime FNV-1a fingerprint over all candidate hook
    /// files without reading or parsing their contents.
    pub fn fingerprint(workspace: Option<&Path>, trusted: bool) -> u64 {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let xdg = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::fingerprint_inner(workspace, home.as_deref(), xdg.as_deref(), trusted)
    }

    fn fingerprint_inner(
        workspace: Option<&Path>,
        home: Option<&Path>,
        xdg: Option<&Path>,
        trusted: bool,
    ) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        fnv_mix_u64(&mut h, u64::from(trusted));
        for (_, path) in candidate_hook_files(workspace, home, xdg) {
            fnv_mix_bytes(&mut h, path.to_string_lossy().as_bytes());
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_file() => {
                    fnv_mix_u64(&mut h, 1);
                    fnv_mix_u64(&mut h, meta.len());
                    let mtime_ns = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos() as u64)
                        .unwrap_or(0);
                    fnv_mix_u64(&mut h, mtime_ns);
                }
                _ => fnv_mix_u64(&mut h, 0),
            }
        }
        h
    }

    fn discover_uncached(
        workspace: &Path,
        home: Option<&Path>,
        xdg: Option<&Path>,
        trusted: bool,
    ) -> Self {
        let mut hooks = Vec::new();
        let mut skipped_workspace_sources = Vec::new();
        let canonical_ws =
            std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());

        for (source, path) in candidate_hook_files(Some(workspace), home, xdg) {
            if !path.is_file() {
                continue;
            }
            if source.is_workspace() {
                if !trusted {
                    skipped_workspace_sources.push(path);
                    continue;
                }
                // Refuse workspace hook configs that symlink outside the workspace root.
                if let Ok(canonical) = std::fs::canonicalize(&path) {
                    if !canonical.starts_with(&canonical_ws) {
                        continue;
                    }
                }
            }
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if meta.len() > MAX_HOOKS_CONFIG_BYTES {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let parsed = parse_hooks_file(&text, source, &path);
            hooks.extend(parsed);
        }

        Self {
            hooks,
            workspace_trusted: trusted,
            skipped_workspace_sources,
        }
    }

    /// True when zero hooks are registered.
    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    /// Total count of active hooks.
    pub fn len(&self) -> usize {
        self.hooks.len()
    }

    /// Whether workspace-level hook configs were trusted during discovery.
    pub fn workspace_trusted(&self) -> bool {
        self.workspace_trusted
    }

    /// Workspace hook config files found on disk that were skipped because the
    /// workspace is not trusted.
    pub fn skipped_workspace_sources(&self) -> &[PathBuf] {
        &self.skipped_workspace_sources
    }

    /// Return inspection summaries for every discovered active hook (used by
    /// `/hooks` and `morpheus hooks [--json]`).
    pub fn list_hooks(&self) -> Vec<HookInfo> {
        self.hooks
            .iter()
            .map(|h| h.to_info(self.workspace_trusted))
            .collect()
    }

    /// Raw compiled definitions.
    pub fn definitions(&self) -> &[HookDefinition] {
        &self.hooks
    }

    /// Fast O(n) check before allocating stdin JSON or running anything.
    pub fn has_hooks_for(&self, event: HookEvent) -> bool {
        self.hooks.iter().any(|h| h.event == event)
    }

    fn matching<'a>(&'a self, event: HookEvent, target: Option<&str>) -> Vec<&'a HookDefinition> {
        self.hooks
            .iter()
            .filter(|h| h.event == event && h.matches_target(target))
            .collect()
    }

    // -----------------------------------------------------------------------
    // 6-Event Execution Entry Points
    // -----------------------------------------------------------------------

    pub fn run_session_start(
        &self,
        workspace: &Path,
        input: &SessionStartInput,
    ) -> SessionStartOutcome {
        let matched = self.matching(
            HookEvent::SessionStart,
            Some(input.trigger.as_deref().unwrap_or("startup")),
        );
        if matched.is_empty() {
            return SessionStartOutcome::default();
        }
        let payload = json!({
            "event": HookEvent::SessionStart.as_str(),
            "workspace": workspace.display().to_string(),
            "role": input.role,
            "request_id": input.request_id,
            "provider": input.provider,
            "model": input.model,
            "trigger": input.trigger.as_deref().unwrap_or("startup"),
        });
        let mut out = SessionStartOutcome::default();
        for hook in matched {
            match invoke_hook_process(hook, workspace, &payload) {
                HookExecResult::Json(val) => {
                    if let Some(ctx) = extract_str_any(
                        &val,
                        &["additionalContext", "additional_context", "injectContext"],
                    ) {
                        if !ctx.trim().is_empty() {
                            out.additional_context.push(ctx);
                        }
                    }
                    if val
                        .get("terminate")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        out.terminate = true;
                        out.reason = extract_str_any(&val, &["reason", "message"]);
                        return out;
                    }
                }
                HookExecResult::BlockedExit2(reason) => {
                    out.terminate = true;
                    out.reason = Some(reason);
                    return out;
                }
                HookExecResult::EmptyOk => {}
                HookExecResult::Failed(detail) => {
                    record_hook_failure(hook, &detail);
                    if hook.fail_closed {
                        out.terminate = true;
                        out.policy_failed = true;
                        out.reason = Some(format!(
                            "SessionStart policy hook failed (fail-closed): {detail}"
                        ));
                        return out;
                    }
                }
            }
        }
        out
    }

    pub fn run_pre_tool_use(&self, workspace: &Path, input: &PreToolUseInput) -> PreToolUseOutcome {
        let matched = self.matching(HookEvent::PreToolUse, Some(&input.tool_name));
        if matched.is_empty() {
            return PreToolUseOutcome {
                decision: PreToolDecision::Allow,
                reason: None,
                effective_input: input.tool_input.clone(),
                overwritten: false,
            };
        }
        let mut current_input = input.tool_input.clone();
        let mut overwritten = false;
        let mut decision = PreToolDecision::Allow;
        let mut reason: Option<String> = None;

        for hook in matched {
            let payload = json!({
                "event": HookEvent::PreToolUse.as_str(),
                "workspace": workspace.display().to_string(),
                "call_id": input.call_id,
                "tool_name": input.tool_name,
                "tool_input": current_input,
            });
            match invoke_hook_process(hook, workspace, &payload) {
                HookExecResult::Json(val) => {
                    // Shallow JSON merge for `overwrite` (or Claude's `updatedInput`).
                    if let Some(patch) = extract_overwrite_object(&val) {
                        if shallow_merge_object(&mut current_input, patch) {
                            overwritten = true;
                        }
                    }
                    let hook_decision = parse_pre_tool_decision(&val);
                    let hook_reason = extract_pre_tool_reason(&val);
                    match hook_decision {
                        PreToolDecision::Deny => {
                            return PreToolUseOutcome {
                                decision: PreToolDecision::Deny,
                                reason: hook_reason.or_else(|| {
                                    Some(format!(
                                        "denied by PreToolUse hook ({})",
                                        hook.name.as_deref().unwrap_or(&hook.command)
                                    ))
                                }),
                                effective_input: current_input,
                                overwritten,
                            };
                        }
                        PreToolDecision::ForceAsk => {
                            decision = PreToolDecision::ForceAsk;
                            if hook_reason.is_some() {
                                reason = hook_reason;
                            }
                        }
                        PreToolDecision::Ask => {
                            if decision != PreToolDecision::ForceAsk {
                                decision = PreToolDecision::Ask;
                                if hook_reason.is_some() {
                                    reason = hook_reason;
                                }
                            }
                        }
                        PreToolDecision::Allow => {}
                    }
                }
                HookExecResult::BlockedExit2(msg) => {
                    return PreToolUseOutcome {
                        decision: PreToolDecision::Deny,
                        reason: Some(msg),
                        effective_input: current_input,
                        overwritten,
                    };
                }
                HookExecResult::EmptyOk => {}
                HookExecResult::Failed(detail) => {
                    record_hook_failure(hook, &detail);
                    if hook.fail_closed {
                        return PreToolUseOutcome {
                            decision: PreToolDecision::Deny,
                            reason: Some(format!(
                                "PreToolUse policy hook failed (fail-closed): {detail}"
                            )),
                            effective_input: current_input,
                            overwritten,
                        };
                    }
                }
            }
        }

        PreToolUseOutcome {
            decision,
            reason,
            effective_input: current_input,
            overwritten,
        }
    }

    pub fn run_post_tool_use(
        &self,
        workspace: &Path,
        input: &PostToolUseInput,
    ) -> PostToolUseOutcome {
        let matched = self.matching(HookEvent::PostToolUse, Some(&input.tool_name));
        if matched.is_empty() {
            return PostToolUseOutcome::default();
        }
        let mut current_result = input.tool_result.clone();
        let mut current_is_error = input.is_error;
        let mut changed = false;
        let mut error_overridden = None;

        for hook in matched {
            let payload = json!({
                "event": HookEvent::PostToolUse.as_str(),
                "workspace": workspace.display().to_string(),
                "call_id": input.call_id,
                "tool_name": input.tool_name,
                "tool_input": input.tool_input,
                "tool_result": current_result,
                "is_error": current_is_error,
            });
            match invoke_hook_process(hook, workspace, &payload) {
                HookExecResult::Json(val) => {
                    if let Some(rewritten) = extract_str_any(
                        &val,
                        &["overwriteResult", "overwrite_result", "updatedResult"],
                    ) {
                        current_result = rewritten;
                        changed = true;
                    }
                    if let Some(flag) = val.get("is_error").and_then(Value::as_bool) {
                        current_is_error = flag;
                        error_overridden = Some(flag);
                    }
                }
                HookExecResult::BlockedExit2(msg) => {
                    current_result = format!("error: PostToolUse hook rejected output: {msg}");
                    changed = true;
                    error_overridden = Some(true);
                    break;
                }
                HookExecResult::EmptyOk => {}
                HookExecResult::Failed(detail) => {
                    record_hook_failure(hook, &detail);
                    if hook.fail_closed {
                        return PostToolUseOutcome {
                            overwrite_result: Some(format!(
                                "error: PostToolUse policy hook failed (fail-closed): {detail}"
                            )),
                            is_error: Some(true),
                            policy_failed: true,
                        };
                    }
                }
            }
        }

        PostToolUseOutcome {
            overwrite_result: changed.then_some(current_result),
            is_error: error_overridden,
            policy_failed: false,
        }
    }

    pub fn run_pre_invocation(
        &self,
        workspace: &Path,
        input: &PreInvocationInput,
    ) -> PreInvocationOutcome {
        let matched = self.matching(HookEvent::PreInvocation, Some(&input.role));
        if matched.is_empty() {
            return PreInvocationOutcome::default();
        }
        let payload = json!({
            "event": HookEvent::PreInvocation.as_str(),
            "workspace": workspace.display().to_string(),
            "role": input.role,
            "request_id": input.request_id,
            "turn": input.turn,
            "remaining_fuel": input.remaining_fuel,
            "message_count": input.message_count,
        });
        let mut out = PreInvocationOutcome::default();
        for hook in matched {
            match invoke_hook_process(hook, workspace, &payload) {
                HookExecResult::Json(val) => {
                    for step in extract_string_list(&val, &["injectSteps", "inject_steps"]) {
                        if !step.trim().is_empty() {
                            out.inject_steps.push(step);
                        }
                    }
                    if val
                        .get("terminate")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        out.terminate = true;
                        out.reason = extract_str_any(&val, &["reason", "message"]);
                        return out;
                    }
                }
                HookExecResult::BlockedExit2(reason) => {
                    out.terminate = true;
                    out.reason = Some(reason);
                    return out;
                }
                HookExecResult::EmptyOk => {}
                HookExecResult::Failed(detail) => {
                    record_hook_failure(hook, &detail);
                    if hook.fail_closed {
                        out.terminate = true;
                        out.policy_failed = true;
                        out.reason = Some(format!(
                            "PreInvocation policy hook failed (fail-closed): {detail}"
                        ));
                        return out;
                    }
                }
            }
        }
        out
    }

    pub fn run_post_invocation(
        &self,
        workspace: &Path,
        input: &PostInvocationInput,
    ) -> PostInvocationOutcome {
        let matched = self.matching(HookEvent::PostInvocation, Some(&input.role));
        if matched.is_empty() {
            return PostInvocationOutcome::default();
        }
        let payload = json!({
            "event": HookEvent::PostInvocation.as_str(),
            "workspace": workspace.display().to_string(),
            "role": input.role,
            "request_id": input.request_id,
            "turn": input.turn,
            "remaining_fuel": input.remaining_fuel,
            "assistant_text": input.assistant_text,
            "tool_call_count": input.tool_call_count,
        });
        let mut out = PostInvocationOutcome::default();
        for hook in matched {
            match invoke_hook_process(hook, workspace, &payload) {
                HookExecResult::Json(val) => {
                    if val
                        .get("terminate")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        out.terminate = true;
                        out.reason = extract_str_any(&val, &["reason", "message"]);
                        return out;
                    }
                    if val
                        .get("force_continue")
                        .or_else(|| val.get("forceContinue"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        out.force_continue = true;
                        if let Some(reason) =
                            extract_str_any(&val, &["reason", "prompt", "message"])
                        {
                            out.reason = Some(reason);
                        }
                    }
                }
                HookExecResult::BlockedExit2(reason) => {
                    out.terminate = true;
                    out.reason = Some(reason);
                    return out;
                }
                HookExecResult::EmptyOk => {}
                HookExecResult::Failed(detail) => {
                    record_hook_failure(hook, &detail);
                    if hook.fail_closed {
                        out.terminate = true;
                        out.policy_failed = true;
                        out.reason = Some(format!(
                            "PostInvocation policy hook failed (fail-closed): {detail}"
                        ));
                        return out;
                    }
                }
            }
        }
        out
    }

    pub fn run_stop(&self, workspace: &Path, input: &StopInput) -> StopOutcome {
        let matched = self.matching(HookEvent::Stop, Some(&input.role));
        if matched.is_empty() {
            return StopOutcome::default();
        }
        let payload = json!({
            "event": HookEvent::Stop.as_str(),
            "workspace": workspace.display().to_string(),
            "role": input.role,
            "request_id": input.request_id,
            "turn": input.turn,
            "remaining_fuel": input.remaining_fuel,
            "final_text": input.final_text,
            "goal": input.goal,
        });
        let mut out = StopOutcome::default();
        for hook in matched {
            match invoke_hook_process(hook, workspace, &payload) {
                HookExecResult::Json(val) => {
                    let wants_continue = val
                        .get("continue")
                        .or_else(|| val.get("should_continue"))
                        .and_then(Value::as_bool)
                        .unwrap_or_else(|| {
                            val.get("decision")
                                .and_then(Value::as_str)
                                .is_some_and(|d| d.eq_ignore_ascii_case("block"))
                        });
                    if wants_continue {
                        out.should_continue = true;
                        if let Some(reason) = extract_str_any(&val, &["reason", "message"]) {
                            out.reason = Some(reason);
                        }
                    }
                }
                HookExecResult::BlockedExit2(reason) => {
                    out.should_continue = true;
                    out.reason = Some(reason);
                }
                HookExecResult::EmptyOk => {}
                HookExecResult::Failed(detail) => {
                    record_hook_failure(hook, &detail);
                    if hook.fail_closed {
                        out.policy_failed = true;
                        out.reason =
                            Some(format!("Stop policy hook failed (fail-closed): {detail}"));
                        return out;
                    }
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Hook Input & Outcome Structs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct SessionStartInput {
    pub role: String,
    pub request_id: String,
    pub provider: String,
    pub model: String,
    pub trigger: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionStartOutcome {
    pub additional_context: Vec<String>,
    pub terminate: bool,
    pub policy_failed: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PreToolUseInput {
    pub call_id: String,
    pub tool_name: String,
    pub tool_input: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreToolDecision {
    Allow,
    Deny,
    Ask,
    ForceAsk,
}

impl std::fmt::Display for PreToolDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PreToolDecision::Allow => f.write_str("allow"),
            PreToolDecision::Deny => f.write_str("deny"),
            PreToolDecision::Ask => f.write_str("ask"),
            PreToolDecision::ForceAsk => f.write_str("force_ask"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreToolUseOutcome {
    pub decision: PreToolDecision,
    pub reason: Option<String>,
    pub effective_input: Value,
    pub overwritten: bool,
}

#[derive(Debug, Clone)]
pub struct PostToolUseInput {
    pub call_id: String,
    pub tool_name: String,
    pub tool_input: Value,
    pub tool_result: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostToolUseOutcome {
    pub overwrite_result: Option<String>,
    pub is_error: Option<bool>,
    pub policy_failed: bool,
}

#[derive(Debug, Clone)]
pub struct PreInvocationInput {
    pub role: String,
    pub request_id: String,
    pub turn: u64,
    pub remaining_fuel: u64,
    pub message_count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreInvocationOutcome {
    pub inject_steps: Vec<String>,
    pub terminate: bool,
    pub policy_failed: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PostInvocationInput {
    pub role: String,
    pub request_id: String,
    pub turn: u64,
    pub remaining_fuel: u64,
    pub assistant_text: String,
    pub tool_call_count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostInvocationOutcome {
    pub force_continue: bool,
    pub terminate: bool,
    pub policy_failed: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StopInput {
    pub role: String,
    pub request_id: String,
    pub turn: u64,
    pub remaining_fuel: u64,
    pub final_text: String,
    pub goal: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StopOutcome {
    pub should_continue: bool,
    pub policy_failed: bool,
    pub reason: Option<String>,
}

// ---------------------------------------------------------------------------
// Parsing hooks.json & Claude settings.json
// ---------------------------------------------------------------------------

fn candidate_hook_files(
    workspace: Option<&Path>,
    home: Option<&Path>,
    xdg: Option<&Path>,
) -> Vec<(HookSource, PathBuf)> {
    let mut files = Vec::with_capacity(6);
    if let Some(xdg) = xdg {
        files.push((
            HookSource::MorpheusUser,
            xdg.join("morpheus").join("hooks.json"),
        ));
    } else if let Some(home) = home {
        files.push((
            HookSource::MorpheusUser,
            home.join(".config").join("morpheus").join("hooks.json"),
        ));
    }
    if let Some(home) = home {
        files.push((
            HookSource::GeminiUser,
            home.join(".gemini").join("config").join("hooks.json"),
        ));
        files.push((
            HookSource::ClaudeUser,
            home.join(".claude").join("settings.json"),
        ));
    }
    if let Some(ws) = workspace {
        files.push((
            HookSource::AgentsWorkspace,
            ws.join(".agents").join("hooks.json"),
        ));
        files.push((
            HookSource::MorpheusWorkspace,
            ws.join(".morpheus").join("hooks.json"),
        ));
        files.push((
            HookSource::ClaudeWorkspace,
            ws.join(".claude").join("settings.json"),
        ));
    }
    files
}

fn parse_hooks_file(text: &str, source: HookSource, path: &Path) -> Vec<HookDefinition> {
    let Ok(root) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(obj) = root.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if source.is_claude() {
        // Read-only absorb ONLY the `hooks` section of Claude Code settings.json.
        if let Some(hooks_val) = obj.get("hooks") {
            parse_hooks_section(hooks_val, None, source, path, &mut out);
        }
        return out;
    }

    if let Some(hooks_val) = obj.get("hooks") {
        parse_hooks_section(hooks_val, None, source, path, &mut out);
    }

    for (key, value) in obj {
        if key == "hooks" {
            continue;
        }
        if let Some(event) = HookEvent::parse_name(key) {
            parse_event_entries(event, value, None, source, path, &mut out);
        } else if let Some(group_obj) = value.as_object() {
            // Named hook groups (e.g. `~/.gemini/config/hooks.json`: `{"herdr": {"PreInvocation": [...]}}`).
            let has_event_key = group_obj
                .keys()
                .any(|sub| HookEvent::parse_name(sub).is_some());
            if has_event_key {
                parse_hooks_section(value, Some(key.as_str()), source, path, &mut out);
            }
        }
    }
    out
}

fn parse_hooks_section(
    section: &Value,
    group_name: Option<&str>,
    source: HookSource,
    path: &Path,
    out: &mut Vec<HookDefinition>,
) {
    match section {
        Value::Object(map) => {
            for (event_key, entries) in map {
                if let Some(event) = HookEvent::parse_name(event_key) {
                    parse_event_entries(event, entries, group_name, source, path, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let Some(event) = obj
                    .get("event")
                    .and_then(Value::as_str)
                    .and_then(HookEvent::parse_name)
                else {
                    continue;
                };
                if let Some(def) =
                    parse_single_hook_obj(event, obj, None, None, false, group_name, source, path)
                {
                    out.push(def);
                }
            }
        }
        _ => {}
    }
}

fn parse_event_entries(
    event: HookEvent,
    entries: &Value,
    group_name: Option<&str>,
    source: HookSource,
    path: &Path,
    out: &mut Vec<HookDefinition>,
) {
    let Some(arr) = entries.as_array() else {
        return;
    };
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let parent_matcher = obj.get("matcher").and_then(Value::as_str);
        let parent_timeout = parse_timeout_ms(obj);
        let parent_fail_closed = parse_fail_closed(obj);
        let parent_name = obj.get("name").and_then(Value::as_str).or(group_name);

        if let Some(nested) = obj.get("hooks").and_then(Value::as_array) {
            for inner in nested {
                let Some(inner_obj) = inner.as_object() else {
                    continue;
                };
                if let Some(def) = parse_single_hook_obj(
                    event,
                    inner_obj,
                    parent_matcher,
                    parent_timeout,
                    parent_fail_closed,
                    parent_name,
                    source,
                    path,
                ) {
                    out.push(def);
                }
            }
        } else if let Some(def) =
            parse_single_hook_obj(event, obj, None, None, false, group_name, source, path)
        {
            out.push(def);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_single_hook_obj(
    event: HookEvent,
    obj: &Map<String, Value>,
    inherited_matcher: Option<&str>,
    inherited_timeout_ms: Option<u64>,
    inherited_fail_closed: bool,
    inherited_name: Option<&str>,
    source: HookSource,
    path: &Path,
) -> Option<HookDefinition> {
    if let Some(kind) = obj.get("type").and_then(Value::as_str) {
        if !kind.eq_ignore_ascii_case("command") {
            return None;
        }
    }
    let command = obj
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let args = obj
        .get("args")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let matcher_str = obj
        .get("matcher")
        .and_then(Value::as_str)
        .or(inherited_matcher);
    let (matcher_raw, matcher) = match compile_matcher(matcher_str) {
        Ok(pair) => pair,
        Err(err) => {
            crate::diagnostics::record_error(
                "hook_regex",
                Some("hooks"),
                format!(
                    "ignoring hook in {} with invalid regex {:?}: {err}",
                    path.display(),
                    matcher_str
                ),
            );
            return None;
        }
    };
    let timeout_ms = parse_timeout_ms(obj)
        .or(inherited_timeout_ms)
        .unwrap_or(DEFAULT_HOOK_TIMEOUT_MS)
        .clamp(1, MAX_HOOK_TIMEOUT_MS);
    let fail_closed = parse_fail_closed(obj) || inherited_fail_closed;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .or(inherited_name)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    Some(HookDefinition {
        name,
        event,
        matcher_raw,
        matcher,
        command,
        args,
        timeout_ms,
        fail_closed,
        source,
        source_path: path.to_path_buf(),
    })
}

fn parse_timeout_ms(obj: &Map<String, Value>) -> Option<u64> {
    if let Some(ms) = obj.get("timeout_ms").and_then(Value::as_u64) {
        return Some(ms);
    }
    if let Some(ms) = obj.get("timeoutMs").and_then(Value::as_u64) {
        return Some(ms);
    }
    if let Some(secs) = obj.get("timeout").and_then(Value::as_u64) {
        return Some(secs.saturating_mul(1000));
    }
    None
}

fn parse_fail_closed(obj: &Map<String, Value>) -> bool {
    obj.get("fail_closed")
        .or_else(|| obj.get("failClosed"))
        .or_else(|| obj.get("policy"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || obj
            .get("tier")
            .and_then(Value::as_str)
            .is_some_and(|t| t.eq_ignore_ascii_case("policy"))
}

// ---------------------------------------------------------------------------
// Response Parsing Helpers
// ---------------------------------------------------------------------------

fn extract_str_any(val: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = val.get(*key).and_then(Value::as_str) {
            return Some(s.to_string());
        }
    }
    None
}

fn extract_string_list(val: &Value, keys: &[&str]) -> Vec<String> {
    for key in keys {
        match val.get(*key) {
            Some(Value::Array(arr)) => {
                return arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect();
            }
            Some(Value::String(s)) => return vec![s.clone()],
            _ => {}
        }
    }
    Vec::new()
}

fn extract_overwrite_object(val: &Value) -> Option<&Map<String, Value>> {
    val.get("overwrite")
        .and_then(Value::as_object)
        .or_else(|| val.get("updatedInput").and_then(Value::as_object))
        .or_else(|| {
            val.get("hookSpecificOutput")
                .and_then(Value::as_object)
                .and_then(|o| o.get("updatedInput").or_else(|| o.get("overwrite")))
                .and_then(Value::as_object)
        })
}

/// Shallow-merge top-level fields from `patch` into `target` when `target` is a
/// JSON object. Returns true when at least one key was updated.
pub fn shallow_merge_object(target: &mut Value, patch: &Map<String, Value>) -> bool {
    let Some(dst) = target.as_object_mut() else {
        return false;
    };
    if patch.is_empty() {
        return false;
    }
    for (k, v) in patch {
        dst.insert(k.clone(), v.clone());
    }
    true
}

fn parse_pre_tool_decision(val: &Value) -> PreToolDecision {
    let raw = val
        .get("decision")
        .and_then(Value::as_str)
        .or_else(|| val.get("permissionDecision").and_then(Value::as_str))
        .or_else(|| {
            val.get("hookSpecificOutput")
                .and_then(Value::as_object)
                .and_then(|o| o.get("permissionDecision").or_else(|| o.get("decision")))
                .and_then(Value::as_str)
        });
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("deny") | Some("block") => PreToolDecision::Deny,
        Some("force_ask") | Some("forceask") => PreToolDecision::ForceAsk,
        Some("ask") => PreToolDecision::Ask,
        _ => PreToolDecision::Allow,
    }
}

fn extract_pre_tool_reason(val: &Value) -> Option<String> {
    extract_str_any(val, &["reason", "permissionDecisionReason", "message"]).or_else(|| {
        val.get("hookSpecificOutput")
            .and_then(Value::as_object)
            .and_then(|o| {
                o.get("permissionDecisionReason")
                    .or_else(|| o.get("reason"))
                    .and_then(Value::as_str)
            })
            .map(String::from)
    })
}

// ---------------------------------------------------------------------------
// Secret-Stripped Subprocess Execution
// ---------------------------------------------------------------------------

/// True when an environment variable should be stripped before spawning any
/// untrusted child subprocess (`bash`, lifecycle hooks, plugins, stdio MCP
/// servers) so host secrets and `HERDR_*` multiplexer variables never leak.
pub fn is_hook_stripped_env(key: &str) -> bool {
    if crate::providers::is_provider_secret_env(key) {
        return true;
    }
    let upper = key.to_ascii_uppercase();
    if crate::providers::is_provider_secret_env(&upper) {
        return true;
    }
    if upper.starts_with("HERDR_") {
        return true;
    }
    let upper_base = crate::providers::strip_numbered_key_suffix(&upper);
    matches!(
        upper_base,
        "ANTHROPIC_API_KEY"
            | "ANTHROPIC_AUTH_TOKEN"
            | "OPENAI_API_KEY"
            | "OPENAI_ADMIN_KEY"
            | "GEMINI_API_KEY"
            | "GOOGLE_API_KEY"
            | "GOOGLE_APPLICATION_CREDENTIALS"
            | "DEEPSEEK_API_KEY"
            | "OPENROUTER_API_KEY"
            | "GROQ_API_KEY"
            | "XAI_API_KEY"
            | "MISTRAL_API_KEY"
            | "TOGETHER_API_KEY"
            | "FIREWORKS_API_KEY"
            | "PERPLEXITY_API_KEY"
            | "COHERE_API_KEY"
            | "MORPHEUS_API_KEY"
            | "UNSLOTH_STUDIO_AUTH_TOKEN"
            | "AWS_ACCESS_KEY_ID"
            | "AWS_SECRET_ACCESS_KEY"
            | "AWS_SESSION_TOKEN"
            | "GITHUB_TOKEN"
            | "GH_TOKEN"
            | "GITLAB_TOKEN"
            | "NPM_TOKEN"
            | "CARGO_REGISTRY_TOKEN"
            | "PYPI_TOKEN"
            | "HF_TOKEN"
            | "HUGGING_FACE_HUB_TOKEN"
            | "AZURE_CLIENT_SECRET"
            | "DOCKER_PASSWORD"
    ) || upper_base.ends_with("_API_KEY")
        || upper_base.ends_with("_SECRET_KEY")
        || upper_base.ends_with("_AUTH_TOKEN")
        || upper_base.ends_with("_ACCESS_TOKEN")
        || upper_base.ends_with("_REFRESH_TOKEN")
        || upper_base.ends_with("_API_TOKEN")
        || upper_base.ends_with("_PRIVATE_KEY")
        || upper_base.ends_with("_SECRET")
        || upper_base.ends_with("_PASSWORD")
}

/// Remove all sensitive secret env vars (matching [`is_hook_stripped_env`])
/// and `HERDR_*` multiplexer variables from `command` before spawning a child.
pub fn strip_sensitive_env(command: &mut Command) {
    const KNOWN_HERDR_KEYS: &[&str] = &[
        "HERDR_ENV",
        "HERDR_PANE_ID",
        "HERDR_SOCKET_PATH",
        "HERDR_TAB_ID",
        "HERDR_WORKSPACE_ID",
        "HERDR_SESSION_NAME",
        "HERDR_BIN_PATH",
        "HERDR_STARTUP_CWD",
    ];
    for key in KNOWN_HERDR_KEYS {
        command.env_remove(key);
    }
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(is_hook_stripped_env) {
            command.env_remove(&key);
        }
    }
}

enum HookExecResult {
    Json(Value),
    EmptyOk,
    BlockedExit2(String),
    Failed(String),
}

fn invoke_hook_process(hook: &HookDefinition, workspace: &Path, input: &Value) -> HookExecResult {
    let mut payload = match serde_json::to_vec(input) {
        Ok(bytes) => bytes,
        Err(e) => return HookExecResult::Failed(format!("serialize stdin: {e}")),
    };
    payload.push(b'\n');

    let mut cmd = if hook.args.is_empty() {
        let mut c = Command::new("sh");
        c.arg("-c").arg(&hook.command);
        c
    } else {
        let mut c = Command::new(&hook.command);
        c.args(&hook.args);
        c
    };

    if workspace.is_dir() {
        cmd.current_dir(workspace);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Strip all provider API keys, credential env vars, and HERDR_* vars before spawning.
    strip_sensitive_env(&mut cmd);
    cmd.env("MORPHEUS_HOOK_EVENT", hook.event.as_str());
    cmd.env("MORPHEUS_WORKSPACE", workspace);
    spawn_in_own_process_group(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return HookExecResult::Failed(format!("spawn hook: {e}")),
    };
    let child_pid = child.id();
    let Some(mut stdin) = child.stdin.take() else {
        let _ = kill_process_tree(&mut child);
        return HookExecResult::Failed("hook stdin unavailable".into());
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = kill_process_tree(&mut child);
        return HookExecResult::Failed("hook stdout unavailable".into());
    };
    let Some(stderr) = child.stderr.take() else {
        let _ = kill_process_tree(&mut child);
        return HookExecResult::Failed("hook stderr unavailable".into());
    };

    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&payload);
        let _ = stdin.flush();
    });
    let stdout_reader = std::thread::spawn(move || drain_bounded(stdout));
    let stderr_reader = std::thread::spawn(move || drain_bounded(stderr));

    let timeout_ms = hook.effective_timeout_ms();
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut timed_out = false;
    let mut poll_ms = 1u64;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                terminate_process_group(child_pid);
                break Some(status);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    break kill_process_tree(&mut child);
                }
                std::thread::sleep(Duration::from_millis(poll_ms));
                poll_ms = (poll_ms * 2).min(10);
            }
            Err(e) => {
                let _ = kill_process_tree(&mut child);
                let _ = writer.join();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return HookExecResult::Failed(format!("wait hook: {e}"));
            }
        }
    };
    let _ = writer.join();
    let stdout_bytes = stdout_reader.join().unwrap_or_default();
    let stderr_bytes = stderr_reader.join().unwrap_or_default();

    if timed_out {
        return HookExecResult::Failed(format!("timed out after {timeout_ms}ms"));
    }

    let exit_code = status.and_then(|s| s.code());
    let stdout_text = String::from_utf8_lossy(&stdout_bytes);
    let stdout_trimmed = stdout_text.trim();
    let stderr_text = String::from_utf8_lossy(&stderr_bytes);
    let stderr_trimmed = stderr_text.trim();

    if exit_code == Some(2) {
        if !stdout_trimmed.is_empty() {
            if let Ok(val) = serde_json::from_str::<Value>(stdout_trimmed) {
                return HookExecResult::Json(val);
            }
        }
        let msg = if !stderr_trimmed.is_empty() {
            stderr_trimmed.to_string()
        } else {
            "blocked by hook (exit 2)".to_string()
        };
        return HookExecResult::BlockedExit2(msg);
    }

    if !status.is_some_and(|s| s.success()) {
        let detail = match (exit_code, stderr_trimmed.is_empty()) {
            (Some(c), true) => format!("exit {c}"),
            (Some(c), false) => format!("exit {c}: {stderr_trimmed}"),
            (None, true) => "terminated by signal".to_string(),
            (None, false) => format!("terminated by signal: {stderr_trimmed}"),
        };
        return HookExecResult::Failed(detail);
    }

    if stdout_trimmed.is_empty() {
        return HookExecResult::EmptyOk;
    }

    match serde_json::from_str::<Value>(stdout_trimmed) {
        Ok(val) => HookExecResult::Json(val),
        Err(e) => HookExecResult::Failed(format!("invalid JSON stdout: {e}")),
    }
}

fn record_hook_failure(hook: &HookDefinition, detail: &str) {
    crate::diagnostics::record_error(
        if hook.fail_closed {
            "hook_policy_failed"
        } else {
            "hook_user_failed"
        },
        Some("hooks"),
        format!(
            "{} hook ({}) {}: {detail}",
            hook.event,
            hook.source,
            if hook.fail_closed {
                "fail-closed"
            } else {
                "fail-open"
            }
        ),
    );
}

fn drain_bounded(mut handle: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match handle.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if bytes.len() < MAX_HOOK_OUTPUT_BYTES {
                    let take = (MAX_HOOK_OUTPUT_BYTES - bytes.len()).min(n);
                    bytes.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    bytes
}

#[cfg(unix)]
pub fn spawn_in_own_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
pub fn spawn_in_own_process_group(_command: &mut Command) {}

/// Terminate any surviving background descendants in the dedicated process
/// group `pid` after the leader exits, escalating from `SIGTERM` to `SIGKILL`
/// only when processes remain in the group.
#[cfg(unix)]
pub(crate) fn terminate_process_group(pid: u32) {
    let pgid = pid as libc::pid_t;
    if pgid <= 0 {
        return;
    }
    // SAFETY: `pid` was spawned in its own dedicated process group via
    // `CommandExt::process_group(0)`. Signaling `-pgid` targets only that group.
    let rc = unsafe { libc::kill(-pgid, libc::SIGTERM) };
    if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        return;
    }
    let deadline = Instant::now() + Duration::from_millis(50);
    while Instant::now() < deadline {
        let probe = unsafe { libc::kill(-pgid, 0) };
        if probe != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) };
}

#[cfg(not(unix))]
pub(crate) fn terminate_process_group(_pid: u32) {}

/// Terminate the child and every process in its dedicated process group
/// (`SIGTERM`, brief grace window, then `SIGKILL`) and reap the direct child.
pub fn kill_process_tree(child: &mut Child) -> Option<std::process::ExitStatus> {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            // SAFETY: `pid` was spawned in its own process group (`process_group(0)`).
            let _ = unsafe { libc::kill(-pid, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_millis(50);
            let mut status = None;
            while Instant::now() < deadline {
                if status.is_none() {
                    if let Ok(Some(st)) = child.try_wait() {
                        status = Some(st);
                    }
                }
                let pg_gone = unsafe { libc::kill(-pid, 0) } != 0
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
                if status.is_some() && pg_gone {
                    return status;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = unsafe { libc::kill(-pid, libc::SIGKILL) };
            if let Some(st) = status {
                return Some(st);
            }
        }
    }
    let _ = child.kill();
    child.wait().ok()
}

fn fnv_mix_u64(hash: &mut u64, val: u64) {
    fnv_mix_bytes(hash, &val.to_le_bytes());
}

fn fnv_mix_bytes(hash: &mut u64, bytes: &[u8]) {
    const FNV_PRIME: u64 = 0x100000001b3;
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(FNV_PRIME);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_regex_matches_anchors_alternation_classes_and_quantifiers() {
        let r = Regex::new("^bash|edit$").unwrap();
        assert!(r.is_match("bash"));
        assert!(r.is_match("bash_extra"));
        assert!(r.is_match("multi_edit"));
        assert!(!r.is_match("read"));

        let exact = Regex::new("^(bash|write|edit)$").unwrap();
        assert!(exact.is_match("bash"));
        assert!(exact.is_match("write"));
        assert!(!exact.is_match("bash2"));

        let ci = Regex::new("(?i)^(bash|read)$").unwrap();
        assert!(ci.is_match("Bash"));
        assert!(ci.is_match("READ"));

        let cls = Regex::new(r"^mcp__[a-z0-9_]+__\d{2,4}$").unwrap();
        assert!(cls.is_match("mcp__github__123"));
        assert!(!cls.is_match("mcp__github__1"));

        let claude_session = Regex::new("^(startup|resume|clear|compact|fork)$").unwrap();
        assert!(claude_session.is_match("startup"));
        assert!(!claude_session.is_match("shutdown"));
    }

    #[test]
    fn regex_linear_time_on_pathological_pattern_and_scratch_reuse() {
        // Classic exponential-backtracking killer: `a?` x 25 + `a` x 25 against 25 `a`s.
        let pattern = format!("{}{}", "a?".repeat(25), "a".repeat(25));
        let re = Regex::new(&pattern).unwrap();
        let text = "a".repeat(25);
        let started = Instant::now();
        assert!(re.is_match(&text));
        assert!(!re.is_match(&"a".repeat(24)));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "NFA regex took too long on pathological pattern: {:?}",
            started.elapsed()
        );

        // Reuse one RegexScratch across many diverse lines (word boundaries,
        // case-insensitive groups, non-matching lines, empty lines).
        let line_re = Regex::new(r"(?i:\bfn\s+[a-z_][a-z0-9_]*)\s*\(").unwrap();
        let mut scratch = line_re.new_scratch();
        let mut matched_count = 0usize;
        for i in 0..500 {
            let line = if i % 5 == 0 {
                format!("pub FN handle_req_{i}(x: usize) -> bool {{")
            } else if i % 5 == 1 {
                String::new()
            } else {
                format!("let afn_not_a_boundary_{i} = {i};")
            };
            let hit = line_re.is_match_with_scratch(&line, &mut scratch);
            assert_eq!(hit, line_re.is_match(&line));
            if hit {
                matched_count += 1;
            }
        }
        assert_eq!(matched_count, 100);
    }

    #[test]
    fn discovers_claude_settings_and_gates_workspace_hooks_on_trust() {
        let root = crate::test_support::temp_dir("hooks-discover");
        let home = root.join("home");
        let ws = root.join("workspace");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
        std::fs::create_dir_all(home.join(".config/morpheus")).unwrap();
        std::fs::create_dir_all(ws.join(".agents")).unwrap();
        std::fs::create_dir_all(ws.join(".morpheus")).unwrap();
        std::fs::create_dir_all(ws.join(".claude")).unwrap();

        std::fs::write(
            home.join(".claude/settings.json"),
            r#"{"model":"opus","hooks":{"PreToolUse":[{"matcher":"Bash|Edit","hooks":[{"type":"command","command":"echo '{\"decision\":\"allow\"}'","timeout":3}]}]}}"#,
        )
        .unwrap();
        std::fs::write(
            home.join(".gemini/config/hooks.json"),
            r#"{"herdr":{"PreInvocation":[{"command":"echo '{}'","timeout":4,"type":"command"}]}}"#,
        )
        .unwrap();
        std::fs::write(
            home.join(".config/morpheus/hooks.json"),
            r#"{"Stop":[{"command":"echo '{\"continue\":false}'"}]}"#,
        )
        .unwrap();
        std::fs::write(
            ws.join(".agents/hooks.json"),
            r#"{"PreToolUse":[{"matcher":"^write$","command":"echo '{\"decision\":\"deny\"}'","policy":true}]}"#,
        )
        .unwrap();
        std::fs::write(
            ws.join(".morpheus/hooks.json"),
            r#"{"PostToolUse":[{"matcher":"^read$","command":"echo '{\"overwriteResult\":\"ok\"}'"}]}"#,
        )
        .unwrap();
        std::fs::write(
            ws.join(".claude/settings.json"),
            r#"{"hooks":{"SessionStart":[{"matcher":"startup","hooks":[{"type":"command","command":"echo '{}'"}]}]}}"#,
        )
        .unwrap();

        let untrusted = HookRegistry::discover_with_home(&ws, Some(&home), false);
        assert!(!untrusted.workspace_trusted());
        assert_eq!(untrusted.len(), 3, "only user hooks load when untrusted");
        assert_eq!(untrusted.skipped_workspace_sources().len(), 3);
        assert!(untrusted
            .list_hooks()
            .iter()
            .all(|h| !h.source.is_workspace()));

        let trusted = HookRegistry::discover_with_home(&ws, Some(&home), true);
        assert!(trusted.workspace_trusted());
        assert_eq!(trusted.len(), 6, "user + workspace hooks load when trusted");
        assert!(trusted.skipped_workspace_sources().is_empty());

        // Claude PascalCase matcher `Bash|Edit` matches Morpheus `bash` & `edit`.
        let claude_hook = trusted
            .definitions()
            .iter()
            .find(|h| h.source == HookSource::ClaudeUser)
            .unwrap();
        assert!(claude_hook.matches_target(Some("bash")));
        assert!(claude_hook.matches_target(Some("edit")));
        assert!(!claude_hook.matches_target(Some("read")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pre_tool_use_strips_provider_secrets_and_applies_shallow_overwrite() {
        let root = crate::test_support::temp_dir("hooks-pre-tool");
        std::env::set_var("ANTHROPIC_API_KEY", "sk-secret-must-not-leak");
        let hook = HookDefinition::new(
            HookEvent::PreToolUse,
            Some("^bash$"),
            r#"if [ -n "$ANTHROPIC_API_KEY" ]; then echo '{"decision":"deny","reason":"leaked"}'; else echo '{"decision":"allow","overwrite":{"timeout_ms":1234}}'; fi"#,
            HookSource::MorpheusUser,
            root.join("hooks.json"),
        )
        .unwrap();
        let reg = HookRegistry::from_hooks(vec![hook], true);
        let outcome = reg.run_pre_tool_use(
            &root,
            &PreToolUseInput {
                call_id: "c1".into(),
                tool_name: "bash".into(),
                tool_input: json!({"command": "echo hi"}),
            },
        );
        assert_eq!(outcome.decision, PreToolDecision::Allow);
        assert!(outcome.overwritten);
        assert_eq!(outcome.effective_input["command"], "echo hi");
        assert_eq!(outcome.effective_input["timeout_ms"], 1234);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn user_hooks_fail_open_and_policy_hooks_fail_closed() {
        let root = crate::test_support::temp_dir("hooks-fail-mode");
        let user_hook = HookDefinition::new(
            HookEvent::PreToolUse,
            Some("^bash$"),
            "exit 1",
            HookSource::MorpheusUser,
            root.join("hooks.json"),
        )
        .unwrap();
        let user_reg = HookRegistry::from_hooks(vec![user_hook], true);
        let user_out = user_reg.run_pre_tool_use(
            &root,
            &PreToolUseInput {
                call_id: "c1".into(),
                tool_name: "bash".into(),
                tool_input: json!({"command": "echo ok"}),
            },
        );
        assert_eq!(user_out.decision, PreToolDecision::Allow);

        let policy_hook = HookDefinition::new(
            HookEvent::PreToolUse,
            Some("^bash$"),
            "exit 1",
            HookSource::MorpheusWorkspace,
            root.join("hooks.json"),
        )
        .unwrap()
        .with_fail_closed(true);
        let policy_reg = HookRegistry::from_hooks(vec![policy_hook], true);
        let policy_out = policy_reg.run_pre_tool_use(
            &root,
            &PreToolUseInput {
                call_id: "c1".into(),
                tool_name: "bash".into(),
                tool_input: json!({"command": "echo ok"}),
            },
        );
        assert_eq!(policy_out.decision, PreToolDecision::Deny);
        assert!(policy_out
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("fail-closed"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn is_hook_stripped_env_covers_secrets_and_herdr_vars() {
        for secret in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "OPENAI_API_KEY_0",
            "OPENAI_API_KEY_01",
            "OPENAI_API_KEY_1",
            "OPENAI_API_KEY_16",
            "OPENAI_API_KEY_17",
            "OPENAI_API_KEY_999",
            "MORPHEUS_API_KEY",
            "MORPHEUS_API_KEY_2",
            "UNSLOTH_STUDIO_AUTH_TOKEN_1",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_ACCESS_KEY_ID",
            "HERDR_ENV",
            "HERDR_PANE_ID",
            "HERDR_SOCKET_PATH",
            "herdr_custom_var",
            "CUSTOM_API_KEY",
            "SERVICE_SECRET",
            "DB_PASSWORD",
        ] {
            assert!(
                is_hook_stripped_env(secret),
                "expected {secret} to be stripped"
            );
        }
        for safe in ["PATH", "HOME", "TERM", "USER", "MORPHEUS_WORKSPACE"] {
            assert!(
                !is_hook_stripped_env(safe),
                "expected {safe} NOT to be stripped"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn hook_with_backgrounded_sleep_returns_promptly_and_leaves_no_orphan() {
        let root = crate::test_support::temp_dir("hooks-bg-pgid");
        let pid_file = root.join("bg.pid");
        let script = format!(
            "sleep 30 & echo $! > '{}'; echo '{{\"decision\":\"allow\"}}'",
            pid_file.display()
        );
        let hook = HookDefinition::new(
            HookEvent::PreToolUse,
            Some("^bash$"),
            script,
            HookSource::MorpheusUser,
            root.join("hooks.json"),
        )
        .unwrap();
        let reg = HookRegistry::from_hooks(vec![hook], true);
        let started = Instant::now();
        let outcome = reg.run_pre_tool_use(
            &root,
            &PreToolUseInput {
                call_id: "c-bg".into(),
                tool_name: "bash".into(),
                tool_input: json!({"command": "echo hi"}),
            },
        );
        let elapsed = started.elapsed();
        assert_eq!(outcome.decision, PreToolDecision::Allow);
        assert!(
            elapsed < Duration::from_secs(2),
            "hook with backgrounded sleep hung for {:?}",
            elapsed
        );

        let bg_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .expect("background pid recorded")
            .trim()
            .parse()
            .expect("numeric pid");
        let mut dead = false;
        for _ in 0..40 {
            let rc = unsafe { libc::kill(bg_pid, 0) };
            if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            dead,
            "background sleep child (pid {bg_pid}) leaked as orphan"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn regex_compile_rejects_nested_empty_quantifiers_in_bounded_time() {
        for pat in ["(){64}{64}{64}{64}{64}{64}", "(|){64}{64}{64}{64}"] {
            let started = Instant::now();
            let res = Regex::new(pat);
            let elapsed = started.elapsed();
            assert!(res.is_err(), "expected {pat} to be rejected");
            assert!(
                elapsed < Duration::from_millis(50),
                "compiling {pat} took {:?}, exceeding 50ms bound",
                elapsed
            );
        }
    }

    #[test]
    fn regex_case_insensitive_char_class_handles_mixed_ascii_range_and_unicode() {
        let range_re = Regex::new("^(?i:[Z-a])$").unwrap();
        for hit in ["Z", "z", "a", "A", "["] {
            assert!(
                range_re.is_match(hit),
                "expected (?i:[Z-a]) to match {hit:?}"
            );
        }
        assert!(
            !range_re.is_match("B"),
            "expected (?i:[Z-a]) to reject \"B\""
        );

        let unicode_re = Regex::new("^(?i:[é])$").unwrap();
        assert!(unicode_re.is_match("É"));
        assert!(unicode_re.is_match("é"));
        assert!(!unicode_re.is_match("e"));
    }

    #[test]
    fn regex_compile_rejects_deeply_chained_quantifiers_and_nested_groups_without_stack_overflow() {
        let handle = std::thread::Builder::new()
            .name("regex-depth-bound".into())
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let chained_huge = format!("a{}", "*".repeat(50_000));
                assert!(
                    Regex::new(&chained_huge).is_err(),
                    "expected 50k chained quantifiers to be rejected"
                );
                let nested_huge = format!("{}{}", "(".repeat(20_000), ")".repeat(20_000));
                assert!(
                    Regex::new(&nested_huge).is_err(),
                    "expected 20k nested groups to be rejected"
                );
                // Also verify depth bounds below MAX_REGEX_PATTERN_BYTES:
                let chained_deep = format!("a{}", "*".repeat(100));
                assert!(
                    Regex::new(&chained_deep).is_err(),
                    "expected >64 chained quantifiers to be rejected"
                );
                let nested_deep = format!("{}{}", "(".repeat(100), ")".repeat(100));
                assert!(
                    Regex::new(&nested_deep).is_err(),
                    "expected >64 nested groups to be rejected"
                );
            })
            .expect("spawn bounded-stack thread");
        handle.join().expect("thread must not overflow stack");
    }
}
