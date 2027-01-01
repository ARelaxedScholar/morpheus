//! Desktop 4D Pentachoron Voice Overlay and Durable Stash Drawer.
//!
//! Zero cost when closed: `TuiState` stores `Option<VoiceOverlay>` and
//! `Option<StashModal>`, both `None` at startup.

use super::emblem::render_3d_morpheus_emblem_reactive;
use crate::tui_theme::TuiPalette;
use morpheus_runtime::{
    normalize_pcm_s16le, pcm_s16le_to_wav, resolve_stt_endpoint, snap_and_parse_intent,
    transcribe_wav_with_raw, AudioCapture, RepoLexicon, StashDraft, StashFilter, StashItem,
    StashSource, StashState, StashStore, StashTargetMode, VoiceDeform, VoiceIntent,
    VOICE_SAMPLE_RATE,
};
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum VoicePhase {
    Listening,
    Transcribing,
    Review,
    Error(String),
}

struct FinalizeReq {
    tail_wav: Vec<u8>,
    total_dur: f32,
    peak_db: f32,
    capture_backend: String,
    target_repo: PathBuf,
    recent_terms: Vec<String>,
}

enum VoiceStreamEvent {
    Partial { text: String, backend: String },
    Final(Result<(VoiceIntent, String), String>),
}

pub(super) struct VoiceOverlay {
    pub(super) phase: VoicePhase,
    capture: Option<AudioCapture>,
    finalize_tx: Option<Sender<FinalizeReq>>,
    stt_rx: Option<Receiver<VoiceStreamEvent>>,
    cancel_stt: Arc<AtomicBool>,
    pub(super) live_transcript: String,
    pub(super) intent: Option<VoiceIntent>,
    pub(super) backend_label: String,
    pub(super) repos: Vec<PathBuf>,
    pub(super) repo_idx: usize,
    pub(super) new_worktree: bool,
    pub(super) spawn_headless: bool,
    pub(super) started_at: Instant,
    /// When the user hits Enter or Shift+Enter while still Listening, auto-finish
    /// as soon as transcription returns instead of stopping in Review.
    pub(super) auto_action: Option<VoiceCommit>,
}

