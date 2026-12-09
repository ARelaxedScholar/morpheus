//! Memory substrate: handle-addressed receipts, Mark-promoted cards, and a
//! disposable SQLite FTS5 index derived purely from `cards/*.md`.

use crate::error::{Result, RuntimeError};
use crate::hash::{parse_handle, sha256_hex};
use morpheus_core::{DefaultMarkPolicy, MarkPolicy, MarkState};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn atomic_write_file(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp = parent.join(format!(".{name}.tmp.{pid}.{seq}"));
    std::fs::write(&tmp, bytes)?;
    if let Err(err) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

/// A bound, content-addressed receipt handle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptHandle {
    pub handle: String,
    pub sha256: String,
    pub bytes: u64,
}

/// A Mark-promoted immutable card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    pub slug: String,
    pub handle: String,
    pub sha256: String,
    pub scope: String,
    pub mark_ref: String,
    pub summary: String,
    pub body: String,
}

/// Input to promotion. `slug` is derived from `scope` when absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardDraft {
    pub slug: Option<String>,
    pub handle: String,
    pub scope: String,
    pub summary: String,
    pub mark_ref: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardSearchHit {
    pub slug: String,
    pub scope: String,
    pub summary: String,
    pub snippet: String,
    pub handle: String,
    pub sha256: String,
}

/// Root layout:
///
/// ```text
/// <root>/handles/<sha256>.blob
/// <root>/cards/<slug>.md
/// <root>/.morpheus/index.sqlite
/// ```
#[derive(Debug, Clone)]
pub struct MemoryStore {
    root: PathBuf,
}

