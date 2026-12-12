//! 3-Mode Studio Crew Router (`FastPath`, `ParallelCrew`, `DirectBypass`) driving
//! `<20ms` `MusicalContextSieve` injection, concurrent specialist waves, and bounded handoff hops.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use isor_protocol::{
    CrewChatRequest, CrewRole, CrewRoutingMode, CrewTurnEvent, MusicalSieveQuery,
    SIEVE_MAX_TOKENS_CAP, TurnId,
};
use isor_session::SessionBackend;
use tokio::sync::Notify;
use tokio::task::JoinSet;

use crate::error::HarnessError;
use crate::handoff::{
    HandoffDirective, parse_column1_handoffs, parse_user_direct_target, summarize_role_response,
};
use crate::pool::AcpSessionPool;
use crate::provider::{RolePromptOutcome, RoleSessionUpdate, RoleStopReason};
use crate::sieve::build_musical_context_sieve_from_backend;

/// Cooperative + subprocess cancellation token for an in-flight Studio Crew turn.
#[derive(Debug, Default)]
pub struct TurnCancellationToken {
    cancelled: AtomicBool,
    notify: Notify,
}

impl TurnCancellationToken {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

/// Result summary of a completed [`CrewRouter`] turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrewTurnOutcome {
    pub turn_id: TurnId,
    pub mode: CrewRoutingMode,
    pub completed_roles: Vec<CrewRole>,
    pub hops_executed: u8,
    pub hop_cap_reached: bool,
    pub has_pending_preview: bool,
}

struct SingleRoleRun {
    role: CrewRole,
    handoffs: Vec<HandoffDirective>,
}

/// 3-Mode Studio Crew Router (`FastPath`, `ParallelCrew`, `DirectBypass`).
#[derive(Clone)]
pub struct CrewRouter {
    backend: Arc<SessionBackend>,
    pool: Arc<AcpSessionPool>,
    sieve_max_tokens: u32,
}

impl CrewRouter {
    #[must_use]
    pub fn new(backend: Arc<SessionBackend>, pool: Arc<AcpSessionPool>) -> Self {
        Self {
            backend,
            pool,
            sieve_max_tokens: SIEVE_MAX_TOKENS_CAP,
        }
    }

    #[must_use]
    pub const fn backend(&self) -> &Arc<SessionBackend> {
        &self.backend
    }

    #[must_use]
    pub const fn pool(&self) -> &Arc<AcpSessionPool> {
        &self.pool
    }

    /// Classifies an incoming [`CrewChatRequest`] into its initial `(CrewRoutingMode, CrewRole, instruction)`.
    #[must_use]
    pub fn classify_request(req: &CrewChatRequest) -> (CrewRoutingMode, CrewRole, String) {
        if let Some(target) = req.explicit_target
            && target != CrewRole::Producer
        {
            return (
                CrewRoutingMode::DirectBypass,
                target,
                req.prompt.trim().to_owned(),
            );
        }

        if req.explicit_target.is_none()
            && let Some((target, rest)) = parse_user_direct_target(&req.prompt)
        {
            let instruction = if rest.is_empty() {
                req.prompt.trim().to_owned()
            } else {
                rest
            };
            return (CrewRoutingMode::DirectBypass, target, instruction);
        }

        (
            CrewRoutingMode::FastPath,
            CrewRole::Producer,
            req.prompt.trim().to_owned(),
        )
    }

    /// Executes a complete Studio Crew turn (`TurnRouted` -> role waves -> `TurnFinished` / `TurnFailed`).
    pub async fn execute_turn(
        &self,
        turn_id: TurnId,
        req: CrewChatRequest,
    ) -> Result<CrewTurnOutcome, HarnessError> {
        let cancel_token = Arc::new(TurnCancellationToken::new());
        self.execute_turn_internal(turn_id, req, true, cancel_token)
            .await
    }

    /// Executes a Studio Crew turn using an external [`TurnCancellationToken`] and optional pre-emitted `TurnRouted`.
    pub async fn execute_turn_with_cancel(
        &self,
        turn_id: TurnId,
        req: CrewChatRequest,
        emit_turn_routed: bool,
        cancel_token: Arc<TurnCancellationToken>,
    ) -> Result<CrewTurnOutcome, HarnessError> {
        self.execute_turn_internal(turn_id, req, emit_turn_routed, cancel_token)
            .await
    }

