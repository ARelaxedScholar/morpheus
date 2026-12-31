//! Lightspeed Repo Atlas: lazy, mtime-cached structural symbol & dependency map.
//!
//! Zero cost at startup: nothing is scanned until an agent or operator queries
//! `atlas://`, `/atlas`, or `morpheus atlas`. Scans supported source files
//! in-process (zero daemon, zero external parser binaries), builds an import
//! dependency graph, blends damped PageRank with recent git churn, and renders
//! token-budgeted repo overviews, per-file outlines, symbol lookups, and
//! pre-edit blast-radius (`impact`) graphs.

use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

const MAX_ATLAS_FILES: usize = 1_500;
const MAX_ATLAS_DEPTH: usize = 10;
const MAX_ATLAS_FILE_BYTES: u64 = 512 * 1024;
const MAX_ATLAS_GIT_STDOUT_BYTES: u64 = 512 * 1024;
const ATLAS_GIT_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_SYMBOLS_PER_FILE: usize = 64;
pub const DEFAULT_ATLAS_BUDGET_CHARS: usize = 7_200; // ~1,800 tokens
const DEFAULT_OVERVIEW_CHAR_BUDGET: usize = DEFAULT_ATLAS_BUDGET_CHARS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AtlasLang {
    Rust,
    TypeScript,
    Python,
    Go,
    Cpp,
}

impl AtlasLang {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs" => Some(Self::TypeScript),
            "py" => Some(Self::Python),
            "go" => Some(Self::Go),
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hxx" => Some(Self::Cpp),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtlasSymbol {
    pub name: String,
    pub kind: String,
    pub line: usize,
    pub signature: String,
    pub exported: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AtlasFile {
    pub path: String,
    pub lang: AtlasLang,
    pub lines: usize,
    pub symbols: Vec<AtlasSymbol>,
    pub imports: Vec<String>,
    pub dependents: Vec<String>,
    pub churn: u32,
    pub dirty: bool,
    pub rank: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoAtlas {
    pub root: PathBuf,
    pub files: Vec<AtlasFile>,
    pub build_ms: u64,
    pub cached: bool,
    pub total_symbols: usize,
    pub total_edges: usize,
}

#[derive(Clone)]
struct CachedAtlas {
    fingerprint: u64,
    atlas: RepoAtlas,
}

static ATLAS_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedAtlas>>> = OnceLock::new();

fn path_matches_needle(path: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    if path == needle {
        return true;
    }
    if let Some(prefix_len) = path.len().checked_sub(needle.len()) {
        path.ends_with(needle) && prefix_len > 0 && path.as_bytes()[prefix_len - 1] == b'/'
    } else {
        false
    }
}

fn hash_file_meta(hasher: &mut DefaultHasher, tag: &str, path: &Path) {
    tag.hash(hasher);
    if let Ok(meta) = std::fs::metadata(path) {
        true.hash(hasher);
        meta.len().hash(hasher);
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        mtime.hash(hasher);
    } else {
        false.hash(hasher);
    }
}

fn resolve_git_dir(root: &Path) -> Option<PathBuf> {
    let mut cur = Some(root);
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file() {
            if let Ok(text) = std::fs::read_to_string(&dot_git) {
                if let Some(rest) = text.trim().strip_prefix("gitdir:") {
                    let target = PathBuf::from(rest.trim());
                    return Some(if target.is_absolute() {
                        target
                    } else {
                        dir.join(target)
                    });
                }
            }
        }
        cur = dir.parent();
    }
    None
}

impl RepoAtlas {
    /// Build or return a cached [`RepoAtlas`] for `workspace_root`.
    /// Never runs at process startup; only called on explicit query.
    pub fn build(workspace_root: &Path) -> Self {
        let t0 = Instant::now();
        let root =
            std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());

        let mut raw_paths: Vec<(PathBuf, String, AtlasLang, u64, u128)> = Vec::new();
        collect_source_files(&root, &root, 0, &mut raw_paths);
        raw_paths.sort_by(|a, b| a.1.cmp(&b.1));

        let mut hasher = DefaultHasher::new();
        raw_paths.len().hash(&mut hasher);
        for (_, rel, _, len, mtime) in &raw_paths {
            rel.hash(&mut hasher);
            len.hash(&mut hasher);
            mtime.hash(&mut hasher);
        }
        if let Some(git_dir) = resolve_git_dir(&root) {
            hash_file_meta(&mut hasher, "git_head", &git_dir.join("HEAD"));
            hash_file_meta(&mut hasher, "git_index", &git_dir.join("index"));
        } else {
            hash_file_meta(&mut hasher, "git_head", &root.join(".git/HEAD"));
            hash_file_meta(&mut hasher, "git_index", &root.join(".git/index"));
        }
        let fingerprint = hasher.finish();

        let cache = ATLAS_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(guard) = cache.lock() {
            if let Some(hit) = guard.get(&root) {
                if hit.fingerprint == fingerprint {
                    let mut atlas = hit.atlas.clone();
                    atlas.cached = true;
                    atlas.build_ms = t0.elapsed().as_millis() as u64;
                    return atlas;
                }
            }
        }

        let (churn_map, dirty_set) = collect_git_heat(&root);

