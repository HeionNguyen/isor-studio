//! Warm `@producer` + lazy-spawn & `idle_ttl` eviction session pool (`AcpSessionPool`)
//! with zero-orphan process-group teardown across harness switches and shutdown.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use isor_protocol::{AcpHarnessConfig, AcpHarnessKind, CrewRole, TurnId};
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard};
use tokio::task::JoinHandle;

use crate::acp_client::AcpCliProvider;
use crate::error::HarnessError;
use crate::mcp_server::ALL_CREW_ROLES;
use crate::provider::{
    AgentProvider, RolePromptOutcome, RoleSession, RoleSessionConfig, RoleSessionUpdate,
};

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

const fn role_index(role: CrewRole) -> usize {
    match role {
        CrewRole::Producer => 0,
        CrewRole::Composer => 1,
        CrewRole::Sound => 2,
        CrewRole::Mixer => 3,
    }
}

/// Canonical default `SOUL.md` system persona per Studio Crew role (`docs/03-STUDIO-CREW-ACP-MCP-SPEC.md §2.3`).
#[must_use]
pub const fn default_role_soul(role: CrewRole) -> &'static str {
    match role {
        CrewRole::Producer => {
            "# @producer — Session Architect (`session.toml`)\n\
             - Own `session.toml` exclusively (`session.set_globals`, `section.upsert_map`, `chord.set_progression`, `track.manage_roster`).\n\
             - Lock `Key/Scale`, `Chord Progression`, and per-track Register & Frequency Allocation Hints (e.g. Sub-Bass `C1-C2`, Chords/Pad `C3-C5`, Lead `C4-C6`) before delegating.\n\
             - Never author detailed MIDI notes or deep EQ curves directly.\n\
             - Wrap conversational mentions of teammates in inline backticks (`@composer`, `@sound`, `@mixer`) and delegate strictly via trailing column-1 `@composer`, `@sound`, or `@mixer` directives."
        }
        CrewRole::Composer => {
            "# @composer — Symbolic Score Author (`scores/*.score`)\n\
             - Own `scores/*.score` exclusively (`score.write_clip`, `score.transform_clip`, `score.delete_clip`).\n\
             - Compose strictly in `IsorScore` symbolic DSL within the locked `Key/Scale`, chord progression, and track register assigned by `@producer`.\n\
             - Apply genre-appropriate `groove` templates and `humanize` settings so clips breathe musically."
        }
        CrewRole::Sound => {
            "# @sound — Synth, Sample & Rack Designer (`racks/*.rack.toml`)\n\
             - Own `racks/*.rack.toml` exclusively (`catalog.search_samples`, `catalog.search_plugins`, `rack.configure_chain`, `rack.set_params_and_macros`).\n\
             - Search user samples and installed CLAP/VST3 plugins or configure Built-in Core Rack instruments and FX chains.\n\
             - Bind descriptive 8-Knob Smart Macros so performers can shape timbre intuitively."
        }
        CrewRole::Mixer => {
            "# @mixer — Acoustic Balance & Loudness Engineer (`mixer.toml`)\n\
             - Own `mixer.toml` exclusively (`analysis.bounce_metrics`, `mixer.set_strips`, `mixer.configure_routing`, `mixer.write_automation`).\n\
             - Always run `analysis.bounce_metrics` on modified bar ranges before concluding.\n\
             - Target balanced integrated loudness (`-14` to `-11 LUFS`), `True-Peak <= -1.0 dBTP`, `0` clipped samples, and apply HPF or Sidechain routing to resolve `low_end_masking_pairs`."
        }
    }
}

/// Configuration for [`AcpSessionPool`].
#[derive(Clone, Debug)]
pub struct AcpSessionPoolConfig {
    pub harness: AcpHarnessConfig,
    pub project_cwd_abs: PathBuf,
    pub mcp_bridge_exe_abs: PathBuf,
    pub sockets: [(CrewRole, PathBuf); 4],
    pub role_souls: [String; 4],
}