impl Drop for VoiceOverlay {
    fn drop(&mut self) {
        self.cancel_stt.store(true, Ordering::Release);
        self.finalize_tx = None;
        self.capture = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VoiceCommit {
    SendNow,
    Stash,
    EditInComposer,
}

impl VoiceOverlay {
    pub(super) fn open(current_repo: &Path) -> Self {
        // Warm local STT (in-process TinyASR by default) in the background while the user speaks.
        #[cfg(not(test))]
        morpheus_runtime::prewarm_local_stt();
        let mut repos = Vec::new();
        let canonical =
            std::fs::canonicalize(current_repo).unwrap_or_else(|_| current_repo.to_path_buf());
        repos.push(canonical.clone());
        if let Ok(store) = StashStore::open_default() {
            if let Ok(recent) = store.recent_repos(12) {
                for r in recent {
                    if !repos.contains(&r) {
                        repos.push(r);
                    }
                }
            }
        }

        let (seg_tx, seg_rx) = mpsc::channel::<Vec<u8>>();
        let cancel_stt = Arc::new(AtomicBool::new(false));
        match AudioCapture::start_streaming(seg_tx) {
            Ok(cap) => {
                let (fin_tx, fin_rx) = mpsc::channel::<FinalizeReq>();
                let (ev_tx, ev_rx) = mpsc::channel::<VoiceStreamEvent>();
                let cancel_clone = Arc::clone(&cancel_stt);
                let _ = thread::Builder::new()
                    .name("morpheus-voice-stt".into())
                    .spawn(move || voice_stream_worker(seg_rx, fin_rx, ev_tx, cancel_clone));
                Self {
                    phase: VoicePhase::Listening,
                    backend_label: cap.backend_name().to_string(),
                    capture: Some(cap),
                    finalize_tx: Some(fin_tx),
                    stt_rx: Some(ev_rx),
                    cancel_stt,
                    live_transcript: String::new(),
                    intent: None,
                    repos,
                    repo_idx: 0,
                    new_worktree: false,
                    spawn_headless: false,
                    started_at: Instant::now(),
                    auto_action: None,
                }
            }
            Err(err) => Self {
                phase: VoicePhase::Error(err.to_string()),
                backend_label: "none".into(),
                capture: None,
                finalize_tx: None,
                stt_rx: None,
                cancel_stt,
                live_transcript: String::new(),
                intent: None,
                repos,
                repo_idx: 0,
                new_worktree: false,
                spawn_headless: false,
                started_at: Instant::now(),
                auto_action: None,
            },
        }
    }

    pub(super) fn target_repo(&self) -> &Path {
        self.repos
            .get(self.repo_idx)
            .map(PathBuf::as_path)
            .unwrap_or_else(|| Path::new("."))
    }

    pub(super) fn cycle_repo(&mut self, delta: isize) {
        if self.repos.len() <= 1 {
            return;
        }
        let len = self.repos.len() as isize;
        self.repo_idx = ((self.repo_idx as isize + delta).rem_euclid(len)) as usize;
    }

    pub(super) fn finish_capture(
        &mut self,
        auto_action: Option<VoiceCommit>,
        recent_terms: Vec<String>,
    ) {
        if self.phase != VoicePhase::Listening {
            return;
        }
        self.auto_action = auto_action;
        let Some(cap) = self.capture.take() else {
            self.phase = VoicePhase::Error("audio capture was not active".into());
            return;
        };
        let capture_backend = cap.backend_name().to_string();
        let (tail_wav, total_dur, peak_db) = cap.stop_tail_wav();
        let target_repo = self.target_repo().to_path_buf();
        self.phase = VoicePhase::Transcribing;

        if let Some(tx) = self.finalize_tx.take() {
            if tx
                .send(FinalizeReq {
                    tail_wav,
                    total_dur,
                    peak_db,
                    capture_backend,
                    target_repo,
                    recent_terms,
                })
                .is_err()
            {
                self.phase = VoicePhase::Error("STT worker disconnected".into());
            }
        } else {
            self.phase = VoicePhase::Error("STT worker was not active".into());
        }
    }

    /// Poll background streaming STT updates and completion. Returns
    /// `Some(VoiceCommit)` if an auto-action is ready to execute immediately.
    pub(super) fn poll(&mut self) -> (bool, Option<VoiceCommit>) {
        let mut changed = false;
        loop {
            let recv = match self.stt_rx.as_ref() {
                Some(rx) => rx.try_recv(),
                None => return (changed, None),
            };
            match recv {
                Ok(VoiceStreamEvent::Partial { text, backend }) => {
                    self.live_transcript = text;
                    self.backend_label = backend;
                    changed = true;
                }
                Ok(VoiceStreamEvent::Final(Ok((intent, label)))) => {
                    self.stt_rx = None;
                    self.backend_label = label;
                    self.live_transcript = intent.cleaned_text.clone();
                    if intent.target_mode_override == Some(StashTargetMode::NewWorktree) {
                        self.new_worktree = true;
                    }
                    let mut auto =
                        if intent.stash_hint && self.auto_action == Some(VoiceCommit::SendNow) {
                            self.auto_action = None;
                            Some(VoiceCommit::Stash)
                        } else {
                            self.auto_action.take()
                        };
                    // Never blindly auto-execute slash commands (such as `/undo` or
                    // `/naked`) via hands-free `SendNow`; pause in `Review` for
                    // explicit user confirmation.
                    if auto == Some(VoiceCommit::SendNow)
                        && intent.cleaned_text.trim_start().starts_with('/')
                    {
                        auto = None;
                    }
                    self.intent = Some(intent);
                    self.phase = VoicePhase::Review;
                    return (true, auto);
                }
                Ok(VoiceStreamEvent::Final(Err(msg))) => {
                    self.stt_rx = None;
                    self.auto_action = None;
                    self.phase = VoicePhase::Error(msg);
                    return (true, None);
                }
                Err(TryRecvError::Empty) => return (changed, None),
                Err(TryRecvError::Disconnected) => {
                    self.stt_rx = None;
                    self.auto_action = None;
                    if self.phase == VoicePhase::Transcribing {
                        self.phase = VoicePhase::Error("STT worker disconnected".into());
                        return (true, None);
                    }
                    return (changed, None);
                }
            }
        }
    }

    pub(super) fn deform_snapshot(&self, elapsed_secs: f64) -> VoiceDeform {
        match self.phase {
            VoicePhase::Listening => self
                .capture
                .as_ref()
                .map(AudioCapture::snapshot)
                .unwrap_or_default(),
            VoicePhase::Transcribing => {
                let pulse = (elapsed_secs * 4.5).sin() * 0.5 + 0.5;
                VoiceDeform {
                    rms: 0.25 + pulse * 0.25,
                    low: 0.2 + pulse * 0.2,
                    mid: 0.45,
                    high: 0.15,
                    mic_ready: true,
                }
            }
            VoicePhase::Review => VoiceDeform {
                rms: 0.08,
                low: 0.05,
                mid: 0.08,
                high: 0.0,
                mic_ready: true,
            },
            VoicePhase::Error(_) => VoiceDeform {
                rms: 0.0,
                low: 0.0,
                mid: 0.0,
                high: 0.0,
                mic_ready: false,
            },
        }
    }

    pub(super) fn build_stash_draft(&self) -> Option<StashDraft> {
        let intent = self.intent.as_ref()?;
        let target_mode = if self.new_worktree {
            StashTargetMode::NewWorktree
        } else {
            StashTargetMode::CurrentSession
        };
        Some(StashDraft {
            source: StashSource::TuiVoice,
            target_repo: self.target_repo().to_path_buf(),
            target_mode,
            target_worktree: intent.worktree_name.clone(),
            target_harness: intent.harness_override.clone(),
            spawn_headless: self.spawn_headless,
            raw_text: intent.raw_text.clone(),
            cleaned_text: intent.cleaned_text.clone(),
            actions: intent.actions.clone(),
        })
    }
}

/// Dim every cell in the current frame so the transcript gently recedes while
/// the 4D Pentachoron takes center stage.
pub(super) fn dim_backdrop(frame: &mut Frame, area: Rect, p: &TuiPalette) {
    let buf = frame.buffer_mut();
    for y in area.y..area.y.saturating_add(area.height) {
        for x in area.x..area.x.saturating_add(area.width) {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_style(
                    Style::default()
                        .fg(p.text_dim)
                        .bg(p.bg)
                        .add_modifier(Modifier::DIM),
                );
            }
        }
    }
}

pub(super) fn draw_voice_overlay(
    frame: &mut Frame,
    area: Rect,
    overlay: &VoiceOverlay,
    elapsed_secs: f64,
    p: &TuiPalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    dim_backdrop(frame, area, p);

    let panel_w = area.width.saturating_sub(6).clamp(36, 86).min(area.width);
    let panel_h = area.height.saturating_sub(4).clamp(16, 34).min(area.height);
    let panel = Rect {
        x: area.x + area.width.saturating_sub(panel_w) / 2,
        y: area.y + area.height.saturating_sub(panel_h) / 2,
        width: panel_w,
        height: panel_h,
    };
    if panel.width < 4 || panel.height < 4 {
        return;
    }

    frame.render_widget(Clear, panel);
    frame.render_widget(Block::default().style(Style::default().bg(p.bg)), panel);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(10),
            Constraint::Length(1),
            Constraint::Length(4),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(panel);

    // 1. Centered audio-reactive 4D Pentachoron.
    let deform = overlay.deform_snapshot(elapsed_secs);
    let emblem_lines = render_3d_morpheus_emblem_reactive(
        elapsed_secs,
        chunks[0].width,
        chunks[0].height.saturating_add(11),
        p,
        Some(deform),
    );
    let emblem_h = emblem_lines.len() as u16;
    let emblem_top = chunks[0]
        .y
        .saturating_add(chunks[0].height.saturating_sub(emblem_h) / 2);
    let emblem_rect = Rect {
        x: chunks[0].x,
        y: emblem_top,
        width: chunks[0].width,
        height: emblem_h.min(chunks[0].height),
    };
    frame.render_widget(
        Paragraph::new(emblem_lines).alignment(Alignment::Center),
        emblem_rect,
    );

    // 2. Live status / level meter strip.
    let status_line = match &overlay.phase {
        VoicePhase::Listening => {
            let secs = overlay.started_at.elapsed().as_secs_f32();
            let bars = ((deform.rms * 16.0).round() as usize).min(16);
            let meter = format!("{}{}", "█".repeat(bars), "░".repeat(16 - bars));
            let state_label = if !deform.mic_ready {
                "WARMING MIC"
            } else if deform.rms > 0.14 {
                "SPEAKING"
            } else {
                "LISTENING"
            };
            let badge_bg = if deform.rms > 0.14 {
                p.accent_alt
            } else {
                p.accent
            };
            let stt_hint = morpheus_runtime::tinyasr_status_hint()
                .map(|h| format!(" · {h}"))
                .unwrap_or_default();
            Line::from(vec![
                Span::styled(
                    format!(" ● {state_label} "),
                    Style::default()
                        .fg(p.bg)
                        .bg(badge_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        "  {meter}  {secs:.1}s · {}{stt_hint}",
                        overlay.backend_label
                    ),
                    Style::default().fg(p.text_dim),
                ),
            ])
        }
        VoicePhase::Transcribing => {
            let label = match morpheus_runtime::tinyasr_status_hint() {
                Some(hint) => format!(" ◐ {} ", hint.to_ascii_uppercase()),
                None => " ◐ TRANSCRIBING WITH REPO LEXICON... ".to_string(),
            };
            Line::from(vec![Span::styled(
                label,
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent_alt)
                    .add_modifier(Modifier::BOLD),
            )])
        }
        VoicePhase::Review => Line::from(vec![Span::styled(
            format!(" ✓ READY ({}) ", overlay.backend_label),
            Style::default()
                .fg(p.bg)
                .bg(p.accent)
                .add_modifier(Modifier::BOLD),
        )]),
        VoicePhase::Error(_) => Line::from(vec![Span::styled(
            " ! VOICE ERROR ",
            Style::default()
                .fg(p.bg)
                .bg(p.error)
                .add_modifier(Modifier::BOLD),
        )]),
    };
    frame.render_widget(
        Paragraph::new(status_line).alignment(Alignment::Center),
        chunks[1],
    );

