//! Pure, zero-I/O state machine for TUI turn lifecycle, sub-agent monitor
//! accounting, mid-turn steering, cancellation, and delayed force-termination.
//!
//! All branching for turn arbitration lives here as `step(&mut self, TurnEvent)
//! -> Vec<TurnEffect>`, keeping the TUI shell as thin plumbing over OS threads,
//! channels, and child signals.

use std::collections::{BTreeMap, VecDeque};

/// Execution backend kind for an active turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnKind {
    Builtin,
    ExternalCli,
    Acp,
    Codex,
    Plan,
}

impl TurnKind {
    /// True when cancellation must wait for the background thread to finish
    /// reaping child processes before another turn may start.
    pub fn must_reap_before_next_turn(self) -> bool {
        matches!(self, Self::Plan)
    }

    /// True when cancellation escalates to a delayed force-terminate if the
    /// protocol interrupt does not end the turn in time.
    pub fn uses_force_terminate_timer(self) -> bool {
        matches!(self, Self::Acp | Self::Codex)
    }
}

/// Pure decision for how `/steer` behaves when a turn is already active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusySteerAction {
    /// Push into the built-in loop's step-boundary steer mailbox.
    MailboxSteer,
    /// Cancel the active turn, then either dispatch immediately or queue if
    /// the cancelled turn is still reaping (e.g., an active plan thread).
    InterruptAndContinue,
}

/// Pure classifier used by both [`TurnMachine`] and the TUI `/steer` handler.
pub fn classify_busy_steer(harness_supports_freehand: bool, has_images: bool) -> BusySteerAction {
    if harness_supports_freehand && !has_images {
        BusySteerAction::MailboxSteer
    } else {
        BusySteerAction::InterruptAndContinue
    }
}

