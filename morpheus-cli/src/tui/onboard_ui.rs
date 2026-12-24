//! Interactive 4-step `/onboard` wizard modal for the Ratatui control pane.
//!
//! Built directly from real-world Day-0 onboarding lessons:
//! - Step 1 (`Backends`): clear 100% local / 0-telemetry mental model + every
//!   harness, BYOK API key (`0600 secrets.toml`), and local LLM (`Ollama`,
//!   `LM Studio`, `vLLM`, `llama.cpp`) in one place with 1-key setup.
//! - Step 2 (`Trust & Safety`): transparent preview of gated workspace files
//!   (`AGENTS.md`, `.mcp.json`, hooks, profiles) with instant live `/trust`
//!   toggle, explicit permission posture (`ask` vs `reject` vs `allow`),
//!   429 auto-failover toggle, and live-preview color theme cycling.
//! - Step 3 (`Try Workflows`): hands-on live tryouts of `Ctrl+P` mid-thread
//!   hotswap, `/resume` cross-harness session search, `/undo` non-invasive Git
//!   checkpoints, and `Ctrl+G` calm one-pane team orchestration.
//! - Step 4 (`Shell & Dotfiles`): 1-key clipboard copy for `zsh`/`bash`/`fish`
//!   completions, `tmux` popup, `morpheus.nvim`, and portable dotfiles sync.

use super::layout::str_display_width;
use super::welcome_ui::AbsorptionReceipt;
use crate::onboard::{
    detect_user_shell, harness_install_hint, shell_completion_install_hint, LocalEndpointProbe,
    WorkspaceTrustSurface, NVIM_LAZY_SNIPPET, TMUX_POPUP_SNIPPET,
};
use crate::tui_theme::TuiPalette;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use morpheus_runtime::PermissionPosture;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;

