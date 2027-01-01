//! Warm ACP/Codex session handles and external harness binary preflight checks.

use morpheus_runtime::acp::AcpResume;
use morpheus_runtime::{
    is_acp_harness, AcpSession, CodexSession, HarnessSpec, PermissionPosture, RuntimeError,
    TokenTotals,
};
use std::path::Path;
use std::sync::Mutex;

use super::{acp_launch, read_harness_auth_epoch};

pub(super) struct WarmAcp {
    pub(super) harness: String,
    pub(super) model: String,
    /// A fresh fallback session still needs the same model selection as a
    /// cold first turn. A loaded conversation already has its own model.
    pub(super) needs_model: bool,
    /// Whether this warm ACP session actually holds conversation history
    /// (loaded via `session/load` or completed at least one prompt turn).
    pub(super) has_history: bool,
    pub(super) effort: Option<String>,
    pub(super) permission: PermissionPosture,
    pub(super) auth_epoch: u64,
    pub(super) session: AcpSession,
    pub(super) last_thread_total: TokenTotals,
}

impl WarmAcp {
    pub(super) fn matches_live(
        &mut self,
        harness: &str,
        model: &str,
        permission: PermissionPosture,
        auth_epoch: u64,
    ) -> bool {
        self.harness == harness
            && self.model == model
            && self.permission == permission
            && self.auth_epoch == auth_epoch
            && self.session.is_alive()
    }

    pub(super) fn resume(
        previous: Option<Self>,
        harness: String,
        model: String,
        permission: PermissionPosture,
        auth_epoch_path: Option<&Path>,
        dir: &Path,
        id: &str,
    ) -> Result<(Self, AcpResume), RuntimeError> {
        let current_epoch = read_harness_auth_epoch(auth_epoch_path, &harness);
        if let Some(mut warm) = previous {
            if warm.matches_live(&harness, &model, permission, current_epoch) {
                let outcome = warm.session.resume_or_new(id, dir)?;
                warm.needs_model = outcome != AcpResume::Loaded;
                warm.has_history = outcome == AcpResume::Loaded;
                warm.effort = None;
                warm.last_thread_total = TokenTotals::default();
                return Ok((warm, outcome));
            }
        }
        let spawn_epoch = read_harness_auth_epoch(auth_epoch_path, &harness);
        let (program, args) = acp_launch(&harness, permission, &model);
        let (session, outcome) = AcpSession::spawn_resuming(program, &args, dir, id)?;
        Ok((
            Self {
                harness,
                model,
                needs_model: outcome != AcpResume::Loaded,
                has_history: outcome == AcpResume::Loaded,
                effort: None,
                permission,
                auth_epoch: spawn_epoch,
                session,
                last_thread_total: TokenTotals::default(),
            },
            outcome,
        ))
    }
}

pub(super) struct WarmCodex {
    pub(super) harness: String,
    pub(super) model: String,
    pub(super) effort: Option<String>,
    pub(super) permission: PermissionPosture,
    pub(super) auth_epoch: u64,
    pub(super) session: CodexSession,
    pub(super) last_thread_total: TokenTotals,
}

impl WarmCodex {
    pub(super) fn matches_live(
        &mut self,
        harness: &str,
        model: &str,
        effort: Option<&str>,
        permission: PermissionPosture,
        auth_epoch: u64,
    ) -> bool {
        self.harness == harness
            && self.model == model
            && self.effort.as_deref() == effort
            && self.permission == permission
            && self.auth_epoch == auth_epoch
            && self.session.is_alive()
    }
}

/// Preflight external CLI binary availability before gating/recording on the
/// ledger so a missing binary never spams ledger errors. Skips the check when
/// a live, matching warm session is already running and will be reused without
/// spawning the CLI binary.
#[allow(clippy::too_many_arguments)]
pub(super) fn preflight_harness_binary(
    spec: &HarnessSpec,
    model: &str,
    effort: Option<&str>,
    permission: PermissionPosture,
    review_read_only: bool,
    warm_codex: &Mutex<Option<WarmCodex>>,
    warm_acp: &Mutex<Option<WarmAcp>>,
    auth_epoch_path: Option<&Path>,
) -> Result<(), String> {
    let has_live_warm_session = if review_read_only {
        false
    } else if spec.name == "codex" {
        warm_codex.try_lock().ok().is_some_and(|mut guard| {
            guard.as_mut().is_some_and(|warm| {
                let current_auth_epoch = read_harness_auth_epoch(auth_epoch_path, spec.name);
                warm.matches_live(spec.name, model, effort, permission, current_auth_epoch)
            })
        })
    } else if is_acp_harness(spec.name) {
        warm_acp.try_lock().ok().is_some_and(|mut guard| {
            guard.as_mut().is_some_and(|warm| {
                let current_auth_epoch = read_harness_auth_epoch(auth_epoch_path, spec.name);
                warm.matches_live(spec.name, model, permission, current_auth_epoch)
            })
        })
    } else {
        false
    };
    let required_program = if review_read_only {
        spec.cli.map(|cli| cli.program)
    } else if spec.name == "codex" {
        Some(spec.cli.map(|cli| cli.program).unwrap_or("codex"))
    } else if is_acp_harness(spec.name) {
        Some(acp_launch(spec.name, permission, model).0)
    } else {
        spec.cli.map(|cli| cli.program)
    };
    if let Some(program) = required_program {
        if !has_live_warm_session && !program_on_path(program) {
            return Err(missing_harness_binary_message(spec.name, program));
        }
    }
    Ok(())
}

pub(super) fn program_on_path(program: &str) -> bool {
    let path = Path::new(program);
    if path.is_absolute() || program.contains(std::path::MAIN_SEPARATOR) {
        return path.is_file();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(program).is_file())
}

pub(super) fn missing_harness_binary_message(harness: &str, program: &str) -> String {
    format!(
        "{harness} CLI (`{program}`) is not installed on PATH. Press Ctrl+P to switch to an available harness or built-in Morpheus, run /auth to configure a provider key, or install `{program}` and run `morpheus doctor`."
    )
}
