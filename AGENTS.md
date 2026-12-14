# `isor-studio` — Constitutional Repository Rules (`AGENTS.md`)

`isor-studio` is a local-first, native macOS Agentic DAW (`GPL-3.0-or-later`) built in **Rust + GPUI (`Metal`) + `CoreAudio`** and orchestrated at runtime by a 4-role ACP Studio Crew (`@producer`, `@composer`, `@sound`, `@mixer`) operating over open `<name>.isor/` project folders.

All contributors and automated coding agents MUST enforce the disjoint crate boundaries and `P0` invariants below.

---

## 1. Disjoint Workspace Crate Partition (Strict DAG — Zero Cycles)

| Architectural Layer | Tier | Workspace Crate Paths | Allowed Internal Dependencies | Forbidden Dependencies (`P0` Violation) |
| :--- | :--- | :--- | :--- | :--- |
| **Shared Core & Protocol** | `<shared-crates>` | `crates/isor-core`, `crates/isor-protocol` | `isor-protocol` -> `isor-core` only | `gpui`, `cpal`, `midir`, `clack-host`, `vst3`, `rusqlite`, `tokio` process/IO |
| **Application Entrypoint** | `<binary-glue>` | `crates/isor-app` *(thin wiring `main.rs` <= 150 lines, touched at workspace integration)* | Workspace crates needed to boot app | Business logic, DSP math, or custom UI layout trees |
| **Backend & Audio Runtime** | `<backend-crates>` | `crates/isor-session`, `crates/isor-score`, `crates/isor-engine`, `crates/isor-plugin-host`, `crates/isor-plugin-bridge`, `crates/isor-catalog`, `crates/isor-analysis`, `crates/isor-harness`, `crates/isor-cli` | `isor-core`, `isor-protocol`, and acyclic peer `<backend-crates>` per `docs/02-SYSTEM-ARCHITECTURE.md` | **`gpui`**, UI crates (`isor-*-ui`, `isor-workspace`, `isor-ui-kit`) |
| **GPUI Desktop UI** | `<ui-crates>` | `crates/isor-ui-kit`, `crates/isor-timeline-ui`, `crates/isor-mixer-ui`, `crates/isor-chat-ui`, `crates/isor-workspace` | `isor-core`, `isor-protocol`, `gpui`, and `isor-ui-kit` -> domain UI crates -> `isor-workspace` | **`cpal`**, **`midir`**, **`clack-host`**, **`vst3`**, **`rusqlite`**, or any `<backend-crates>` |

- **Boundary rule:** `<ui-crates>` communicate with `<backend-crates>` **exclusively** through traits, bounded channels, and immutable `Arc` snapshots/telemetry types defined in `crates/isor-protocol`.

---

## 2. Hard Real-Time Audio Invariants (`P0` Audit Blockers)

Applies to `crates/isor-engine/src/rt/**` and `crates/isor-plugin-bridge/src/rt/**`:
1. **Zero Heap Allocations or Deallocations:** Never allocate (`Box::new`, `Vec::push`, `String`, `HashMap`) or drop the final `Arc`/`Box` on the audio callback thread. Reclaim retired `CompiledGraph` and buffer nodes exclusively via a lock-free return queue (`rtrb` / `basedrop`) drained on a non-RT collector thread.
2. **Zero Blocking Primitives:** Never call `std::sync::{Mutex, RwLock}`, `parking_lot` blocking locks, `Condvar`, `thread::sleep`, file/socket I/O, `println!`/`tracing` syscalls, or dynamic dispatch allocations inside the RT callback. Use pre-allocated arenas, `Atomic*` (`Ordering::Acquire`/`Release`/`Relaxed`), and bounded SPSC `rtrb` ring buffers.
3. **Mandatory Deterministic Verification:** Every `isor-engine` DSP/graph slice MUST pass an offline bounce unit/integration test guarded by `assert_no_alloc` (zero audio hardware required in headless CI and `cargo test --workspace --locked`).
4. **Out-of-Process Third-Party Plugins:** CLAP and VST3 plugins execute inside `isor-plugin-bridge` over POSIX shared memory (`shm_open` + `mmap`). A hung or crashed plugin worker MUST auto-bypass cleanly without stalling the CoreAudio callback or crashing the main process.

