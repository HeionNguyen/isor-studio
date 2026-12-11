# Changelog

All notable architectural milestones and slice completions for `isor-studio` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). `isor-studio` is currently in pre-release `0.1.0` development across 13 vertical architecture slices (`Slice 00` – `Slice 12`).

## [Unreleased]

### Added — Slice 07: ACP Process Pool & 4-Bot Studio Crew Orchestration (`2026-12-11`)
- **Shared ACP & Live Turn Contracts (`crates/isor-protocol`):**
  - Added validated `ProviderKind::AcpCli`, `AcpHarnessKind` (`AgyAcp` / `"agy acp"`, `Codex` / `"codex"`, `ClaudeCode` / `"claude-code"`), `AcpHarnessConfig`, `CrewRoutingMode` (`FastPath`, `ParallelCrew`, `DirectBypass`), `QuickChoiceReply`, and tagged `CrewTurnEvent` streaming variants (`TurnRouted`, `RoleSpawned`, `RoleMessageChunk`, `RoleToolActivity`, `HandoffTriggered`, `RoleCompleted`, `QuickChoiceRequested`, `TurnFinished`, `TurnFailed`) guarded by `#[serde(try_from = "Raw...")]`.
  - Upgraded `CrewChatRequest` invariant validation and extended `ProjectCommand` (`SetAcpHarness`, `SelectQuickChoice`, `CancelCrewTurn`) plus `BackendEvent` (`CrewTurn`, `HarnessSelected`) and `MockStudioBackend` test helpers.
- **ACP v5.8.0 CLI Host, Session Pool & 3-Mode Router (`crates/isor-harness`, `crates/isor-cli`, `crates/isor-session`):**
  - Implemented `AgentProvider` / `RoleSession` traits and `AcpCliProvider` on `agent-client-protocol = "5.8.0"` (`Send + 'static` `Client.v1()`, `ByteStreams` stdio via `tokio-util/compat`, strict single-server `mcpServers: [isor-mcp-scoped]` isolation, and non-blocking `RequestPermissionRequest` -> `QuickChoicePrompt` translation).
  - Added `isor-cli mcp-stdio` bidirectional stdio-to-Unix-socket JSON-RPC bridge so external ACP CLI harnesses connect strictly to each role's authoritative `McpSocketCluster` socket (`p.sock`, `c.sock`, `s.sock`, `m.sock`).
  - Implemented `AcpSessionPool` with warm `@producer` primary session retention, lazy spawn and `idle_ttl_ms` eviction for `@composer` / `@sound` / `@mixer`, strict 4-role socket validation, live harness switching, and RAII `ProcessGroupGuard` (`Command::process_group(0)` + `libc::killpg` `SIGTERM` -> `shutdown_grace_ms` -> `SIGKILL`) guaranteeing zero orphan process groups.
  - Implemented the AST-safe column-1 handoff parser (`parse_column1_handoffs`, `parse_user_direct_target`) ignoring fenced code blocks, inline backticks, mid-line/indented mentions, and `@producer` self-loops (`max_handoff_hops <= 3`).
  - Implemented 3-mode `CrewRouter` (*Fast-Path*, *Parallel Crew* running `@composer` + `@sound` concurrently before `@mixer`, and *Direct `@bot` 1-Hop Bypass*), non-cyclic `CrewOrchestrator` / `StudioCrewBackend` (`Weak<CrewOrchestratorState>` RAII teardown), and standalone `mock-acp-agent` subprocess binary executing real role-scoped `rmcp` tool mutations.
- **Zone 4 Studio Crew Dock & Application Wiring (`crates/isor-chat-ui`, `crates/isor-workspace`, `crates/isor-app`):**
  - Completed the GPUI Zone 4 Studio Crew Dock header CLI Harness dropdown, live routing mode badge, coalesced streaming role message/tool/handoff cards, non-blocking Cancel Turn control, layered `Escape` dismissal for `@bot` autocomplete before chat blur, and non-blocking `Quick-Choice Chips` with dual-event deduplication and cancelled-turn filtering.
  - Wired `StudioCrewBackend` and clean Tokio shutdown into `crates/isor-app/src/main.rs` (`147` lines, within the `<= 150L` `<binary-glue>` budget) with end-to-end real-subprocess verification (`186/186` workspace tests passing).