        // Build lookup indexes for resolving raw import strings to repo-relative paths.
        let path_set: HashSet<String> = raw_paths
            .iter()
            .map(|(_, rel, _, _, _)| rel.clone())
            .collect();
        let mut stem_index: HashMap<String, Vec<String>> = HashMap::new();
        for (_, rel, _, _, _) in &raw_paths {
            if let Some(stem) = Path::new(rel).file_stem().and_then(|s| s.to_str()) {
                if stem != "mod" && stem != "index" && stem != "__init__" && stem != "lib" {
                    stem_index
                        .entry(stem.to_string())
                        .or_default()
                        .push(rel.clone());
                }
            }
            // For `foo/mod.rs` or `foo/index.ts`, also index parent dir name `foo`.
            if let Some(fname) = Path::new(rel).file_name().and_then(|s| s.to_str()) {
                if matches!(
                    fname,
                    "mod.rs" | "index.ts" | "index.tsx" | "index.js" | "__init__.py"
                ) {
                    if let Some(parent_name) = Path::new(rel)
                        .parent()
                        .and_then(Path::file_name)
                        .and_then(|s| s.to_str())
                    {
                        stem_index
                            .entry(parent_name.to_string())
                            .or_default()
                            .push(rel.clone());
                    }
                }
            }
        }

        let mut files: Vec<AtlasFile> = Vec::with_capacity(raw_paths.len());
        let mut raw_imports_per_file: Vec<Vec<String>> = Vec::with_capacity(raw_paths.len());

        for (abs, rel, lang, _, _) in &raw_paths {
            let Ok(text) = std::fs::read_to_string(abs) else {
                continue;
            };
            let line_count = text.lines().count();
            let (symbols, raw_imports) = extract_symbols_and_imports(&text, *lang);
            let churn = churn_map.get(rel).copied().unwrap_or(0);
            let dirty = dirty_set.contains(rel);
            files.push(AtlasFile {
                path: crate::advisor::sanitize_single_line(rel, 256),
                lang: *lang,
                lines: line_count,
                symbols,
                imports: Vec::new(),
                dependents: Vec::new(),
                churn,
                dirty,
                rank: 0.0,
            });
            raw_imports_per_file.push(raw_imports);
        }