/// Pure guard: after cancelling an active turn, may the caller immediately
/// dispatch a replacement turn, or must it queue the prompt because a plan is
/// still reaping?
pub fn can_dispatch_immediately_after_cancel(still_busy: bool) -> bool {
    !still_busy
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTurn {
    pub id: u64,
    pub kind: TurnKind,
    pub cancelling: bool,
    pub has_partial_output: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerMonitorState {
    Running { turn_id: u64 },
    Finished,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedMessage {
    pub text: String,
    pub kind: TurnKind,
}

/// All external inputs that drive turn, monitor, steer, and cancel transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEvent {
    SubmitPrompt {
        text: String,
        kind: TurnKind,
    },
    SteerPrompt {
        text: String,
        kind: TurnKind,
        has_images: bool,
        harness_supports_freehand: bool,
    },
    ForceSend {
        text: String,
        kind: TurnKind,
    },
    CancelRequested {
        preserve_partial: bool,
        reason: String,
    },
    /// `/new` or `/fork`: cancels any active turn and clears queued prompts and
    /// undelivered steers so nothing from the old session leaks into the new tab.
    SessionReset {
        reason: String,
    },
    TurnStreamed {
        turn_id: u64,
    },
    TurnFinished {
        turn_id: u64,
    },
    SubAgentStarted {
        turn_id: u64,
        worker_id: String,
    },
    SubAgentFinished {
        turn_id: u64,
        worker_id: String,
    },
    SteerConsumed {
        turn_id: u64,
        count: usize,
    },
    /// Fires 450ms after cancelling an ACP/Codex turn.
    ForceTerminateTimerFired {
        turn_id: u64,
    },
}

/// Pure side-effect descriptions executed by the imperative shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEffect {
    DispatchTurn {
        turn_id: u64,
        kind: TurnKind,
        prompt: String,
    },
    SendCancelSignal {
        turn_id: u64,
        kind: TurnKind,
    },
    ScheduleForceTerminate {
        turn_id: u64,
    },
    ForceTerminateChild {
        turn_id: u64,
    },
    PreservePartialOutput {
        turn_id: u64,
        reason: String,
    },
    MarkAllRunningWorkersCancelled {
        reason: String,
    },
    DeliverSteerToMailbox {
        text: String,
    },
    Toast(&'static str),
}

#[derive(Debug, Default, Clone)]
pub struct TurnMachine {
    pub next_turn_id: u64,
    pub active_turn: Option<ActiveTurn>,
    /// Tracks turn ids that have been cancelled and are still awaiting their
    /// async exit (for ACP/Codex 450ms timer safety).
    pub cancelled_inflight: BTreeMap<u64, TurnKind>,
    pub queued_prompts: VecDeque<QueuedMessage>,
    pub steer_mailbox: Vec<String>,
    pub monitor_workers: BTreeMap<String, WorkerMonitorState>,
}

impl TurnMachine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_busy(&self) -> bool {
        self.active_turn.is_some()
    }

    pub fn running_worker_count(&self) -> usize {
        self.monitor_workers
            .values()
            .filter(|state| matches!(state, WorkerMonitorState::Running { .. }))
            .count()
    }

    pub fn step(&mut self, event: TurnEvent) -> Vec<TurnEffect> {
        let mut effects = Vec::new();
        match event {
            TurnEvent::SubmitPrompt { text, kind } => {
                if self.is_busy() {
                    self.queued_prompts.push_back(QueuedMessage { text, kind });
                } else {
                    self.start_turn(text, kind, &mut effects);
                }
            }

            TurnEvent::SteerPrompt {
                text,
                kind,
                has_images,
                harness_supports_freehand,
            } => {
                if !self.is_busy() {
                    self.start_turn(text, kind, &mut effects);
                    return effects;
                }
                match classify_busy_steer(harness_supports_freehand, has_images) {
                    BusySteerAction::MailboxSteer => {
                        self.steer_mailbox.push(text.clone());
                        effects.push(TurnEffect::DeliverSteerToMailbox { text });
                        effects.push(TurnEffect::Toast(
                            "steered · the agent sees it before its next step",
                        ));
                    }
                    BusySteerAction::InterruptAndContinue => {
                        self.cancel_active(true, "steered", &mut effects);
                        if can_dispatch_immediately_after_cancel(self.is_busy()) {
                            effects
                                .push(TurnEffect::Toast("steered · interrupted the current step"));
                            self.start_turn(text, kind, &mut effects);
                        } else {
                            self.queued_prompts.push_back(QueuedMessage { text, kind });
                            effects.push(TurnEffect::Toast("plan still stopping · steer queued"));
                        }
                    }
                }
            }

            TurnEvent::ForceSend { text, kind } => {
                if self.is_busy() {
                    self.cancel_active(true, "steered", &mut effects);
                    if !can_dispatch_immediately_after_cancel(self.is_busy()) {
                        self.queued_prompts.push_back(QueuedMessage { text, kind });
                        effects.push(TurnEffect::Toast("plan still stopping · message queued"));
                        return effects;
                    }
                    effects.push(TurnEffect::Toast(
                        "interrupted active turn · force-sent message",
                    ));
                }
                self.start_turn(text, kind, &mut effects);
            }

            TurnEvent::CancelRequested {
                preserve_partial,
                reason,
            } => {
                if self.is_busy() {
                    self.cancel_active(preserve_partial, &reason, &mut effects);
                }
            }

            TurnEvent::SessionReset { reason } => {
                if self.is_busy() {
                    self.cancel_active(false, &reason, &mut effects);
                }
                // Nothing from the old session may leak into the fresh tab.
                self.queued_prompts.clear();
                self.steer_mailbox.clear();
            }

            TurnEvent::TurnStreamed { turn_id } => {
                if let Some(active) = self.active_turn.as_mut() {
                    if active.id == turn_id {
                        active.has_partial_output = true;
                    }
                }
            }

            TurnEvent::SubAgentStarted { turn_id, worker_id } => {
                let owns_active = self
                    .active_turn
                    .as_ref()
                    .is_some_and(|t| t.id == turn_id && !t.cancelling);
                if owns_active {
                    self.monitor_workers
                        .insert(worker_id, WorkerMonitorState::Running { turn_id });
                }
            }

            TurnEvent::SubAgentFinished { turn_id, worker_id } => {
                if let Some(state) = self.monitor_workers.get_mut(&worker_id) {
                    if matches!(*state, WorkerMonitorState::Running { turn_id: id } if id == turn_id)
                    {
                        *state = WorkerMonitorState::Finished;
                    }
                }
            }

            TurnEvent::SteerConsumed { turn_id, count } => {
                if self.active_turn.as_ref().is_some_and(|t| t.id == turn_id) {
                    let drain_n = count.min(self.steer_mailbox.len());
                    self.steer_mailbox.drain(..drain_n);
                }
            }

            TurnEvent::TurnFinished { turn_id } => {
                self.cancelled_inflight.remove(&turn_id);
                let is_active = self.active_turn.as_ref().is_some_and(|t| t.id == turn_id);
                if !is_active {
                    return effects;
                }
                let finished = self.active_turn.take().unwrap();
                if finished.cancelling {
                    self.mark_running_workers_cancelled("cancelled", &mut effects);
                } else {
                    for state in self.monitor_workers.values_mut() {
                        if matches!(*state, WorkerMonitorState::Running { turn_id: id } if id == turn_id)
                        {
                            *state = WorkerMonitorState::Finished;
                        }
                    }
                }
                self.requeue_steers(finished.kind);
                if let Some(next) = self.queued_prompts.pop_front() {
                    self.start_turn(next.text, next.kind, &mut effects);
                }
            }

            TurnEvent::ForceTerminateTimerFired { turn_id } => {
                if self.cancelled_inflight.remove(&turn_id).is_some() {
                    effects.push(TurnEffect::ForceTerminateChild { turn_id });
                }
            }
        }
        effects
    }

    fn start_turn(&mut self, prompt: String, kind: TurnKind, effects: &mut Vec<TurnEffect>) {
        self.next_turn_id += 1;
        let turn_id = self.next_turn_id;
        self.active_turn = Some(ActiveTurn {
            id: turn_id,
            kind,
            cancelling: false,
            has_partial_output: false,
        });
        effects.push(TurnEffect::DispatchTurn {
            turn_id,
            kind,
            prompt,
        });
    }

    fn cancel_active(
        &mut self,
        preserve_partial: bool,
        reason: &str,
        effects: &mut Vec<TurnEffect>,
    ) {
        let Some(active) = self.active_turn.as_mut() else {
            return;
        };
        let turn_id = active.id;
        let kind = active.kind;
        let had_partial = active.has_partial_output;
        let already_cancelling = active.cancelling;

        if preserve_partial && had_partial {
            active.has_partial_output = false;
            effects.push(TurnEffect::PreservePartialOutput {
                turn_id,
                reason: reason.to_string(),
            });
        }

        if !already_cancelling {
            active.cancelling = true;
            effects.push(TurnEffect::SendCancelSignal { turn_id, kind });
            if kind.uses_force_terminate_timer() {
                self.cancelled_inflight.insert(turn_id, kind);
                effects.push(TurnEffect::ScheduleForceTerminate { turn_id });
            }
        }

        if kind.must_reap_before_next_turn() {
            return;
        }

        self.active_turn = None;
        self.mark_running_workers_cancelled(reason, effects);
        self.requeue_steers(kind);
    }

    fn mark_running_workers_cancelled(&mut self, reason: &str, effects: &mut Vec<TurnEffect>) {
        let mut any = false;
        for state in self.monitor_workers.values_mut() {
            if matches!(*state, WorkerMonitorState::Running { .. }) {
                *state = WorkerMonitorState::Cancelled;
                any = true;
            }
        }
        if any {
            effects.push(TurnEffect::MarkAllRunningWorkersCancelled {
                reason: reason.to_string(),
            });
        }
    }

    fn requeue_steers(&mut self, fallback_kind: TurnKind) {
        let undelivered: Vec<String> = std::mem::take(&mut self.steer_mailbox);
        for text in undelivered.into_iter().rev() {
            self.queued_prompts.push_front(QueuedMessage {
                text,
                kind: fallback_kind,
            });
        }
    }
}
