//! Slash-command registry, contextual argument autocomplete, `/<harness>:`
//! native passthrough parsing, and slash-hint palette rendering.

use super::layout::str_display_width;
use crate::plan_turn::is_builtin_harness;
use crate::theme;
use crate::tui_theme::TuiPalette;
use morpheus_runtime::{adapter_for, all_harness_specs};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use std::path::{Path, PathBuf};

pub(super) const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/palette", "[query]  open unified Command Palette (Ctrl+K / Alt+K)"),
    ("/inbox", "[all|needs-you|working|settled|snoozed]  open Attention & Triage Inbox (Alt+N)"),
    ("/onboard", "[backends|trust|tour|shell|reset]  30s guided setup & interactive tour"),
    ("/trust", "[status|enable|revoke|list]  inspect & enable repo rules, MCP, hooks & profiles"),
    ("/model", "[name|#]  fuzzy-find models across all harnesses"),
    ("/new", "[name]  start a fresh session / tab (clears context & warm ACP)"),
    ("/resume", "[query]  resume a Morpheus tab or foreign session (agy/pi/claude/codex/reasonix)"),
    ("/view", "[full|agent]  toggle Full Conversation vs Agent Context view (Ctrl+T)"),
    ("/steer", "[msg]  redirect the running turn (built-in: next step; external: interrupts the current step)"),
    ("/force", "[msg]  interrupt the active turn and send now (Ctrl+S / Alt+Enter)"),
    ("/fork", "[name]  branch current conversation into a new tab"),
    ("/tree", "browse full history & branches; type to fuzzy-find a jump point, Enter to rewind or switch"),
    ("/compact", "[focus | --continue <next> | --llm]  deterministic zero-LLM blackhole compact & reset warm session"),
    ("/copy", "copy last assistant reply to clipboard"),
    ("/image", "[path|clear]  attach an image file (or press Ctrl+V to paste from clipboard)"),
    ("/export", "[path]  export conversation transcript to Markdown"),
    (
        "/ask",
        "[question]  ephemeral read-only side-thread (project + Morpheus self-help & bug-to-PR)",
    ),
    ("/bug", "<description>  review & submit a privacy-preserving diagnostic issue"),
    ("/git_issue", "<description>  same review pane; title uses the [issue] prefix"),
    ("/name", "<name>  rename the current session tab"),
    ("/settings", "interactive TUI settings editor"),
    ("/voice", "open the 4D Pentachoron voice overlay (Ctrl+Space)"),
    ("/stash", "[<prompt>]  open durable stash drawer or stash a prompt for later"),
    ("/mouse", "[on|off]  toggle terminal mouse capture (on by default; off = native text select/copy)"),
    ("/permission", "[reject|ask|allow]  tool & plan authority posture (allow = YOLO auto-approve)"),
    ("/yolo", "[on|off]  toggle YOLO mode (auto-approve tools and orchestrator plans)"),
    ("/profile", "[name]  switch or create an isolated memory profile (remembered per dir)"),
    ("/team", "[slot] [harness/model|clear]  configure orchestrator team in modal (Ctrl+G / Alt+T)"),
    ("/skills", "[query] · pin|unpin|use|show|run|reload|clear  interactive skill picker & pins"),
    ("/rules", "show absorbed project instruction files (AGENTS.md, CLAUDE.md, GEMINI.md, ...)"),
    ("/hooks", "list discovered lifecycle hooks (source, event, matcher, command, trust status)"),
    ("/goal", "<objective|off>  enable or clear goal-verification stop gate on built-in turns"),
    ("/sim", "[status|list|show <id>|record <cause> :: <edit> [:: <why>]|prompt|clear]  Self-Improvement Memory"),
    ("/mcp", "[list|tools|show|add|remove|import|enable|disable|reload]  MCP servers from every harness"),
    ("/diff", "[staged|stat|turn [n]|checkpoint [id]|<ref>]  colorized git diff in-pane"),
    ("/review", "[uncommitted|branch [base]|<rev>]  read-only ranked P0-P3 code review sweep"),
    ("/annotate", "[list|clear|send|<path:line> <note>]  manage line-pinned diff review notes"),
    ("/gitview", "open interactive Git review drawer: stage, commit, log, $EDITOR (Alt+G)"),
    ("/atlas", "[impact <target>|file <path>|symbol <query>]  ranked Repo Atlas symbol & dependency map"),
    ("/autocheck", "[on|off|status|<cmd>]  opt-in post-edit build/test auto-verification loop (max 2 retries)"),
    ("/undo", "[list|<id|n>]  restore working tree to a per-turn git checkpoint (pairs the transcript when it can)"),
    ("/rewind", "[list|<id|n>]  atomic: restore files AND drop that turn onward (refuses if unpaired)"),
    ("/worktree", "[list|new <name> [base]|switch <name|main>|remove <name> [--force]]  isolated git worktree tabs"),
    ("/settle", "mark current session tab settled (✓) in triage"),
    ("/snooze", "[note|off]  snooze current session tab (⏸) or wake it"),
    ("/next", "jump to the next tab, worker, or approval needing your attention"),
    ("/auth", "manage harness accounts, live quota, login & logout in one UI"),
    ("/login", "[harness]  sign in or switch to another account for a harness (or open /auth)"),
    ("/logout", "[harness]  sign out of a harness without leaving Morpheus"),
    ("/switch-account", "[harness]  sign out & sign into another account in one step"),
    ("/reload", "hot-reload profiles, tiers, themes, and model catalog"),
    ("/thinking", "[off|low|medium|high|xhigh]  cycle or set reasoning effort"),
    ("/role", "<role>  switch role profile (or press Tab when empty)"),
    ("/freehand", "[on|off]  toggle Freehand A2 bash-only collapse"),
    ("/hashlines", "[on|off|status]  toggle LINE#HASH| anchors on built-in read/search"),
    ("/advisor", "[on|off|status]  toggle async shadow advisor watcher on built-in turns"),
    ("/lsp", "[on|off|status]  toggle lazy post-edit stdio LSP diagnostics"),
    ("/naked", "[on|off|archive]  full-context hotswap dump + direct native session reuse"),
    ("/tier", "frontier|lower  override active model tier"),
    ("/theme", "[name]  list or hot-swap color theme"),
    ("/keybindings", "[reload]  show or reload global keybindings"),
    ("/swap", "<harness>  switch harness (seals HandoffPacket mid-thread)"),
    ("/handoff", "[raw]  inspect last handoff receipt (carried vs. folded vs. dropped)"),
    ("/usage", "cumulative token accounting by harness, model & handoff overhead"),
    ("/inspect", "toggle right-side Grant/Ledger/Models inspector"),
    ("/agents", "open the live sub-agent monitor (Alt+A)"),
    ("/plan", "[runs|list|resume [id]] review a pending plan, list durable runs, or resume one"),
    ("/dry-run", "toggle pre-flight gate & preview mode"),
    ("/provider", "<name>  BYOK provider for built-in loop"),
    ("/base-url", "<url>  provider base URL override"),
    ("/verify", "<crate> <lock>  run in-process Edelweiss check"),
    ("/status", "workspace, harnesses, ledger & marks summary"),
    ("/profiles", "show roles and what each role can do"),
    ("/ledger", "[n]  recent hash-chained Sight ledger rows"),
    ("/cards", "[query]  list or search Mark-promoted cards"),
    ("/learn", "<note>  save cross-harness memory note · mark=REF [model=auto|ID]  distill a Mark"),
    ("/dream", "[model=auto|ID] [compact]  consolidate memory claims & recompile peer cards"),
    ("/unlearn", "[slug|last]  forget a card; the ledger Mark stays"),
    ("/marks", "recent Mark and verification rows"),
    ("/clear", "clear viewport transcript"),
    ("/help", "show keybindings and commands"),
    ("/quit", "exit Morpheus"),
];