        let path_to_idx: HashMap<String, usize> = files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.path.clone(), i))
            .collect();

        let n = files.len();
        let mut out_edges: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut in_edges: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut total_edges = 0usize;

        for (i, raw_imps) in raw_imports_per_file.iter().enumerate() {
            let from_rel = &files[i].path;
            let mut seen_targets = HashSet::new();
            for raw_imp in raw_imps {
                if let Some(target_rel) =
                    resolve_import(from_rel, raw_imp, files[i].lang, &path_set, &stem_index)
                {
                    if target_rel != *from_rel && seen_targets.insert(target_rel.clone()) {
                        if let Some(&j) = path_to_idx.get(&target_rel) {
                            out_edges[i].push(j);
                            in_edges[j].push(i);
                            total_edges += 1;
                        }
                    }
                }
            }
        }

        // Damped PageRank (12 iterations) blended with git churn + dirty working-tree boost.
        if n > 0 {
            let inv_n = 1.0 / (n as f64);
            let mut pr = vec![inv_n; n];
            let mut next = vec![0.0f64; n];
            let d = 0.85f64;
            for _ in 0..12 {
                let base = (1.0 - d) * inv_n;
                next.fill(base);
                for (i, targets) in out_edges.iter().enumerate() {
                    if targets.is_empty() {
                        continue;
                    }
                    let share = d * pr[i] / (targets.len() as f64);
                    for &j in targets {
                        next[j] += share;
                    }
                }
                std::mem::swap(&mut pr, &mut next);
            }
            for i in 0..n {
                let churn_boost = (files[i].churn as f64).ln_1p() * 0.012;
                let dirty_boost = if files[i].dirty { 0.035 } else { 0.0 };
                let sym_boost =
                    (files[i].symbols.iter().filter(|s| s.exported).count() as f64).ln_1p() * 0.004;
                files[i].rank = pr[i] + churn_boost + dirty_boost + sym_boost;
                files[i].imports = out_edges[i]
                    .iter()
                    .map(|&j| files[j].path.clone())
                    .collect();
                files[i].imports.sort();
                files[i].dependents = in_edges[i].iter().map(|&j| files[j].path.clone()).collect();
                files[i].dependents.sort();
            }
        }

        files.sort_by(|a, b| b.rank.total_cmp(&a.rank).then_with(|| a.path.cmp(&b.path)));

        let total_symbols: usize = files.iter().map(|f| f.symbols.len()).sum();
        let atlas = Self {
            root: root.clone(),
            files,
            build_ms: t0.elapsed().as_millis() as u64,
            cached: false,
            total_symbols,
            total_edges,
        };

        if let Ok(mut guard) = cache.lock() {
            if guard.len() >= 16 {
                guard.clear();
            }
            guard.insert(
                root,
                CachedAtlas {
                    fingerprint,
                    atlas: atlas.clone(),
                },
            );
        }

        atlas
    }

    /// Render a token-budgeted ranked Repo Atlas overview (`atlas://`).
    pub fn render_overview(&self, char_budget: Option<usize>) -> String {
        let budget = char_budget
            .unwrap_or(DEFAULT_OVERVIEW_CHAR_BUDGET)
            .clamp(800, 32_000);
        let cache_tag = if self.cached { "cached" } else { "fresh" };
        let mut out = format!(
            "MORPHEUS ATLAS · {} files · {} symbols · {} dep edges ({} ms, {})\n",
            self.files.len(),
            self.total_symbols,
            self.total_edges,
            self.build_ms,
            cache_tag
        );
        out.push_str(
            "Hints: read `atlas://impact/<file|symbol>`, `atlas://file/<path>`, `atlas://symbol/<query>`\n\n",
        );

        if self.files.is_empty() {
            out.push_str("(no supported source files indexed)\n");
            return out;
        }

        let mut shown = 0usize;
        for f in &self.files {
            if out.len() + 180 > budget {
                break;
            }
            let dirty_mark = if f.dirty { " [dirty]" } else { "" };
            let churn_mark = if f.churn > 0 {
                format!(" churn:{}", f.churn)
            } else {
                String::new()
            };
            let dep_mark = if !f.dependents.is_empty() || !f.imports.is_empty() {
                format!(" in:{} out:{}", f.dependents.len(), f.imports.len())
            } else {
                String::new()
            };
            let display_path = crate::advisor::sanitize_single_line(&f.path, 256);
            out.push_str(&format!(
                "{} ({}L{dep_mark}{churn_mark}){dirty_mark}\n",
                display_path, f.lines
            ));

            for (sym_count, sym) in f
                .symbols
                .iter()
                .filter(|s| s.exported)
                .chain(f.symbols.iter().filter(|s| !s.exported))
                .enumerate()
            {
                if sym_count >= 10 || out.len() + sym.signature.len() + 24 > budget {
                    break;
                }
                out.push_str(&format!("  L{:<5} {}\n", sym.line, sym.signature));
            }
            shown += 1;
        }

        if shown < self.files.len() {
            out.push_str(&format!(
                "\n... +{} lower-ranked file(s) omitted for budget. Query `atlas://file/<path>` or `atlas://symbol/<query>`.\n",
                self.files.len() - shown
            ));
        }
        out
    }

    /// Render a single file's symbol outline, imports, and reverse dependents (`atlas://file/<path>`).
    pub fn render_file_outline(&self, query_path: &str) -> String {
        let needle = query_path.trim().trim_start_matches("./");
        if needle.is_empty() {
            return "usage: atlas://file/<path>".into();
        }
        let clean_needle = crate::advisor::sanitize_single_line(needle, 256);
        let Some(file) = self.files.iter().find(|f| f.path == needle).or_else(|| {
            self.files
                .iter()
                .find(|f| path_matches_needle(&f.path, needle))
        }) else {
            return format!(
                "atlas://file/{clean_needle}: not found in indexed files ({} total)",
                self.files.len()
            );
        };

        let file_path = crate::advisor::sanitize_single_line(&file.path, 256);
        let mut out = format!(
            "ATLAS FILE · {} ({} lines · churn:{} · in:{} · out:{})\n",
            file_path,
            file.lines,
            file.churn,
            file.dependents.len(),
            file.imports.len()
        );
        if !file.dependents.is_empty() {
            let deps: Vec<String> = file
                .dependents
                .iter()
                .map(|d| crate::advisor::sanitize_single_line(d, 256))
                .collect();
            out.push_str(&format!(
                "Depended on by ({}): {}\n",
                file.dependents.len(),
                deps.join(", ")
            ));
        }
        if !file.imports.is_empty() {
            let imps: Vec<String> = file
                .imports
                .iter()
                .map(|i| crate::advisor::sanitize_single_line(i, 256))
                .collect();
            out.push_str(&format!(
                "Imports ({}): {}\n",
                file.imports.len(),
                imps.join(", ")
            ));
        }
        out.push('\n');
        if file.symbols.is_empty() {
            out.push_str("(no top-level symbols extracted)\n");
        } else {
            for sym in &file.symbols {
                let vis = if sym.exported { "pub" } else { "   " };
                out.push_str(&format!(
                    "  L{:<5} {vis} {:<9} {}\n",
                    sym.line, sym.kind, sym.signature
                ));
            }
        }
        out
    }

    /// Render cross-repo symbol lookup (`atlas://symbol/<query>`).
    pub fn render_symbol_search(&self, query: &str) -> String {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return "usage: atlas://symbol/<query>".into();
        }
        let clean_query = crate::advisor::sanitize_single_line(query.trim(), 256);
        let mut hits: Vec<(&AtlasFile, &AtlasSymbol, u8)> = Vec::new();
        for f in &self.files {
            for s in &f.symbols {
                let lower = s.name.to_ascii_lowercase();
                if lower == q {
                    hits.push((f, s, 0));
                } else if lower.starts_with(&q) {
                    hits.push((f, s, 1));
                } else if lower.contains(&q) {
                    hits.push((f, s, 2));
                }
            }
        }
        hits.sort_by(|a, b| {
            a.2.cmp(&b.2)
                .then_with(|| b.0.rank.total_cmp(&a.0.rank))
                .then_with(|| a.0.path.cmp(&b.0.path))
        });

        let mut out = format!(
            "ATLAS SYMBOL · {:?} · {} match(es)\n\n",
            clean_query,
            hits.len()
        );
        if hits.is_empty() {
            out.push_str("(no matching symbols)\n");
            return out;
        }
        for (f, s, _) in hits.iter().take(40) {
            let f_path = crate::advisor::sanitize_single_line(&f.path, 256);
            out.push_str(&format!(
                "  {}:{:<5} [{}] {}\n",
                f_path, s.line, s.kind, s.signature
            ));
        }
        out
    }

    /// Render blast-radius / impact map for a file or symbol (`atlas://impact/<target>`).
    pub fn render_impact(&self, target: &str) -> String {
        let needle = target.trim().trim_start_matches("./");
        if needle.is_empty() {
            return "usage: atlas://impact/<file_or_symbol>".into();
        }
        let clean_needle = crate::advisor::sanitize_single_line(needle, 256);

        // First try resolving as a file path; otherwise locate defining files by symbol name.
        let target_files: Vec<&AtlasFile> = if let Some(exact) =
            self.files.iter().find(|f| f.path == needle).or_else(|| {
                self.files
                    .iter()
                    .find(|f| path_matches_needle(&f.path, needle))
            }) {
            vec![exact]
        } else {
            let lower = needle.to_ascii_lowercase();
            self.files
                .iter()
                .filter(|f| {
                    f.symbols
                        .iter()
                        .any(|s| s.name.to_ascii_lowercase() == lower)
                })
                .take(8)
                .collect()
        };

        if target_files.is_empty() {
            return format!(
                "atlas://impact/{clean_needle}: no matching file or symbol found. Try `atlas://symbol/{clean_needle}`."
            );
        }

        let file_map: HashMap<&str, &AtlasFile> =
            self.files.iter().map(|f| (f.path.as_str(), f)).collect();

        let mut out = format!("ATLAS IMPACT · {clean_needle}\n\n");
        for tf in &target_files {
            let mut indirect: BTreeMap<&str, usize> = BTreeMap::new();
            for dep in &tf.dependents {
                if let Some(df) = file_map.get(dep.as_str()) {
                    for dep2 in &df.dependents {
                        if dep2 != &tf.path && !tf.dependents.contains(dep2) {
                            *indirect.entry(dep2.as_str()).or_insert(0) += 1;
                        }
                    }
                }
            }
            let tf_path = crate::advisor::sanitize_single_line(&tf.path, 256);
            out.push_str(&format!(
                "Target: {} ({}L · churn:{} · {} direct dependent(s) · {} 2-hop dependent(s))\n",
                tf_path,
                tf.lines,
                tf.churn,
                tf.dependents.len(),
                indirect.len()
            ));
            if !tf.dependents.is_empty() {
                out.push_str("  Direct dependents (likely affected):\n");
                for d in tf.dependents.iter().take(25) {
                    let clean_d = crate::advisor::sanitize_single_line(d, 256);
                    out.push_str(&format!("    <- {clean_d}\n"));
                }
            } else {
                out.push_str("  Direct dependents: (none - leaf module)\n");
            }
            if !indirect.is_empty() {
                out.push_str("  2-hop transitive dependents:\n");
                for d in indirect.keys().take(15) {
                    let clean_d = crate::advisor::sanitize_single_line(d, 256);
                    out.push_str(&format!("    <<- {clean_d}\n"));
                }
            }
            if !tf.imports.is_empty() {
                out.push_str("  Depends on:\n");
                for imp in tf.imports.iter().take(15) {
                    let clean_imp = crate::advisor::sanitize_single_line(imp, 256);
                    out.push_str(&format!("    -> {clean_imp}\n"));
                }
            }
            out.push('\n');
        }
        out
    }

    /// Dispatch a virtual URI body after `atlas://`.
    pub fn render_uri(&self, rest: &str) -> String {
        let trimmed = rest.trim().trim_matches('/');
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("overview") {
            return self.render_overview(None);
        }
        if let Some(target) = trimmed.strip_prefix("impact/") {
            return self.render_impact(target);
        }
        if let Some(path) = trimmed.strip_prefix("file/") {
            return self.render_file_outline(path);
        }
        if let Some(sym) = trimmed.strip_prefix("symbol/") {
            return self.render_symbol_search(sym);
        }
        // Shorthand: if it looks like a file path in the repo, show outline; else symbol search.
        if self
            .files
            .iter()
            .any(|f| path_matches_needle(&f.path, trimmed))
        {
            self.render_file_outline(trimmed)
        } else {
            self.render_symbol_search(trimmed)
        }
    }

    /// Return a cloned cached [`RepoAtlas`] for `workspace_root` without
    /// performing any filesystem scan.
    pub fn cached_for(workspace_root: &Path) -> Option<Self> {
        let root =
            std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
        let cache = ATLAS_CACHE.get()?;
        let guard = cache.lock().ok()?;
        guard.get(&root).map(|hit| {
            let mut atlas = hit.atlas.clone();
            atlas.cached = true;
            atlas
        })
    }

    /// Fast 1-hop dependency spreading activation for memory retrieval.
    ///
    /// Uses the warm `ATLAS_CACHE` when available. On a cold cache, only builds
    /// the atlas if at least one explicit `seed_path` exists on disk under
    /// `workspace_root`, so unrelated or non-existent workspaces are never
    /// crawled on cold turns. Returns matched seed files followed by their
    /// 1-hop `imports` and `dependents` (deduplicated).
    pub fn one_hop_neighbors(
        workspace_root: &Path,
        seed_paths: &[String],
        seed_symbols: &[String],
    ) -> Vec<String> {
        if seed_paths.is_empty() && seed_symbols.is_empty() {
            return Vec::new();
        }
        let atlas = if let Some(cached) = Self::cached_for(workspace_root) {
            cached
        } else {
            if !workspace_root.is_dir() {
                return Vec::new();
            }
            let has_existing_seed = seed_paths.iter().any(|p| {
                let clean = p.trim().trim_start_matches("./");
                !clean.is_empty() && workspace_root.join(clean).is_file()
            });
            if !has_existing_seed {
                return Vec::new();
            }
            Self::build(workspace_root)
        };

        let mut matched_indices: Vec<usize> = Vec::new();
        let mut seen_idx: HashSet<usize> = HashSet::new();

        for raw in seed_paths {
            let needle = raw.trim().trim_start_matches("./");
            if needle.is_empty() {
                continue;
            }
            for (idx, file) in atlas.files.iter().enumerate() {
                if (file.path == needle || path_matches_needle(&file.path, needle))
                    && seen_idx.insert(idx)
                {
                    matched_indices.push(idx);
                }
            }
        }

        for sym in seed_symbols {
            let lower = sym.trim().to_ascii_lowercase();
            if lower.len() < 3 {
                continue;
            }
            for (idx, file) in atlas.files.iter().enumerate() {
                if file
                    .symbols
                    .iter()
                    .any(|s| s.name.to_ascii_lowercase() == lower)
                    && seen_idx.insert(idx)
                {
                    matched_indices.push(idx);
                }
            }
        }

        if matched_indices.is_empty() {
            return Vec::new();
        }

        let mut out: Vec<String> = Vec::new();
        let mut seen_paths: HashSet<String> = HashSet::new();
        for &idx in &matched_indices {
            let p = atlas.files[idx].path.clone();
            if seen_paths.insert(p.clone()) {
                out.push(p);
            }
        }
        for &idx in &matched_indices {
            let file = &atlas.files[idx];
            for dep in file.imports.iter().chain(file.dependents.iter()) {
                if seen_paths.insert(dep.clone()) {
                    out.push(dep.clone());
                }
            }
        }
        out
    }
}