---

## 3. GPUI & macOS Desktop UI Invariants (`P0` Audit Blockers)

Applies to all `<ui-crates>`:
1. **Foreground Thread Purity:** Never perform disk I/O, `.isor/` TOML/score parsing, SQLite queries, IPC socket waits, or subprocess operations on the GPUI foreground thread. Dispatch all I/O and heavy work onto `cx.background_executor()`.
2. **Zero Entity-Tree Thrashing at 120Hz:** Do NOT emit GPUI entity notifications (`cx.notify()`) on every audio buffer for playhead position or Peak/RMS meters. Poll lock-free `AtomicU64` playhead sample counters and `rtrb` meter snapshots directly inside animation-frame custom `Element` paint passes.
3. **Floating Plugin Windows Only:** Never embed third-party C++/Cocoa VST3/CLAP `NSView` surfaces inline inside GPUI layout trees. Host native plugin editors strictly in separate floating child OS windows managed via `isor-plugin-bridge`, while rendering the 8-Knob Smart Macro Rack natively in GPUI.
4. **Headless Testability:** Every `<ui-crates>` slice MUST verify state transitions, actions, and layout state via deterministic `#[gpui::test]` tests driven by mock `isor-protocol` backends (keep OS desktop windows closed during `cargo test --workspace --locked`).

---

## 4. Production Rust, Concurrency & ACP Harness Invariants

1. **Zero Panics in Production Code:** `.unwrap()`, `.expect()`, `panic!()`, `todo!()`, `unimplemented!()`, and `dbg!()` are strictly forbidden in non-test `*.rs` files (enforced automatically by CI static gates). Return typed `thiserror` / protocol `Result` errors.
2. **Async Lock Hygiene & Bounded Queues:** Never hold synchronous `Mutex`/`RwLock` guards across `.await` points. All inter-task channels (`tokio::sync::mpsc`, `async_channel`, `rtrb`) MUST have explicit capacity bounds and clean cancellation/shutdown handling. State-snapshot channels (`BackendEvent::SnapshotUpdated`) MUST broadcast inside the state-mutating critical section via `async_channel::Sender::force_send` (evicting the oldest stale snapshot on overflow, never tail-dropping the newest revision via `try_send`), and UI consumers MUST ignore snapshots with `revision_id < current.revision_id`. While `has_pending_preview` is `true`, `base_state` `Undo`/`Redo` MUST be disabled (`can_undo = false`, `can_redo = false`) and rejected until `AcceptPreview` or `RevertPreview` completes.
3. **ACP Subprocess Lifecycle (`crates/isor-harness`):**
   - MVP supports external **ACP CLI Harnesses only** (`antigravity-cli` / `agy acp`, `codex`, `claude-code`) behind the extensible `AgentProvider` trait.
   - Launch ACP sessions with `mcpServers` restricted strictly to the embedded `isor-mcp` server.
   - Never invoke blocking interactive form RPCs; translate agent questions into non-blocking UI Quick-Choice events in `isor-protocol`.
   - Enforce process-group cleanup (`kill_on_drop` + explicit session release) so zero orphan CLI/plugin processes survive session close or app exit.