impl AcpSessionPoolConfig {
    pub fn new(
        harness: AcpHarnessConfig,
        project_cwd_abs: PathBuf,
        mcp_bridge_exe_abs: PathBuf,
        sockets: [(CrewRole, PathBuf); 4],
    ) -> Result<Self, HarnessError> {
        let cfg = Self {
            harness,
            project_cwd_abs,
            mcp_bridge_exe_abs,
            sockets,
            role_souls: ALL_CREW_ROLES.map(|role| default_role_soul(role).to_owned()),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates harness settings, absolute paths, and 4 distinct role-locked non-empty socket bindings.
    pub fn validate(&self) -> Result<(), HarnessError> {
        self.harness.validate()?;
        if !self.project_cwd_abs.is_absolute() {
            return Err(HarnessError::InvalidSessionConfig(format!(
                "pool project_cwd_abs must be absolute, got '{}'",
                self.project_cwd_abs.display()
            )));
        }
        if !self.mcp_bridge_exe_abs.is_absolute() {
            return Err(HarnessError::InvalidSessionConfig(format!(
                "pool mcp_bridge_exe_abs must be absolute, got '{}'",
                self.mcp_bridge_exe_abs.display()
            )));
        }
        for (role, sock_path) in &self.sockets {
            if sock_path.as_os_str().is_empty() || sock_path.to_string_lossy().trim().is_empty() {
                return Err(HarnessError::InvalidSessionConfig(format!(
                    "pool socket path for role '{}' must not be empty",
                    role.as_str()
                )));
            }
        }
        for expected_role in ALL_CREW_ROLES {
            let count = self
                .sockets
                .iter()
                .filter(|(role, _)| *role == expected_role)
                .count();
            if count != 1 {
                return Err(HarnessError::InvalidSessionConfig(format!(
                    "pool sockets must contain role '{}' exactly once, found {count}",
                    expected_role.as_str()
                )));
            }
        }
        for i in 0..self.sockets.len() {
            for j in (i + 1)..self.sockets.len() {
                if self.sockets[i].1 == self.sockets[j].1 {
                    return Err(HarnessError::InvalidSessionConfig(format!(
                        "pool sockets for '{}' and '{}' must not share identical path '{}'",
                        self.sockets[i].0.as_str(),
                        self.sockets[j].0.as_str(),
                        self.sockets[i].1.display()
                    )));
                }
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn with_role_soul(mut self, role: CrewRole, soul_markdown: impl Into<String>) -> Self {
        self.role_souls[role_index(role)] = soul_markdown.into();
        self
    }

    #[must_use]
    pub fn socket_for_role(&self, role: CrewRole) -> &Path {
        for (r, p) in &self.sockets {
            if *r == role {
                return p.as_path();
            }
        }
        self.sockets[0].1.as_path()
    }
}

struct PooledRoleEntry {
    session: Arc<Box<dyn RoleSession>>,
    generation: u64,
    in_use: bool,
    last_active: Instant,
}

struct PoolInner {
    cfg: AcpSessionPoolConfig,
    generation: u64,
    shut_down: bool,
    slots: [Option<PooledRoleEntry>; 4],
}

impl PoolInner {
    fn build_role_config(&self, role: CrewRole) -> RoleSessionConfig {
        RoleSessionConfig {
            role,
            harness: self.cfg.harness.clone(),
            project_cwd_abs: self.cfg.project_cwd_abs.clone(),
            mcp_bridge_exe_abs: self.cfg.mcp_bridge_exe_abs.clone(),
            socket_path: self.cfg.socket_for_role(role).to_path_buf(),
            soul_markdown: self.cfg.role_souls[role_index(role)].clone(),
        }
    }
}

async fn teardown_shared_session(session_arc: Arc<Box<dyn RoleSession>>, grace_ms: u64) {
    let _ = session_arc.cancel();

    let mut current = session_arc;
    let deadline = Instant::now() + Duration::from_millis(grace_ms.max(50));
    loop {
        match Arc::try_unwrap(current) {
            Ok(mut boxed) => {
                let _ = boxed.shutdown().await;
                return;
            }
            Err(still_shared) => {
                if Instant::now() >= deadline {
                    still_shared.abort_sync();
                    drop(still_shared);
                    return;
                }
                current = still_shared;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
}

struct PoolCore {
    provider: Arc<dyn AgentProvider>,
    inner: Mutex<PoolInner>,
    role_gates: [Arc<AsyncMutex<()>>; 4],
    reaper_notify: Notify,
    reaper_stop: AtomicBool,
}

impl PoolCore {
    fn current_idle_ttl(&self) -> Duration {
        let guard = lock_unpoisoned(&self.inner);
        Duration::from_millis(guard.cfg.harness.idle_ttl_ms)
    }

    async fn reap_expired(&self) -> usize {
        let (evicted, grace_ms) = {
            let mut guard = lock_unpoisoned(&self.inner);
            if guard.shut_down {
                return 0;
            }
            let ttl = Duration::from_millis(guard.cfg.harness.idle_ttl_ms);
            let grace = guard.cfg.harness.shutdown_grace_ms;
            let now = Instant::now();
            let mut to_close = Vec::new();

            // `@producer` stays warm across turns; `@composer`, `@sound`, and `@mixer` evict after `idle_ttl`.
            for role in [CrewRole::Composer, CrewRole::Sound, CrewRole::Mixer] {
                let idx = role_index(role);
                let should_evict = guard.slots[idx].as_ref().is_some_and(|entry| {
                    !entry.in_use
                        && (!entry.session.is_alive()
                            || now.saturating_duration_since(entry.last_active) >= ttl)
                });
                if should_evict && let Some(entry) = guard.slots[idx].take() {
                    to_close.push(entry.session);
                }
            }
            (to_close, grace)
        };

        let count = evicted.len();
        for sess in evicted {
            teardown_shared_session(sess, grace_ms).await;
        }
        count
    }
}

/// Checked-out lease on a pooled [`RoleSession`] releasing its busy flag and updating
/// `last_active` automatically on drop.
pub struct PooledRoleLease {
    role: CrewRole,
    reused_warm: bool,
    generation: u64,
    session: Arc<Box<dyn RoleSession>>,
    core: Arc<PoolCore>,
    _gate_guard: OwnedMutexGuard<()>,
}

impl PooledRoleLease {
    #[must_use]
    pub const fn role(&self) -> CrewRole {
        self.role
    }

    #[must_use]
    pub const fn reused_warm(&self) -> bool {
        self.reused_warm
    }

    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.session.pid()
    }

    pub async fn prompt(
        &self,
        turn_id: TurnId,
        text: String,
        event_tx: async_channel::Sender<RoleSessionUpdate>,
    ) -> Result<RolePromptOutcome, HarnessError> {
        self.session.prompt(turn_id, text, event_tx).await
    }

    pub fn cancel(&self) -> Result<(), HarnessError> {
        self.session.cancel()
    }
}

impl Drop for PooledRoleLease {
    fn drop(&mut self) {
        let idx = role_index(self.role);
        let mut notify_reaper = false;
        {
            let mut guard = lock_unpoisoned(&self.core.inner);
            if let Some(ref mut entry) = guard.slots[idx]
                && entry.generation == self.generation
            {
                entry.in_use = false;
                entry.last_active = Instant::now();
                if self.role != CrewRole::Producer {
                    notify_reaper = true;
                }
            }
        }
        if notify_reaper {
            self.core.reaper_notify.notify_one();
        }
    }
}

/// 4-role ACP process pool keeping `@producer` warm and lazy-spawning / TTL-evicting
/// `@composer`, `@sound`, and `@mixer`.
pub struct AcpSessionPool {
    core: Arc<PoolCore>,
    reaper_handle: Mutex<Option<JoinHandle<()>>>,
}

impl AcpSessionPool {
    /// Creates an [`AcpSessionPool`] backed by [`AcpCliProvider`] and spawns the background `idle_ttl` reaper.
    pub fn new(cfg: AcpSessionPoolConfig) -> Self {
        Self::with_provider(cfg, Arc::new(AcpCliProvider::new()))
    }

    /// Creates an [`AcpSessionPool`] with a custom [`AgentProvider`].
    pub fn with_provider(cfg: AcpSessionPoolConfig, provider: Arc<dyn AgentProvider>) -> Self {
        let core = Arc::new(PoolCore {
            provider,
            inner: Mutex::new(PoolInner {
                cfg,
                generation: 1,
                shut_down: false,
                slots: [None, None, None, None],
            }),
            role_gates: [
                Arc::new(AsyncMutex::new(())),
                Arc::new(AsyncMutex::new(())),
                Arc::new(AsyncMutex::new(())),
                Arc::new(AsyncMutex::new(())),
            ],
            reaper_notify: Notify::new(),
            reaper_stop: AtomicBool::new(false),
        });

        let reaper_core = Arc::clone(&core);
        let reaper_handle = tokio::spawn(async move {
            loop {
                if reaper_core.reaper_stop.load(Ordering::Acquire) {
                    break;
                }
                let ttl = reaper_core.current_idle_ttl();
                let tick = (ttl / 4).clamp(Duration::from_millis(10), Duration::from_secs(1));
                tokio::select! {
                    () = tokio::time::sleep(tick) => {}
                    () = reaper_core.reaper_notify.notified() => {}
                }
                if reaper_core.reaper_stop.load(Ordering::Acquire) {
                    break;
                }
                let _ = reaper_core.reap_expired().await;
            }
        });

        Self {
            core,
            reaper_handle: Mutex::new(Some(reaper_handle)),
        }
    }

    /// Pre-spawns `@producer` so the primary front-desk role is warm before the first user turn.
    /// Returns `Ok(true)` if newly spawned or `Ok(false)` if `@producer` was already warm.
    pub async fn warm_producer(&self) -> Result<bool, HarnessError> {
        let lease = self.acquire_role(CrewRole::Producer).await?;
        Ok(!lease.reused_warm())
    }

    /// Acquires an exclusive prompt lease on `role`, reusing an existing warm session when alive
    /// or lazy-spawning a fresh role subprocess.
    pub async fn acquire_role(&self, role: CrewRole) -> Result<PooledRoleLease, HarnessError> {
        let idx = role_index(role);
        let gate_guard = Arc::clone(&self.core.role_gates[idx]).lock_owned().await;

        let (existing_or_stale, role_cfg, generation, grace_ms) = {
            let mut guard = lock_unpoisoned(&self.core.inner);
            if guard.shut_down {
                return Err(HarnessError::ShuttingDown);
            }
            let pool_gen = guard.generation;
            let grace = guard.cfg.harness.shutdown_grace_ms;

            if let Some(ref mut entry) = guard.slots[idx]
                && entry.session.is_alive()
            {
                entry.in_use = true;
                entry.last_active = Instant::now();
                return Ok(PooledRoleLease {
                    role,
                    reused_warm: true,
                    generation: entry.generation,
                    session: Arc::clone(&entry.session),
                    core: Arc::clone(&self.core),
                    _gate_guard: gate_guard,
                });
            }

            let stale = guard.slots[idx].take().map(|e| e.session);
            let cfg = guard.build_role_config(role);
            (stale, cfg, pool_gen, grace)
        };

        if let Some(dead_session) = existing_or_stale {
            teardown_shared_session(dead_session, grace_ms).await;
        }

        let spawned = self.core.provider.spawn_role_session(role_cfg).await?;
        let shared = Arc::new(spawned);

        let race_evict = {
            let mut guard = lock_unpoisoned(&self.core.inner);
            if guard.shut_down || guard.generation != generation {
                Some((shared.clone(), guard.cfg.harness.shutdown_grace_ms))
            } else {
                guard.slots[idx] = Some(PooledRoleEntry {
                    session: Arc::clone(&shared),
                    generation,
                    in_use: true,
                    last_active: Instant::now(),
                });
                None
            }
        };

        if let Some((orphaned, grace)) = race_evict {
            drop(shared);
            teardown_shared_session(orphaned, grace).await;
            return Err(HarnessError::SessionClosed {
                role,
                reason: "harness configuration changed while session was spawning".to_owned(),
            });
        }

        Ok(PooledRoleLease {
            role,
            reused_warm: false,
            generation,
            session: shared,
            core: Arc::clone(&self.core),
            _gate_guard: gate_guard,
        })
    }

    /// Switches the active [`AcpHarnessKind`], cleanly shutting down all existing pooled sessions
    /// (`0` orphan processes) while preserving custom `command_override` / TTL / hop settings.
    pub async fn switch_harness(&self, kind: AcpHarnessKind) -> Result<(), HarnessError> {
        let next_cfg = {
            let guard = lock_unpoisoned(&self.core.inner);
            let mut cfg = guard.cfg.harness.clone();
            cfg.kind = kind;
            cfg
        };
        self.set_harness_config(next_cfg).await
    }

    /// Replaces the full [`AcpHarnessConfig`] and cleanly tears down all pooled role sessions.
    pub async fn set_harness_config(&self, cfg: AcpHarnessConfig) -> Result<(), HarnessError> {
        cfg.validate()?;
        let (to_close, old_grace_ms) = {
            let mut guard = lock_unpoisoned(&self.core.inner);
            if guard.shut_down {
                return Err(HarnessError::ShuttingDown);
            }
            let old_grace = guard.cfg.harness.shutdown_grace_ms;
            guard.cfg.harness = cfg;
            guard.generation = guard.generation.wrapping_add(1);
            let mut sessions = Vec::new();
            for slot in &mut guard.slots {
                if let Some(entry) = slot.take() {
                    sessions.push(entry.session);
                }
            }
            (sessions, old_grace)
        };

        self.core.reaper_notify.notify_one();
        for sess in to_close {
            teardown_shared_session(sess, old_grace_ms).await;
        }
        Ok(())
    }

    /// Updates `project_cwd_abs` when a new `.isor/` folder is opened, tearing down existing pooled sessions.
    pub async fn set_project_cwd(&self, project_cwd_abs: PathBuf) -> Result<(), HarnessError> {
        if !project_cwd_abs.is_absolute() {
            return Err(HarnessError::InvalidSessionConfig(format!(
                "project_cwd_abs must be absolute, got '{}'",
                project_cwd_abs.display()
            )));
        }
        let (to_close, grace_ms) = {
            let mut guard = lock_unpoisoned(&self.core.inner);
            if guard.shut_down {
                return Err(HarnessError::ShuttingDown);
            }
            if guard.cfg.project_cwd_abs == project_cwd_abs {
                return Ok(());
            }
            let grace = guard.cfg.harness.shutdown_grace_ms;
            guard.cfg.project_cwd_abs = project_cwd_abs;
            guard.generation = guard.generation.wrapping_add(1);
            let mut sessions = Vec::new();
            for slot in &mut guard.slots {
                if let Some(entry) = slot.take() {
                    sessions.push(entry.session);
                }
            }
            (sessions, grace)
        };

        for sess in to_close {
            teardown_shared_session(sess, grace_ms).await;
        }
        Ok(())
    }

    #[must_use]
    pub fn harness_config(&self) -> AcpHarnessConfig {
        let guard = lock_unpoisoned(&self.core.inner);
        guard.cfg.harness.clone()
    }

    #[must_use]
    pub fn harness_kind(&self) -> AcpHarnessKind {
        let guard = lock_unpoisoned(&self.core.inner);
        guard.cfg.harness.kind
    }

    /// Returns `(CrewRole, pid)` for all live pooled role subprocesses.
    #[must_use]
    pub fn active_pids(&self) -> Vec<(CrewRole, u32)> {
        let guard = lock_unpoisoned(&self.core.inner);
        let mut out = Vec::new();
        for role in ALL_CREW_ROLES {
            if let Some(ref entry) = guard.slots[role_index(role)]
                && let Some(pid) = entry.session.pid()
            {
                out.push((role, pid));
            }
        }
        out
    }

    /// Returns `true` when `role` currently holds a live warm subprocess in the pool.
    #[must_use]
    pub fn is_role_warm(&self, role: CrewRole) -> bool {
        let guard = lock_unpoisoned(&self.core.inner);
        guard.slots[role_index(role)]
            .as_ref()
            .is_some_and(|entry| entry.session.is_alive())
    }

    /// Delivers a non-blocking Quick-Choice option selection to `role`'s active session.
    #[must_use]
    pub fn resolve_quick_choice(&self, role: CrewRole, option_id: &str) -> bool {
        let session_opt = {
            let guard = lock_unpoisoned(&self.core.inner);
            guard.slots[role_index(role)]
                .as_ref()
                .map(|entry| Arc::clone(&entry.session))
        };
        session_opt.is_some_and(|sess| sess.resolve_quick_choice(option_id))
    }

    /// Sends ACP cancellation to `role` if currently warm/active.
    pub fn cancel_role(&self, role: CrewRole) {
        let session_opt = {
            let guard = lock_unpoisoned(&self.core.inner);
            guard.slots[role_index(role)]
                .as_ref()
                .map(|entry| Arc::clone(&entry.session))
        };
        if let Some(sess) = session_opt {
            let _ = sess.cancel();
        }
    }

    /// Sends ACP cancellation across all pooled sessions.
    pub fn cancel_all_active(&self) {
        let sessions: Vec<Arc<Box<dyn RoleSession>>> = {
            let guard = lock_unpoisoned(&self.core.inner);
            guard
                .slots
                .iter()
                .filter_map(|slot| slot.as_ref().map(|e| Arc::clone(&e.session)))
                .collect()
        };
        for sess in sessions {
            let _ = sess.cancel();
        }
    }

    /// Immediately runs one `idle_ttl` eviction sweep and returns the number of reaped sessions.
    pub async fn reap_expired_now(&self) -> usize {
        self.core.reap_expired().await
    }

    /// Gracefully closes all pooled ACP sessions (`SIGTERM` -> `shutdown_grace_ms` -> `SIGKILL` process group)
    /// and stops the background reaper with `0` orphan processes.
    pub async fn shutdown_all(&self) -> Result<(), HarnessError> {
        self.core.reaper_stop.store(true, Ordering::Release);
        self.core.reaper_notify.notify_waiters();

        let reaper = {
            let mut guard = lock_unpoisoned(&self.reaper_handle);
            guard.take()
        };
        if let Some(handle) = reaper {
            handle.abort();
            let _ = handle.await;
        }

        let (to_close, grace_ms) = {
            let mut guard = lock_unpoisoned(&self.core.inner);
            guard.shut_down = true;
            guard.generation = guard.generation.wrapping_add(1);
            let grace = guard.cfg.harness.shutdown_grace_ms;
            let mut sessions = Vec::new();
            for slot in &mut guard.slots {
                if let Some(entry) = slot.take() {
                    sessions.push(entry.session);
                }
            }
            (sessions, grace)
        };

        for sess in to_close {
            teardown_shared_session(sess, grace_ms).await;
        }
        Ok(())
    }

    /// Synchronously stops the background reaper and force-terminates + reaps all pooled role
    /// sessions (`0` orphan OS processes even when dropped without awaiting `shutdown_all`).
    pub fn abort_all_sync(&self) {
        self.core.reaper_stop.store(true, Ordering::Release);
        self.core.reaper_notify.notify_waiters();
        if let Some(handle) = lock_unpoisoned(&self.reaper_handle).take() {
            handle.abort();
        }
        let entries: Vec<PooledRoleEntry> = {
            let mut guard = lock_unpoisoned(&self.core.inner);
            guard.shut_down = true;
            guard.generation = guard.generation.wrapping_add(1);
            let mut taken = Vec::with_capacity(4);
            for slot in &mut guard.slots {
                if let Some(entry) = slot.take() {
                    taken.push(entry);
                }
            }
            taken
        };
        for entry in entries {
            let _ = entry.session.cancel();
            entry.session.abort_sync();
        }
    }
}

impl Drop for AcpSessionPool {
    fn drop(&mut self) {
        self.abort_all_sync();
    }
}