fn collect_source_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<(PathBuf, String, AtlasLang, u64, u128)>,
) {
    if depth > MAX_ATLAS_DEPTH || out.len() >= MAX_ATLAS_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut sorted_entries: Vec<std::fs::DirEntry> = entries.flatten().collect();
    sorted_entries.sort_by_key(|e| e.file_name());
    for entry in sorted_entries {
        if out.len() >= MAX_ATLAS_FILES {
            break;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.')
            || matches!(
                name_str.as_ref(),
                "target"
                    | "node_modules"
                    | "dist"
                    | "build"
                    | "__pycache__"
                    | ".git"
                    | "vendor"
                    | ".venv"
                    | "venv"
                    | "out"
            )
        {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            collect_source_files(root, &path, depth + 1, out);
        } else if ft.is_file() {
            let Some(lang) = AtlasLang::from_path(&path) else {
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.len() > MAX_ATLAS_FILE_BYTES {
                continue;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            if let Ok(rel) = path.strip_prefix(root) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                out.push((path, rel_str, lang, meta.len(), mtime));
            }
        }
    }
}

fn hardened_git(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.args([
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.quotepath=false",
    ])
    .current_dir(root)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    crate::hooks::strip_sensitive_env(&mut cmd);
    crate::hooks::spawn_in_own_process_group(&mut cmd);
    cmd
}

fn run_hardened_git_capped(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut cmd = hardened_git(root);
    cmd.args(args);
    let mut child = cmd.spawn().ok()?;
    let out_h = child.stdout.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = p
                .by_ref()
                .take(MAX_ATLAS_GIT_STDOUT_BYTES)
                .read_to_end(&mut buf);
            buf
        })
    });
    let deadline = Instant::now() + ATLAS_GIT_TIMEOUT;
    let mut status = None;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                status = Some(st);
                crate::hooks::terminate_process_group(child.id());
                break;
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = crate::hooks::kill_process_tree(&mut child);
                break;
            }
        }
    }
    let bytes = out_h.and_then(|h| h.join().ok()).unwrap_or_default();
    if status.is_some_and(|st| st.success()) {
        Some(bytes)
    } else {
        None
    }
}

