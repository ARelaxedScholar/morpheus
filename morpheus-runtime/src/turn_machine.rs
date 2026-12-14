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
    /// `/new` or `/fork`: cancels any active turn and clears queued prompts,
    /// undelivered steers, and armed/pending handoffs so nothing from the old
    /// session leaks into the new tab.
    SessionReset {
        reason: String,
    },
    /// Arm a sealed handoff block for the next dispatched turn (e.g. after
    /// `/resume` or a warm substrate respawn).
    ArmHandoff {
        payload: String,
    },
    TurnStreamed {
        turn_id: u64,
    },
    TurnFinished {
        turn_id: u64,
    },
    /// Active turn ended with an error, refusal, or disconnect before a
    /// completed reply was observed; restores any pending handoff.
    TurnFailed {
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
    /// Sealed handoff armed for the next dispatched turn.
    pub armed_handoff: Option<String>,
    /// Handoff consumed by the currently active turn, held until completion so
    /// cancellation or failure restores it back into `armed_handoff`.
    pub pending_handoff: Option<String>,
}

impl TurnMachine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn arm_handoff(&mut self, payload: impl Into<String>) {
        self.armed_handoff = Some(payload.into());
    }

    pub fn armed_handoff(&self) -> Option<&str> {
        self.armed_handoff.as_deref()
    }

    pub fn pending_handoff(&self) -> Option<&str> {
        self.pending_handoff.as_deref()
    }

    pub fn restore_pending_handoff(&mut self) {
        if let Some(payload) = self.pending_handoff.take() {
            if self.armed_handoff.is_none() {
                self.armed_handoff = Some(payload);
            }
        }
    }

    pub fn clear_handoff(&mut self) {
        self.armed_handoff = None;
        self.pending_handoff = None;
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
                self.clear_handoff();
            }

            TurnEvent::ArmHandoff { payload } => {
                self.arm_handoff(payload);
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
                let Some(finished) = self.active_turn.take() else {
                    return effects;
                };
                if finished.cancelling {
                    self.restore_pending_handoff();
                    self.mark_running_workers_cancelled("cancelled", &mut effects);
                } else {
                    // Turn completed cleanly: commit the one-shot handoff.
                    self.pending_handoff = None;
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

            TurnEvent::TurnFailed { turn_id } => {
                self.cancelled_inflight.remove(&turn_id);
                let is_active = self.active_turn.as_ref().is_some_and(|t| t.id == turn_id);
                if !is_active {
                    return effects;
                }
                let Some(failed) = self.active_turn.take() else {
                    return effects;
                };
                self.restore_pending_handoff();
                self.mark_running_workers_cancelled("failed", &mut effects);
                self.requeue_steers(failed.kind);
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
        let handoff = self.armed_handoff.take();
        if let Some(ctx) = handoff.as_ref() {
            self.pending_handoff = Some(ctx.clone());
        }
        let wire_prompt = match handoff {
            Some(ctx) => format!("{ctx}{prompt}"),
            None => prompt,
        };
        self.active_turn = Some(ActiveTurn {
            id: turn_id,
            kind,
            cancelling: false,
            has_partial_output: false,
        });
        effects.push(TurnEffect::DispatchTurn {
            turn_id,
            kind,
            prompt: wire_prompt,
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
        self.restore_pending_handoff();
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

#[cfg(test)]
mod tests {
    use super::*;

    const HANDOFF: &str = "[MORPHEUS HANDOFF · sha256:test]\nPRIOR CONTEXT\n---\n";

    fn dispatched_prompts(effects: &[TurnEffect]) -> Vec<(u64, String)> {
        effects
            .iter()
            .filter_map(|e| match e {
                TurnEffect::DispatchTurn {
                    turn_id, prompt, ..
                } => Some((*turn_id, prompt.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn handoff_commits_on_completion_and_is_not_replayed_on_second_turn() {
        let mut tm = TurnMachine::new();
        tm.step(TurnEvent::ArmHandoff {
            payload: HANDOFF.into(),
        });
        assert_eq!(tm.armed_handoff(), Some(HANDOFF));
        assert_eq!(tm.pending_handoff(), None);

        let e1 = tm.step(TurnEvent::SubmitPrompt {
            text: "first".into(),
            kind: TurnKind::Acp,
        });
        let dispatches = dispatched_prompts(&e1);
        assert_eq!(dispatches.len(), 1);
        assert!(dispatches[0].1.starts_with(HANDOFF));
        assert!(dispatches[0].1.ends_with("first"));
        assert_eq!(tm.armed_handoff(), None);
        assert_eq!(tm.pending_handoff(), Some(HANDOFF));

        tm.step(TurnEvent::TurnFinished {
            turn_id: dispatches[0].0,
        });
        assert_eq!(tm.armed_handoff(), None);
        assert_eq!(tm.pending_handoff(), None);

        let e2 = tm.step(TurnEvent::SubmitPrompt {
            text: "second".into(),
            kind: TurnKind::Acp,
        });
        let dispatches2 = dispatched_prompts(&e2);
        assert_eq!(dispatches2.len(), 1);
        assert_eq!(dispatches2[0].1, "second");
    }

    #[test]
    fn handoff_restores_on_cancel_steer_force_send_and_failure() {
        // 1. Esc cancel restores handoff for the next turn.
        let mut tm = TurnMachine::new();
        tm.arm_handoff(HANDOFF);
        let e1 = tm.step(TurnEvent::SubmitPrompt {
            text: "first".into(),
            kind: TurnKind::Acp,
        });
        assert!(dispatched_prompts(&e1)[0].1.starts_with(HANDOFF));
        tm.step(TurnEvent::CancelRequested {
            preserve_partial: true,
            reason: "cancelled".into(),
        });
        assert_eq!(tm.armed_handoff(), Some(HANDOFF));
        assert_eq!(tm.pending_handoff(), None);
        let e2 = tm.step(TurnEvent::SubmitPrompt {
            text: "retry".into(),
            kind: TurnKind::Acp,
        });
        let d2 = dispatched_prompts(&e2);
        assert!(d2[0].1.starts_with(HANDOFF));
        assert!(d2[0].1.ends_with("retry"));

        // 2. Steer (InterruptAndContinue) restores handoff into replacement turn.
        let e3 = tm.step(TurnEvent::SteerPrompt {
            text: "steered".into(),
            kind: TurnKind::Acp,
            has_images: false,
            harness_supports_freehand: false,
        });
        let d3 = dispatched_prompts(&e3);
        assert_eq!(d3.len(), 1);
        assert!(d3[0].1.starts_with(HANDOFF));
        assert!(d3[0].1.ends_with("steered"));

        // 3. ForceSend restores handoff into replacement turn.
        let e4 = tm.step(TurnEvent::ForceSend {
            text: "forced".into(),
            kind: TurnKind::Acp,
        });
        let d4 = dispatched_prompts(&e4);
        assert_eq!(d4.len(), 1);
        assert!(d4[0].1.starts_with(HANDOFF));
        assert!(d4[0].1.ends_with("forced"));

        // 4. TurnFailed restores handoff for the next turn.
        tm.step(TurnEvent::TurnFailed { turn_id: d4[0].0 });
        assert_eq!(tm.armed_handoff(), Some(HANDOFF));
        assert_eq!(tm.pending_handoff(), None);
    }

    #[test]
    fn cancelled_plan_restores_handoff_for_queued_replacement_turn() {
        let mut tm = TurnMachine::new();
        tm.arm_handoff(HANDOFF);
        let e1 = tm.step(TurnEvent::SubmitPrompt {
            text: "plan turn".into(),
            kind: TurnKind::Plan,
        });
        let plan_id = dispatched_prompts(&e1)[0].0;

        // Force-send while plan is running cancels it and queues the message.
        let e2 = tm.step(TurnEvent::ForceSend {
            text: "after plan".into(),
            kind: TurnKind::Acp,
        });
        assert!(dispatched_prompts(&e2).is_empty());
        assert_eq!(tm.pending_handoff(), Some(HANDOFF));

        // When the cancelled plan finishes reaping, handoff is restored and
        // immediately attached to the queued replacement turn.
        let e3 = tm.step(TurnEvent::TurnFinished { turn_id: plan_id });
        let d3 = dispatched_prompts(&e3);
        assert_eq!(d3.len(), 1);
        assert!(d3[0].1.starts_with(HANDOFF));
        assert!(d3[0].1.ends_with("after plan"));
    }

    #[test]
    fn session_reset_clears_armed_and_pending_handoffs() {
        let mut tm = TurnMachine::new();
        tm.arm_handoff(HANDOFF);
        tm.step(TurnEvent::SubmitPrompt {
            text: "old".into(),
            kind: TurnKind::Acp,
        });
        assert_eq!(tm.pending_handoff(), Some(HANDOFF));

        tm.step(TurnEvent::SessionReset {
            reason: "new session".into(),
        });
        assert_eq!(tm.armed_handoff(), None);
        assert_eq!(tm.pending_handoff(), None);

        let e = tm.step(TurnEvent::SubmitPrompt {
            text: "fresh".into(),
            kind: TurnKind::Acp,
        });
        assert_eq!(dispatched_prompts(&e)[0].1, "fresh");
    }

    #[test]
    fn mismatched_turn_finish_and_fail_are_ignored_without_panicking() {
        let mut tm = TurnMachine::new();
        // Idle: mismatched turn events produce no effects and do not panic.
        assert!(tm.step(TurnEvent::TurnFinished { turn_id: 99 }).is_empty());
        assert!(tm.step(TurnEvent::TurnFailed { turn_id: 99 }).is_empty());

        // Active turn 1: events for turn 99 leave active turn intact.
        let e = tm.step(TurnEvent::SubmitPrompt {
            text: "hello".into(),
            kind: TurnKind::Acp,
        });
        assert_eq!(dispatched_prompts(&e)[0].0, 1);
        assert!(tm.step(TurnEvent::TurnFinished { turn_id: 99 }).is_empty());
        assert!(tm.step(TurnEvent::TurnFailed { turn_id: 99 }).is_empty());
        assert_eq!(tm.active_turn.as_ref().map(|t| t.id), Some(1));

        // Matching turn_id finishes cleanly.
        assert!(tm.step(TurnEvent::TurnFinished { turn_id: 1 }).is_empty());
        assert!(tm.active_turn.is_none());
    }

    #[test]
    fn property_handoff_never_lost_across_cancellations_steers_and_failures() {
        // Deterministic LCG property test over 100 seeds x 40 events.
        for seed in 1u64..=100 {
            let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let mut next_rand = || -> u64 {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                state >> 32
            };

            let mut tm = TurnMachine::new();
            tm.arm_handoff(HANDOFF);
            let mut committed = false;
            let mut ever_delivered_on_wire = false;

            for step_idx in 0..40 {
                let active_id = tm.active_turn.as_ref().map(|t| t.id);
                let active_cancelling = tm.active_turn.as_ref().is_some_and(|t| t.cancelling);
                let kind = match next_rand() % 4 {
                    0 => TurnKind::Acp,
                    1 => TurnKind::Codex,
                    2 => TurnKind::ExternalCli,
                    _ => TurnKind::Plan,
                };
                let choice = next_rand() % 6;
                let effects = match choice {
                    0 => tm.step(TurnEvent::SubmitPrompt {
                        text: format!("p{step_idx}"),
                        kind,
                    }),
                    1 => tm.step(TurnEvent::SteerPrompt {
                        text: format!("s{step_idx}"),
                        kind,
                        has_images: false,
                        harness_supports_freehand: false,
                    }),
                    2 => tm.step(TurnEvent::ForceSend {
                        text: format!("f{step_idx}"),
                        kind,
                    }),
                    3 => tm.step(TurnEvent::CancelRequested {
                        preserve_partial: true,
                        reason: "cancelled".into(),
                    }),
                    4 => {
                        if let Some(id) = active_id {
                            if !active_cancelling {
                                committed = true;
                            }
                            tm.step(TurnEvent::TurnFinished { turn_id: id })
                        } else {
                            Vec::new()
                        }
                    }
                    _ => {
                        if let Some(id) = active_id {
                            tm.step(TurnEvent::TurnFailed { turn_id: id })
                        } else {
                            Vec::new()
                        }
                    }
                };

                for (_, prompt) in dispatched_prompts(&effects) {
                    if prompt.starts_with(HANDOFF) {
                        ever_delivered_on_wire = true;
                    }
                }

                // Core conservation invariant: until a non-cancelling turn
                // completes cleanly, the handoff must never be lost!
                if !committed {
                    assert!(
                        tm.armed_handoff().is_some() || tm.pending_handoff().is_some(),
                        "seed={seed} step={step_idx}: handoff lost before any turn completed"
                    );
                } else {
                    assert!(
                        ever_delivered_on_wire,
                        "seed={seed} step={step_idx}: turn completed without ever delivering handoff on wire"
                    );
                }
            }
        }
    }
}