#[derive(Debug)]
pub(super) struct SlashMatch {
    pub(super) cmd: String,
    pub(super) desc: String,
    pub(super) harness: Option<String>,
}

#[derive(Default)]
pub(super) struct SlashCompleteCtx<'a> {
    pub(super) skills: &'a [morpheus_runtime::Skill],
    pub(super) pinned_skills: &'a [String],
    pub(super) models: &'a [String],
    pub(super) mcp_servers: &'a [String],
    pub(super) themes: &'a [String],
}

pub(super) fn draw_slash_hints(
    frame: &mut Frame,
    area: Rect,
    matches: &[SlashMatch],
    start: usize,
    selected: usize,
    p: &TuiPalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    frame.render_widget(Clear, area);
    let cmd_col = matches
        .iter()
        .skip(start)
        .take(10)
        .map(|m| str_display_width(&m.cmd))
        .max()
        .unwrap_or(14)
        .clamp(14, 34);
    let mut lines = Vec::new();
    for (offset, m) in matches.iter().skip(start).take(10).enumerate() {
        let is_selected = start + offset == selected;
        let row_bg = if is_selected {
            p.surface
        } else {
            p.surface_alt
        };
        let padded_cmd = format!("{:<width$}", m.cmd, width = cmd_col);
        let mut spans = vec![
            Span::styled(
                if is_selected { " ▸ " } else { "   " },
                Style::default()
                    .fg(p.accent)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                padded_cmd.clone(),
                Style::default()
                    .fg(if m.harness.is_some() {
                        p.accent_alt
                    } else {
                        p.accent
                    })
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        if let Some(h) = &m.harness {
            spans.push(Span::styled(
                format!("[{h}] "),
                Style::default()
                    .fg(p.accent_alt)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        spans.push(Span::styled(
            format!(" {}", m.desc),
            Style::default()
                .fg(if is_selected { p.text } else { p.text_dim })
                .bg(row_bg),
        ));
        // Fill the rest of the row so the selected background spans the full
        // palette width instead of stopping at the description.
        let used = 3
            + str_display_width(&padded_cmd) as u16
            + m.harness
                .as_ref()
                .map(|h| str_display_width(&format!("[{h}] ")) as u16)
                .unwrap_or(0)
            + str_display_width(&format!(" {}", m.desc)) as u16;
        let pad = area.width.saturating_sub(used) as usize;
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), Style::default().bg(row_bg)));
        }
        lines.push(Line::from(spans));
    }
    let counter = if matches.len() > 10 {
        format!("  {}/{}", selected + 1, matches.len())
    } else {
        String::new()
    };
    lines.push(Line::from(vec![
        Span::styled("   ", Style::default().bg(p.surface_alt)),
        Span::styled(
            "↑/↓ move · Enter choose · Tab complete",
            Style::default().fg(p.muted).bg(p.surface_alt),
        ),
        Span::styled(counter, Style::default().fg(p.muted).bg(p.surface_alt)),
    ]));
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(p.surface_alt)),
        area,
    );
}