/// Provider API key environment slots supported by inline `/onboard` key paste.
pub(super) const ONBOARD_API_KEY_ENVS: &[(&str, &str, &str)] = &[
    ("ANTHROPIC_API_KEY", "Anthropic", "anthropic"),
    ("OPENAI_API_KEY", "OpenAI", "openai"),
    ("GEMINI_API_KEY", "Gemini", "gemini"),
    ("DEEPSEEK_API_KEY", "DeepSeek", "deepseek"),
    ("OPENROUTER_API_KEY", "OpenRouter", "openrouter"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OnboardStep {
    Backends = 0,
    TrustAndPrefs = 1,
    Workflows = 2,
    Environment = 3,
}

impl OnboardStep {
    pub(super) const ALL: [OnboardStep; 4] = [
        OnboardStep::Backends,
        OnboardStep::TrustAndPrefs,
        OnboardStep::Workflows,
        OnboardStep::Environment,
    ];

    pub(super) fn index(self) -> usize {
        self as usize
    }

    pub(super) fn from_index(idx: usize) -> Self {
        match idx % 4 {
            0 => Self::Backends,
            1 => Self::TrustAndPrefs,
            2 => Self::Workflows,
            _ => Self::Environment,
        }
    }

    pub(super) fn next(self) -> Self {
        Self::from_index(self.index() + 1)
    }

    pub(super) fn prev(self) -> Self {
        Self::from_index((self.index() + 3) % 4)
    }

    pub(super) fn short_label(self) -> &'static str {
        match self {
            Self::Backends => "1. Backends",
            Self::TrustAndPrefs => "2. Trust & Safety",
            Self::Workflows => "3. Try Workflows",
            Self::Environment => "4. Shell & Dotfiles",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct OnboardKeyDraft {
    pub(super) env_idx: usize,
    pub(super) value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OnboardHarnessState {
    Ready,
    NeedsLogin,
    NotInstalled,
}

#[derive(Debug, Clone)]
pub(super) struct OnboardBackendRow {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) state: OnboardHarnessState,
    pub(super) detail: String,
    pub(super) is_active: bool,
}

#[derive(Debug, Clone, Default)]
pub(super) struct OnboardHitMap {
    pub(super) modal_rect: Option<Rect>,
    pub(super) step_tabs: Vec<(Rect, OnboardStep)>,
    pub(super) row_rects: Vec<(Rect, usize)>,
    pub(super) prev_button: Option<Rect>,
    pub(super) next_button: Option<Rect>,
    pub(super) close_button: Option<Rect>,
}

#[derive(Debug, Clone)]
pub(super) struct OnboardModal {
    pub(super) step: OnboardStep,
    pub(super) selected: usize,
    pub(super) key_draft: Option<OnboardKeyDraft>,
    pub(super) local_probes: Vec<LocalEndpointProbe>,
    pub(super) status_banner: Option<(String, bool)>,
    pub(super) tried_hotswap: bool,
    pub(super) tried_resume: bool,
    pub(super) tried_git: bool,
    pub(super) tried_team: bool,
    pub(super) hit: OnboardHitMap,
}

impl OnboardModal {
    pub(super) fn open(step: OnboardStep) -> Self {
        Self {
            step,
            selected: 0,
            key_draft: None,
            local_probes: Vec::new(),
            status_banner: None,
            tried_hotswap: false,
            tried_resume: false,
            tried_git: false,
            tried_team: false,
            hit: OnboardHitMap::default(),
        }
    }

    pub(super) fn set_step(&mut self, step: OnboardStep) {
        self.step = step;
        self.selected = 0;
        self.key_draft = None;
    }

    pub(super) fn row_count(&self, backend_rows_len: usize) -> usize {
        match self.step {
            OnboardStep::Backends => backend_rows_len.max(1),
            OnboardStep::TrustAndPrefs => 5,
            OnboardStep::Workflows => 4,
            OnboardStep::Environment => 6,
        }
    }

    pub(super) fn clamp_selected(&mut self, backend_rows_len: usize) {
        let count = self.row_count(backend_rows_len);
        if self.selected >= count {
            self.selected = count.saturating_sub(1);
        }
    }
}

/// High-level state mutations requested by keyboard or mouse events in `/onboard`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OnboardAction {
    None,
    Close {
        seed_starter_prompt: bool,
    },
    Quit,
    PassSlashToComposer,
    SaveApiKey {
        env_key: &'static str,
        provider_label: &'static str,
        provider_name: &'static str,
        value: String,
    },
    PasteClipboardIntoKey,
    ProbeLocalEndpoints,
    ConnectLocalEndpoint {
        provider: &'static str,
        base_url: String,
        model: &'static str,
        label: &'static str,
    },
    UseOrLoginHarness(String),
    OpenAuthHub,
    ToggleWorkspaceTrust,
    CyclePermission {
        reverse: bool,
    },
    ToggleAutoFailover,
    CycleTheme {
        reverse: bool,
    },
    ToggleMouseCapture,
    TryModelPicker,
    TryResumePicker,
    TryGitSafetyCheck,
    TryTeamModal,
    CopySnippet {
        label: &'static str,
        text: String,
    },
}

pub(super) struct OnboardRenderCtx<'a> {
    pub(super) receipt: &'a AbsorptionReceipt,
    pub(super) trust: &'a WorkspaceTrustSurface,
    pub(super) backend_rows: &'a [OnboardBackendRow],
    pub(super) active_harness: &'a str,
    pub(super) active_model: &'a str,
    pub(super) permission: PermissionPosture,
    pub(super) auto_failover: bool,
    pub(super) theme_name: &'a str,
    pub(super) mouse_capture: bool,
    pub(super) ready_keys: &'a [String],
}

pub(super) fn onboard_bottom_hints(modal: &OnboardModal) -> &'static str {
    if modal.key_draft.is_some() {
        " Type/paste API key (0600 secrets.toml) · Tab/←/→ provider · Ctrl+V paste · Enter save · Esc/Ctrl+C cancel"
    } else {
        " ↑/↓ select · Enter action · Tab/1-4 step · a API key · o probe local · / command · Esc/Ctrl+C close · Ctrl+D quit"
    }
}

pub(super) fn handle_onboard_key(
    modal: &mut OnboardModal,
    key: KeyEvent,
    backend_rows: &[OnboardBackendRow],
) -> OnboardAction {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let plain = !ctrl && !alt;

    // Inline masked API key input sub-mode.
    if modal.key_draft.is_some() {
        if ctrl && (key.code == KeyCode::Char('c') || key.code == KeyCode::Char('C')) {
            modal.key_draft = None;
            return OnboardAction::None;
        }
        if ctrl && (key.code == KeyCode::Char('d') || key.code == KeyCode::Char('D')) {
            modal.key_draft = None;
            return OnboardAction::Quit;
        }
        match key.code {
            KeyCode::Esc => {
                modal.key_draft = None;
            }
            KeyCode::Tab | KeyCode::Right => {
                if let Some(d) = modal.key_draft.as_mut() {
                    d.env_idx = (d.env_idx + 1) % ONBOARD_API_KEY_ENVS.len();
                }
            }
            KeyCode::BackTab | KeyCode::Left => {
                if let Some(d) = modal.key_draft.as_mut() {
                    d.env_idx =
                        (d.env_idx + ONBOARD_API_KEY_ENVS.len() - 1) % ONBOARD_API_KEY_ENVS.len();
                }
            }
            KeyCode::Backspace => {
                if let Some(d) = modal.key_draft.as_mut() {
                    d.value.pop();
                }
            }
            KeyCode::Char('u') | KeyCode::Char('U') if ctrl => {
                if let Some(d) = modal.key_draft.as_mut() {
                    d.value.clear();
                }
            }
            KeyCode::Char('v') | KeyCode::Char('V') if ctrl => {
                return OnboardAction::PasteClipboardIntoKey;
            }
            KeyCode::Enter => {
                if let Some(draft) = modal.key_draft.take() {
                    let (env_key, provider_label, provider_name) =
                        ONBOARD_API_KEY_ENVS[draft.env_idx];
                    return OnboardAction::SaveApiKey {
                        env_key,
                        provider_label,
                        provider_name,
                        value: draft.value,
                    };
                }
            }
            KeyCode::Char(c) if plain => {
                if let Some(d) = modal.key_draft.as_mut() {
                    d.value.push(c);
                }
            }
            _ => {}
        }
        return OnboardAction::None;
    }

    if ctrl && (key.code == KeyCode::Char('c') || key.code == KeyCode::Char('C')) {
        return OnboardAction::Close {
            seed_starter_prompt: false,
        };
    }
    if ctrl && (key.code == KeyCode::Char('d') || key.code == KeyCode::Char('D')) {
        return OnboardAction::Quit;
    }
    if ctrl && (key.code == KeyCode::Char('p') || key.code == KeyCode::Char('P')) {
        modal.tried_hotswap = true;
        return OnboardAction::TryModelPicker;
    }

    modal.clamp_selected(backend_rows.len());
    let row_count = modal.row_count(backend_rows.len());

    match key.code {
        KeyCode::Esc => OnboardAction::Close {
            seed_starter_prompt: false,
        },
        KeyCode::Char('q') if plain => OnboardAction::Close {
            seed_starter_prompt: false,
        },
        KeyCode::Char('/') if plain => OnboardAction::PassSlashToComposer,
        KeyCode::Tab => {
            if shift {
                modal.set_step(modal.step.prev());
            } else {
                modal.set_step(modal.step.next());
            }
            OnboardAction::None
        }
        KeyCode::Char(']') | KeyCode::Char('n') if plain => {
            modal.set_step(modal.step.next());
            OnboardAction::None
        }
        KeyCode::BackTab => {
            modal.set_step(modal.step.prev());
            OnboardAction::None
        }
        KeyCode::Char('[') | KeyCode::Char('p') if plain => {
            modal.set_step(modal.step.prev());
            OnboardAction::None
        }
        KeyCode::Char('1') if plain => {
            modal.set_step(OnboardStep::Backends);
            OnboardAction::None
        }
        KeyCode::Char('2') if plain => {
            modal.set_step(OnboardStep::TrustAndPrefs);
            OnboardAction::None
        }
        KeyCode::Char('3') if plain => {
            modal.set_step(OnboardStep::Workflows);
            OnboardAction::None
        }
        KeyCode::Char('4') if plain => {
            modal.set_step(OnboardStep::Environment);
            OnboardAction::None
        }
        KeyCode::Up => {
            modal.selected = modal.selected.saturating_sub(1);
            OnboardAction::None
        }
        KeyCode::Char('k') if plain => {
            modal.selected = modal.selected.saturating_sub(1);
            OnboardAction::None
        }
        KeyCode::Down => {
            if modal.selected + 1 < row_count {
                modal.selected += 1;
            }
            OnboardAction::None
        }
        KeyCode::Char('j') if plain => {
            if modal.selected + 1 < row_count {
                modal.selected += 1;
            }
            OnboardAction::None
        }
        KeyCode::Char('a') | KeyCode::Char('A') if plain => {
            modal.set_step(OnboardStep::Backends);
            modal.key_draft = Some(OnboardKeyDraft {
                env_idx: 0,
                value: String::new(),
            });
            OnboardAction::None
        }
        KeyCode::Char('o') | KeyCode::Char('O') if plain => {
            modal.set_step(OnboardStep::Backends);
            OnboardAction::ProbeLocalEndpoints
        }
        KeyCode::Char('l') | KeyCode::Char('L') if plain && modal.step == OnboardStep::Backends => {
            if let Some(row) = backend_rows.get(modal.selected) {
                if row.id != "morpheus-keys" && row.id != "local-llm" {
                    return OnboardAction::UseOrLoginHarness(row.id.clone());
                }
            }
            OnboardAction::OpenAuthHub
        }
        KeyCode::Left => activate_row(modal, backend_rows, true),
        KeyCode::Right | KeyCode::Enter => activate_row(modal, backend_rows, false),
        KeyCode::Char(' ') if plain => activate_row(modal, backend_rows, false),
        _ => OnboardAction::None,
    }
}

pub(super) fn activate_row(
    modal: &mut OnboardModal,
    backend_rows: &[OnboardBackendRow],
    reverse: bool,
) -> OnboardAction {
    match modal.step {
        OnboardStep::Backends => {
            let Some(row) = backend_rows.get(modal.selected) else {
                return OnboardAction::None;
            };
            if row.id == "morpheus-keys" {
                modal.key_draft = Some(OnboardKeyDraft {
                    env_idx: 0,
                    value: String::new(),
                });
                OnboardAction::None
            } else if row.id == "local-llm" {
                if let Some(live) = modal.local_probes.iter().find(|p| p.reachable) {
                    OnboardAction::ConnectLocalEndpoint {
                        provider: live.provider,
                        base_url: live.base_url.clone(),
                        model: live.default_model,
                        label: live.label,
                    }
                } else {
                    OnboardAction::ProbeLocalEndpoints
                }
            } else {
                OnboardAction::UseOrLoginHarness(row.id.clone())
            }
        }
        OnboardStep::TrustAndPrefs => match modal.selected {
            0 => OnboardAction::ToggleWorkspaceTrust,
            1 => OnboardAction::CyclePermission { reverse },
            2 => OnboardAction::ToggleAutoFailover,
            3 => OnboardAction::CycleTheme { reverse },
            4 => OnboardAction::ToggleMouseCapture,
            _ => OnboardAction::None,
        },
        OnboardStep::Workflows => match modal.selected {
            0 => {
                modal.tried_hotswap = true;
                OnboardAction::TryModelPicker
            }
            1 => {
                modal.tried_resume = true;
                OnboardAction::TryResumePicker
            }
            2 => {
                modal.tried_git = true;
                OnboardAction::TryGitSafetyCheck
            }
            3 => {
                modal.tried_team = true;
                OnboardAction::TryTeamModal
            }
            _ => OnboardAction::None,
        },
        OnboardStep::Environment => {
            let shell = detect_user_shell();
            match modal.selected {
                0 => OnboardAction::CopySnippet {
                    label: "shell completions command",
                    text: shell_completion_install_hint(shell).to_string(),
                },
                1 => OnboardAction::CopySnippet {
                    label: "tmux popup binding",
                    text: TMUX_POPUP_SNIPPET.to_string(),
                },
                2 => OnboardAction::CopySnippet {
                    label: "Neovim lazy.nvim plugin spec",
                    text: NVIM_LAZY_SNIPPET.to_string(),
                },
                3 => OnboardAction::CopySnippet {
                    label: "dotfiles export command",
                    text: "morpheus onboard --export-dotfiles".to_string(),
                },
                4 => OnboardAction::Close {
                    seed_starter_prompt: true,
                },
                5 => OnboardAction::Close {
                    seed_starter_prompt: false,
                },
                _ => OnboardAction::None,
            }
        }
    }
}

fn truncate_cols(text: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if str_display_width(text) <= max_cols {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let budget = max_cols.saturating_sub(1);
    for ch in text.chars() {
        let w = str_display_width(&ch.to_string());
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

pub(super) fn draw_onboard_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    modal: &mut OnboardModal,
    ctx: &OnboardRenderCtx<'_>,
    p: &TuiPalette,
) {
    modal.hit = OnboardHitMap::default();
    if area.width < 12 || area.height < 6 {
        return;
    }

    let modal_w = area.width.saturating_sub(4).clamp(44, 98).min(area.width);
    let modal_h = area.height.saturating_sub(2).clamp(16, 28).min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(modal_w) / 2,
        y: area.y + area.height.saturating_sub(modal_h) / 2,
        width: modal_w,
        height: modal_h,
    };
    modal.hit.modal_rect = Some(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), rect);

    let inner = Rect {
        x: rect.x.saturating_add(2),
        y: rect.y.saturating_add(1),
        width: rect.width.saturating_sub(4),
        height: rect.height.saturating_sub(2),
    };
    if inner.width < 16 || inner.height < 6 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Title + active harness/model badge
            Constraint::Length(1), // Privacy & local-first guarantee
            Constraint::Length(1), // Clickable 4-step tab bar
            Constraint::Length(1), // Divider / context summary
            Constraint::Min(4),    // Step body
            Constraint::Length(1), // Status banner (feedback / probe / key saved)
            Constraint::Length(1), // Footer navigation buttons
        ])
        .split(inner);

    let w = inner.width as usize;

    // 1. Header
    let active_badge = format!("active: {} · {}", ctx.active_harness, ctx.active_model);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                "◆ MORPHEUS QUICKSTART ",
                Style::default()
                    .fg(p.accent)
                    .bg(p.surface)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                truncate_cols(&active_badge, w.saturating_sub(23)),
                Style::default().fg(p.muted).bg(p.surface),
            ),
        ])),
        chunks[0],
    );

    // 2. Local-first & zero-telemetry assurance
    let privacy =
        "✓ 100% local Rust binary · 0 telemetry · 0 cloud account · 0 vendor configs modified";
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate_cols(privacy, w),
            Style::default().fg(p.success).bg(p.surface),
        ))),
        chunks[1],
    );

    // 3. Step tabs (clickable)
    let mut tab_spans: Vec<Span<'static>> = Vec::new();
    let mut cur_x = chunks[2].x;
    for (idx, step) in OnboardStep::ALL.iter().copied().enumerate() {
        if idx > 0 {
            tab_spans.push(Span::styled(" ", Style::default().bg(p.surface)));
            cur_x = cur_x.saturating_add(1);
        }
        let label = format!(" {} ", step.short_label());
        let label_w = str_display_width(&label) as u16;
        if chunks[2].height > 0
            && cur_x.saturating_add(label_w) <= chunks[2].x.saturating_add(chunks[2].width)
        {
            let is_active = modal.step == step;
            let style = if is_active {
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(p.text_dim).bg(p.surface_alt)
            };
            tab_spans.push(Span::styled(label, style));
            modal.hit.step_tabs.push((
                Rect {
                    x: cur_x,
                    y: chunks[2].y,
                    width: label_w,
                    height: 1,
                },
                step,
            ));
            cur_x = cur_x.saturating_add(label_w);
        }
    }
    frame.render_widget(Paragraph::new(Line::from(tab_spans)), chunks[2]);

    // 4. Context summary line per step
    let subhead = match modal.step {
        OnboardStep::Backends => format!(
            "Absorbed in {} ms · pick an existing CLI login, save a 0600 API key, or connect a local LLM:",
            ctx.receipt.elapsed_ms
        ),
        OnboardStep::TrustAndPrefs => {
            "Explicit workspace trust, tool approval posture, 429 failover, and live theme:".into()
        }
        OnboardStep::Workflows => {
            "Press Enter on any workflow below to test it live (Esc returns right here):".into()
        }
        OnboardStep::Environment => {
            "Press Enter to copy 1-line shell/editor integrations, or finish setup:".into()
        }
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate_cols(&subhead, w),
            Style::default().fg(p.text_dim).bg(p.surface),
        ))),
        chunks[3],
    );

    // 5. Main body
    modal.clamp_selected(ctx.backend_rows.len());
    if let Some(draft) = modal.key_draft.as_ref() {
        draw_inline_key_prompt(frame, chunks[4], draft, p);
    } else {
        match modal.step {
            OnboardStep::Backends => draw_backends_step(frame, chunks[4], modal, ctx, p),
            OnboardStep::TrustAndPrefs => draw_trust_prefs_step(frame, chunks[4], modal, ctx, p),
            OnboardStep::Workflows => draw_workflows_step(frame, chunks[4], modal, p),
            OnboardStep::Environment => draw_environment_step(frame, chunks[4], modal, p),
        }
    }

    // 6. Status banner
    let banner_line = if let Some((msg, ok)) = modal.status_banner.as_ref() {
        let color = if *ok { p.success } else { p.warning };
        let prefix = if *ok { "✓ " } else { "! " };
        Line::from(Span::styled(
            truncate_cols(&format!("{prefix}{msg}"), w),
            Style::default()
                .fg(color)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ))
    } else {
        Line::from(Span::styled(
            truncate_cols(
                "Tip: type `/` at any time to jump straight to slash commands, or re-open later with `/onboard`.",
                w,
            ),
            Style::default().fg(p.muted).bg(p.surface),
        ))
    };
    frame.render_widget(Paragraph::new(banner_line), chunks[5]);

    // 7. Footer clickable buttons
    let mut footer_spans: Vec<Span<'static>> = Vec::new();
    let mut fx = chunks[6].x;
    let prev_lbl = " [Shift+Tab] Prev ";
    let next_lbl = if modal.step == OnboardStep::Environment {
        " [Enter] Done "
    } else {
        " [Tab] Next Step "
    };
    let close_lbl = " [Esc] Skip ";

    for (kind, lbl, fg, bg) in [
        (0u8, prev_lbl, p.text_dim, p.surface_alt),
        (1u8, next_lbl, p.bg, p.accent),
        (2u8, close_lbl, p.text_dim, p.surface_alt),
    ] {
        if kind > 0 {
            footer_spans.push(Span::styled(" ", Style::default().bg(p.surface)));
            fx = fx.saturating_add(1);
        }
        let bw = str_display_width(lbl) as u16;
        if chunks[6].height > 0
            && fx.saturating_add(bw) <= chunks[6].x.saturating_add(chunks[6].width)
        {
            footer_spans.push(Span::styled(
                lbl.to_string(),
                Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD),
            ));
            let btn_rect = Rect {
                x: fx,
                y: chunks[6].y,
                width: bw,
                height: 1,
            };
            match kind {
                0 => modal.hit.prev_button = Some(btn_rect),
                1 => modal.hit.next_button = Some(btn_rect),
                _ => modal.hit.close_button = Some(btn_rect),
            }
            fx = fx.saturating_add(bw);
        }
    }
    frame.render_widget(Paragraph::new(Line::from(footer_spans)), chunks[6]);
}

