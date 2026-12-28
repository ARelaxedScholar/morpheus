//! Per-host, per-tab append-only sight ledger.
//!
//! One JSONL file per `(host, tab)`: `logs/<host>-<tab>.jsonl`. No two writers
//! share a file. Rows are hash-chained with SHA-256 and carry a monotonic
//! `seq`. A refusal is still a row.

use crate::error::{Result, RuntimeError};
use crate::hash::sha256_hex;
use crate::profiles::{prompt_section_names, toolset_names};
use morpheus_core::{
    BudgetMeterMode, EdgMode, FreehandMode, PolicyAxes, ReceiptsMode, RefusalReason,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Previous-hash value for the first row of a log.
pub const GENESIS_SHA256: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Initial tail window used by [`SightLedger::last_row`]. Doubles until it
/// covers the last non-empty line, so rows of any size are read faithfully.
const TAIL_WINDOW_BYTES: u64 = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RowKind {
    RequestShaped,
    ResponseObserved,
    DeliveryRefused,
    VerificationFailed,
    MarkRecorded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRef {
    pub id: String,
    pub child: String,
    pub parent_grant: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteRef {
    pub provider: String,
    pub model: String,
    pub tier: String,
}

impl RouteRef {
    pub fn new(provider: impl Into<String>, model: impl Into<String>, tier: &str) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            tier: tier.to_string(),
        }
    }
}

/// Policy snapshot as recorded on the ledger (names, not raw masks).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicySnapshot {
    pub freehand: String,
    pub toolsets: Vec<String>,
    pub prompt_sections: Vec<String>,
    pub receipts: String,
    pub edg: String,
    pub budget_meter: String,
}

impl PolicySnapshot {
    pub fn from_axes(axes: &PolicyAxes) -> Self {
        Self {
            freehand: match axes.freehand {
                FreehandMode::Off => "off".into(),
                FreehandMode::On => "on".into(),
            },
            toolsets: toolset_names(axes.toolsets),
            prompt_sections: prompt_section_names(axes.prompt_sections),
            receipts: match axes.receipts {
                ReceiptsMode::Full => "full".into(),
                ReceiptsMode::Handle => "handle".into(),
            },
            edg: match axes.edg {
                EdgMode::Off => "off".into(),
                EdgMode::GdrCcs => "gdr_ccs".into(),
            },
            budget_meter: match axes.budget_meter {
                BudgetMeterMode::Off => "off".into(),
                BudgetMeterMode::Visible => "visible".into(),
            },
        }
    }
}

/// Ablation accounting written on every shaped request (§5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShapeAccounting {
    pub prefix_bytes: u64,
    pub prefix_tokens: u64,
    pub tools_count: u64,
    pub tools_bytes: u64,
    pub request_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElidedRef {
    pub receipt_id: String,
    pub handle: String,
    pub bytes: u64,
    pub retrievable_by: String,
}

impl ElidedRef {
    pub fn new(receipt_id: impl Into<String>, handle: impl Into<String>, bytes: u64) -> Self {
        Self {
            receipt_id: receipt_id.into(),
            handle: handle.into(),
            bytes,
            retrievable_by: "read_handle".into(),
        }
    }
}

/// Mark evidence recorded in the ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkRow {
    pub task_id: String,
    /// Caller-authored description. Recorded for audit; never injected into a
    /// prompt (verified cards use a verifier-generated summary).
    pub claim: String,
    pub verifier: String,
    /// Verifier-specific evidence (command, args, exit code, expected hash,
    /// crate dir). Missing on rows written before this field existed.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub verifier_params: Value,
    pub artifact_ref: String,
    pub artifact_sha256: String,
    pub mark_state: String,
}

/// One ledger row. Field order is fixed, so serialization is deterministic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerRow {
    pub seq: u64,
    pub recorded_at_unix_ms: u64,
    pub kind: RowKind,
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<RouteRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<PolicySnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape: Option<ShapeAccounting>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub elided: Vec<ElidedRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refusals: Vec<String>,
    /// Mask axes a delegated child dropped because its target adapter has no
    /// official enforcement mechanism for them. Empty for a fully enforced
    /// run, so existing ledger hashes are unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relaxed_axes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<MarkRow>,
    #[serde(default)]
    pub prev_row_sha256: String,
    #[serde(default)]
    pub row_sha256: String,
}