pub(super) fn is_morpheus_command(slash_cmd: &str) -> bool {
    crate::commands::is_builtin_slash_name(slash_cmd)
}

/// Next highlighted palette row, wrapping at both ends. `None` when there is
/// nothing to select.
pub(super) fn next_slash_selection(current: usize, len: usize, forward: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let current = current.min(len - 1);
    Some(if forward {
        (current + 1) % len
    } else if current == 0 {
        len - 1
    } else {
        current - 1
    })
}

/// First visible row of a palette window that keeps `selected` in view.
pub(super) fn slash_window_start(len: usize, selected: usize, visible: usize) -> usize {
    if len == 0 || visible == 0 {
        return 0;
    }
    let visible = visible.min(len);
    selected
        .min(len - 1)
        .saturating_sub(visible - 1)
        .min(len - visible)
}

pub(super) fn parse_harness_passthrough_command(cmd: &str) -> Option<(&'static str, &str)> {
    let (prefix, native) = cmd.split_once(':')?;
    if native.is_empty() || native.contains(':') {
        return None;
    }
    let spec = adapter_for(prefix).ok()?;
    if is_builtin_harness(spec.name) {
        return None;
    }
    Some((spec.name, native))
}

pub(super) fn has_native_harness_command(harness: &str, name: &str) -> bool {
    let canonical = adapter_for(harness)
        .map(|spec| spec.name)
        .unwrap_or(harness);
    native_harness_commands(canonical)
        .iter()
        .any(|(cmd, _)| *cmd == name)
}

pub(super) fn native_harness_commands(harness: &str) -> &'static [(&'static str, &'static str)] {
    match harness {
        "agy" => &[
            (
                "goal",
                "Run until the specified goal is completely finished",
            ),
            ("plan", "Step-by-step planning before execution"),
            ("grill-me", "Align on a plan through interactive Q&A"),
            ("teamwork", "Coordinate a team of autonomous agents"),
            ("learn", "Persist a lesson or behavior for future tasks"),
            ("boost", "Deep thinking and rigorous verification mode"),
            (
                "schedule",
                "Run an instruction on a timer or recurring schedule",
            ),
            ("browser", "Web browsing and web app interaction"),
            ("compact", "Compact AGY native conversation context"),
        ],
        "claude" => &[
            ("mcp", "Manage Claude Code MCP servers"),
            ("agents", "Manage custom Claude Code subagents"),
            ("review", "Request a code review"),
            ("cost", "Show Claude Code token usage and cost"),
            ("doctor", "Check Claude Code installation health"),
            ("permissions", "Inspect or update tool permissions"),
            ("memory", "Edit CLAUDE.md memory files"),
            ("init", "Initialize CLAUDE.md in workspace"),
            ("compact", "Compact Claude Code conversation context"),
        ],
        "codex" => &[
            ("review", "Run Codex code review against repository"),
            ("diff", "Show git diff in Codex"),
            ("approvals", "Inspect Codex approval policy"),
            ("mcp", "Inspect Codex MCP servers"),
            ("compact", "Compact Codex conversation context"),
        ],
        "opencode" => &[
            ("agents", "Switch or list OpenCode agents"),
            ("mcp", "Manage OpenCode MCP servers"),
            ("connect", "Connect an OpenCode provider"),
            ("undo", "Undo last OpenCode edit"),
            ("redo", "Redo last OpenCode edit"),
            ("share", "Share current OpenCode session"),
            ("compact", "Compact OpenCode session context"),
        ],
        "pi" => &[
            ("mcp", "Manage Pi MCP servers"),
            ("extensions", "List Pi extensions"),
            ("share", "Share Pi session"),
        ],
        _ => &[],
    }
}