fn parse_git_status_porcelain_z(bytes: &[u8], workspace_prefix: &str) -> HashSet<String> {
    let mut dirty = HashSet::new();
    let mut parts = bytes.split(|&b| b == 0);
    while let Some(entry) = parts.next() {
        if entry.len() < 4 {
            continue;
        }
        let x = entry[0];
        let y = entry[1];
        if entry[2] != b' ' {
            continue;
        }
        let raw_path = String::from_utf8_lossy(&entry[3..]);
        let path_str = raw_path.replace('\\', "/");
        if x == b'R' || x == b'C' || y == b'R' || y == b'C' {
            // In porcelain v1 `-z`, rename/copy entries emit a second NUL-terminated original path.
            let _ = parts.next();
        }
        let rel = if workspace_prefix.is_empty() {
            path_str.as_str()
        } else if let Some(stripped) = path_str.strip_prefix(workspace_prefix) {
            stripped
        } else {
            continue;
        };
        if !rel.is_empty() {
            dirty.insert(rel.to_string());
        }
    }
    dirty
}

fn collect_git_heat(root: &Path) -> (HashMap<String, u32>, HashSet<String>) {
    let mut churn: HashMap<String, u32> = HashMap::new();
    let mut dirty: HashSet<String> = HashSet::new();

    if let Some(bytes) = run_hardened_git_capped(
        root,
        &[
            "log",
            "--relative",
            "-n",
            "60",
            "--name-only",
            "--pretty=format:",
        ],
    ) {
        for line in String::from_utf8_lossy(&bytes).lines() {
            let p = line.trim();
            if !p.is_empty() {
                *churn.entry(p.to_string()).or_insert(0) += 1;
            }
        }
    }

    let workspace_prefix = run_hardened_git_capped(root, &["rev-parse", "--show-prefix"])
        .map(|b| {
            String::from_utf8_lossy(&b)
                .trim_end_matches(['\r', '\n'])
                .replace('\\', "/")
        })
        .unwrap_or_default();

    if let Some(bytes) = run_hardened_git_capped(
        root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
    ) {
        dirty = parse_git_status_porcelain_z(&bytes, &workspace_prefix);
    }

    (churn, dirty)
}