impl LedgerRow {
    fn base(kind: RowKind, request_id: impl Into<String>) -> Self {
        Self {
            seq: 0,
            recorded_at_unix_ms: crate::now_unix_ms(),
            kind,
            request_id: request_id.into(),
            run: None,
            harness: None,
            route: None,
            policy: None,
            shape: None,
            elided: Vec::new(),
            refusals: Vec::new(),
            relaxed_axes: Vec::new(),
            reason: None,
            detail: None,
            turn_count: None,
            verifier: None,
            mark_state: None,
            mark: None,
            prev_row_sha256: String::new(),
            row_sha256: String::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn request_shaped(
        request_id: impl Into<String>,
        harness: impl Into<String>,
        route: RouteRef,
        policy: PolicySnapshot,
        shape: ShapeAccounting,
    ) -> Self {
        let mut row = Self::base(RowKind::RequestShaped, request_id);
        row.harness = Some(harness.into());
        row.route = Some(route);
        row.policy = Some(policy);
        row.shape = Some(shape);
        row
    }

    /// Record the adapter axes this request could not enforce. The relaxation
    /// is part of the shaped row, so it is part of the hash chain and can never
    /// be a silent widening.
    pub fn with_relaxed_axes(mut self, relaxed_axes: Vec<String>) -> Self {
        self.relaxed_axes = relaxed_axes;
        self
    }

    pub fn response_observed(
        request_id: impl Into<String>,
        harness: impl Into<String>,
        turn_count: u64,
    ) -> Self {
        let mut row = Self::base(RowKind::ResponseObserved, request_id);
        row.harness = Some(harness.into());
        row.turn_count = Some(turn_count);
        row
    }

    pub fn delivery_refused(
        request_id: impl Into<String>,
        harness: impl Into<String>,
        reason: RefusalReason,
        detail: impl Into<String>,
    ) -> Self {
        let mut row = Self::base(RowKind::DeliveryRefused, request_id);
        row.harness = Some(harness.into());
        row.reason = Some(refusal_reason_str(reason).to_string());
        row.refusals = vec![refusal_reason_str(reason).to_string()];
        row.detail = Some(detail.into());
        row
    }

    pub fn verification_failed(
        request_id: impl Into<String>,
        verifier: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        let mut row = Self::base(RowKind::VerificationFailed, request_id);
        row.verifier = Some(verifier.into());
        row.detail = Some(detail.into());
        row
    }

    pub fn mark_recorded(request_id: impl Into<String>, mark: MarkRow) -> Self {
        let mut row = Self::base(RowKind::MarkRecorded, request_id);
        row.verifier = Some(mark.verifier.clone());
        row.mark_state = Some(mark.mark_state.clone());
        row.mark = Some(mark);
        row
    }

    /// Compute the SHA-256 over the row with `row_sha256` blanked, including the `prev` link.
    pub fn try_compute_sha256(&self) -> Result<String> {
        if self.row_sha256.is_empty() {
            let bytes = serde_json::to_vec(self)?;
            return Ok(sha256_hex(&bytes));
        }
        let mut clone = self.clone();
        clone.row_sha256.clear();
        let bytes = serde_json::to_vec(&clone)?;
        Ok(sha256_hex(&bytes))
    }

    /// SHA-256 over the row with `row_sha256` blanked, including the `prev` link.
    pub fn compute_sha256(&self) -> String {
        self.try_compute_sha256().unwrap_or_default()
    }

    fn compute_sha256_mut(&mut self) -> Result<String> {
        let saved = std::mem::take(&mut self.row_sha256);
        let bytes = serde_json::to_vec(self);
        self.row_sha256 = saved;
        let bytes = bytes?;
        Ok(sha256_hex(&bytes))
    }

    fn seal(mut self, seq: u64, prev_row_sha256: String) -> Result<Self> {
        self.seq = seq;
        self.prev_row_sha256 = prev_row_sha256;
        self.row_sha256.clear();
        self.row_sha256 = self.try_compute_sha256()?;
        Ok(self)
    }
}

/// Exact snake_case vocabulary for the ledger (§2.4).
pub fn refusal_reason_str(reason: RefusalReason) -> &'static str {
    match reason {
        RefusalReason::BelowTierCrossover => "below_tier_crossover",
        RefusalReason::ToolsetNotGranted => "toolset_not_granted",
        RefusalReason::PromptSectionNotGranted => "prompt_section_not_granted",
        RefusalReason::UnboundReceipt => "unbound_receipt",
        RefusalReason::StalePolicy => "stale_policy",
        RefusalReason::UnknownHarness => "unknown_harness",
        RefusalReason::UnsupportedAdapterAxis => "unsupported_adapter_axis",
        RefusalReason::MalformedBarricadeArtifact => "malformed_barricade_artifact",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainReport {
    pub rows: u64,
    pub head_sha256: String,
    pub verified: bool,
}

/// One append-only log file.
#[derive(Debug, Clone)]
pub struct SightLedger {
    dir: PathBuf,
    host: String,
    tab: String,
    path: PathBuf,
}

impl SightLedger {
    pub fn open(
        dir: impl AsRef<Path>,
        host: impl Into<String>,
        tab: impl Into<String>,
    ) -> Result<Self> {
        let host = host.into();
        let tab = tab.into();
        if host.is_empty() || tab.is_empty() {
            return Err(RuntimeError::Ledger(
                "host and tab must both be non-empty".into(),
            ));
        }
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{host}-{tab}.jsonl"));
        Ok(Self {
            dir,
            host,
            tab,
            path,
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn tab(&self) -> &str {
        &self.tab
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Sidecar file where truncated/torn trailing bytes recovered after a
    /// mid-write crash are preserved for audit without polluting `*.jsonl`.
    pub fn quarantine_path(&self) -> PathBuf {
        quarantine_path_for(&self.path)
    }

    /// Detect and truncate/quarantine an incomplete trailing JSONL line (for
    /// example after a mid-write crash), leaving all valid prior rows intact.
    ///
    /// Returns `Ok(true)` if a torn trailing line was quarantined and
    /// truncated, or `Ok(false)` if the ledger was already clean or absent.
    pub fn recover_torn_tail(&self) -> Result<bool> {
        let mut file = match OpenOptions::new().read(true).append(true).open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        file.lock()?;
        let (_, _, recovered) = Self::recover_and_read_last_row(&self.path, &mut file)?;
        Ok(recovered)
    }

    /// Append one row, assigning `seq` and the hash-chain link.
    ///
    /// Writers take an exclusive lock on the ledger file for the whole
    /// read-head/seal/append sequence, and the serialized row plus its trailing
    /// newline is written with a single `write_all`. If a prior crash left a
    /// torn trailing JSONL line at EOF, it is quarantined to
    /// `<ledger>.quarantine` and truncated before sealing the new row so valid
    /// prior rows and the hash chain recover deterministically.
    pub fn append(&self, row: LedgerRow) -> Result<LedgerRow> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.path)?;
        file.lock()?;
        let (last_row, needs_leading_newline, _) =
            Self::recover_and_read_last_row(&self.path, &mut file)?;
        let (seq, prev) = match last_row {
            Some(last) => (last.seq + 1, last.row_sha256),
            None => (1, GENESIS_SHA256.to_string()),
        };
        let sealed = row.seal(seq, prev)?;
        let mut line = Vec::new();
        if needs_leading_newline {
            line.push(b'\n');
        }
        serde_json::to_writer(&mut line, &sealed)?;
        line.push(b'\n');
        file.write_all(&line)?;
        file.sync_all()?;
        Ok(sealed)
    }

    /// Read only the last non-empty row by seeking to a growing tail window.
    ///
    /// The window starts at [`TAIL_WINDOW_BYTES`] and doubles until it reaches
    /// a newline boundary preceding the final row (or covers the whole file),
    /// so a single row larger than the window is still parsed faithfully.
    /// Readers take a shared lock so a concurrent append is never observed
    /// halfway through its row.
    pub fn last_row(&self) -> Result<Option<LedgerRow>> {
        let Some(mut file) = self.open_for_read()? else {
            return Ok(None);
        };
        file.lock_shared()?;
        Self::read_last_row(&mut file)
    }

    fn recover_and_read_last_row(
        path: &Path,
        file: &mut File,
    ) -> Result<(Option<LedgerRow>, bool, bool)> {
        let len = file.metadata()?.len();
        let Some(span) = Self::find_last_non_empty_line(file, len)? else {
            return Ok((None, false, false));
        };

        if let Ok(row) = Self::parse_ledger_row_bytes(&span.bytes) {
            return Ok((Some(row), !span.file_ends_with_newline, false));
        }

        // The final non-empty line is incomplete/corrupt (for example a crash
        // mid-write). Quarantine the exact trailing bytes and truncate cleanly
        // to the preceding newline boundary (or byte 0 if it was the first row).
        file.seek(SeekFrom::Start(span.file_start))?;
        let mut torn_bytes = Vec::new();
        file.read_to_end(&mut torn_bytes)?;
        quarantine_torn_tail(path, &torn_bytes);
        file.set_len(span.file_start)?;
        file.sync_all()?;

        if span.file_start == 0 {
            return Ok((None, false, true));
        }

        let prev_row = Self::read_last_row_before(file, span.file_start)?;
        Ok((prev_row, false, true))
    }

    fn read_last_row(file: &mut File) -> Result<Option<LedgerRow>> {
        let len = file.metadata()?.len();
        let Some(span) = Self::find_last_non_empty_line(file, len)? else {
            return Ok(None);
        };
        match Self::parse_ledger_row_bytes(&span.bytes) {
            Ok(row) => Ok(Some(row)),
            Err(_) if !span.file_ends_with_newline => {
                // Unterminated partial line at EOF (crash mid-write before a
                // writer has recovered it): return the last complete prior row.
                if span.file_start == 0 {
                    Ok(None)
                } else {
                    Self::read_last_row_before(file, span.file_start)
                }
            }
            Err(err) => Err(err),
        }
    }

    fn read_last_row_before(file: &mut File, end_offset: u64) -> Result<Option<LedgerRow>> {
        let Some(span) = Self::find_last_non_empty_line(file, end_offset)? else {
            return Ok(None);
        };
        let row = Self::parse_ledger_row_bytes(&span.bytes)?;
        Ok(Some(row))
    }

    fn parse_ledger_row_bytes(bytes: &[u8]) -> Result<LedgerRow> {
        let line = std::str::from_utf8(bytes)
            .map_err(|e| RuntimeError::Ledger(format!("invalid utf-8: {e}")))?;
        serde_json::from_str::<LedgerRow>(line)
            .map_err(|e| RuntimeError::Ledger(format!("invalid final row: {e}")))
    }

    fn find_last_non_empty_line(file: &mut File, end_offset: u64) -> Result<Option<LastLineSpan>> {
        if end_offset == 0 {
            return Ok(None);
        }

        let mut window = TAIL_WINDOW_BYTES.min(end_offset);
        loop {
            let start = end_offset - window;
            let read_len = (end_offset - start) as usize;
            file.seek(SeekFrom::Start(start))?;
            let mut buf = vec![0u8; read_len];
            file.read_exact(&mut buf)?;

            let file_ends_with_newline = buf.last() == Some(&b'\n');

            // The last non-empty segment is the final row, unless the window
            // starts mid-line and that segment is the window's first one: then
            // it may be truncated, so grow the window instead of parsing it.
            let mut last_non_empty: Option<(usize, usize)> = None;
            let mut cursor = 0usize;
            for segment in buf.split(|&b| b == b'\n') {
                let seg_start = cursor;
                let seg_end = cursor + segment.len();
                if !segment.trim_ascii().is_empty() {
                    last_non_empty = Some((seg_start, seg_end));
                }
                cursor = seg_end + 1;
            }

            match last_non_empty {
                Some((0, _)) if start > 0 => {
                    window = window.saturating_mul(2).min(end_offset);
                }
                Some((rel_start, rel_end)) => {
                    return Ok(Some(LastLineSpan {
                        file_start: start + rel_start as u64,
                        bytes: buf[rel_start..rel_end].to_vec(),
                        file_ends_with_newline,
                    }));
                }
                None => {
                    if start == 0 {
                        // Region is non-empty but holds no rows (whitespace only).
                        return Ok(None);
                    }
                    window = window.saturating_mul(2).min(end_offset);
                }
            }
        }
    }

    /// Find the most recent `MarkRecorded` or `VerificationFailed` row by
    /// scanning backward from EOF in growing tail windows, avoiding a full-file
    /// JSON parse on every startup or turn completion.
    pub fn latest_mark_kind(&self) -> Result<Option<RowKind>> {
        let Some(mut file) = self.open_for_read()? else {
            return Ok(None);
        };
        file.lock_shared()?;
        let len = file.metadata()?.len();
        if len == 0 {
            return Ok(None);
        }
        let mut window = TAIL_WINDOW_BYTES.min(len);
        let mut checked_from = len;
        loop {
            let start = len - window;
            let read_len = checked_from - start;
            if read_len == 0 {
                return Ok(None);
            }
            file.seek(SeekFrom::Start(start))?;
            let mut buf = vec![0u8; read_len as usize];
            file.read_exact(&mut buf)?;

            // When starting mid-file, skip the first (possibly truncated) line
            // and re-include it in the next larger window.
            let slice = if start > 0 {
                match buf.iter().position(|&b| b == b'\n') {
                    Some(nl) => {
                        checked_from = start + (nl as u64) + 1;
                        &buf[nl + 1..]
                    }
                    None => {
                        if window >= len {
                            return Ok(None);
                        }
                        window = window.saturating_mul(2).min(len);
                        continue;
                    }
                }
            } else {
                checked_from = 0;
                &buf[..]
            };

            for raw_line in slice.rsplit(|&b| b == b'\n') {
                let trimmed = raw_line.trim_ascii();
                if trimmed.is_empty() {
                    continue;
                }
                // Fast byte prefilter before JSON parsing: only mark rows carry these kinds.
                let is_mark_candidate = trimmed.windows(12).any(|w| w == b"MarkRecorded")
                    || trimmed.windows(18).any(|w| w == b"VerificationFailed");
                if !is_mark_candidate {
                    continue;
                }
                if let Ok(line_str) = std::str::from_utf8(trimmed) {
                    if let Ok(row) = serde_json::from_str::<LedgerRow>(line_str) {
                        if matches!(
                            row.kind,
                            RowKind::MarkRecorded | RowKind::VerificationFailed
                        ) {
                            return Ok(Some(row.kind));
                        }
                    }
                }
            }

            if checked_from == 0 || window >= len {
                return Ok(None);
            }
            window = window.saturating_mul(2).min(len);
        }
    }

    /// Read every row in order, under a shared lock.
    pub fn rows(&self) -> Result<Vec<LedgerRow>> {
        let Some(file) = self.open_for_read()? else {
            return Ok(Vec::new());
        };
        file.lock_shared()?;
        Self::read_rows(file)
    }

    fn read_rows(file: File) -> Result<Vec<LedgerRow>> {
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut rows = Vec::new();
        let mut line = String::new();
        let mut line_no = 0usize;
        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            line_no += 1;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let row: LedgerRow = serde_json::from_str(trimmed)
                .map_err(|e| RuntimeError::Ledger(format!("invalid row at line {line_no}: {e}")))?;
            rows.push(row);
        }
        Ok(rows)
    }

    fn open_for_read(&self) -> Result<Option<File>> {
        match File::open(&self.path) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Verify the whole file in one streaming pass and also return up to
    /// `tail_limit` most recent `(seq, kind)` pairs (newest first) without
    /// buffering the entire ledger in memory.
    pub fn verify_chain_with_recent(
        &self,
        tail_limit: usize,
    ) -> Result<(ChainReport, Vec<(u64, RowKind)>)> {
        let Some(file) = self.open_for_read()? else {
            return Ok((
                ChainReport {
                    rows: 0,
                    head_sha256: GENESIS_SHA256.to_string(),
                    verified: true,
                },
                Vec::new(),
            ));
        };
        file.lock_shared()?;
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut prev = GENESIS_SHA256.to_string();
        let mut count = 0u64;
        let mut recent: VecDeque<(u64, RowKind)> =
            VecDeque::with_capacity(tail_limit.saturating_add(1));
        let mut line = String::new();
        let mut line_no = 0usize;
        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            line_no += 1;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut row: LedgerRow = serde_json::from_str(trimmed)
                .map_err(|e| RuntimeError::Ledger(format!("invalid row at line {line_no}: {e}")))?;
            count += 1;
            if row.seq != count {
                return Err(RuntimeError::ChainBroken {
                    seq: row.seq,
                    detail: format!("expected seq {count}, found {}", row.seq),
                });
            }
            if row.prev_row_sha256 != prev {
                return Err(RuntimeError::ChainBroken {
                    seq: row.seq,
                    detail: "prev_row_sha256 does not match the previous row".into(),
                });
            }
            let recomputed = row.compute_sha256_mut()?;
            if recomputed != row.row_sha256 {
                return Err(RuntimeError::ChainBroken {
                    seq: row.seq,
                    detail: "row_sha256 does not match row contents".into(),
                });
            }
            prev = row.row_sha256;
            if tail_limit > 0 {
                if recent.len() == tail_limit {
                    recent.pop_front();
                }
                recent.push_back((row.seq, row.kind));
            }
        }
        let recent_rev: Vec<(u64, RowKind)> = recent.into_iter().rev().collect();
        Ok((
            ChainReport {
                rows: count,
                head_sha256: prev,
                verified: true,
            },
            recent_rev,
        ))
    }

    /// Verify the whole file: monotonic seq, previous-hash linkage, and the
    /// SHA-256 of every row against its stored `row_sha256`.
    pub fn verify_chain(&self) -> Result<ChainReport> {
        Ok(self.verify_chain_with_recent(0)?.0)
    }
}

struct LastLineSpan {
    file_start: u64,
    bytes: Vec<u8>,
    file_ends_with_newline: bool,
}

fn quarantine_path_for(ledger_path: &Path) -> PathBuf {
    let mut name = ledger_path.as_os_str().to_os_string();
    name.push(".quarantine");
    PathBuf::from(name)
}

fn quarantine_torn_tail(ledger_path: &Path, torn_bytes: &[u8]) {
    if torn_bytes.is_empty() {
        return;
    }
    let quarantine_path = quarantine_path_for(ledger_path);
    if let Ok(mut qfile) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&quarantine_path)
    {
        let _ = qfile.write_all(torn_bytes);
        if !torn_bytes.ends_with(b"\n") {
            let _ = qfile.write_all(b"\n");
        }
        let _ = qfile.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::sha256_handle;
    use morpheus_core::PolicyAxes;

    fn sample_request_row(id: &str) -> LedgerRow {
        let axes = PolicyAxes {
            freehand: FreehandMode::Off,
            toolsets: 0b0000_0011,
            prompt_sections: 0b0000_0101,
            receipts: ReceiptsMode::Handle,
            edg: EdgMode::GdrCcs,
            budget_meter: BudgetMeterMode::Visible,
        };
        let mut row = LedgerRow::request_shaped(
            id,
            "reasonix",
            RouteRef::new("deepseek", "deepseek-v4.1-pro", "frontier"),
            PolicySnapshot::from_axes(&axes),
            ShapeAccounting {
                prefix_bytes: 100,
                prefix_tokens: 25,
                tools_count: 2,
                tools_bytes: 40,
                request_sha256: sha256_hex(b"request"),
            },
        );
        row.elided
            .push(ElidedRef::new("r_1", sha256_handle(b"receipt"), 4096));
        row
    }

    #[test]
    fn append_and_verify_chain() {
        let dir = crate::test_support::temp_dir("ledger-chain");
        let ledger = SightLedger::open(&dir, "host-a", "tab-1").unwrap();

        let first = ledger.append(sample_request_row("req_1")).unwrap();
        let second = ledger
            .append(LedgerRow::response_observed("req_1", "reasonix", 1))
            .unwrap();
        let third = ledger
            .append(LedgerRow::delivery_refused(
                "req_2",
                "claude",
                RefusalReason::UnsupportedAdapterAxis,
                "freehand:on on native_cli",
            ))
            .unwrap();

        assert_eq!(first.seq, 1);
        assert_eq!(first.prev_row_sha256, GENESIS_SHA256);
        assert_eq!(second.seq, 2);
        assert_eq!(second.prev_row_sha256, first.row_sha256);
        assert_eq!(third.seq, 3);
        assert_eq!(third.prev_row_sha256, second.row_sha256);
        assert_eq!(third.reason.as_deref(), Some("unsupported_adapter_axis"));

        let report = ledger.verify_chain().unwrap();
        assert!(report.verified);
        assert_eq!(report.rows, 3);
        assert_eq!(report.head_sha256, third.row_sha256);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_appends_keep_one_valid_chain() {
        use std::sync::{Arc, Barrier};

        let dir = crate::test_support::temp_dir("ledger-concurrent");
        let writers = 8;
        let barrier = Arc::new(Barrier::new(writers));
        std::thread::scope(|scope| {
            for writer in 0..writers {
                let barrier = Arc::clone(&barrier);
                let dir = dir.clone();
                scope.spawn(move || {
                    let ledger = SightLedger::open(&dir, "host-concurrent", "tab-1").unwrap();
                    barrier.wait();
                    for turn in 0..5 {
                        ledger
                            .append(sample_request_row(&format!("req_{writer}_{turn}")))
                            .unwrap();
                    }
                });
            }
        });

        // Every row from every writer must be present exactly once, in a single
        // unbroken chain, with no interleaved or partially written lines.
        let ledger = SightLedger::open(&dir, "host-concurrent", "tab-1").unwrap();
        let report = ledger.verify_chain().unwrap();
        assert!(report.verified);
        assert_eq!(report.rows, (writers * 5) as u64);
        let rows = ledger.rows().unwrap();
        assert_eq!(
            rows.iter().map(|row| row.seq).collect::<Vec<_>>(),
            (1..=(writers * 5) as u64).collect::<Vec<_>>()
        );
        assert_eq!(
            rows.iter()
                .map(|row| row.request_id.clone())
                .collect::<std::collections::HashSet<_>>()
                .len(),
            writers * 5
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tampering_is_detected() {
        let dir = crate::test_support::temp_dir("ledger-tamper");
        let ledger = SightLedger::open(&dir, "host-b", "tab-2").unwrap();
        ledger.append(sample_request_row("req_1")).unwrap();
        ledger
            .append(LedgerRow::response_observed("req_1", "reasonix", 1))
            .unwrap();

        let text = std::fs::read_to_string(ledger.path()).unwrap();
        let tampered = text.replace("reasonix", "someoneelse");
        std::fs::write(ledger.path(), tampered).unwrap();

        let err = ledger.verify_chain().unwrap_err();
        assert!(matches!(err, RuntimeError::ChainBroken { .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropping_a_row_breaks_the_chain() {
        let dir = crate::test_support::temp_dir("ledger-drop");
        let ledger = SightLedger::open(&dir, "host-c", "tab-3").unwrap();
        ledger.append(sample_request_row("req_1")).unwrap();
        ledger
            .append(LedgerRow::response_observed("req_1", "reasonix", 1))
            .unwrap();

        let text = std::fs::read_to_string(ledger.path()).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        lines.remove(0);
        std::fs::write(ledger.path(), lines.join("\n") + "\n").unwrap();

        let err = ledger.verify_chain().unwrap_err();
        assert!(matches!(err, RuntimeError::ChainBroken { .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn last_row_reads_tail_and_handles_large_rows() {
        let dir = crate::test_support::temp_dir("ledger-last-row");
        let ledger = SightLedger::open(&dir, "host-d", "tab-4").unwrap();

        // Missing/empty file: no last row.
        assert_eq!(ledger.last_row().unwrap(), None);

        let first = ledger.append(sample_request_row("req_1")).unwrap();
        assert_eq!(ledger.last_row().unwrap(), Some(first));

        let second = ledger
            .append(LedgerRow::response_observed("req_1", "reasonix", 1))
            .unwrap();
        assert_eq!(ledger.last_row().unwrap(), Some(second));

        // A row larger than the initial 8 KiB window (and > 16 KiB total)
        // forces the window-doubling path.
        let big = ledger
            .append(LedgerRow::verification_failed(
                "req_2",
                "checker",
                "x".repeat(20_000),
            ))
            .unwrap();
        assert!(serde_json::to_string(&big).unwrap().len() > 16 * 1024);
        assert_eq!(ledger.last_row().unwrap(), Some(big));

        // The same applies when the large row is the only row in the file.
        let lone = SightLedger::open(&dir, "host-d", "tab-5").unwrap();
        let only = lone
            .append(LedgerRow::verification_failed(
                "req_3",
                "checker",
                "y".repeat(20_000),
            ))
            .unwrap();
        assert!(serde_json::to_string(&only).unwrap().len() > 16 * 1024);
        assert_eq!(lone.last_row().unwrap(), Some(only));

        // Sequential appends stay cheap and the full chain still verifies.
        let chain = SightLedger::open(&dir, "host-e", "tab-6").unwrap();
        for i in 1..=200u64 {
            let row = chain
                .append(LedgerRow::response_observed(
                    format!("req_{i}"),
                    "reasonix",
                    i,
                ))
                .unwrap();
            assert_eq!(row.seq, i);
            assert_eq!(chain.last_row().unwrap().map(|r| r.seq), Some(i));
        }
        let report = chain.verify_chain().unwrap();
        assert!(report.verified);
        assert_eq!(report.rows, 200);
        assert_eq!(
            report.head_sha256,
            chain.last_row().unwrap().unwrap().row_sha256
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn latest_mark_kind_and_verify_chain_with_recent_match_full_scan() {
        let dir = crate::test_support::temp_dir("ledger-mark-and-recent");
        let ledger = SightLedger::open(&dir, "host-f", "tab-7").unwrap();
        assert_eq!(ledger.latest_mark_kind().unwrap(), None);

        let (empty_report, empty_recent) = ledger.verify_chain_with_recent(4).unwrap();
        assert!(empty_report.verified);
        assert_eq!(empty_report.rows, 0);
        assert!(empty_recent.is_empty());

        // Write a mark row followed by > 16 KiB of non-mark rows so the
        // backward tail scanner must grow its window past TAIL_WINDOW_BYTES.
        ledger
            .append(LedgerRow::verification_failed(
                "req_0",
                "checker",
                "initial failure",
            ))
            .unwrap();
        for i in 1..=30u64 {
            ledger
                .append(LedgerRow::delivery_refused(
                    format!("req_{i}"),
                    "reasonix",
                    RefusalReason::StalePolicy,
                    "x".repeat(800),
                ))
                .unwrap();
        }
        assert_eq!(
            ledger.latest_mark_kind().unwrap(),
            Some(RowKind::VerificationFailed)
        );

        ledger
            .append(LedgerRow::mark_recorded(
                "req_31",
                MarkRow {
                    task_id: "task_31".into(),
                    claim: "verified".into(),
                    verifier: "edelweiss".into(),
                    verifier_params: serde_json::Value::Null,
                    artifact_ref: "morpheus-core".into(),
                    artifact_sha256: "a".repeat(64),
                    mark_state: "Marked".into(),
                },
            ))
            .unwrap();
        ledger
            .append(LedgerRow::response_observed("req_32", "reasonix", 1))
            .unwrap();
        assert_eq!(
            ledger.latest_mark_kind().unwrap(),
            Some(RowKind::MarkRecorded)
        );

        let (report, recent) = ledger.verify_chain_with_recent(3).unwrap();
        assert!(report.verified);
        assert_eq!(report.rows, 33);
        assert_eq!(
            recent,
            vec![
                (33, RowKind::ResponseObserved),
                (32, RowKind::MarkRecorded),
                (31, RowKind::DeliveryRefused),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn try_compute_sha256_matches_compute_sha256_and_sealed_hash() {
        let dir = crate::test_support::temp_dir("ledger-try-sha");
        let ledger = SightLedger::open(&dir, "host-sha", "tab-1").unwrap();
        let unsealed = sample_request_row("req_sha");
        assert_eq!(
            unsealed.try_compute_sha256().unwrap(),
            unsealed.compute_sha256()
        );

        let sealed = ledger.append(unsealed).unwrap();
        assert!(!sealed.row_sha256.is_empty());
        assert_eq!(sealed.try_compute_sha256().unwrap(), sealed.row_sha256);
        assert_eq!(sealed.compute_sha256(), sealed.row_sha256);

        let report = ledger.verify_chain().unwrap();
        assert!(report.verified);
        assert_eq!(report.head_sha256, sealed.row_sha256);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refusal_vocabulary_is_exact() {
        assert_eq!(
            refusal_reason_str(RefusalReason::BelowTierCrossover),
            "below_tier_crossover"
        );
        assert_eq!(
            refusal_reason_str(RefusalReason::UnsupportedAdapterAxis),
            "unsupported_adapter_axis"
        );
        assert_eq!(
            refusal_reason_str(RefusalReason::MalformedBarricadeArtifact),
            "malformed_barricade_artifact"
        );
    }

    #[test]
    fn bug_11_append_recovers_from_torn_trailing_jsonl_line() {
        let dir = crate::test_support::temp_dir("ledger-torn-tail");
        let ledger = SightLedger::open(&dir, "host-crash", "tab-1").unwrap();

        let r1 = ledger.append(sample_request_row("req_1")).unwrap();
        let r2 = ledger
            .append(LedgerRow::response_observed("req_1", "reasonix", 1))
            .unwrap();
        let _r3 = ledger
            .append(LedgerRow::response_observed("req_2", "reasonix", 2))
            .unwrap();

        // Simulate a crash mid-write by truncating the trailing line inside a JSON string.
        let full_bytes = std::fs::read(ledger.path()).unwrap();
        let torn_len = full_bytes.len() - 32;
        let line_start = full_bytes[..torn_len]
            .iter()
            .rposition(|&b| b == b'\n')
            .unwrap()
            + 1;
        let expected_torn = full_bytes[line_start..torn_len].to_vec();
        std::fs::write(ledger.path(), &full_bytes[..torn_len]).unwrap();

        // Read-only `last_row()` sees the last complete prior row before recovery.
        assert_eq!(ledger.last_row().unwrap(), Some(r2.clone()));

        // `append()` must quarantine & truncate the torn trailing line and recover cleanly.
        let r3_recovered = ledger
            .append(LedgerRow::response_observed("req_3", "reasonix", 3))
            .unwrap();
        assert_eq!(r3_recovered.seq, 3);
        assert_eq!(r3_recovered.prev_row_sha256, r2.row_sha256);

        // Prior valid rows are untouched, chain verifies, and torn bytes were quarantined.
        let rows = ledger.rows().unwrap();
        assert_eq!(rows, vec![r1, r2, r3_recovered.clone()]);
        let report = ledger.verify_chain().unwrap();
        assert!(report.verified);
        assert_eq!(report.rows, 3);
        assert_eq!(report.head_sha256, r3_recovered.row_sha256);

        let quarantined = std::fs::read(ledger.quarantine_path()).unwrap();
        assert!(
            quarantined.starts_with(&expected_torn),
            "quarantine file must preserve torn bytes"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bug_11_recovers_lone_torn_row_large_torn_row_and_missing_newline() {
        let dir = crate::test_support::temp_dir("ledger-torn-edges");

        // 1) Crash during the very first row -> truncates cleanly to 0 and restarts at seq 1.
        let lone = SightLedger::open(&dir, "host-lone", "tab-1").unwrap();
        std::fs::write(lone.path(), b"{\"seq\":1,\"kind\":\"RequestSha").unwrap();
        assert_eq!(lone.last_row().unwrap(), None);
        let first = lone.append(sample_request_row("req_fresh")).unwrap();
        assert_eq!(first.seq, 1);
        assert_eq!(first.prev_row_sha256, GENESIS_SHA256);
        assert!(lone.verify_chain().unwrap().verified);

        // 2) Torn trailing row larger than TAIL_WINDOW_BYTES (8 KiB) forces window doubling.
        let big = SightLedger::open(&dir, "host-big", "tab-2").unwrap();
        let b1 = big.append(sample_request_row("req_b1")).unwrap();
        let mut torn_large = b"{\"seq\":2,\"detail\":\"".to_vec();
        torn_large.extend(std::iter::repeat_n(b'z', 20_000));
        {
            let mut f = OpenOptions::new().append(true).open(big.path()).unwrap();
            f.write_all(&torn_large).unwrap();
        }
        let b2 = big
            .append(LedgerRow::response_observed("req_b2", "morpheus", 1))
            .unwrap();
        assert_eq!(b2.seq, 2);
        assert_eq!(b2.prev_row_sha256, b1.row_sha256);
        let report = big.verify_chain().unwrap();
        assert!(report.verified);
        assert_eq!(report.rows, 2);

        // 3) Invalid UTF-8 / NUL zero-fill tail after a valid row recovers cleanly.
        let nul = SightLedger::open(&dir, "host-nul", "tab-3").unwrap();
        let n1 = nul.append(sample_request_row("req_n1")).unwrap();
        {
            let mut f = OpenOptions::new().append(true).open(nul.path()).unwrap();
            f.write_all(&[0xff, 0xfe, 0x00, 0x00]).unwrap();
        }
        assert!(nul.recover_torn_tail().unwrap());
        assert!(!nul.recover_torn_tail().unwrap());
        let n2 = nul
            .append(LedgerRow::response_observed("req_n2", "morpheus", 1))
            .unwrap();
        assert_eq!(n2.seq, 2);
        assert_eq!(n2.prev_row_sha256, n1.row_sha256);
        assert!(nul.verify_chain().unwrap().verified);

        // 4) Valid trailing row missing its final '\n' is preserved and separated cleanly.
        let no_nl = SightLedger::open(&dir, "host-nonl", "tab-4").unwrap();
        let m1 = no_nl.append(sample_request_row("req_m1")).unwrap();
        let mut raw = std::fs::read(no_nl.path()).unwrap();
        assert_eq!(raw.pop(), Some(b'\n'));
        std::fs::write(no_nl.path(), raw).unwrap();
        let m2 = no_nl
            .append(LedgerRow::response_observed("req_m2", "morpheus", 1))
            .unwrap();
        assert_eq!(m2.seq, 2);
        assert_eq!(m2.prev_row_sha256, m1.row_sha256);
        assert_eq!(no_nl.rows().unwrap().len(), 2);
        assert!(no_nl.verify_chain().unwrap().verified);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn historical_budget_exhausted_ledger_row_deserializes_and_verifies() {
        let dir = crate::test_support::temp_dir("ledger-legacy-budget-exhausted");
        let ledger = SightLedger::open(&dir, "host-legacy", "tab-1").unwrap();
        let mut legacy_row = LedgerRow::delivery_refused(
            "req_legacy_1",
            "morpheus",
            RefusalReason::StalePolicy,
            "legacy fuel exhausted row",
        );
        legacy_row.reason = Some("budget_exhausted".into());
        legacy_row.refusals = vec!["budget_exhausted".into()];
        let appended = ledger.append(legacy_row).unwrap();
        assert_eq!(appended.reason.as_deref(), Some("budget_exhausted"));

        let rows = ledger.rows().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].reason.as_deref(), Some("budget_exhausted"));
        assert_eq!(rows[0].refusals, vec!["budget_exhausted".to_string()]);
        let report = ledger.verify_chain().unwrap();
        assert!(report.verified);
        assert_eq!(report.rows, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