pub(super) fn build_skill_slash_invocation(
    skill: &morpheus_runtime::Skill,
    args: &str,
) -> (String, String) {
    let trimmed_args = args.trim();
    if skill.body.contains("$ARGUMENTS") {
        let mut expanded = skill.clone();
        expanded.body = skill.body.replace("$ARGUMENTS", trimmed_args);
        let prompt = if trimmed_args.is_empty() {
            format!("Follow skill `{}`.", skill.name)
        } else {
            trimmed_args.to_string()
        };
        (expanded.prompt_block(), prompt)
    } else {
        let prompt = if trimmed_args.is_empty() {
            format!("Follow skill `{}`.", skill.name)
        } else {
            trimmed_args.to_string()
        };
        (skill.prompt_block(), prompt)
    }
}

#[cfg(test)]
pub(super) fn matching_slash_commands(
    input: &str,
    harness: &str,
    harness_commands: &[(String, String)],
    custom_commands: &[morpheus_runtime::CustomCommand],
) -> Vec<SlashMatch> {
    matching_slash_commands_with_ctx(
        input,
        harness,
        harness_commands,
        custom_commands,
        &SlashCompleteCtx::default(),
    )
}

pub(super) fn matching_slash_commands_with_ctx(
    input: &str,
    harness: &str,
    harness_commands: &[(String, String)],
    custom_commands: &[morpheus_runtime::CustomCommand],
    ctx: &SlashCompleteCtx<'_>,
) -> Vec<SlashMatch> {
    if !input.starts_with('/') {
        return Vec::new();
    }
    if let Some((head, rest_raw)) = input.split_once(' ') {
        if head[1..].contains('/') {
            return Vec::new();
        }
        return matching_slash_arguments(head, rest_raw, ctx);
    }
    if input[1..].contains('/') {
        return Vec::new();
    }

    // Explicit `/<harness>:<cmd>` passthrough completion (including commands
    // normally shadowed by Morpheus such as `/agy:plan`, `/claude:mcp`,
    // `/codex:diff`, `/opencode:undo`).
    if let Some((prefix_raw, cmd_prefix)) = input[1..].split_once(':') {
        if let Ok(spec) = adapter_for(prefix_raw) {
            if !is_builtin_harness(spec.name) {
                let mut out = Vec::new();
                for (name, desc) in native_harness_commands(spec.name) {
                    if name.starts_with(cmd_prefix) {
                        out.push(SlashMatch {
                            cmd: format!("/{}:{name}", spec.name),
                            desc: format!("{desc} (native {} passthrough)", spec.name),
                            harness: Some(spec.name.to_string()),
                        });
                    }
                }
                if spec.name == harness {
                    for (name, desc) in harness_commands {
                        let cmd = format!("/{}:{name}", spec.name);
                        if name.starts_with(cmd_prefix) && !out.iter().any(|m| m.cmd == cmd) {
                            out.push(SlashMatch {
                                cmd,
                                desc: desc.clone(),
                                harness: Some(spec.name.to_string()),
                            });
                        }
                    }
                }
                return out;
            }
        }
        return Vec::new();
    }

    let active_canonical = adapter_for(harness)
        .map(|spec| spec.name)
        .unwrap_or(harness);
    let mut out: Vec<SlashMatch> = SLASH_COMMANDS
        .iter()
        .filter(|(cmd, _)| cmd.starts_with(input))
        .map(|(cmd, desc)| {
            let desc = if !is_builtin_harness(active_canonical)
                && cmd
                    .strip_prefix('/')
                    .is_some_and(|name| has_native_harness_command(active_canonical, name))
            {
                let name = cmd.trim_start_matches('/');
                format!("{desc} · /{active_canonical}:{name} for native {active_canonical}")
            } else {
                (*desc).to_string()
            };
            SlashMatch {
                cmd: (*cmd).to_string(),
                desc,
                harness: None,
            }
        })
        .collect();
    for command in custom_commands {
        let cmd = format!("/{}", command.name);
        if is_morpheus_command(&cmd) || !cmd.starts_with(input) {
            continue;
        }
        out.push(SlashMatch {
            cmd,
            desc: command.description.clone(),
            harness: Some("morpheus".to_string()),
        });
    }
    for skill in ctx.skills {
        if skill.disable_slash_command {
            continue;
        }
        let cmd = format!("/{}", skill.name);
        if is_morpheus_command(&cmd)
            || !cmd.starts_with(input)
            || out.iter().any(|existing| existing.cmd == cmd)
        {
            continue;
        }
        let badge = if skill.is_compiled() { "dag" } else { "skill" };
        let pinned_prefix = if ctx
            .pinned_skills
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&skill.name))
        {
            "★ "
        } else {
            ""
        };
        let base_desc = if skill.description.trim().is_empty() {
            format!("invoke skill ({})", skill.source)
        } else {
            skill.description.trim().to_string()
        };
        let desc = match skill
            .argument_hint
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
        {
            Some(hint) => format!("{pinned_prefix}{hint}  {base_desc}"),
            None => format!("{pinned_prefix}{base_desc}"),
        };
        out.push(SlashMatch {
            cmd,
            desc,
            harness: Some(badge.to_string()),
        });
    }
    for (name, desc) in harness_commands {
        let cmd = format!("/{name}");
        if is_morpheus_command(&cmd)
            || !cmd.starts_with(input)
            || out.iter().any(|existing| existing.cmd == cmd)
        {
            continue;
        }
        out.push(SlashMatch {
            cmd,
            desc: desc.clone(),
            harness: Some(harness.to_string()),
        });
    }
    // When on a wrapped external harness, surface escaped `/<harness>:<cmd>`
    // entries for shadowed commands when the input prefix matches `/<harness>`.
    if !is_builtin_harness(harness) && input.len() > 1 {
        let escaped_prefix = format!("/{harness}:");
        if escaped_prefix.starts_with(input) {
            for (name, desc) in native_harness_commands(harness) {
                if is_morpheus_command(&format!("/{name}")) {
                    let cmd = format!("/{harness}:{name}");
                    if !out.iter().any(|existing| existing.cmd == cmd) {
                        out.push(SlashMatch {
                            cmd,
                            desc: format!("{desc} (native {harness} passthrough)"),
                            harness: Some(harness.to_string()),
                        });
                    }
                }
            }
        }
    }
    out
}