4. **Disjoint `.isor/` File Ownership at Runtime:** Enforce runtime write guards in `isor-mcp` / `isor-cli` so `@producer` writes only `session.toml`, `@composer` writes only `scores/*.score`, `@sound` writes only `racks/*.rack.toml`, and `@mixer` writes only `mixer.toml`.
5. **Protocol DTO Validation & Trait Re-Exports (`crates/isor-protocol`):** Every public `Deserialize` domain struct or nested sub-DTO MUST enforce invariants via `#[serde(try_from = "Raw...")]` (never raw `#[derive(Deserialize)]`), and any external channel/wire crate exposed in public `isor-protocol` trait signatures (e.g. `pub use async_channel;`) MUST be re-exported at the crate root.
6. **3-Lane Media & Cancellation Isolation (`crates/isor-workspace`):** GPUI workspace dispatchers MUST NOT serialize long-running synchronous media jobs (`ImportMedia`, `ExportMedia`) on the same FIFO channel as control-plane commands or `CancelJob`. Partition command dispatch into an ordered control-plane lane, an out-of-band cancellation lane, and a dedicated bounded OS worker thread for blocking media I/O/DSP so neither GPUI foreground nor cooperative `TestDispatcher` workers stall or deadlock.
7. **RAII Active-Job Cleanup & Benign Late Cancellation (`crates/isor-session`):** Background job handlers (`handle_import_media`, `handle_export_media`) MUST guard registered jobs with RAII cleanup (`ActiveJobGuard`) and contain all `?` error paths inside closures so `active_jobs` cleanup and terminal `JobStatus::Failed` emission always run on error. `CancelJob` for an unknown or already-finished `job_id` MUST return `Ok(())` as a benign no-op rather than fabricating `JobStatus::Cancelled`.
8. **A/B Slot Transport Isolation & Sync Ordering (`crates/isor-engine`, `crates/isor-session`):** Because `AbSlot::PreviewB` can modify `bpm` or `time_signature` independently of `AbSlot::OriginalA`, `AudioEngine::apply_transport` MUST diff and recompile ONLY `guard.active_slot`'s graph cache (never overwriting `cached_base` / `slot_a` while `active_slot == AbSlot::PreviewB`). `SessionBackend::execute_engine_sync` MUST execute `sync_session_graphs` -> `set_active_ab_slot` -> `apply_transport` in strict order and emit transport updates on every branch-switching command (`SetAbSlot`, `ToggleAbSlot`, `BeginPreview`, `AcceptPreview`, `RevertPreview`, `Undo`, `Redo`).
9. **Authoritative Per-Role MCP Sockets (`crates/isor-harness`, `crates/isor-cli`):** `McpSocketCluster` binds a dedicated Unix Domain Socket per `CrewRole` (`p.sock`, `c.sock`, `s.sock`, `m.sock`, path `<= 80` bytes on macOS `sockaddr_un`). Server-side tool visibility (`list_tools`), execution authorization (`call_tool`), and `.isor-cache/preview/` file staging (`PreviewFileGuard`) MUST derive exclusively from the bound socket's `authoritative_role`, never trusting caller-supplied role flags or environment variables. `AcpSessionPoolConfig` MUST validate upfront that all 4 distinct `CrewRole` variants map to non-empty socket paths rather than falling back to `sockets[0]`.
10. **RAII Non-Cyclic Orchestrator Shutdown & Zero-Orphan Process Groups (`crates/isor-harness`):** Background orchestrator worker tasks (`CrewOrchestrator` / `StudioCrewBackend`) MUST capture inner state exclusively via `Weak<CrewOrchestratorState>` while keeping the command channel `Sender` (`op_tx`) and worker `JoinHandle` in the outer RAII handle so dropping all external handles (even without awaiting explicit `.shutdown().await`) closes `op_tx`, cancels active turns (sharing `McpSocketCluster`'s authoritative `Arc<AtomicU64>` active-turn cell via `ActiveClusterTurnGuard` and scoping `CancelCrewTurn { turn_id: Some(id) }` strictly to matching active turns), and tears down every ACP subprocess group (`Command::process_group(0)` + `ProcessGroupGuard` `libc::killpg` `SIGTERM` -> `shutdown_grace_ms` -> `SIGKILL`, reaping via `tokio::process::Child::try_wait` rather than raw `libc::waitpid` to prevent PID-reuse races) with zero surviving orphan processes (`ESRCH`).
11. **Non-Blocking ACP `RequestPermissionRequest` -> `QuickChoice` & Cancelled-Turn Guards (`crates/isor-harness`, `crates/isor-chat-ui`):** Never block the ACP protocol loop on interactive prompts. Dispatch `RequestPermissionRequest` inside `cx.spawn`, emitting non-blocking `QuickChoicePrompt` events (`BackendEvent::QuickChoicesReported` + `CrewTurnEvent::QuickChoiceRequested`) paired with a bounded `oneshot` that resolves strictly when `option_id` is in the pending prompt's `valid_option_ids` (never falling back to `pending_permissions[0]` on unrelated MCP chip selections) and settles cleanly with `RequestPermissionOutcome::Cancelled` on turn cancellation or drop. `ChatFeedState` MUST deduplicate dual-broadcast `QuickChoicePrompt` events by `(turn_id, prompt)` regardless of `selected_option_id` and MUST discard late `TurnRouted`, `TurnFailed`, and `QuickChoicePrompt` events matching `last_cancelled_turn_id`.
12. **GPUI `Escape` Autocomplete-Before-Blur Precedence (`crates/isor-workspace`, `crates/isor-chat-ui`):** In `gpui = "0.2.2"`, keymap action bindings (`KeyBinding::new("escape", BlurChat, Some("ChatInput"))`) execute before bubble-phase `on_key_down` listeners. Workspace `BlurChat` action handlers MUST dismiss open chat transient popups first (`if self.chat_feed.dismiss_autocomplete() { cx.notify(); return; }`) so the first `Escape` closes `@bot` autocomplete while retaining chat input focus and a second `Escape` blurs focus back to the workspace.

---

## 5. Authoritative Documentation & Reference Map

Consult the specification or verified crate reference sheet relevant to the active change (when introducing a new external framework/FFI crate, add a compiler-verified reference sheet under `docs/refs/`):
- [`docs/refs/gpui-0.2.2.md`](docs/refs/gpui-0.2.2.md) — Verified `gpui = "0.2.2"` API signatures (`Render`, `Element` `inspector_id`/`source_location`, Rust 2024 `Context::spawn`, `#[gpui::test]` `VisualTestContext`).
- [`docs/refs/cpal-0.16.0.md`](docs/refs/cpal-0.16.0.md) — Verified `cpal = "0.16.0"` macOS CoreAudio stream & headless fallback semantics.
- [`docs/refs/midir-0.10.3.md`](docs/refs/midir-0.10.3.md) — Verified `midir = "0.10.3"` macOS CoreMIDI lock-free input callback patterns.
- [`docs/refs/rtrb-0.4.1.md`](docs/refs/rtrb-0.4.1.md) — Verified `rtrb = "0.4.1"` wait-free SPSC ring-buffer contracts.
- [`docs/refs/assert_no_alloc-1.1.2.md`](docs/refs/assert_no_alloc-1.1.2.md) — Verified `assert_no_alloc = "1.1.2"` RT audio allocation guard setup.
- [`docs/refs/symphonia-0.6.1.md`](docs/refs/symphonia-0.6.1.md) — Verified `symphonia = "0.6.1"` (`pcm`/`flac`/`mp3`/`wav`) decoding to planar/interleaved `f32`.
- [`docs/refs/rubato-5.1.0.md`](docs/refs/rubato-5.1.0.md) — Verified `rubato = "5.1.0"` offline high-quality resampling (`Fft`, `Async`, `audioadapter`, delay/tail handling).
- [`docs/refs/midly-0.5.3.md`](docs/refs/midly-0.5.3.md) — Verified `midly = "0.5.3"` SMF Format 0/1 parsing & Format 1 writing.
- [`docs/refs/flacenc-0.5.1.md`](docs/refs/flacenc-0.5.1.md) — Verified `flacenc = "0.5.1"` pure-Rust 24-bit stereo FLAC encoding & roundtrip contracts.
- [`docs/refs/rmcp-3.12.1.md`](docs/refs/rmcp-3.12.1.md) — Verified `rmcp = "3.12.1"` embedded server & client over `tokio::net::UnixStream`, dynamic `ServerHandler` tool dispatch, structured results/errors, and shutdown.
- [`docs/refs/schemars-1.2.3.md`](docs/refs/schemars-1.2.3.md) — Verified `schemars = "1.2.3"` Draft 2020-12 JSON Schema generation into `rmcp::model::Tool::input_schema` (`Arc<JsonObject>`).
- [`docs/refs/serde_json-1.0.154.md`](docs/refs/serde_json-1.0.154.md) — Verified `serde_json = "1.0.154"` `Value`/`Map` (`JsonObject`) helpers and MCP tool argument/result encoding.
- [`docs/refs/clap-4.6.10.md`](docs/refs/clap-4.6.10.md) — Verified `clap = "4.6.10"` (`derive`, `env`) global flag & `ValueEnum` patterns for `ISOR_SESSION_SOCKET` and `ISOR_CREW_ROLE`.
- [`docs/refs/agent-client-protocol-5.8.0.md`](docs/refs/agent-client-protocol-5.8.0.md) — Verified `agent-client-protocol = "5.8.0"` (`Send + 'static` `Client.v1()` / `Agent.v1()`, `ByteStreams` stdio `tokio-util/compat`, scoped `McpServer::Stdio`, non-blocking permission & cancellation dispatch, macOS `killpg` process-group cleanup).
- [`docs/refs/rusqlite-0.43.0.md`](docs/refs/rusqlite-0.43.0.md) — Verified `rusqlite = "0.43.0"` (`bundled` SQLite `3.54.1`, `SQLITE_ENABLE_FTS5`, `bm25()`, WAL/`NORMAL`/`busy_timeout` PRAGMAs, `Transaction`, `params!`, and zero-panic error handling).
- [`scripts/repo-gate.sh`](scripts/repo-gate.sh) — Executable DAG boundary, Hard Real-Time Audio & synchronization invariant checks.
- [`docs/01-PRODUCT-VISION-AND-UX.md`](docs/01-PRODUCT-VISION-AND-UX.md) — MVP scope locks, Single-Window 4-Zone Linear Timeline UX, Musical Diff A/B workflow.
- [`docs/02-SYSTEM-ARCHITECTURE.md`](docs/02-SYSTEM-ARCHITECTURE.md) — Crate dependency graph, `isor-protocol` contracts, CoreAudio RT graph, 4-Inst/5-FX Core Rack, CLAP/VST3 `shm` sandbox.
- [`docs/03-STUDIO-CREW-ACP-MCP-SPEC.md`](docs/03-STUDIO-CREW-ACP-MCP-SPEC.md) — 4-Bot Studio Crew (`1 Room — 2 Modes`), ACP pool lifecycle, `<20ms` Musical Context Sieve, scoped MCP/CLI tools.
- [`docs/04-ISOR-FORMAT-AND-SCORE-DSL.md`](docs/04-ISOR-FORMAT-AND-SCORE-DSL.md) — `<name>.isor/` TOML schemas, `IsorScore` symbolic grammar, Groove/Humanizer engine, WAV/FLAC/Stem/MIDI I/O.
- [`docs/05-ARCHITECTURE-ROADMAP.md`](docs/05-ARCHITECTURE-ROADMAP.md) — Ordered vertical architecture milestones (`Slice 00` – `Slice 12`) across Shared, Backend, and GPUI layers.
- [`docs/06-DEVELOPMENT-GUIDE.md`](docs/06-DEVELOPMENT-GUIDE.md) — macOS build environment (`sccache`, `cargo-nextest`), headless verification gates, and contributor workflow.
- [`CHANGELOG.md`](CHANGELOG.md) — Chronological engineering changelog across vertical architecture slices (`Slice 00` – `Slice 08`).