    // 3. Transcript / action preview / error message directly below the Pentachoron.
    let body_lines: Vec<Line<'static>> = match &overlay.phase {
        VoicePhase::Listening => {
            if overlay.live_transcript.is_empty() {
                vec![Line::from(Span::styled(
                    "Speak naturally (hold Ctrl+Space or tap to toggle). Enter: send, Space: review.",
                    Style::default().fg(p.text_dim),
                ))]
            } else {
                vec![Line::from(Span::styled(
                    format!("\"{}…\"", tail_excerpt(&overlay.live_transcript, 220)),
                    Style::default().fg(p.text),
                ))]
            }
        }
        VoicePhase::Transcribing => {
            if overlay.live_transcript.is_empty() {
                vec![Line::from(Span::styled(
                    "Snapping symbols and file paths against workspace...",
                    Style::default().fg(p.text_dim),
                ))]
            } else {
                vec![Line::from(Span::styled(
                    format!("\"{}…\"", tail_excerpt(&overlay.live_transcript, 220)),
                    Style::default().fg(p.text_dim),
                ))]
            }
        }
        VoicePhase::Review => {
            let mut lines = Vec::new();
            if let Some(intent) = &overlay.intent {
                lines.push(Line::from(Span::styled(
                    format!("\"{}\"", tail_excerpt(&intent.cleaned_text, 240)),
                    Style::default().fg(p.text).add_modifier(Modifier::BOLD),
                )));
                if let Some(preview) = intent.action_preview() {
                    lines.push(Line::from(Span::styled(
                        format!("▸ {preview}"),
                        Style::default().fg(p.accent),
                    )));
                }
            }
            lines
        }
        VoicePhase::Error(msg) => vec![Line::from(Span::styled(
            msg.clone(),
            Style::default().fg(p.error),
        ))],
    };
    frame.render_widget(
        Paragraph::new(body_lines)
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        chunks[2],
    );

    // 4. Target pill (repo · mode · spawn).
    let repo_label = overlay
        .target_repo()
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    let mode_label = if overlay.new_worktree {
        "new worktree"
    } else {
        "current session"
    };
    let spawn_label = if overlay.spawn_headless {
        " · spawn headless"
    } else {
        ""
    };
    let target_line = Line::from(vec![
        Span::styled(" target: ", Style::default().fg(p.text_dim)),
        Span::styled(
            format!(" {repo_label} · {mode_label}{spawn_label} "),
            Style::default()
                .fg(p.text)
                .bg(p.surface_alt)
                .add_modifier(Modifier::BOLD),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(target_line).alignment(Alignment::Center),
        chunks[3],
    );

    // 5. Key hints.
    let hints = match overlay.phase {
        VoicePhase::Listening => {
            "Release Ctrl+Space or Space: review  ·  Enter: send  ·  Shift+Enter: stash  ·  Esc: cancel"
        }
        VoicePhase::Transcribing => "Esc: cancel",
        VoicePhase::Review => {
            "Enter: send  ·  Shift+Enter: stash  ·  Tab: edit  ·  r: retry  ·  ←/→: repo  ·  w: worktree  ·  s: spawn  ·  Esc: cancel"
        }
        VoicePhase::Error(_) => "r: retry  ·  Esc: close",
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            hints,
            Style::default().fg(p.text_dim),
        )))
        .alignment(Alignment::Center),
        chunks[4],
    );
}