fn extract_symbols_and_imports(text: &str, lang: AtlasLang) -> (Vec<AtlasSymbol>, Vec<String>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();

    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        match lang {
            AtlasLang::Rust => extract_rust_line(trimmed, line_no, &mut symbols, &mut imports),
            AtlasLang::TypeScript => extract_ts_line(trimmed, line_no, &mut symbols, &mut imports),
            AtlasLang::Python => {
                extract_python_line(raw, trimmed, line_no, &mut symbols, &mut imports)
            }
            AtlasLang::Go => extract_go_line(trimmed, line_no, &mut symbols, &mut imports),
            AtlasLang::Cpp => extract_cpp_line(trimmed, line_no, &mut symbols, &mut imports),
        }
    }

    symbols.truncate(MAX_SYMBOLS_PER_FILE);
    (symbols, imports)
}

fn clean_sig(s: &str) -> String {
    let stripped = s
        .trim_end_matches('{')
        .trim_end_matches(';')
        .trim_end_matches(':')
        .trim();
    crate::advisor::sanitize_single_line(stripped, 96)
}

fn ident_prefix(s: &str) -> String {
    s.chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

fn extract_rust_line(
    trimmed: &str,
    line: usize,
    symbols: &mut Vec<AtlasSymbol>,
    imports: &mut Vec<String>,
) {
    if trimmed.starts_with("//") || trimmed.starts_with('#') {
        return;
    }
    if let Some(rest) = trimmed
        .strip_prefix("use ")
        .or_else(|| trimmed.strip_prefix("pub use "))
    {
        let path = rest.trim_end_matches(';').trim();
        if !path.is_empty() {
            imports.push(path.to_string());
        }
        return;
    }
    if let Some(rest) = trimmed
        .strip_prefix("mod ")
        .or_else(|| trimmed.strip_prefix("pub mod "))
        .or_else(|| trimmed.strip_prefix("pub(crate) mod "))
        .or_else(|| trimmed.strip_prefix("pub(super) mod "))
    {
        let name = ident_prefix(rest.trim());
        if !name.is_empty() && trimmed.ends_with(';') {
            imports.push(format!("mod::{name}"));
        }
        return;
    }

    let (exported, body) = if let Some(r) = trimmed.strip_prefix("pub(crate) ") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("pub(super) ") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("pub ") {
        (true, r)
    } else {
        (false, trimmed)
    };
    let body = body
        .strip_prefix("async ")
        .or_else(|| body.strip_prefix("unsafe "))
        .or_else(|| body.strip_prefix("const "))
        .unwrap_or(body);

    for (kw, kind) in [
        ("fn ", "fn"),
        ("struct ", "struct"),
        ("enum ", "enum"),
        ("trait ", "trait"),
        ("type ", "type"),
    ] {
        if let Some(after) = body.strip_prefix(kw) {
            let name = ident_prefix(after.trim());
            if !name.is_empty() {
                symbols.push(AtlasSymbol {
                    name,
                    kind: kind.into(),
                    line,
                    signature: clean_sig(trimmed),
                    exported,
                });
            }
            return;
        }
    }
}

fn extract_ts_line(
    trimmed: &str,
    line: usize,
    symbols: &mut Vec<AtlasSymbol>,
    imports: &mut Vec<String>,
) {
    if trimmed.starts_with("//") || trimmed.starts_with('*') {
        return;
    }
    if trimmed.starts_with("import ")
        || trimmed.starts_with("export ") && trimmed.contains(" from ")
    {
        if let Some(idx) = trimmed.find(" from ") {
            let after = trimmed[idx + 6..].trim().trim_end_matches(';');
            let target = after.trim_matches(['\'', '"']);
            if !target.is_empty() {
                imports.push(target.to_string());
            }
        }
    }
    let (exported, body) = if let Some(r) = trimmed.strip_prefix("export default ") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("export ") {
        (true, r)
    } else {
        (false, trimmed)
    };
    let body = body.strip_prefix("async ").unwrap_or(body);
    for (kw, kind) in [
        ("function ", "fn"),
        ("class ", "class"),
        ("interface ", "interface"),
        ("type ", "type"),
        ("enum ", "enum"),
    ] {
        if let Some(after) = body.strip_prefix(kw) {
            let name = ident_prefix(after.trim());
            if !name.is_empty() {
                symbols.push(AtlasSymbol {
                    name,
                    kind: kind.into(),
                    line,
                    signature: clean_sig(trimmed),
                    exported,
                });
            }
            return;
        }
    }
    if exported {
        if let Some(after) = body.strip_prefix("const ") {
            let name = ident_prefix(after.trim());
            if !name.is_empty() {
                symbols.push(AtlasSymbol {
                    name,
                    kind: "const".into(),
                    line,
                    signature: clean_sig(trimmed),
                    exported: true,
                });
            }
        }
    }
}

fn extract_python_line(
    raw: &str,
    trimmed: &str,
    line: usize,
    symbols: &mut Vec<AtlasSymbol>,
    imports: &mut Vec<String>,
) {
    if trimmed.starts_with('#') {
        return;
    }
    if let Some(rest) = trimmed.strip_prefix("from ") {
        if let Some((module, _)) = rest.split_once(" import ") {
            let m = module.trim();
            if !m.is_empty() {
                imports.push(m.to_string());
            }
        }
        return;
    }
    if let Some(rest) = trimmed.strip_prefix("import ") {
        for part in rest.split(',') {
            let m = part.split_whitespace().next().unwrap_or("");
            if !m.is_empty() {
                imports.push(m.to_string());
            }
        }
        return;
    }
    let top_level = !raw.starts_with(' ') && !raw.starts_with('\t');
    let body = trimmed.strip_prefix("async ").unwrap_or(trimmed);
    for (kw, kind) in [("def ", "fn"), ("class ", "class")] {
        if let Some(after) = body.strip_prefix(kw) {
            let name = ident_prefix(after.trim());
            if !name.is_empty() {
                symbols.push(AtlasSymbol {
                    name: name.clone(),
                    kind: kind.into(),
                    line,
                    signature: clean_sig(trimmed),
                    exported: top_level && !name.starts_with('_'),
                });
            }
            return;
        }
    }
}

fn extract_go_line(
    trimmed: &str,
    line: usize,
    symbols: &mut Vec<AtlasSymbol>,
    imports: &mut Vec<String>,
) {
    if trimmed.starts_with("//") {
        return;
    }
    if let Some(rest) = trimmed.strip_prefix("import ") {
        let q = rest.trim().trim_matches('"');
        if !q.is_empty() && !q.starts_with('(') {
            imports.push(q.to_string());
        }
        return;
    }
    if let Some(after) = trimmed.strip_prefix("func ") {
        let rest = if after.starts_with('(') {
            after
                .split_once(')')
                .map(|(_, r)| r.trim())
                .unwrap_or(after)
        } else {
            after.trim()
        };
        let name = ident_prefix(rest);
        if !name.is_empty() {
            let exported = name.chars().next().is_some_and(|c| c.is_ascii_uppercase());
            symbols.push(AtlasSymbol {
                name,
                kind: "fn".into(),
                line,
                signature: clean_sig(trimmed),
                exported,
            });
        }
        return;
    }
    if let Some(after) = trimmed.strip_prefix("type ") {
        let name = ident_prefix(after.trim());
        if !name.is_empty() {
            let exported = name.chars().next().is_some_and(|c| c.is_ascii_uppercase());
            symbols.push(AtlasSymbol {
                name,
                kind: "type".into(),
                line,
                signature: clean_sig(trimmed),
                exported,
            });
        }
    }
}

fn extract_cpp_line(
    trimmed: &str,
    line: usize,
    symbols: &mut Vec<AtlasSymbol>,
    imports: &mut Vec<String>,
) {
    if let Some(rest) = trimmed.strip_prefix("#include ") {
        let t = rest.trim();
        if let Some(inner) = t.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            imports.push(inner.to_string());
        }
        return;
    }
    for (kw, kind) in [
        ("class ", "class"),
        ("struct ", "struct"),
        ("enum ", "enum"),
    ] {
        if let Some(after) = trimmed.strip_prefix(kw) {
            let name = ident_prefix(after.trim());
            if !name.is_empty() && !trimmed.ends_with(';') {
                symbols.push(AtlasSymbol {
                    name,
                    kind: kind.into(),
                    line,
                    signature: clean_sig(trimmed),
                    exported: true,
                });
            }
            return;
        }
    }
}