### Added — Slice 06: Musical Context Sieve & Role-Scoped MCP/CLI Tools (`2026-12-10`)
- Locked all 18 role-scoped MCP/CLI tool schemas (`McpToolId`, Draft 2020-12 JSON Schema via `schemars`), `MusicalContextSieve` (`<= 400` tokens, `< 5ms` on 32-track projects), `ActionPill`, `QuickChoicePrompt`, and `MusicalDiffSummary` in `crates/isor-protocol`.
- Implemented 4-socket authoritative `McpSocketCluster` (`rmcp` over Unix Domain Sockets `<= 80` bytes), `PreviewFileGuard` staging in `.isor-cache/preview/`, stateless `isor-cli` (`list-tools`, `call`), A/B slot transport isolation (`OriginalA` vs `PreviewB`), and initial Zone 4 `CrewChatDockView` (`ActionPillCard`, `QuickChoiceCard`, sticky `MusicalDiffBar`).

### Added — Slice 05: Audio Import, GPU Waveform Mipmaps & Multi-Format Export (`2026-12-08`)
- Added `.wav`/`.flac`/`.mp3` decoding (`symphonia`), high-quality offline resampling (`rubato`), `SHA-256` content-addressed `assets/` storage, 4-level `WaveformMipmap` GPU rendering, zero-allocation RT audio clip playback, SMF Format 0/1 MIDI import/export (`midly`), and non-blocking Master WAV/24-bit FLAC (`flacenc`)/phase-accurate Stems export (`Cmd+Shift+E`) over a 3-lane workspace dispatcher.

### Added — Slice 04: Built-in Core Rack & 120Hz Mixer Console (`2026-12-08`)
- Implemented 4 built-in instruments (`IsorDrum`, `IsorKeys` `.sfz` subset, `IsorPoly` 16-voice synth, `IsorLoop`), 5 built-in effects (`ParametricEq4`, `SidechainComp`, `TapeSaturator`, `ChorusDelay`, `LushReverb`), acyclic sidechain routing, atomic `racks/*.rack.toml` persistence, 8-Knob Smart Macro Rack, 120Hz lock-free Mixer Console, and `crates/isor-app` boot wiring.

### Added — Slice 03: Lock-Free CoreAudio Engine & 120Hz Transport (`2026-12-07`)
- Implemented zero-allocation `CompiledGraph` audio callback (`cpal` CoreAudio + headless fallback, `midir` CoreMIDI, `rtrb` telemetry/garbage return queues, 64-sample A/B graph crossfade) verified under `assert_no_alloc`, paired with Zone 1 Transport Bar, `Cmd+K` computer MIDI keyboard, and zero-`cx.notify()` 120Hz playhead/meter painting.

### Added — Slice 02: `IsorScore v1` Symbolic Compiler & Scale-Locked Piano Roll (`2026-12-05`)
- Implemented deterministic 960 PPQ `IsorScore v1` parser/compiler (`grid`, `voicing`, `notes`, scale-lock diagnostics, groove templates + `ChaCha8` humanizer) and interactive GPUI Song-Block Ruler, Chord Track, and Scale-Locked Piano Roll.

### Added — Slice 01: `.isor/` Session Store, Undo/Redo & 4-Zone GPUI Shell (`2026-12-04`)
- Implemented immutable `Arc` `SessionState`, `Undo/Redo` stack, `PreviewRevision` A/B branching, atomic `<name>.isor/` TOML persistence, `isor-ui-kit` Dark Metal controls, and the single-window 4-zone GPUI workspace shell.

### Added — Slice 00: 14-Crate Workspace Bootstrap & Core Contracts (`2026-12-02`)
- Bootstrapped the strict acyclic workspace DAG (`isor-core`, `isor-protocol`, backend runtime crates, GPUI desktop UI crates, and `isor-app` binary entrypoint) with deterministic musical time/pitch primitives and `scripts/repo-gate.sh`.