pub(super) fn matching_slash_arguments(
    head: &str,
    rest_raw: &str,
    ctx: &SlashCompleteCtx<'_>,
) -> Vec<SlashMatch> {
    const BUILTIN_THEMES: &[&str] = &[
        "morpheus",
        "tokyo-night",
        "catppuccin-mocha",
        "gruvbox",
        "nord",
        "transparent",
    ];
    let rest_trimmed = rest_raw.trim_start();
    match head {
        "/onboard" | "/setup" | "/quickstart" | "/welcome" | "/tour" => {
            if rest_trimmed.contains(' ') {
                return Vec::new();
            }
            let needle = rest_trimmed.to_ascii_lowercase();
            [
                (
                    "backends",
                    "connect agent CLIs, 0600 API keys, or local Ollama",
                ),
                (
                    "trust",
                    "workspace trust, tool posture, 429 failover & live theme",
                ),
                (
                    "tour",
                    "60-second hands-on tryout of Ctrl+P, /resume, /undo & Ctrl+G",
                ),
                (
                    "shell",
                    "completions, tmux popup, Neovim plugin & portable dotfiles",
                ),
                ("reset", "reset onboarding state and start at step 1"),
            ]
            .into_iter()
            .filter(|(sub, _)| needle.is_empty() || sub.starts_with(&needle))
            .map(|(sub, desc)| SlashMatch {
                cmd: format!("{head} {sub}"),
                desc: desc.to_string(),
                harness: None,
            })
            .collect()
        }
        "/trust" => {
            if rest_trimmed.contains(' ') {
                return Vec::new();
            }
            let needle = rest_trimmed.to_ascii_lowercase();
            [
                (
                    "status",
                    "inspect gated or active repo-scoped files (read-only)",
                ),
                (
                    "enable",
                    "trust this workspace and hot-reload rules, MCP & hooks",
                ),
                (
                    "revoke",
                    "untrust this workspace and disable repo-scoped configs",
                ),
                ("list", "list all trusted workspaces on this machine"),
            ]
            .into_iter()
            .filter(|(sub, _)| needle.is_empty() || sub.starts_with(&needle))
            .map(|(sub, desc)| SlashMatch {
                cmd: format!("/trust {sub}"),
                desc: desc.to_string(),
                harness: None,
            })
            .collect()
        }
        "/skills" => {
            if let Some((sub, tail)) = rest_trimmed.split_once(' ') {
                let needle = tail.trim().to_ascii_lowercase();
                if matches!(sub, "use" | "show" | "pin" | "unpin" | "run") {
                    return ctx
                        .skills
                        .iter()
                        .filter(|s| {
                            if sub == "run" && !s.is_compiled() {
                                return false;
                            }
                            if sub == "unpin"
                                && !ctx
                                    .pinned_skills
                                    .iter()
                                    .any(|p| p.eq_ignore_ascii_case(&s.name))
                            {
                                return false;
                            }
                            needle.is_empty() || s.name.to_ascii_lowercase().contains(&needle)
                        })
                        .take(20)
                        .map(|s| SlashMatch {
                            cmd: format!("/skills {sub} {}", s.name),
                            desc: if s.description.is_empty() {
                                format!("[{}]", s.source)
                            } else {
                                s.description.clone()
                            },
                            harness: Some(if s.is_compiled() {
                                "dag".into()
                            } else {
                                "skill".into()
                            }),
                        })
                        .collect();
                }
                return Vec::new();
            }
            let needle = rest_trimmed.to_ascii_lowercase();
            [
                ("use", "queue a skill for the next prompt"),
                ("show", "inspect a skill's metadata and instructions"),
                ("pin", "pin a skill for the entire session"),
                ("unpin", "remove a pinned skill"),
                ("run", "execute a compiled DAG skill in-process"),
                ("reload", "reload discovered skills from disk"),
                ("clear", "clear queued and pinned skills"),
            ]
            .into_iter()
            .filter(|(sub, _)| needle.is_empty() || sub.starts_with(&needle))
            .map(|(sub, desc)| SlashMatch {
                cmd: format!("/skills {sub}"),
                desc: desc.to_string(),
                harness: None,
            })
            .collect()
        }
        "/model" => {
            if rest_trimmed.contains(' ') {
                return Vec::new();
            }
            let needle = rest_trimmed.to_ascii_lowercase();
            ctx.models
                .iter()
                .filter(|m| needle.is_empty() || m.to_ascii_lowercase().contains(&needle))
                .take(20)
                .map(|m| SlashMatch {
                    cmd: format!("/model {m}"),
                    desc: "switch active model".to_string(),
                    harness: None,
                })
                .collect()
        }
        "/swap" | "/harness" => {
            if rest_trimmed.contains(' ') {
                return Vec::new();
            }
            let needle = rest_trimmed.to_ascii_lowercase();
            all_harness_specs()
                .into_iter()
                .filter(|spec| {
                    spec.name != "hashmal-py"
                        && (needle.is_empty() || spec.name.starts_with(&needle))
                })
                .map(|spec| SlashMatch {
                    cmd: format!("{head} {}", spec.name),
                    desc: theme::harness_display(spec.name).to_string(),
                    harness: None,
                })
                .collect()
        }
        "/mcp" => {
            if let Some((sub, tail)) = rest_trimmed.split_once(' ') {
                let needle = tail.trim().to_ascii_lowercase();
                if matches!(
                    sub,
                    "show"
                        | "tools"
                        | "probe"
                        | "call"
                        | "remove"
                        | "import"
                        | "enable"
                        | "disable"
                ) && !tail.trim().contains(' ')
                {
                    return ctx
                        .mcp_servers
                        .iter()
                        .filter(|s| needle.is_empty() || s.to_ascii_lowercase().contains(&needle))
                        .take(20)
                        .map(|s| SlashMatch {
                            cmd: format!("/mcp {sub} {s}"),
                            desc: "MCP server".to_string(),
                            harness: None,
                        })
                        .collect();
                }
                return Vec::new();
            }
            let needle = rest_trimmed.to_ascii_lowercase();
            let mut out: Vec<SlashMatch> = [
                ("list", "list discovered MCP servers"),
                ("show", "inspect an MCP server"),
                ("tools", "probe live MCP tools"),
                ("call", "invoke an MCP tool"),
                ("add", "add a new MCP server"),
                ("import", "import a foreign MCP server"),
                ("enable", "enable an MCP server"),
                ("disable", "disable an MCP server"),
                ("remove", "remove an MCP server"),
                ("reload", "reload MCP sessions and tool cache"),
            ]
            .into_iter()
            .filter(|(sub, _)| needle.is_empty() || sub.starts_with(&needle))
            .map(|(sub, desc)| SlashMatch {
                cmd: format!("/mcp {sub}"),
                desc: desc.to_string(),
                harness: None,
            })
            .collect();
            for server in ctx.mcp_servers {
                if needle.is_empty() || server.to_ascii_lowercase().contains(&needle) {
                    out.push(SlashMatch {
                        cmd: format!("/mcp show {server}"),
                        desc: format!("inspect MCP server `{server}`"),
                        harness: Some("mcp".to_string()),
                    });
                }
            }
            out
        }
        "/goal" => {
            if rest_trimmed.contains(' ') {
                return Vec::new();
            }
            let needle = rest_trimmed.to_ascii_lowercase();
            if needle.is_empty() || "off".starts_with(&needle) {
                vec![SlashMatch {
                    cmd: "/goal off".to_string(),
                    desc: "clear active goal verification loop".to_string(),
                    harness: None,
                }]
            } else {
                Vec::new()
            }
        }
        "/theme" => {
            if rest_trimmed.contains(' ') {
                return Vec::new();
            }
            let needle = rest_trimmed.to_ascii_lowercase();
            let candidates: Vec<&str> = if ctx.themes.is_empty() {
                BUILTIN_THEMES.to_vec()
            } else {
                ctx.themes.iter().map(String::as_str).collect()
            };
            candidates
                .into_iter()
                .filter(|t| needle.is_empty() || t.to_ascii_lowercase().starts_with(&needle))
                .map(|t| SlashMatch {
                    cmd: format!("/theme {t}"),
                    desc: "switch color palette".to_string(),
                    harness: None,
                })
                .collect()
        }
        "/sim" => {
            let needle = rest_trimmed.to_ascii_lowercase();
            if needle.contains(' ') {
                return Vec::new();
            }
            [
                ("status", "summary of SIM diagnoses, attempts, and SHA-256"),
                ("list", "list or filter problem entries"),
                (
                    "show",
                    "inspect one SIM problem entry (`P1`) and all attempts",
                ),
                (
                    "record",
                    "record `<root_cause> :: <modification> [:: <rationale>]`",
                ),
                (
                    "prompt",
                    "preview Appendix D.2 optimizer SIM prompt (`full` or `problem-only`)",
                ),
                (
                    "clear",
                    "clear active SIM with lossless `sha256:` backup receipt",
                ),
            ]
            .into_iter()
            .filter(|(sub, _)| needle.is_empty() || sub.starts_with(&needle))
            .map(|(sub, desc)| SlashMatch {
                cmd: format!("/sim {sub}"),
                desc: desc.to_string(),
                harness: None,
            })
            .collect()
        }
        _ => {
            // Show argument-hint when typing `/<skill-name> ` (with no args yet).
            if rest_trimmed.is_empty() && !is_morpheus_command(head) {
                if let Some(skill_name) = head.strip_prefix('/') {
                    if let Some(skill) = ctx.skills.iter().find(|s| {
                        !s.disable_slash_command && s.name.eq_ignore_ascii_case(skill_name)
                    }) {
                        let hint = skill
                            .argument_hint
                            .as_deref()
                            .map(str::trim)
                            .filter(|h| !h.is_empty())
                            .unwrap_or_else(|| {
                                if skill.is_compiled() && skill.body.trim().is_empty() {
                                    "[KEY=VALUE ...]"
                                } else {
                                    "[args]"
                                }
                            });
                        let desc = if skill.description.trim().is_empty() {
                            hint.to_string()
                        } else {
                            format!("{hint}  {}", skill.description.trim())
                        };
                        return vec![SlashMatch {
                            cmd: format!("/{}", skill.name),
                            desc,
                            harness: Some(if skill.is_compiled() {
                                "dag".into()
                            } else {
                                "skill".into()
                            }),
                        }];
                    }
                }
            }
            Vec::new()
        }
    }
}