fn resolve_import(
    from_rel: &str,
    raw_imp: &str,
    lang: AtlasLang,
    path_set: &HashSet<String>,
    stem_index: &HashMap<String, Vec<String>>,
) -> Option<String> {
    let from_dir = Path::new(from_rel)
        .parent()
        .unwrap_or_else(|| Path::new(""));
    match lang {
        AtlasLang::Rust => {
            if let Some(mod_name) = raw_imp.strip_prefix("mod::") {
                for cand in [
                    from_dir.join(format!("{mod_name}.rs")),
                    from_dir.join(mod_name).join("mod.rs"),
                ] {
                    let key = cand.to_string_lossy().replace('\\', "/");
                    if path_set.contains(&key) {
                        return Some(key);
                    }
                }
            }
            // Extract second segment from `crate::foo::bar` or `super::foo::bar` or `self::foo`.
            let seg = raw_imp
                .strip_prefix("crate::")
                .or_else(|| raw_imp.strip_prefix("super::"))
                .or_else(|| raw_imp.strip_prefix("self::"))
                .and_then(|r| r.split("::").next())
                .map(|s| s.trim_matches(['{', '}']))?;
            let matches = stem_index.get(seg)?;
            // Prefer a match within the same crate prefix (first path component).
            let crate_root = from_rel.split('/').next().unwrap_or("");
            matches
                .iter()
                .find(|m| m.starts_with(crate_root))
                .or_else(|| matches.first())
                .cloned()
        }
        AtlasLang::TypeScript => {
            if raw_imp.starts_with('.') {
                let joined = normalize_rel_path(&from_dir.join(raw_imp));
                for ext in [
                    "",
                    ".ts",
                    ".tsx",
                    ".js",
                    ".jsx",
                    "/index.ts",
                    "/index.tsx",
                    "/index.js",
                ] {
                    let cand = format!("{joined}{ext}");
                    if path_set.contains(&cand) {
                        return Some(cand);
                    }
                }
            }
            None
        }
        AtlasLang::Python => {
            let clean = raw_imp.trim_start_matches('.').replace('.', "/");
            for suffix in [".py", "/__init__.py"] {
                let cand = format!("{clean}{suffix}");
                if path_set.contains(&cand) {
                    return Some(cand);
                }
                let local = normalize_rel_path(&from_dir.join(&cand));
                if path_set.contains(&local) {
                    return Some(local);
                }
            }
            let last = raw_imp.rsplit('.').next()?;
            stem_index.get(last).and_then(|v| v.first()).cloned()
        }
        AtlasLang::Go => {
            let last = raw_imp.rsplit('/').next()?;
            stem_index.get(last).and_then(|v| v.first()).cloned()
        }
        AtlasLang::Cpp => {
            let local = normalize_rel_path(&from_dir.join(raw_imp));
            if path_set.contains(&local) {
                return Some(local);
            }
            let stem = Path::new(raw_imp).file_stem()?.to_str()?;
            stem_index.get(stem).and_then(|v| v.first()).cloned()
        }
    }
}

