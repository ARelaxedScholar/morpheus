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
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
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
    pub claim: String,
    pub verifier: String,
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

    /// SHA-256 over the row with `row_sha256` blanked, including the `prev` link.
    pub fn compute_sha256(&self) -> String {
        let mut clone = self.clone();
        clone.row_sha256.clear();
        let bytes = serde_json::to_vec(&clone).expect("ledger row is serializable");
        sha256_hex(&bytes)
    }

    fn seal(mut self, seq: u64, prev_row_sha256: String) -> Self {
        self.seq = seq;
        self.prev_row_sha256 = prev_row_sha256;
        self.row_sha256 = self.compute_sha256();
        self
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
        RefusalReason::BudgetExhausted => "budget_exhausted",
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

    /// Append one row, assigning `seq` and the hash-chain link.
    ///
    /// Writers take an exclusive lock on the ledger file for the whole
    /// read-head/seal/append sequence, and the serialized row plus its trailing
    /// newline is written with a single `write_all`. This keeps the chain valid
    /// even when several Morpheus processes share one profile state directory
    /// (for example two unpinned TUI windows on the `default` profile).
    pub fn append(&self, row: LedgerRow) -> Result<LedgerRow> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.path)?;
        file.lock()?;
        let (seq, prev) = match Self::read_last_row(&mut file)? {
            Some(last) => (last.seq + 1, last.row_sha256),
            None => (1, GENESIS_SHA256.to_string()),
        };
        let sealed = row.seal(seq, prev);
        let mut line = serde_json::to_vec(&sealed)?;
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

    fn read_last_row(file: &mut File) -> Result<Option<LedgerRow>> {
        let len = file.metadata()?.len();
        if len == 0 {
            return Ok(None);
        }

        let mut window = TAIL_WINDOW_BYTES.min(len);
        loop {
            let start = len - window;
            file.seek(SeekFrom::Start(start))?;
            let mut buf = Vec::with_capacity(window as usize);
            file.read_to_end(&mut buf)?;

            // The last non-empty segment is the final row, unless the window
            // starts mid-line and that segment is the window's first one: then
            // it may be truncated, so grow the window instead of parsing it.
            let mut last_non_empty: Option<(usize, &[u8])> = None;
            for (idx, line) in buf.split(|&b| b == b'\n').enumerate() {
                if !line.trim_ascii().is_empty() {
                    last_non_empty = Some((idx, line));
                }
            }

            match last_non_empty {
                // A non-empty first segment while the window starts mid-file
                // may be truncated: grow the window instead of parsing it.
                Some((0, _)) if start > 0 => {
                    window = window.saturating_mul(2).min(len);
                }
                Some((_, line)) => {
                    let line = std::str::from_utf8(line)
                        .map_err(|e| RuntimeError::Ledger(format!("invalid utf-8: {e}")))?;
                    let row = serde_json::from_str::<LedgerRow>(line)
                        .map_err(|e| RuntimeError::Ledger(format!("invalid final row: {e}")))?;
                    return Ok(Some(row));
                }
                None => {
                    if start == 0 {
                        // File is non-empty but holds no rows (whitespace only).
                        return Ok(None);
                    }
                    window = window.saturating_mul(2).min(len);
                }
            }
        }
    }

    /// Read every row in order, under a shared lock.
    pub fn rows(&self) -> Result<Vec<LedgerRow>> {
        let Some(mut file) = self.open_for_read()? else {
            return Ok(Vec::new());
        };
        file.lock_shared()?;
        Self::read_rows(&mut file)
    }

    fn read_rows(file: &mut File) -> Result<Vec<LedgerRow>> {
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let mut rows = Vec::new();
        for (idx, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let row: LedgerRow = serde_json::from_str(line).map_err(|e| {
                RuntimeError::Ledger(format!("invalid row at line {}: {e}", idx + 1))
            })?;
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

    /// Verify the whole file: monotonic seq, previous-hash linkage, and the
    /// SHA-256 of every row against its stored `row_sha256`.
    pub fn verify_chain(&self) -> Result<ChainReport> {
        let rows = self.rows()?;
        let mut prev = GENESIS_SHA256.to_string();
        for (idx, row) in rows.iter().enumerate() {
            let expected_seq = idx as u64 + 1;
            if row.seq != expected_seq {
                return Err(RuntimeError::ChainBroken {
                    seq: row.seq,
                    detail: format!("expected seq {expected_seq}, found {}", row.seq),
                });
            }
            if row.prev_row_sha256 != prev {
                return Err(RuntimeError::ChainBroken {
                    seq: row.seq,
                    detail: "prev_row_sha256 does not match the previous row".into(),
                });
            }
            let recomputed = row.compute_sha256();
            if recomputed != row.row_sha256 {
                return Err(RuntimeError::ChainBroken {
                    seq: row.seq,
                    detail: "row_sha256 does not match row contents".into(),
                });
            }
            prev = row.row_sha256.clone();
        }
        Ok(ChainReport {
            rows: rows.len() as u64,
            head_sha256: prev,
            verified: true,
        })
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
            (writers * 5) as usize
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
}