fn tail_excerpt(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let skip = total.saturating_sub(max_chars);
    let tail: String = text.chars().skip(skip).collect();
    let trimmed = tail.split_once(' ').map(|(_, rest)| rest).unwrap_or(&tail);
    format!("…{trimmed}")
}

fn append_transcript_chunk(committed: &mut String, piece: &str) {
    let piece = piece.trim();
    if piece.is_empty() {
        return;
    }
    if !committed.is_empty() {
        committed.push(' ');
    }
    committed.push_str(piece);
}

fn voice_stream_worker(
    seg_rx: Receiver<Vec<u8>>,
    fin_rx: Receiver<FinalizeReq>,
    ev_tx: Sender<VoiceStreamEvent>,
    cancel: Arc<AtomicBool>,
) {
    let mut endpoint_cache: Option<morpheus_runtime::SttEndpoint> = None;
    let empty_lexicon = RepoLexicon::default();
    let mut committed = String::new();
    let mut last_raw = String::new();
    let mut last_err: Option<String> = None;

    let process_segment = |mut pcm: Vec<u8>,
                           endpoint_cache: &mut Option<morpheus_runtime::SttEndpoint>,
                           committed: &mut String,
                           last_raw: &mut String,
                           last_err: &mut Option<String>| {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        if endpoint_cache.is_none() {
            match resolve_stt_endpoint() {
                Ok(ep) => *endpoint_cache = Some(ep),
                Err(e) => {
                    *last_err = Some(e.to_string());
                    return;
                }
            }
        }
        let Some(ref ep) = *endpoint_cache else {
            return;
        };
        normalize_pcm_s16le(&mut pcm);
        let wav = pcm_s16le_to_wav(&pcm, VOICE_SAMPLE_RATE, 1);
        match transcribe_wav_with_raw(ep, &wav, &empty_lexicon) {
            Ok((clean, raw)) => {
                if !raw.is_empty() {
                    *last_raw = raw;
                }
                if !clean.is_empty() {
                    append_transcript_chunk(committed, &clean);
                    let _ = ev_tx.send(VoiceStreamEvent::Partial {
                        text: committed.clone(),
                        backend: ep.label.clone(),
                    });
                }
            }
            Err(e) => {
                *last_err = Some(e.to_string());
            }
        }
    };

    let finalize_stream = |req: FinalizeReq,
                           endpoint_cache: &mut Option<morpheus_runtime::SttEndpoint>,
                           committed: &mut String,
                           last_raw: &mut String,
                           last_err: &mut Option<String>|
     -> Result<(VoiceIntent, String), String> {
        let endpoint = match endpoint_cache.take() {
            Some(ep) => ep,
            None => resolve_stt_endpoint().map_err(|e| e.to_string())?,
        };
        let lexicon = RepoLexicon::build(&req.target_repo, &req.recent_terms);
        let (tail_clean, tail_raw) = transcribe_wav_with_raw(&endpoint, &req.tail_wav, &lexicon)
            .map_err(|e| e.to_string())?;
        if !tail_raw.is_empty() {
            *last_raw = tail_raw;
        }
        append_transcript_chunk(committed, &tail_clean);
        if committed.trim().is_empty() {
            if let Some(err) = last_err.take() {
                return Err(err);
            }
            let detail = if req.total_dur < 0.15 {
                format!(
                    "no speech detected ({:.1}s · clip too short · {})",
                    req.total_dur, req.capture_backend
                )
            } else if !last_raw.is_empty() {
                format!(
                    "no speech detected ({:.1}s · mic {:.0} dB · {} · stt: {})",
                    req.total_dur, req.peak_db, req.capture_backend, last_raw
                )
            } else {
                format!(
                    "no speech detected ({:.1}s · mic {:.0} dB · {})",
                    req.total_dur, req.peak_db, req.capture_backend
                )
            };
            return Err(detail);
        }
        let intent = snap_and_parse_intent(committed, &lexicon);
        Ok((intent, endpoint.label))
    };

    loop {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        if let Ok(req) = fin_rx.try_recv() {
            // Drain any completed clauses already queued before finalizing the tail.
            while let Ok(seg) = seg_rx.try_recv() {
                process_segment(
                    seg,
                    &mut endpoint_cache,
                    &mut committed,
                    &mut last_raw,
                    &mut last_err,
                );
            }
            let res = finalize_stream(
                req,
                &mut endpoint_cache,
                &mut committed,
                &mut last_raw,
                &mut last_err,
            );
            let _ = ev_tx.send(VoiceStreamEvent::Final(res));
            return;
        }

        match seg_rx.recv_timeout(Duration::from_millis(25)) {
            Ok(seg) => process_segment(
                seg,
                &mut endpoint_cache,
                &mut committed,
                &mut last_raw,
                &mut last_err,
            ),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // Capture stopped; wait briefly for FinalizeReq (or exit on cancel/disconnect).
                if let Ok(req) = fin_rx.recv_timeout(Duration::from_millis(500)) {
                    let res = finalize_stream(
                        req,
                        &mut endpoint_cache,
                        &mut committed,
                        &mut last_raw,
                        &mut last_err,
                    );
                    let _ = ev_tx.send(VoiceStreamEvent::Final(res));
                }
                return;
            }
        }
    }
}