    async fn execute_turn_internal(
        &self,
        turn_id: TurnId,
        req: CrewChatRequest,
        emit_turn_routed: bool,
        cancel_token: Arc<TurnCancellationToken>,
    ) -> Result<CrewTurnOutcome, HarnessError> {
        req.validate()?;
        let (initial_mode, initial_role, initial_instruction) = Self::classify_request(&req);
        let harness_cfg = self.pool.harness_config();
        let max_hops = harness_cfg.max_handoff_hops;

        if emit_turn_routed {
            self.backend
                .emit_crew_turn_event(CrewTurnEvent::TurnRouted {
                    turn_id,
                    mode: initial_mode,
                    initial_role,
                    harness: harness_cfg.kind,
                });
        }

        if cancel_token.is_cancelled() {
            return Err(HarnessError::TurnCancelled { turn_id });
        }

        let mut completed_roles: Vec<CrewRole> = Vec::with_capacity(4);
        let mut effective_mode = initial_mode;
        let mut hops_executed: u8 = 0;
        let mut hop_cap_reached = false;

        let first_run = self
            .run_single_role(
                turn_id,
                initial_role,
                initial_instruction,
                None,
                Arc::clone(&cancel_token),
            )
            .await?;
        completed_roles.push(first_run.role);

        let mut wave_from = first_run.role;
        let mut pending_directives = first_run.handoffs;

        if initial_mode == CrewRoutingMode::FastPath && !pending_directives.is_empty() {
            effective_mode = CrewRoutingMode::ParallelCrew;
        }

        while !pending_directives.is_empty() {
            if cancel_token.is_cancelled() {
                return Err(HarnessError::TurnCancelled { turn_id });
            }
            if hops_executed >= max_hops {
                hop_cap_reached = true;
                break;
            }

            hops_executed = hops_executed.saturating_add(1);
            let current_hop = hops_executed;
            let wave_targets: Vec<CrewRole> = pending_directives.iter().map(|d| d.target).collect();
            let is_parallel = pending_directives.len() > 1;

            self.backend
                .emit_crew_turn_event(CrewTurnEvent::HandoffTriggered {
                    turn_id,
                    from: wave_from,
                    targets: Arc::from(wave_targets.as_slice()),
                    parallel: is_parallel,
                    hop: current_hop,
                });

            let wave_results = self
                .run_wave(
                    turn_id,
                    wave_from,
                    current_hop,
                    pending_directives,
                    Arc::clone(&cancel_token),
                )
                .await?;

            let mut next_directives: Vec<HandoffDirective> = Vec::new();
            let mut next_from = wave_from;
            let mut wave_roles: Vec<CrewRole> = Vec::with_capacity(wave_results.len());

            for res in wave_results {
                completed_roles.push(res.role);
                wave_roles.push(res.role);
                if !res.handoffs.is_empty() && next_directives.is_empty() {
                    next_from = res.role;
                }
                for dir in res.handoffs {
                    if !next_directives
                        .iter()
                        .any(|existing| existing.target == dir.target)
                    {
                        next_directives.push(dir);
                    }
                }
            }

            // In Mode 2 (`ParallelCrew`), once the `@composer` / `@sound` wave finishes with preview
            // mutations, ensure `@mixer` runs once to execute `analysis.bounce_metrics` + strip balance
            // if `@mixer` has not yet run and was not already explicitly queued.
            let mixer_already_ran = completed_roles.contains(&CrewRole::Mixer);
            if next_directives.is_empty()
                && effective_mode == CrewRoutingMode::ParallelCrew
                && !mixer_already_ran
                && hops_executed < max_hops
                && self.backend.snapshot().has_pending_preview
                && wave_roles
                    .iter()
                    .any(|r| matches!(r, CrewRole::Composer | CrewRole::Sound))
            {
                next_from = wave_roles[0];
                next_directives.push(HandoffDirective::new(
                    CrewRole::Mixer,
                    "Run analysis.bounce_metrics on the modified preview bars and balance mixer strips, headroom, and low-end masking.",
                ));
            }

            wave_from = next_from;
            pending_directives = next_directives;
        }

        let has_pending_preview = self.backend.snapshot().has_pending_preview;
        self.backend
            .emit_crew_turn_event(CrewTurnEvent::TurnFinished {
                turn_id,
                mode: effective_mode,
                completed_roles: Arc::from(completed_roles.as_slice()),
                has_pending_preview,
            });

        Ok(CrewTurnOutcome {
            turn_id,
            mode: effective_mode,
            completed_roles,
            hops_executed,
            hop_cap_reached,
            has_pending_preview,
        })
    }