pub(super) fn discover_custom_commands(dir: &Path) -> Vec<morpheus_runtime::CustomCommand> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    morpheus_runtime::custom_commands::discover(
        dir,
        home.as_deref(),
        morpheus_runtime::is_workspace_trusted(dir),
    )
}

pub(super) fn discover_harness_commands(dir: &Path, harness: &str) -> Vec<(String, String)> {
    let mut cmds: Vec<(String, String)> = Vec::new();
    let mut push_unique = |name: String, desc: String| {
        let clean = name.trim().trim_start_matches('/').to_string();
        if clean.is_empty() || is_morpheus_command(&format!("/{clean}")) {
            return;
        }
        if !cmds.iter().any(|(n, _)| n == &clean) {
            cmds.push((clean, desc));
        }
    };

    match harness {
        "agy" => {
            for (name, desc) in [
                (
                    "goal",
                    "Run until the specified goal is completely finished",
                ),
                ("plan", "Step-by-step planning before execution"),
                ("grill-me", "Align on a plan through interactive Q&A"),
                ("teamwork", "Coordinate a team of autonomous agents"),
                ("learn", "Persist a lesson or behavior for future tasks"),
                ("boost", "Deep thinking and rigorous verification mode"),
                (
                    "schedule",
                    "Run an instruction on a timer or recurring schedule",
                ),
                ("browser", "Web browsing and web app interaction"),
            ] {
                push_unique(name.into(), desc.into());
            }
        }
        "claude" => {
            for (name, desc) in [
                ("mcp", "Manage Claude Code MCP servers"),
                ("agents", "Manage custom Claude Code subagents"),
                ("review", "Request a code review"),
                ("cost", "Show Claude Code token usage and cost"),
                ("doctor", "Check Claude Code installation health"),
                ("permissions", "Inspect or update tool permissions"),
                ("memory", "Edit CLAUDE.md memory files"),
                ("init", "Initialize CLAUDE.md in workspace"),
            ] {
                push_unique(name.into(), desc.into());
            }
        }
        "codex" => {
            for (name, desc) in [
                ("review", "Run Codex code review against repository"),
                ("diff", "Show git diff in Codex"),
                ("approvals", "Inspect Codex approval policy"),
                ("mcp", "Inspect Codex MCP servers"),
            ] {
                push_unique(name.into(), desc.into());
            }
        }
        "opencode" => {
            for (name, desc) in [
                ("agents", "Switch or list OpenCode agents"),
                ("mcp", "Manage OpenCode MCP servers"),
                ("connect", "Connect an OpenCode provider"),
                ("undo", "Undo last OpenCode edit"),
                ("redo", "Redo last OpenCode edit"),
                ("share", "Share current OpenCode session"),
            ] {
                push_unique(name.into(), desc.into());
            }
        }
        "pi" => {
            for (name, desc) in [
                ("mcp", "Manage Pi MCP servers"),
                ("extensions", "List Pi extensions"),
                ("share", "Share Pi session"),
            ] {
                push_unique(name.into(), desc.into());
            }
        }
        _ => {}
    }

    let home = std::env::var("HOME").ok().map(PathBuf::from);
    let mut scan_dirs: Vec<PathBuf> = Vec::new();
    match harness {
        "claude" => {
            scan_dirs.push(dir.join(".claude").join("commands"));
            if let Some(h) = &home {
                scan_dirs.push(h.join(".claude").join("commands"));
            }
        }
        "opencode" => {
            scan_dirs.push(dir.join(".opencode").join("command"));
            if let Some(h) = &home {
                scan_dirs.push(h.join(".config").join("opencode").join("command"));
            }
        }
        "pi" => {
            if let Some(h) = &home {
                scan_dirs.push(h.join(".pi").join("agent").join("prompts"));
            }
        }
        _ => {}
    }
    for sd in scan_dirs {
        let Ok(entries) = std::fs::read_dir(&sd) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                let first_line = read_file_head_utf8(&path, 4096)
                    .and_then(|s| {
                        s.lines()
                            .find(|l| !l.trim().is_empty() && !l.trim().starts_with("---"))
                            .map(|l| {
                                l.trim()
                                    .trim_start_matches('#')
                                    .trim()
                                    .chars()
                                    .take(60)
                                    .collect::<String>()
                            })
                    })
                    .unwrap_or_else(|| format!("{harness} custom command"));
                push_unique(stem.to_string(), first_line);
            }
        }
    }
    cmds
}

fn read_file_head_utf8(path: &Path, max_bytes: usize) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(max_bytes.min(4096));
    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}