impl MemoryStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        std::fs::create_dir_all(root.join("handles"))?;
        std::fs::create_dir_all(root.join("cards"))?;
        std::fs::create_dir_all(root.join(".morpheus"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn handles_dir(&self) -> PathBuf {
        self.root.join("handles")
    }

    pub fn cards_dir(&self) -> PathBuf {
        self.root.join("cards")
    }

    pub fn index_path(&self) -> PathBuf {
        self.root.join(".morpheus").join("index.sqlite")
    }

    /// Store a receipt and return its bound handle.
    pub fn put_receipt(&self, bytes: &[u8]) -> Result<ReceiptHandle> {
        let sha256 = sha256_hex(bytes);
        let path = self.handles_dir().join(format!("{sha256}.blob"));
        if !path.exists() {
            atomic_write_file(&path, bytes)?;
        }
        Ok(ReceiptHandle {
            handle: format!("sha256:{sha256}"),
            sha256,
            bytes: bytes.len() as u64,
        })
    }

    /// Retrieve a receipt by handle, verifying the content hash.
    pub fn read_handle(&self, handle: &str) -> Result<Vec<u8>> {
        let hex = parse_handle(handle)
            .ok_or_else(|| RuntimeError::Memory(format!("invalid handle: {handle}")))?
            .to_ascii_lowercase();
        let path = self.handles_dir().join(format!("{hex}.blob"));
        let bytes = std::fs::read(&path)
            .map_err(|e| RuntimeError::Memory(format!("handle {handle} not readable: {e}")))?;
        let observed = sha256_hex(&bytes);
        if observed != hex {
            return Err(RuntimeError::Memory(format!(
                "handle {handle} content hash mismatch: {observed}"
            )));
        }
        Ok(bytes)
    }

    pub fn has_handle(&self, handle: &str) -> bool {
        parse_handle(handle)
            .map(|hex| {
                self.handles_dir()
                    .join(format!("{}.blob", hex.to_ascii_lowercase()))
                    .is_file()
            })
            .unwrap_or(false)
    }

    /// Promote a card. This is refused unless `mark_state` is exactly `Marked`
    /// (checked through the verified `DefaultMarkPolicy::can_promote`).
    pub fn promote_card(&self, draft: CardDraft, mark_state: MarkState) -> Result<Card> {
        if !DefaultMarkPolicy::can_promote(mark_state) {
            return Err(RuntimeError::PromotionRejected(mark_state));
        }
        let hex = parse_handle(&draft.handle)
            .ok_or_else(|| {
                RuntimeError::Memory(format!("invalid card handle: {}", draft.handle))
            })?
            .to_ascii_lowercase();
        let blob = self.handles_dir().join(format!("{hex}.blob"));
        let bytes = std::fs::read(&blob).map_err(|e| {
            RuntimeError::Memory(format!(
                "card artifact {} does not resolve: {e}",
                draft.handle
            ))
        })?;
        let observed = sha256_hex(&bytes);
        if observed != hex {
            return Err(RuntimeError::Memory(format!(
                "card artifact {} hash mismatch",
                draft.handle
            )));
        }

        let slug = draft.slug.clone().unwrap_or_else(|| draft.scope.clone());
        let slug = sanitize_slug(&slug);
        if slug.is_empty() {
            return Err(RuntimeError::Memory(
                "card slug is empty after sanitisation".into(),
            ));
        }

        let card = Card {
            slug: slug.clone(),
            handle: draft.handle,
            sha256: observed,
            scope: draft.scope,
            mark_ref: draft.mark_ref,
            summary: draft.summary,
            body: draft.body,
        };
        let text = render_card(&card);
        atomic_write_file(&self.cards_dir().join(format!("{slug}.md")), text.as_bytes())?;
        Ok(card)
    }

    pub fn list_cards(&self) -> Result<Vec<Card>> {
        let mut paths: Vec<PathBuf> = std::fs::read_dir(self.cards_dir())?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("md"))
            .collect();
        paths.sort();
        paths
            .iter()
            .map(|path| {
                let text = std::fs::read_to_string(path)?;
                parse_card(path, &text)
            })
            .collect()
    }

    pub fn read_card(&self, slug: &str) -> Result<Card> {
        let slug = sanitize_slug(slug);
        let path = self.cards_dir().join(format!("{slug}.md"));
        let text = std::fs::read_to_string(&path)
            .map_err(|e| RuntimeError::Memory(format!("card {slug} not readable: {e}")))?;
        parse_card(&path, &text)
    }

    /// Rebuild the disposable local FTS5 index from `cards/*.md`.
    ///
    /// The index is never a source of truth: deleting it and rebuilding must
    /// yield the same rows every time.
    pub fn rebuild_index(&self) -> Result<usize> {
        let index = self.index_path();
        let parent = index.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;

        let cards = self.list_cards()?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_index = parent.join(format!(".index.sqlite.tmp.{}.{seq}", std::process::id()));
        let _ = std::fs::remove_file(&tmp_index);

        let result = (|| -> Result<usize> {
            let conn = Connection::open(&tmp_index).map_err(sql_err)?;
            conn.execute_batch(
                "PRAGMA journal_mode = MEMORY;
                 PRAGMA synchronous = OFF;
                 CREATE VIRTUAL TABLE cards_fts USING fts5(
                     slug UNINDEXED,
                     scope,
                     summary,
                     body,
                     handle UNINDEXED,
                     sha256 UNINDEXED,
                     mark_ref UNINDEXED
                 );",
            )
            .map_err(sql_err)?;

            let tx = conn.unchecked_transaction().map_err(sql_err)?;
            {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO cards_fts (slug, scope, summary, body, handle, sha256, mark_ref)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    )
                    .map_err(sql_err)?;
                for card in &cards {
                    stmt.execute(params![
                        card.slug,
                        card.scope,
                        card.summary,
                        card.body,
                        card.handle,
                        card.sha256,
                        card.mark_ref
                    ])
                    .map_err(sql_err)?;
                }
            }
            tx.commit().map_err(sql_err)?;
            drop(conn);

            for suffix in ["-wal", "-shm"] {
                let path = PathBuf::from(format!("{}{suffix}", index.display()));
                let _ = std::fs::remove_file(path);
            }
            std::fs::rename(&tmp_index, &index)?;
            Ok(cards.len())
        })();

        if result.is_err() {
            let _ = std::fs::remove_file(&tmp_index);
        }
        result
    }

    /// Search the disposable index. An absent index simply yields no hits.
    pub fn search_cards(&self, query: &str, limit: usize) -> Result<Vec<CardSearchHit>> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        if !self.index_path().is_file() {
            return Ok(Vec::new());
        }
        let query = sanitize_fts_query(query);
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let conn = Connection::open_with_flags(
            self.index_path(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(sql_err)?;
        let _ = conn.busy_timeout(Duration::from_secs(2));
        let mut stmt = conn
            .prepare(
                "SELECT slug, scope, summary,
                        snippet(cards_fts, 3, '[', ']', '…', 12),
                        handle, sha256
                 FROM cards_fts
                 WHERE cards_fts MATCH ?1
                 ORDER BY bm25(cards_fts)
                 LIMIT ?2",
            )
            .map_err(sql_err)?;
        let hits = stmt
            .query_map(params![query, limit as i64], |row| {
                Ok(CardSearchHit {
                    slug: row.get(0)?,
                    scope: row.get(1)?,
                    summary: row.get(2)?,
                    snippet: row.get(3)?,
                    handle: row.get(4)?,
                    sha256: row.get(5)?,
                })
            })
            .map_err(sql_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(sql_err)?;
        Ok(hits)
    }
}

fn sql_err(err: rusqlite::Error) -> RuntimeError {
    RuntimeError::Memory(format!("sqlite: {err}"))
}

/// Deterministic FTS5 query form: alphanumeric tokens are quoted and AND-ed.
/// This keeps punctuation such as `-` from being parsed as query syntax.
fn sanitize_fts_query(query: &str) -> String {
    query
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|token| !token.is_empty())
        .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

fn sanitize_slug(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_dash = false;
    for ch in input.chars() {
        let ch = ch.to_ascii_lowercase();
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out.truncate(80);
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn yaml_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn yaml_unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        let inner = &value[1..value.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        value.to_string()
    }
}

fn render_card(card: &Card) -> String {
    format!(
        "---\nhandle: {}\nsha256: {}\nscope: {}\nmark_ref: {}\nsummary: {}\n---\n{}",
        yaml_quote(&card.handle),
        yaml_quote(&card.sha256),
        yaml_quote(&card.scope),
        yaml_quote(&card.mark_ref),
        yaml_quote(&card.summary),
        card.body
    )
}

fn parse_card(path: &Path, text: &str) -> Result<Card> {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Err(RuntimeError::Memory(format!(
            "card {} has no frontmatter",
            path.display()
        )));
    }
    let mut fields = std::collections::BTreeMap::new();
    let mut body_start = 0usize;
    let mut closed = false;
    for (idx, line) in text.lines().enumerate().skip(1) {
        if line.trim() == "---" {
            body_start = idx + 1;
            closed = true;
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            fields.insert(key.trim().to_string(), yaml_unquote(value));
        }
    }
    if !closed {
        return Err(RuntimeError::Memory(format!(
            "card {} has unterminated frontmatter",
            path.display()
        )));
    }
    let get = |key: &str| -> Result<String> {
        fields
            .get(key)
            .cloned()
            .ok_or_else(|| RuntimeError::Memory(format!("card {} missing {key}", path.display())))
    };
    let body: Vec<&str> = text.lines().skip(body_start).collect();
    let slug = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    Ok(Card {
        slug,
        handle: get("handle")?,
        sha256: get("sha256")?,
        scope: get("scope")?,
        mark_ref: get("mark_ref")?,
        summary: get("summary")?,
        body: body.join("\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft_for(store: &MemoryStore, summary: &str, slug: &str) -> CardDraft {
        let receipt = store.put_receipt(b"verified artifact bytes").unwrap();
        CardDraft {
            slug: Some(slug.into()),
            handle: receipt.handle,
            scope: "morpheus/runtime".into(),
            summary: summary.into(),
            mark_ref: "mark_0001".into(),
            body: "Durable fact body with the word ownership inside it.".into(),
        }
    }

    #[test]
    fn receipts_are_content_addressed_and_retrievable() {
        let dir = crate::test_support::temp_dir("memory-receipts");
        let store = MemoryStore::open(&dir).unwrap();
        let first = store.put_receipt(b"payload").unwrap();
        let second = store.put_receipt(b"payload").unwrap();
        assert_eq!(first.handle, second.handle);
        assert_eq!(first.handle, format!("sha256:{}", sha256_hex(b"payload")));
        assert_eq!(store.read_handle(&first.handle).unwrap(), b"payload");
        assert!(store.has_handle(&first.handle));
        assert!(store.read_handle("sha256:deadbeef").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn promotion_is_blocked_unless_marked() {
        let dir = crate::test_support::temp_dir("memory-promote-block");
        let store = MemoryStore::open(&dir).unwrap();
        let draft = draft_for(&store, "Blocked card", "blocked");

        let pending = store
            .promote_card(draft.clone(), MarkState::Pending)
            .unwrap_err();
        assert!(matches!(
            pending,
            RuntimeError::PromotionRejected(MarkState::Pending)
        ));

        let failed = store
            .promote_card(draft.clone(), MarkState::VerificationFailed)
            .unwrap_err();
        assert!(matches!(
            failed,
            RuntimeError::PromotionRejected(MarkState::VerificationFailed)
        ));
        assert!(store.list_cards().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn marked_promotions_write_cards_and_rebuild_search() {
        let dir = crate::test_support::temp_dir("memory-promote-ok");
        let store = MemoryStore::open(&dir).unwrap();
        let card = store
            .promote_card(
                draft_for(&store, "Ownership rules", "ownership-rules"),
                MarkState::Marked,
            )
            .unwrap();
        assert_eq!(card.slug, "ownership-rules");
        assert!(store.cards_dir().join("ownership-rules.md").is_file());

        let read = store.read_card("ownership-rules").unwrap();
        assert_eq!(read.summary, "Ownership rules");
        assert_eq!(read.sha256, card.sha256);

        assert_eq!(store.rebuild_index().unwrap(), 1);
        let hits = store.search_cards("ownership", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].slug, "ownership-rules");
        assert!(hits[0].snippet.contains("ownership"));

        // The index is disposable and rebuilds deterministically.
        assert_eq!(store.rebuild_index().unwrap(), 1);
        assert_eq!(store.search_cards("ownership", 10).unwrap().len(), 1);
        assert!(store.search_cards("absent-term", 10).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uppercase_hex_handles_and_multiline_frontmatter_round_trip() {
        let dir = crate::test_support::temp_dir("memory-uppercase-yaml");
        let store = MemoryStore::open(&dir).unwrap();
        let receipt = store.put_receipt(b"case-insensitive-hex").unwrap();
        let upper_handle = format!(
            "sha256:{}",
            receipt.handle.trim_start_matches("sha256:").to_ascii_uppercase()
        );
        assert!(store.has_handle(&upper_handle));
        assert_eq!(store.read_handle(&upper_handle).unwrap(), b"case-insensitive-hex");

        let card = store
            .promote_card(
                CardDraft {
                    slug: Some("multiline-card".into()),
                    handle: upper_handle,
                    scope: "morpheus/runtime".into(),
                    summary: "Line one\nLine two\r\n\"quoted\"".into(),
                    mark_ref: "mark_0002".into(),
                    body: "Body text".into(),
                },
                MarkState::Marked,
            )
            .unwrap();
        let reread = store.read_card(&card.slug).unwrap();
        assert_eq!(reread.summary, "Line one\nLine two\r\n\"quoted\"");
        assert_eq!(reread.body, "Body text");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unmarked_artifact_cannot_be_promoted() {
        let dir = crate::test_support::temp_dir("memory-unbound");
        let store = MemoryStore::open(&dir).unwrap();
        let draft = CardDraft {
            slug: Some("unbound".into()),
            handle: format!("sha256:{}", "a".repeat(64)),
            scope: "scope".into(),
            summary: "summary".into(),
            mark_ref: "mark".into(),
            body: "body".into(),
        };
        let err = store.promote_card(draft, MarkState::Marked).unwrap_err();
        assert!(matches!(err, RuntimeError::Memory(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