fn draw_inline_key_prompt(
    frame: &mut Frame<'_>,
    area: Rect,
    draft: &OnboardKeyDraft,
    p: &TuiPalette,
) {
    let w = area.width as usize;
    let (env_key, label, _) = ONBOARD_API_KEY_ENVS[draft.env_idx];
    let mut pills: Vec<Span<'static>> = vec![Span::styled(
        "Provider: ",
        Style::default().fg(p.muted).bg(p.surface),
    )];
    for (idx, (_, prov_label, _)) in ONBOARD_API_KEY_ENVS.iter().enumerate() {
        if idx > 0 {
            pills.push(Span::styled(" ", Style::default().bg(p.surface)));
        }
        let style = if idx == draft.env_idx {
            Style::default()
                .fg(p.bg)
                .bg(p.accent_alt)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.text_dim).bg(p.surface_alt)
        };
        pills.push(Span::styled(format!(" {prov_label} "), style));
    }

    let masked = if draft.value.is_empty() {
        "(paste with Ctrl+V or type key)".to_string()
    } else {
        let len = draft.value.chars().count();
        if len >= 12 {
            let tail: String = draft
                .value
                .chars()
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("{}…{tail} ({len} chars)", "•".repeat(len.min(16)))
        } else {
            format!("{} ({len} chars)", "•".repeat(len))
        }
    };

    let lines = vec![
        Line::from(pills),
        Line::default(),
        Line::from(Span::styled(
            truncate_cols(
                &format!("Save {label} key ({env_key}) atomically to 0600 ~/.config/morpheus/secrets.toml:"),
                w,
            ),
            Style::default().fg(p.text).bg(p.surface).add_modifier(Modifier::BOLD),
        )),
        Line::from(vec![
            Span::styled("▸ ", Style::default().fg(p.accent).bg(p.surface_alt)),
            Span::styled(
                truncate_cols(&masked, w.saturating_sub(3)),
                Style::default()
                    .fg(if draft.value.is_empty() { p.muted } else { p.text })
                    .bg(p.surface_alt),
            ),
        ]),
        Line::default(),
        Line::from(Span::styled(
            truncate_cols(
                "Tab/←/→ switch provider · Ctrl+V paste · Enter save & activate · Esc back",
                w,
            ),
            Style::default().fg(p.muted).bg(p.surface),
        )),
    ];
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_backends_step(
    frame: &mut Frame<'_>,
    area: Rect,
    modal: &mut OnboardModal,
    ctx: &OnboardRenderCtx<'_>,
    p: &TuiPalette,
) {
    let w = area.width as usize;
    let max_rows = area.height as usize;
    if max_rows == 0 {
        return;
    }
    let total = ctx.backend_rows.len();
    let scroll = if modal.selected >= max_rows {
        modal.selected + 1 - max_rows
    } else {
        0
    };

    let mut lines = Vec::new();
    for (vis_idx, (idx, row)) in ctx
        .backend_rows
        .iter()
        .enumerate()
        .skip(scroll)
        .take(max_rows)
        .enumerate()
    {
        let selected = idx == modal.selected;
        let row_bg = if selected { p.surface_alt } else { p.surface };
        let (glyph, glyph_color) = match row.state {
            OnboardHarnessState::Ready => ("✓", p.success),
            OnboardHarnessState::NeedsLogin => ("!", p.warning),
            OnboardHarnessState::NotInstalled => ("·", p.muted),
        };
        let active_tag = if row.is_active { " [active]" } else { "" };
        let left = format!(
            "{}{glyph} {:<16}",
            if selected { "▸ " } else { "  " },
            format!("{}{}", row.label, active_tag)
        );
        let left_cols = str_display_width(&left);
        let detail_budget = w.saturating_sub(left_cols + 2);
        let detail = if row.state == OnboardHarnessState::NotInstalled
            && row.id != "morpheus-keys"
            && row.id != "local-llm"
        {
            format!("not on PATH · {}", harness_install_hint(&row.id))
        } else {
            row.detail.clone()
        };

        let mut spans = vec![
            Span::styled(
                if selected { "▸ " } else { "  " },
                Style::default().fg(p.accent).bg(row_bg),
            ),
            Span::styled(
                format!("{glyph} "),
                Style::default()
                    .fg(glyph_color)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "{:<18}",
                    truncate_cols(&format!("{}{active_tag}", row.label), 18)
                ),
                Style::default()
                    .fg(if selected { p.text } else { p.accent_alt })
                    .bg(row_bg)
                    .add_modifier(if selected || row.is_active {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(
                format!(" {}", truncate_cols(&detail, detail_budget)),
                Style::default()
                    .fg(if selected { p.text } else { p.text_dim })
                    .bg(row_bg),
            ),
        ];
        let used: usize = spans
            .iter()
            .map(|s| str_display_width(s.content.as_ref()))
            .sum();
        if used < w {
            spans.push(Span::styled(
                " ".repeat(w - used),
                Style::default().bg(row_bg),
            ));
        }
        lines.push(Line::from(spans));
        modal.hit.row_rects.push((
            Rect {
                x: area.x,
                y: area.y.saturating_add(vis_idx as u16),
                width: area.width,
                height: 1,
            },
            idx,
        ));
    }

    if lines.len() + 2 <= max_rows {
        lines.push(Line::default());
        let keys_summary = if ctx.ready_keys.is_empty() {
            "Keys: none configured yet · press `a` (or Enter on Built-in BYOK) to save a 0600 key, or `o` to probe localhost LLMs.".to_string()
        } else {
            format!(
                "Keys ready: {} · press `a` to add another key or `o` to probe localhost LLMs.",
                ctx.ready_keys.join(", ")
            )
        };
        lines.push(Line::from(Span::styled(
            truncate_cols(&keys_summary, w),
            Style::default().fg(p.muted).bg(p.surface),
        )));
    }
    let _ = total;
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_trust_prefs_step(
    frame: &mut Frame<'_>,
    area: Rect,
    modal: &mut OnboardModal,
    ctx: &OnboardRenderCtx<'_>,
    p: &TuiPalette,
) {
    let w = area.width as usize;
    let trust_val = if ctx.trust.trusted {
        if ctx.trust.total_items() == 0 {
            "TRUSTED (repo configs enabled)".to_string()
        } else {
            format!(
                "TRUSTED ({} active: {})",
                ctx.trust.total_items(),
                ctx.trust.concise_labels(3).join(", ")
            )
        }
    } else if ctx.trust.total_items() > 0 {
        format!(
            "UNTRUSTED · {} gated ({}) -> Enter to enable",
            ctx.trust.total_items(),
            ctx.trust.concise_labels(3).join(", ")
        )
    } else {
        "UNTRUSTED (0 gated repo files in this directory)".to_string()
    };

    let perm_val = match ctx.permission {
        PermissionPosture::Ask => "ask (surface approval cards · safe default)",
        PermissionPosture::Reject => "reject (strict read-only posture)",
        PermissionPosture::Allow => "allow (YOLO auto-approve tools & plans)",
    };
    let failover_val = if ctx.auto_failover {
        "on (auto-seal SHA-256 handoff & switch on 429/quota walls)"
    } else {
        "off (show inline Enter-to-failover banner on 429/quota walls)"
    };
    let mouse_val = if ctx.mouse_capture {
        "on (wheel scroll & drag-to-copy; `/mouse off` for raw terminal select)"
    } else {
        "off (native terminal selection)"
    };

    let rows: [(&str, String); 5] = [
        ("Workspace Trust", trust_val),
        ("Tool Posture", perm_val.to_string()),
        ("429 Auto-Failover", failover_val.to_string()),
        (
            "Color Theme",
            format!("{} (←/→ live preview)", ctx.theme_name),
        ),
        ("Mouse Capture", mouse_val.to_string()),
    ];

    let mut lines = Vec::new();
    for (idx, (label, val)) in rows.iter().enumerate() {
        if lines.len() >= area.height as usize {
            break;
        }
        let selected = idx == modal.selected;
        let row_bg = if selected { p.surface_alt } else { p.surface };
        let val_budget = w.saturating_sub(22);
        let mut spans = vec![
            Span::styled(
                if selected { "▸ " } else { "  " },
                Style::default().fg(p.accent).bg(row_bg),
            ),
            Span::styled(
                format!("{label:<18}"),
                Style::default()
                    .fg(if selected { p.text } else { p.text_dim })
                    .bg(row_bg)
                    .add_modifier(if selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(
                format!(" {}", truncate_cols(val, val_budget)),
                Style::default()
                    .fg(
                        if idx == 0 && !ctx.trust.trusted && ctx.trust.total_items() > 0 {
                            p.warning
                        } else if selected {
                            p.accent_alt
                        } else {
                            p.text
                        },
                    )
                    .bg(row_bg),
            ),
        ];
        let used: usize = spans
            .iter()
            .map(|s| str_display_width(s.content.as_ref()))
            .sum();
        if used < w {
            spans.push(Span::styled(
                " ".repeat(w - used),
                Style::default().bg(row_bg),
            ));
        }
        modal.hit.row_rects.push((
            Rect {
                x: area.x,
                y: area.y.saturating_add(lines.len() as u16),
                width: area.width,
                height: 1,
            },
            idx,
        ));
        lines.push(Line::from(spans));
    }

    if lines.len() + 2 <= area.height as usize {
        lines.push(Line::default());
        let note = format!(
            "Absorbed workspace: {} rules · {} skills · {} MCP servers (lazy schema mode >12 tools).",
            ctx.receipt.rules_total, ctx.receipt.skills_count, ctx.receipt.mcp_servers_count
        );
        lines.push(Line::from(Span::styled(
            truncate_cols(&note, w),
            Style::default().fg(p.muted).bg(p.surface),
        )));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_workflows_step(
    frame: &mut Frame<'_>,
    area: Rect,
    modal: &mut OnboardModal,
    p: &TuiPalette,
) {
    let w = area.width as usize;
    let items: [(bool, &str, &str); 4] = [
        (
            modal.tried_hotswap,
            "Ctrl+P  Mid-Thread Hotswap",
            "Open universal model/harness picker (13 ms SHA-256 HandoffPacket)",
        ),
        (
            modal.tried_resume,
            "/resume Cross-Harness Search",
            "Search 10k+ sessions across Claude, Codex, AGY, Pi & Morpheus (~20 ms)",
        ),
        (
            modal.tried_git,
            "/undo   Safe Git Checkpoints",
            "Verify per-turn refs/morpheus/checkpoints/* (never touches HEAD or index)",
        ),
        (
            modal.tried_team,
            "Ctrl+G  Calm One-Pane Team",
            "Configure Supervisor + Implementer + Reviewer waves (zero 20-tab chaos)",
        ),
    ];

    let mut lines = Vec::new();
    for (idx, (done, title, desc)) in items.iter().enumerate() {
        if lines.len() >= area.height as usize {
            break;
        }
        let selected = idx == modal.selected;
        let row_bg = if selected { p.surface_alt } else { p.surface };
        let check = if *done { "[✓]" } else { "[ ]" };
        let check_color = if *done { p.success } else { p.muted };
        let desc_budget = w.saturating_sub(36);

        let mut spans = vec![
            Span::styled(
                if selected { "▸ " } else { "  " },
                Style::default().fg(p.accent).bg(row_bg),
            ),
            Span::styled(
                format!("{check} "),
                Style::default()
                    .fg(check_color)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{title:<28}"),
                Style::default()
                    .fg(if selected { p.text } else { p.accent_alt })
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {}", truncate_cols(desc, desc_budget)),
                Style::default()
                    .fg(if selected { p.text } else { p.text_dim })
                    .bg(row_bg),
            ),
        ];
        let used: usize = spans
            .iter()
            .map(|s| str_display_width(s.content.as_ref()))
            .sum();
        if used < w {
            spans.push(Span::styled(
                " ".repeat(w - used),
                Style::default().bg(row_bg),
            ));
        }
        modal.hit.row_rects.push((
            Rect {
                x: area.x,
                y: area.y.saturating_add(lines.len() as u16),
                width: area.width,
                height: 1,
            },
            idx,
        ));
        lines.push(Line::from(spans));
    }

    if lines.len() + 2 <= area.height as usize {
        lines.push(Line::default());
        let done_count = [
            modal.tried_hotswap,
            modal.tried_resume,
            modal.tried_git,
            modal.tried_team,
        ]
        .into_iter()
        .filter(|b| *b)
        .count();
        lines.push(Line::from(Span::styled(
            truncate_cols(
                &format!(
                    "Progress: {done_count}/4 workflows tried · also try `/ask <question>` for ephemeral read-only side-threads."
                ),
                w,
            ),
            Style::default().fg(p.muted).bg(p.surface),
        )));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_environment_step(
    frame: &mut Frame<'_>,
    area: Rect,
    modal: &mut OnboardModal,
    p: &TuiPalette,
) {
    let w = area.width as usize;
    let shell = detect_user_shell();
    let comp_cmd = shell_completion_install_hint(shell);
    let rows: [(&str, &str); 6] = [
        ("Copy Shell Completions", comp_cmd),
        ("Copy Tmux 1-Key Popup", TMUX_POPUP_SNIPPET),
        ("Copy Neovim Plugin Spec", NVIM_LAZY_SNIPPET),
        (
            "Copy Dotfiles Sync Guide",
            "morpheus onboard --export-dotfiles  (plain TOML/JSON, 0600 secrets excluded)",
        ),
        (
            "◆ Seed Starter Prompt",
            "Close setup & pre-fill a repository architecture overview prompt in composer",
        ),
        (
            "✓ Finish Guided Setup",
            "Close setup and drop straight into the empty composer",
        ),
    ];

    let mut lines = Vec::new();
    for (idx, (title, detail)) in rows.iter().enumerate() {
        if lines.len() >= area.height as usize {
            break;
        }
        let selected = idx == modal.selected;
        let row_bg = if selected { p.surface_alt } else { p.surface };
        let detail_budget = w.saturating_sub(28);
        let title_color = if idx >= 4 {
            p.success
        } else if selected {
            p.text
        } else {
            p.accent_alt
        };

        let mut spans = vec![
            Span::styled(
                if selected { "▸ " } else { "  " },
                Style::default().fg(p.accent).bg(row_bg),
            ),
            Span::styled(
                format!("{title:<24}"),
                Style::default()
                    .fg(title_color)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {}", truncate_cols(detail, detail_budget)),
                Style::default()
                    .fg(if selected { p.text } else { p.text_dim })
                    .bg(row_bg),
            ),
        ];
        let used: usize = spans
            .iter()
            .map(|s| str_display_width(s.content.as_ref()))
            .sum();
        if used < w {
            spans.push(Span::styled(
                " ".repeat(w - used),
                Style::default().bg(row_bg),
            ));
        }
        modal.hit.row_rects.push((
            Rect {
                x: area.x,
                y: area.y.saturating_add(lines.len() as u16),
                width: area.width,
                height: 1,
            },
            idx,
        ));
        lines.push(Line::from(spans));
    }

    frame.render_widget(Paragraph::new(lines), area);
}