    async fn run_wave(
        &self,
        turn_id: TurnId,
        from_role: CrewRole,
        hop: u8,
        directives: Vec<HandoffDirective>,
        cancel_token: Arc<TurnCancellationToken>,
    ) -> Result<Vec<SingleRoleRun>, HarnessError> {
        if directives.len() == 1 {
            let mut iter = directives.into_iter();
            if let Some(dir) = iter.next() {
                let single = self
                    .run_single_role(
                        turn_id,
                        dir.target,
                        dir.instruction,
                        Some((from_role, hop)),
                        cancel_token,
                    )
                    .await?;
                return Ok(vec![single]);
            }
            return Ok(Vec::new());
        }

        // Execute multi-target wave (`@composer` + `@sound`) concurrently via `JoinSet`,
        // then restore deterministic directive ordering for `completed_roles` and downstream handoffs.
        let total = directives.len();
        let mut set: JoinSet<(usize, Result<SingleRoleRun, HarnessError>)> = JoinSet::new();

        for (order_idx, dir) in directives.into_iter().enumerate() {
            let router = self.clone();
            let token = Arc::clone(&cancel_token);
            set.spawn(async move {
                let res = router
                    .run_single_role(
                        turn_id,
                        dir.target,
                        dir.instruction,
                        Some((from_role, hop)),
                        token,
                    )
                    .await;
                (order_idx, res)
            });
        }

        let mut indexed: Vec<(usize, SingleRoleRun)> = Vec::with_capacity(total);
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((idx, Ok(run))) => indexed.push((idx, run)),
                Ok((_, Err(err))) => {
                    cancel_token.cancel();
                    self.pool.cancel_all_active();
                    set.abort_all();
                    while set.join_next().await.is_some() {}
                    return Err(err);
                }
                Err(join_err) => {
                    cancel_token.cancel();
                    self.pool.cancel_all_active();
                    set.abort_all();
                    while set.join_next().await.is_some() {}
                    return Err(HarnessError::AcpProtocol {
                        role: from_role,
                        reason: format!("parallel crew task aborted: {join_err}"),
                    });
                }
            }
        }

        indexed.sort_by_key(|(idx, _)| *idx);
        Ok(indexed.into_iter().map(|(_, run)| run).collect())
    }

    async fn run_single_role(
        &self,
        turn_id: TurnId,
        role: CrewRole,
        instruction: String,
        handoff_origin: Option<(CrewRole, u8)>,
        cancel_token: Arc<TurnCancellationToken>,
    ) -> Result<SingleRoleRun, HarnessError> {
        if cancel_token.is_cancelled() {
            return Err(HarnessError::TurnCancelled { turn_id });
        }

        let alerts = self.backend.latest_acoustic_alerts();
        let sieve_query = MusicalSieveQuery::new(None, Vec::new(), alerts, self.sieve_max_tokens)?;
        let sieve = build_musical_context_sieve_from_backend(&self.backend, &sieve_query)?;

        let formatted_prompt = match handoff_origin {
            Some((from_role, hop)) => {
                let body = if instruction.trim().is_empty() {
                    format!(
                        "Execute {} duties for the current preview state.",
                        role.mention_tag()
                    )
                } else {
                    instruction
                };
                format!(
                    "{}\n\n[HANDOFF from={} hop={hop}]\n{body}",
                    sieve.markdown,
                    from_role.mention_tag()
                )
            }
            None => format!("{}\n\n{}", sieve.markdown, instruction),
        };

        let lease = self.pool.acquire_role(role).await?;
        let reused_warm = lease.reused_warm();

        self.backend
            .emit_crew_turn_event(CrewTurnEvent::RoleSpawned {
                turn_id,
                role,
                reused_warm,
            });

        let (upd_tx, upd_rx) = async_channel::bounded::<RoleSessionUpdate>(256);
        let backend_for_updates = Arc::clone(&self.backend);
        let forwarder = tokio::spawn(async move {
            while let Ok(upd) = upd_rx.recv().await {
                match upd {
                    RoleSessionUpdate::MessageChunk {
                        turn_id,
                        role,
                        text,
                        is_thought,
                    } => {
                        if !text.is_empty() {
                            backend_for_updates.emit_crew_turn_event(
                                CrewTurnEvent::RoleMessageChunk {
                                    turn_id,
                                    role,
                                    text,
                                    is_thought,
                                },
                            );
                        }
                    }
                    RoleSessionUpdate::ToolActivity {
                        turn_id,
                        role,
                        tool_name,
                        status,
                    } => {
                        backend_for_updates.emit_crew_turn_event(CrewTurnEvent::RoleToolActivity {
                            turn_id,
                            role,
                            tool_name,
                            status,
                        });
                    }
                    RoleSessionUpdate::QuickChoiceRequested(prompt) => {
                        backend_for_updates.emit_quick_choices(prompt.clone());
                        backend_for_updates
                            .emit_crew_turn_event(CrewTurnEvent::QuickChoiceRequested(prompt));
                    }
                }
            }
        });

        let prompt_outcome: Result<RolePromptOutcome, HarnessError> = {
            let prompt_fut = lease.prompt(turn_id, formatted_prompt, upd_tx);
            tokio::pin!(prompt_fut);

            tokio::select! {
                res = &mut prompt_fut => res,
                () = cancel_token.cancelled() => {
                    let _ = lease.cancel();
                    let _ = tokio::time::timeout(Duration::from_millis(250), &mut prompt_fut).await;
                    Err(HarnessError::TurnCancelled { turn_id })
                }
            }
        };

        let _ = forwarder.await;
        let outcome = prompt_outcome?;

        if outcome.stop_reason == RoleStopReason::Cancelled || cancel_token.is_cancelled() {
            return Err(HarnessError::TurnCancelled { turn_id });
        }

        let handoffs = parse_column1_handoffs(&outcome.response_text);
        let summary = summarize_role_response(role, &outcome.response_text);

        self.backend
            .emit_crew_turn_event(CrewTurnEvent::RoleCompleted {
                turn_id,
                role,
                summary: Arc::from(summary),
            });

        Ok(SingleRoleRun { role, handoffs })
    }
}