/// Compact floating drawer to inspect, resume, promote, or cancel durable stashes.
pub(super) struct StashModal {
    pub(super) items: Vec<StashItem>,
    pub(super) selected: usize,
    pub(super) show_all_repos: bool,
    pub(super) current_repo: PathBuf,
}

impl StashModal {
    pub(super) fn open(current_repo: &Path) -> Self {
        let mut modal = Self {
            items: Vec::new(),
            selected: 0,
            show_all_repos: false,
            current_repo: current_repo.to_path_buf(),
        };
        modal.reload();
        modal
    }

    pub(super) fn reload(&mut self) {
        if let Ok(store) = StashStore::open_default() {
            let _ = store.reap_stale_claims();
            if let Ok(items) = store.list(&StashFilter {
                repo: if self.show_all_repos {
                    None
                } else {
                    Some(self.current_repo.clone())
                },
                include_terminal: false,
                limit: Some(50),
            }) {
                self.items = items;
                if self.selected >= self.items.len() {
                    self.selected = self.items.len().saturating_sub(1);
                }
            }
        }
    }

    pub(super) fn selected_id(&self) -> Option<&str> {
        self.items.get(self.selected).map(|i| i.id.as_str())
    }
}

pub(super) fn draw_stash_modal(frame: &mut Frame, area: Rect, modal: &StashModal, p: &TuiPalette) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let w = area.width.saturating_sub(8).clamp(40, 88).min(area.width);
    let h = area.height.saturating_sub(6).clamp(8, 20).min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    frame.render_widget(Clear, rect);

    let scope = if modal.show_all_repos {
        "all repos"
    } else {
        "this repo"
    };
    let block = Block::default()
        .title(format!(" Durable Stash ({} · {scope}) ", modal.items.len()))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(p.accent))
        .style(Style::default().bg(p.surface));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)])
        .split(inner);

    let mut lines = Vec::new();
    if modal.items.is_empty() {
        lines.push(Line::from(Span::styled(
            " No pending stashed messages. Press Ctrl+Space -> Shift+Enter to stash a voice note.",
            Style::default().fg(p.text_dim),
        )));
    } else {
        for (idx, it) in modal.items.iter().enumerate() {
            let sel = idx == modal.selected;
            let repo_name = it
                .target_repo
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("repo");
            let state_color = match it.state {
                StashState::Queued => p.accent,
                StashState::Running | StashState::Claimed => p.accent_alt,
                StashState::Paused | StashState::Failed => p.error,
                _ => p.text_dim,
            };
            let prefix = if sel { "▸ " } else { "  " };
            let bg = if sel { p.surface_alt } else { p.surface };
            lines.push(Line::from(vec![
                Span::styled(prefix, Style::default().fg(p.accent).bg(bg)),
                Span::styled(
                    format!("[{:<7}] ", it.state.as_str()),
                    Style::default().fg(state_color).bg(bg),
                ),
                Span::styled(
                    format!("{repo_name} ({}) ", it.target_mode.encode()),
                    Style::default().fg(p.text_dim).bg(bg),
                ),
                Span::styled(it.cleaned_text.clone(), Style::default().fg(p.text).bg(bg)),
            ]));
        }
    }

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), chunks[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            " ↑/↓: select · r: resume · p: promote · x: cancel · a: toggle scope · Esc: close",
            Style::default().fg(p.text_dim),
        ))),
        chunks[1],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn inv_voice_trust_7_poll_pauses_in_review_on_slash_command_auto_send() {
        for cmd in ["/undo", "/naked", "/diff staged"] {
            let (tx, rx) = mpsc::channel();
            let mut overlay = VoiceOverlay {
                phase: VoicePhase::Transcribing,
                capture: None,
                finalize_tx: None,
                stt_rx: Some(rx),
                cancel_stt: Arc::new(AtomicBool::new(false)),
                live_transcript: String::new(),
                intent: None,
                repos: vec![PathBuf::from("/tmp")],
                repo_idx: 0,
                started_at: std::time::Instant::now(),
                new_worktree: false,
                spawn_headless: false,
                auto_action: Some(VoiceCommit::SendNow),
                backend_label: "mock".into(),
            };
            let intent = VoiceIntent {
                raw_text: cmd.into(),
                cleaned_text: cmd.into(),
                actions: Vec::new(),
                target_mode_override: None,
                worktree_name: None,
                harness_override: None,
                stash_hint: false,
            };
            tx.send(VoiceStreamEvent::Final(Ok((intent, "mock".into()))))
                .unwrap();
            let (dirty, auto) = overlay.poll();
            assert!(dirty);
            assert_eq!(
                auto, None,
                "slash command {cmd:?} must pause in Review instead of auto-executing SendNow"
            );
            assert!(matches!(overlay.phase, VoicePhase::Review));
        }
    }

    #[test]
    fn poll_applies_live_streaming_partials_while_listening() {
        let (tx, rx) = mpsc::channel();
        let mut overlay = VoiceOverlay {
            phase: VoicePhase::Listening,
            capture: None,
            finalize_tx: None,
            stt_rx: Some(rx),
            cancel_stt: Arc::new(AtomicBool::new(false)),
            live_transcript: String::new(),
            intent: None,
            repos: vec![PathBuf::from("/tmp")],
            repo_idx: 0,
            started_at: std::time::Instant::now(),
            new_worktree: false,
            spawn_headless: false,
            auto_action: None,
            backend_label: "pulseaudio".into(),
        };
        tx.send(VoiceStreamEvent::Partial {
            text: "fix voice streaming".into(),
            backend: "local-tinyasr".into(),
        })
        .unwrap();
        let (dirty, auto) = overlay.poll();
        assert!(dirty);
        assert_eq!(auto, None);
        assert_eq!(overlay.phase, VoicePhase::Listening);
        assert_eq!(overlay.live_transcript, "fix voice streaming");
        assert_eq!(overlay.backend_label, "local-tinyasr");
    }

    #[test]
    fn voice_stream_worker_surfaces_segment_error_when_tail_is_silent() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Mutex;

        static STT_ENV_LOCK: Mutex<()> = Mutex::new(());
        let _lock = STT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_url = std::env::var_os("MORPHEUS_STT_URL");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock stt");
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                let body = b"upstream stt failure";
                let resp = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
            }
        });

        unsafe {
            std::env::set_var(
                "MORPHEUS_STT_URL",
                format!("http://{addr}/v1/audio/transcriptions"),
            );
        }

        let (seg_tx, seg_rx) = mpsc::channel();
        let (fin_tx, fin_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker = std::thread::spawn(move || {
            voice_stream_worker(seg_rx, fin_rx, ev_tx, cancel);
        });

        // Send an audible PCM segment that will fail with HTTP 500.
        let mut audible_pcm = Vec::with_capacity(6_400);
        for i in 0..3_200i32 {
            let s = if i % 2 == 0 { 4000i16 } else { -4000i16 };
            audible_pcm.extend_from_slice(&s.to_le_bytes());
        }
        seg_tx.send(audible_pcm).unwrap();

        // Finalize with a silent tail WAV (so tail transcription returns Ok(("", ""))).
        let silent_tail = pcm_s16le_to_wav(&vec![0u8; 6_400], VOICE_SAMPLE_RATE, 1);
        fin_tx
            .send(FinalizeReq {
                tail_wav: silent_tail,
                target_repo: PathBuf::from("/tmp"),
                recent_terms: Vec::new(),
                total_dur: 1.5,
                peak_db: -12.0,
                capture_backend: "mock".into(),
            })
            .unwrap();

        let event = ev_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker should emit Final event");
        let _ = worker.join();
        let _ = server.join();

        unsafe {
            match prev_url {
                Some(v) => std::env::set_var("MORPHEUS_STT_URL", v),
                None => std::env::remove_var("MORPHEUS_STT_URL"),
            }
        }

        match event {
            VoiceStreamEvent::Final(Err(err)) => {
                assert!(
                    err.contains("HTTP 500") && err.contains("upstream stt failure"),
                    "expected surfaced segment STT error, got: {err}"
                );
                assert!(
                    !err.contains("no speech detected"),
                    "must not mask segment STT error as no speech detected: {err}"
                );
            }
            VoiceStreamEvent::Final(Ok((intent, label))) => {
                panic!(
                    "expected Final(Err(..)), got Final(Ok({:?}, {:?}))",
                    intent.cleaned_text, label
                )
            }
            VoiceStreamEvent::Partial { text, backend } => {
                panic!("expected Final(Err(..)), got Partial({text:?}, {backend:?})")
            }
        }
    }
}