fn normalize_rel_path(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop();
            }
            std::path::Component::Normal(s) => {
                parts.push(s.to_string_lossy().into_owned());
            }
            _ => {}
        }
    }
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_ranked_atlas_with_dependency_graph_and_impact() {
        let tmp = std::env::temp_dir().join(format!(
            "morpheus-atlas-test-{}",
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        std::fs::write(
            tmp.join("src/core.rs"),
            "pub struct Engine {}\npub fn run_engine() {}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.join("src/api.rs"),
            "use crate::core::Engine;\npub fn handle_req() {}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.join("src/main.rs"),
            "mod core;\nmod api;\nuse crate::core::run_engine;\nfn main() {}\n",
        )
        .unwrap();

        let atlas = RepoAtlas::build(&tmp);
        assert_eq!(atlas.files.len(), 3);
        assert!(
            atlas.total_edges >= 2,
            "expected edges, got {}",
            atlas.total_edges
        );
        // `src/core.rs` is depended on by both `api.rs` and `main.rs`, so it ranks #1.
        assert_eq!(atlas.files[0].path, "src/core.rs");

        let impact = atlas.render_impact("src/core.rs");
        assert!(impact.contains("src/api.rs"), "{impact}");
        assert!(impact.contains("src/main.rs"), "{impact}");

        let sym = atlas.render_symbol_search("run_engine");
        assert!(sym.contains("src/core.rs:2"), "{sym}");

        // Second build hits mtime cache cleanly.
        let cached = RepoAtlas::build(&tmp);
        assert!(cached.cached);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn atlas_sanitization_boundary_matching_git_porcelain_z_and_cache_invalidation() {
        let tmp = std::env::temp_dir().join(format!(
            "morpheus-atlas-audit-{}",
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        std::fs::write(
            tmp.join("src/foo_bar.rs"),
            "pub fn evil_sig() { /* \x1b[31mANSI\x1b[0m \u{202E}bidi */ }\n",
        )
        .unwrap();
        std::fs::write(tmp.join("src/bar.rs"), "pub fn real_bar() {}\n").unwrap();

        let atlas = RepoAtlas::build(&tmp);
        // 1. Signatures and echoed queries are sanitized.
        let overview = atlas.render_overview(None);
        assert!(!overview.contains('\x1b'), "ANSI leaked: {overview:?}");
        assert!(!overview.contains('\u{202E}'), "bidi leaked: {overview:?}");

        let sym_out = atlas.render_symbol_search("bad\x1b[31m\nquery");
        assert!(!sym_out.contains('\x1b'));
        assert!(!sym_out.contains("bad\nquery"));

        let imp_out = atlas.render_impact("bad\x1b[31m\ntarget");
        assert!(!imp_out.contains('\x1b'));

        // 2. Empty needle in render_file_outline returns usage.
        assert_eq!(atlas.render_file_outline(""), "usage: atlas://file/<path>");
        assert_eq!(
            atlas.render_file_outline("./"),
            "usage: atlas://file/<path>"
        );

        // 3. '/' boundary suffix matching: `bar.rs` matches `src/bar.rs`, NOT `src/foo_bar.rs`.
        assert!(path_matches_needle("src/bar.rs", "bar.rs"));
        assert!(!path_matches_needle("src/foo_bar.rs", "bar.rs"));
        let bar_outline = atlas.render_file_outline("bar.rs");
        assert!(
            bar_outline.contains("ATLAS FILE · src/bar.rs"),
            "{bar_outline}"
        );

        // 4. Porcelain v1 -z parser consumes second NUL path only for R/C and strips workspace prefix.
        let raw = b" M sub/a.rs\0R  sub/new.rs\0sub/old.rs\0?? sub/untracked.rs\0 M other/x.rs\0";
        let dirty = parse_git_status_porcelain_z(raw, "sub/");
        assert!(dirty.contains("a.rs"));
        assert!(dirty.contains("new.rs"));
        assert!(!dirty.contains("old.rs"));
        assert!(dirty.contains("untracked.rs"));
        assert!(!dirty.contains("other/x.rs"));

        // 5. Cache invalidates when a file's size changes (even if mtime is unchanged or older).
        let cached = RepoAtlas::build(&tmp);
        assert!(cached.cached);
        std::fs::write(
            tmp.join("src/bar.rs"),
            "pub fn real_bar() {}\npub fn added_fn() {}\n",
        )
        .unwrap();
        let rebuilt = RepoAtlas::build(&tmp);
        assert!(!rebuilt.cached);
        assert!(rebuilt
            .render_symbol_search("added_fn")
            .contains("added_fn"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
