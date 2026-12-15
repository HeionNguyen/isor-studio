# 05 — Lộ trình 13 Vertical Slices Kiến trúc (`Slice 00` – `Slice 12`)

Tài liệu này chia nhỏ quá trình xây dựng `isor-studio` (từ nền móng workspace đến hoàn tất MVP trên macOS) thành **13 lát cắt dọc (`Slice 00` – `Slice 12`)**. Mỗi lát cắt đi trọn qua các tầng kiến trúc độc lập:
`Shared Contracts (isor-core, isor-protocol)` -> `Backend & Audio Runtime` + `GPUI Desktop UI` -> `Application Integration & Deterministic Gates`.

---

## Giai đoạn M0 — Khởi tạo Nền móng Workspace & Hợp đồng Lõi

### `Slice 00` (`feat/workspace-bootstrap`) — Khung 14 Crates & Hợp đồng Cốt lõi
- **Tầng Kiến trúc (`crates/isor-core`, `crates/isor-protocol`):**
  - Tạo gốc `Cargo.toml` với `[workspace.members]` đủ 14 crates đúng DAG trong [`AGENTS.md`](../AGENTS.md), khóa phiên bản `[workspace.dependencies]` (`gpui`, `cpal`, `midir`, `rtrb`, `symphonia`, `rubato`, `fundsp`, `rusqlite`, `serde`, `toml`, `thiserror`, `tokio`, `async-channel`, `assert_no_alloc`).
  - Cài đặt đầy đủ kiểu dữ liệu nền tảng trong `crates/isor-core` (`Tick`, `BarBeat`, `SamplePos`, `TempoMap`, `Pitch`, `Scale`, `TrackId`, `RevisionId`) kèm unit tests chuyển đổi thời gian chính xác tuyệt đối.
  - Định nghĩa khung trait `StudioBackendHandle`, `RealtimeTelemetryReader`, `SessionViewSnapshot` và `MockStudioBackend` cơ sở trong `crates/isor-protocol`.
- **Cổng nghiệm thu:** `cargo clippy --workspace --all-targets --locked -- -D warnings` và `cargo test --workspace --locked` xanh 100%; phân vùng DAG khớp [`AGENTS.md`](../AGENTS.md).

---

## Giai đoạn M1 — Core DAW Skeleton & Built-in Sound (Chạy Độc lập Chưa Cần AI)

### `Slice 01` (`feat/isor-session-and-shell`) — Lưu trữ `.isor/`, Undo/Redo & Khung 4 Vùng GPUI
- **Shared Contracts (`isor-protocol`):** Khóa `ProjectCommand` (CRUD Track, Section, Chord, Undo/Redo, A/B Slot) và cấu trúc TOML DTOs.
- **Backend & Audio Runtime (`isor-session`):** Cây trạng thái bất biến `Arc`, ngăn xếp `Undo/Redo`, nhánh `PreviewRevision`, đọc/ghi nguyên tử thư mục `<name>.isor/` (`session.toml`, `mixer.toml`).
- **GPUI Desktop UI (`isor-ui-kit`, `isor-workspace`):** Hệ thống bảng màu phòng thu tối (Dark Metal Theme), các điều khiển cơ bản (Button, Knob, Fader, Meter) và khung bố cục **1 cửa sổ 4 vùng** kèm phím tắt `Space`, `Cmd+Z`, `Cmd+E`, `Cmd+J` kiểm thử qua `#[gpui::test]`.
- **Cổng nghiệm thu:** Test round-trip đọc/ghi `.isor/` không sai lệch byte; `#[gpui::test]` xác minh đóng/mở ngăn kéo và hoàn tác trạng thái.

### `Slice 02` (`feat/isor-score-compiler`) — Trình Biên dịch `IsorScore v1` & Piano Roll GPUI
- **Shared Contracts (`isor-protocol`):** Khóa AST trung gian `CompiledMidiClip`, `ScoreDiagnostic` và các thao tác sửa nốt.
- **Backend & Audio Runtime (`isor-score`, `isor-session`):** Bộ phân tích cú pháp 3 chế độ (`grid`, `voicing`, `notes`), kiểm tra `Scale-Lock`, và bộ tạo *Groove + ChaCha8 Humanizer* ra xung `960 PPQ`.
- **GPUI Desktop UI (`isor-timeline-ui`):** Hiển thị **Song-Block Ruler**, **Chord Track**, các MIDI Clip trên Timeline và tab **Scale-Locked Piano Roll** (vẽ/kéo/xóa nốt, cột Velocity).
- **Cổng nghiệm thu:** Cùng một `seed` sinh ra luồng MIDI giống hệt 100%; lỗi cú pháp trả về đúng dòng/cột; Piano Roll vượt qua bộ test tương tác headless.

### `Slice 03` (`feat/rt-engine-and-transport`) — Đồ thị `CoreAudio` Không Khóa & Đồng bộ Playhead 120Hz
- **Shared Contracts (`isor-protocol`):** Khóa giao thức `EngineTelemetrySnapshot` và sự kiện MIDI thời gian thực.
- **Backend & Audio Runtime (`isor-engine`, `isor-session`):** Bộ biên dịch `CompiledGraph` + luồng thu gom rác nền + đầu ra `CoreAudio` (`cpal`) + đầu vào `CoreMIDI` (`midir`) + chế độ `OfflineBounce` kèm chốt chặn `assert_no_alloc`; tích hợp bộ tạo âm cơ bản và vi chuyển mượt `64-sample crossfade` khi đổi đồ thị A/B.
- **GPUI Desktop UI (`isor-timeline-ui`, `isor-workspace`):** Thanh **Zone 1 Transport Bar** hoạt động thật, chế độ đàn bàn phím chữ Mac (`Cmd+K`), và lớp phủ **Playhead + Peak Meters** đọc trực tiếp `AtomicU64` không gây giật cây `Entity`.
- **Cổng nghiệm thu:** Bài test `OfflineBounce` bọc `assert_no_alloc` xanh tuyệt đối (`0` cấp phát heap); kiểm tra vi chuyển đồ thị A/B không có gai biên độ (*discontinuity spike*).

### `Slice 04` (`feat/builtin-core-rack`) — Bộ 4 Nhạc cụ + 5 FX Nội bộ & Bàn trộn Mixer
- **Shared Contracts (`isor-protocol`):** Khóa lược đồ tham số `CoreRackSpec`, `MacroBinding` và định tuyến `Sidechain`.
- **Backend & Audio Runtime (`isor-engine`, `isor-session`):** Cài đặt 4 nhạc cụ (`IsorDrum` có choke group, `IsorKeys` đọc tập con `.sfz`, `IsorPoly` 16-voice, `IsorLoop`) và 5 FX (`ParametricEq4`, `SidechainComp`, `TapeSaturator`, `ChorusDelay`, `LushReverb`) cùng lưu trữ nguyên tử `racks/*.rack.toml`.
- **GPUI Desktop UI (`isor-mixer-ui`, `isor-workspace`):** Tab **8-Knob Smart Macro Rack & Device Chain** và tab **Mixer Console** (Faders, Pan, Mute/Solo, chọn nguồn Sidechain, đồng hồ 120Hz lock-free).
- **Application Entrypoint (`isor-app`):** Nối dây mỏng `crates/isor-app` để bản dựng macOS đầu tiên mở lên phát được bản nhạc mẫu đầy đủ âm sắc.
- **Cổng nghiệm thu:** Mọi thiết bị Core Rack vượt qua bài test `assert_no_alloc` + kiểm tra không sinh giá trị `NaN`/`Inf` khi vặn cực đại tham số.

### `Slice 05` (`feat/audio-import-waveforms-export`) — Nhập Audio, Waveform Mipmaps & Xuất WAV/FLAC/Stems/MIDI
- **Shared Contracts (`isor-protocol`):** Khóa tiến trình `ImportJob`, `ExportJob`, và cấu trúc `WaveformMipmap` chia sẻ qua `Arc`.
- **Backend & Audio Runtime (`isor-session`, `isor-engine`):** Giải mã `.wav`/`.flac`/`.mp3` (`symphonia`) + lấy mẫu lại (`rubato`) vào `assets/sha256-*`; sinh tháp Mipmap đa độ phân giải; nhập/xuất `.mid` (`midly`); xuất Offline Master WAV/FLAC và Multitrack Stems WAV.
- **GPUI Desktop UI (`isor-timeline-ui`, `isor-workspace`):** Kéo thả file âm thanh lên Timeline, vẽ sóng âm Mipmap bằng GPU mượt ở mọi mức zoom, và hộp thoại `Export` (`Cmd+Shift+E`) có thanh tiến trình.
- **Cổng nghiệm thu:** Xuất Offline một dự án 4 rãnh ra Stems rồi cộng lại khớp pha mẫu âm thanh với bản Master Bounce (`sai số < 1e-6`).

---

## Giai đoạn M2 — Đột phá Tầng Agentic (`Studio Crew` + `ACP` + `Musical Diff`)

### `Slice 06` (`feat/musical-sieve-and-mcp-tools`) — Bộ lọc `Musical Context Sieve` & Máy chủ `isor-mcp` / `isor-cli` *(Đã hoàn thành)*
- **Shared Contracts (`isor-protocol`):** Khóa toàn bộ 18 schema công cụ MCP/CLI phân quyền theo 4 vai trò (`McpToolId`, JSON Schema Draft 2020-12 qua `schemars`), DTO `MusicalContextSieve`, `ActionPill`, `QuickChoicePrompt` và `MusicalDiffSummary`.
- **Backend & Audio Runtime (`isor-harness`, `isor-cli`, `isor-session`, `isor-engine`):** Cài đặt bộ lọc tất định `Musical Context Sieve` (`<20ms`, `<= 400 tokens`), cụm 4 Unix Domain Socket `McpSocketCluster` (`RoleScopedMcpServer` trên `rmcp`) gắn cứng `authoritative_role` cùng `PreviewFileGuard` ghi nháp vào `.isor-cache/preview/`, cách ly biên dịch lại `bpm`/nhịp theo đúng `active_slot` trên `AudioEngine`, và nhị phân `isor-cli` (`list-tools`, `call`) giao tiếp qua Unix Domain Socket.
- **GPUI Desktop UI (`isor-chat-ui`, `isor-workspace`):** Khung **Zone 4 Studio Crew Chat Dock** (`CrewChatDockView`) tích hợp gợi ý `@bot`, các thẻ **Action Pills** tương tác (bấm vào thẻ dời vùng chọn/vòng lặp và con trỏ phát tới đúng ô nhịp), thẻ **Quick-Choice** không chặn và thanh **Sticky Musical Diff A/B Bar** (`A <-> B`, `Accept`, `Revert`).
- **Cổng nghiệm thu:** Đã vượt qua trọn bộ kiểm thử đơn vị, headless GPUI và E2E thực tế (`sieve_and_mcp_server`, `cli_and_mcp_socket_e2e`, `chat_dock_headless`, `musical_sieve_mcp_e2e`): xác nhận `@composer` bị từ chối tức thì nếu cố gọi tool của vai trò khác hoặc vượt rào `PreviewFileGuard`, đồng thời kiểm chứng chạy Sieve dự án 32 rãnh `< 5ms` và chuyển nhánh A/B mượt khi khác `bpm`/nhịp.

### `Slice 07` (`feat/acp-pool-and-studio-crew`) — Hồ Tiến trình `ACP` & Điều phối 4 Bot `Studio Crew` *(Đã hoàn thành)*
- **Shared Contracts (`isor-protocol`):** Khóa `ProviderKind::AcpCli`, `AcpHarnessKind` (`agy acp`, `codex`, `claude-code`), `AcpHarnessConfig`, `CrewRoutingMode` (`FastPath`, `ParallelCrew`, `DirectBypass`), `QuickChoiceReply`, máy trạng thái trực tiếp `CrewTurnEvent` và nâng cấp `CrewChatRequest` với `#[serde(try_from = "Raw...")]`, cùng các lệnh `SetAcpHarness`, `SelectQuickChoice`, `CancelCrewTurn` và sự kiện `BackendEvent::{CrewTurn, HarnessSelected}`.
- **Backend & Audio Runtime (`isor-harness`, `isor-cli`, `isor-session`):** Cài đặt `AcpCliProvider` trên `agent-client-protocol` (`v5.8.0`, `Send + 'static` `Client.v1()`, `ByteStreams` stdio, cô lập cứng `mcpServers: [isor-mcp-scoped]`), cầu nối hai chiều `isor-cli mcp-stdio` nối stdio với Unix Domain Socket phân quyền, hồ tiến trình `AcpSessionPool` (kiểm tra cứng 4 socket phân biệt theo vai trò, giữ ấm `@producer`, khởi chạy lười & thu hồi `idle_ttl` cho `@composer`/`@sound`/`@mixer`, quản lý nhóm tiến trình `ProcessGroupGuard` đảm bảo `0` tiến trình mồ côi), bộ phân tích bàn giao cột 1 `AST-Safe` (`parse_column1_handoffs`), bộ định tuyến 3 chế độ `CrewRouter` (*Fast-Path*, *Parallel Crew*, *Direct `@bot` 1-Hop*), cầu nối `RequestPermissionRequest` -> `QuickChoicePrompt` không chặn, backend hợp thành `StudioCrewBackend` (`CrewOrchestrator` phi chu trình `Weak` + RAII teardown) và nhị phân kiểm thử `mock-acp-agent`.
- **GPUI Desktop UI (`isor-chat-ui`, `isor-workspace`, `isor-app`):** Hoàn thiện **Zone 4 Studio Crew Dock** với menu thả xuống chọn CLI Harness, huy hiệu chế độ định tuyến, luồng hội thoại trực tiếp ghép mảnh `RoleMessageChunk` cùng trạng thái công cụ/bàn giao, nút hủy lượt không chặn, hộp gợi ý `@bot` ưu tiên `Escape` đóng popup trước khi nhả tiêu điểm khỏi ô chat, và thẻ lựa chọn nhanh `Quick-Choice Chips` khử trùng lặp sự kiện kép & lọc bỏ sự kiện muộn của lượt đã hủy; nối dây `StudioCrewBackend` vào `crates/isor-app/src/main.rs` (`147L <= 150L`).
- **Cổng nghiệm thu:** Đã vượt qua trọn bộ `186/186` bài kiểm thử toàn workspace (`crew_contracts`, `mcp_stdio_bridge`, `acp_pool_and_crew`, `acp_crew_session_integration`, `crew_dock_slice07_headless`, `workspace_crew_chat_and_diff`, `acp_studio_crew_e2e`): kiểm chứng thực tế với tiến trình con `mock-acp-agent` trọn chu trình `@producer` -> song song `@composer` + `@sound` -> `@mixer` -> `AcceptPreview` và `RevertPreview` sạch 100%, chuyển đổi CLI Harness và xác nhận `0` tiến trình con/cháu mồ côi (`ESRCH`) cả khi gọi `shutdown()` tường minh lẫn khi `Drop` trực tiếp.

### `Slice 08` (`feat/acoustic-analyzer-closed-loop`) — Đôi tai Kiểm định Âm học Tự động cho `@mixer` *(Đã hoàn thành)*
- **Shared Contracts (`isor-protocol`):** Khóa hằng số ngưỡng (`TRUE_PEAK_WARNING_THRESHOLD_DBTP = -0.3`, `LOW_END_MASKING_MIN_HZ = 40`, `LOW_END_MASKING_MAX_HZ = 160`), bí danh `AcousticReport`, `AcousticWarningSeverity`, `AcousticWarningKind`, `TrackAcousticWarning`, `PreviewAcousticUpdate` và mở rộng `TrackPeakMetric`, `LowEndMaskingAlert`, `AcousticMetricsReport`, `MusicalDiffSummary`, `MusicalDiffBarState` qua `#[serde(try_from = "Raw...")]` tương thích ngược (`#[serde(default)]`).
- **Backend & Audio Runtime (`isor-analysis`, `isor-session`, `isor-harness`):** Triển khai thuần Rust (0 crate ngoài mới, gỡ bỏ `fundsp`) đo độ to chuẩn ITU-R BS.1770-4 / EBU R128 (`LUFS` đa tần số `44.1/48/88.2/96 kHz` kèm gating `-70 LUFS` / `-10 LU`), True-Peak 4x oversampled 48-tap polyphase FIR, phát hiện chồng lấn dải trầm STFT/FFT Radix-2 (`40–160Hz`, lọc trừ Bus/Mute/HPF `>= 110Hz`/Sidechain `<= -1 dB`) và bộ tạo cảnh báo ưu tiên `build_sieve_acoustic_alerts`; lưu `PreviewAcousticUpdate` và bộ đệm `latest_acoustic_alerts` gắn chặt `revision_id` trong `SessionBackend`; ủy quyền trọn gói `analysis.bounce_metrics` về `isor-analysis` trong `spawn_blocking` có so sánh A/B và tự động chèn `[ACOUSTIC_ALERTS]` vào `Musical Context Sieve` trong `CrewRouter` cùng vòng sửa tự động `@mixer` trên `mock-acp-agent`.
- **GPUI Desktop UI (`isor-chat-ui`, `isor-mixer-ui`, `isor-workspace`, `isor-app`):** Hiển thị chênh lệch nội tuyến `Δ LUFS / Δ dBTP`, huy hiệu cảnh báo `CLIPPING / TRUE-PEAK (> -0.3 dBTP)` và `LOW-END MASKING (40-160Hz)` trên `MusicalDiffBar` (Zone 4) đồng bộ tức thời với huy hiệu `CLIP` / `LOW-END` từng rãnh và `TP!` / `CLIP` trên Master Strip của `MixerConsoleView` (Zone 3) với `0` lần gọi `cx.notify()` ở 120Hz.
- **Cổng nghiệm thu:** Đã vượt qua trọn bộ `212/212` bài kiểm thử toàn workspace (`acoustic_calibration`, `preview_and_mcp_session_integration`, `acoustic_closed_loop`, `chat_dock_headless`, `mixer_and_macro_rack`, `workspace_crew_chat_and_diff`, `acoustic_analyzer_closed_loop_e2e`): xác nhận hiệu chuẩn EBU R128 trên `44.1/48/88.2/96 kHz`, đỉnh liên mẫu `fs/4` 45° chuẩn xác trong `0.0007 dB`, phát hiện chính xác hai sóng sin `60Hz` đè nhau (không báo giả khi có HPF/Sidechain/Mute/Bus), tự động chèn `[ACOUSTIC_ALERTS]` trong `<= 400 tokens` / `< 5ms` (32 rãnh), đồng bộ xóa huy hiệu Zone 3 + Zone 4 khi sửa lỗi, `AcceptPreview` hoặc `RevertPreview` với `0` tiến trình mồ côi (`ESRCH`).

---

## Giai đoạn M3 — Hệ sinh thái Mở rộng (`Catalog` + `CLAP/VST3 Sandbox`)

### `Slice 09` (`feat/semantic-sample-catalog`) — Lập chỉ mục Kho Sample Cục bộ (`SQLite FTS5`) *(Đã hoàn thành)*
- **Shared Contracts (`isor-protocol`):** Khóa mô-đun `catalog.rs` (`DRUM_PAD_COUNT = 16`, `SampleCategory` chuẩn hóa khóa wire `"hihat"` kèm bí danh `"hi_hat"`, `SpectralBrightness`, `SampleFolderSpec`, `CatalogIndexStatus`, `SampleCatalogState`, `SampleCatalogQuery`, `SampleSearchResponse`, `SampleAuditionState`, `DrumPadBinding`, `SampleDragPayload`), mở rộng trường âm học tương thích ngược cho `SampleSearchMatch` (`SampleMatch`), bổ sung `drum_pad_samples` / `[[instrument.drum_pads]]` trên `RackInstrumentSpec` & `InstrumentTomlDto`, thêm 8 `ProjectCommand` + 3 `BackendEvent` + phương thức audition trên `EngineBridge` và phủ đầy đủ trên `MockStudioBackend`.
- **Backend & Audio Runtime (`isor-catalog`, `isor-engine`, `isor-session`, `isor-harness`):** Triển khai `SampleCatalogDb` trên `rusqlite = "0.43.0"` (`WAL` + `NORMAL` + `foreign_keys = ON` + `busy_timeout` an toàn, bảng `folders`/`samples`/`samples_fts` đồng bộ trigger kèm khung `plugins`/`plugin_params` cho Slice 10), bộ trích xuất âm học thuần Rust (`symphonia`, `SHA-256`, `LUFS` từ `isor-analysis`, độ sáng phổ tần, hệ số đỉnh stereo, BPM, cao độ gốc, tự phân loại & gắn thẻ), trình quét nền đa luồng gia tăng `SampleIndexer` có hủy hợp tác và chống xung đột FK WAL, bộ truy vấn `bm25()` + lọc BPM/Key (`sanitize_fts5_query`); bổ sung ghi đè PCM 16 pad `IsorDrum` và kênh nghe thử 1-shot không khóa qua `rtrb` + thu gom rác `RetiredAuditionBuffer` trên `isor-engine` (`0` cấp phát RT); nối dây lưu trữ `.rack.toml` / Undo-Redo / A/B Preview / watermark thứ tự audition trên `isor-session`; chia sẻ trực tiếp `SampleCatalogDb` vào `McpCatalogStore` (độc quyền `@sound` trên cụm 4 socket UDS) và điều phối quét/tìm kiếm bất đồng bộ có hàng rào thứ tự truy vấn & hủy gọn không để lại luồng/tiến trình mồ côi trong `StudioCrewBackend`.
- **GPUI Desktop UI (`isor-chat-ui`, `isor-mixer-ui`, `isor-workspace`, `isor-app`):** Bổ sung lưới 16 pad `IsorDrum` (4x4, MIDI `36..=51`) gọn trong ngăn kéo Zone 3 có cuộn dọc khi hẹp, hỗ trợ kéo thả `SampleDragPayload`, nghe thử và khôi phục pad mặc định (`isor-mixer-ui`, `0` `cx.notify()` ở 120Hz); hoàn thiện bảng **Sample Browser & Folder Manager** (nút `[Samples]` trên Zone 1, `ToggleSampleBrowser` giữ ưu tiên đóng lớp bằng `Escape` & khôi phục tiêu điểm) với quản lý thư mục, quét lại có nút `Cancel`, tìm kiếm FTS5 thời gian thực + bộ lọc `SampleCategory`, huy hiệu `BPM`/`Key`/`LUFS`/`Bright|Warm|Dark`, nghe thử nhanh và gán trực tiếp vào pad `IsorDrum` (`isor-workspace`, giữ `crates/isor-app/src/main.rs` ở `147L <= 150L`).
- **Cổng nghiệm thu:** Đã vượt qua trọn bộ `259/259` bài kiểm thử toàn workspace và bản dựng Release (`catalog_contracts`, `catalog_sqlite_fts5`, `core_rack_dsp_and_sidechain`, `rt_no_alloc`, `core_rack_session_integration`, `sieve_and_mcp_server`, `acp_pool_and_crew`, `mixer_and_macro_rack`, `workspace_sample_browser`, `semantic_sample_catalog_e2e`): xác nhận truy vấn FTS5 trên tập `10.000` bản ghi trả về Top-8 trong `< 5ms`, cách ly tuyệt đối công cụ `catalog.search_samples` theo vai trò `@sound` qua Unix Domain Socket, lưu/nạp vòng tròn `[[instrument.drum_pads]]`, kiểm chứng `OfflineBounce` bọc `assert_no_alloc` (`0` cấp phát heap, `0` `NaN`/`Inf`) và tắt `StudioCrewBackend` với `0` luồng/tiến trình mồ côi.

### `Slice 10` (`feat/clap-out-of-process-sandbox`) — Sandbox Tiến trình Rời cho Plugin `CLAP` (`clack-host`)
- **Shared Contracts (`isor-protocol`):** Khóa giao thức điều khiển Plugin Host, `PluginDescriptor` và trạng thái lỗi `PluginFault`.
- **Backend & Audio Runtime (`isor-plugin-host`, `isor-plugin-bridge`, `isor-engine`, `isor-catalog`):** Quét thư mục `/Library/Audio/Plug-Ins/CLAP` & `~/Library/Audio/Plug-Ins/CLAP`; thiết lập vòng đệm âm thanh Shared Memory (`shm_open` + `mmap`); tích hợp `clack-host` trong tiến trình con; cơ chế tự động Dry-Bypass khi tiến trình con bị `SIGSEGV`/timeout và tính bù trễ `PDC`.
- **GPUI Desktop UI (`isor-mixer-ui`):** Hộp chọn nạp plugin `CLAP` vào rãnh, tự động đồng bộ 8 núm Macro, nút `[Open Plugin Window]` mở cửa sổ nổi macOS và nút `[Reload]` khi plugin crash.
- **Cổng nghiệm thu:** Bài test cố tình kích hoạt `std::process::abort()` trong một plugin giả lập bên trong `isor-plugin-bridge` chứng minh `isor-engine` không rơi 1 khung mẫu âm thanh nào và khôi phục lại plugin thành công sau khi bấm `Reload`.

### `Slice 11` (`feat/vst3-hosting-and-automation`) — Mở rộng Hỗ trợ `VST3` & Đường cong Automation
- **Shared Contracts (`isor-protocol`):** Khóa kiểu dữ liệu `AutomationLane` và mở rộng định danh `PluginFormat::Vst3`.
- **Backend & Audio Runtime (`isor-plugin-bridge`, `isor-session`, `isor-engine`):** Bổ sung backend nạp `.vst3` vào chung kiến trúc `isor-plugin-bridge`; cài đặt nội suy mẫu chính xác cho các đường cong `Automation` của cả Mixer lẫn tham số Plugin/Macro.
- **GPUI Desktop UI (`isor-timeline-ui`):** Lớp vẽ và chỉnh sửa điểm neo đường cong `Automation` trực tiếp trên các rãnh của Timeline.
- **Cổng nghiệm thu:** Quét, nạp, tự động hóa tham số và đóng gói trạng thái dự án `.isor/` với plugin VST3 giả lập vượt qua toàn bộ bài test headless.

### `Slice 12` (`feat/starter-pack-and-onboarding-polish`) — Đóng gói `.app` macOS, Starter Pack & Trải nghiệm 3 Phút Đầu
- **Shared Contracts & Packaging:** Khóa kịch bản đóng gói `isor-studio.app` (chứa cả `isor-studio`, `isor-plugin-bridge`, `isor-cli` và thư mục `Resources/starter-pack/`).
- **Backend & Audio Runtime (`isor-session`, `isor-harness`):** Tích hợp tự động dò tìm đường dẫn các CLI Harness (`agy`, `codex`, `claude`) đã cài trên máy Mac, kiểm tra phiên bản (`agy >= 1.5.15`), và tạo sẵn 3 dự án mẫu đa thể loại (Lo-Fi R&B, Synthwave, Indie Pop).
- **GPUI Desktop UI (`isor-workspace`, `isor-chat-ui`):** Màn hình chào mừng 1 bước (*Welcome Check*: xác nhận thiết bị `CoreAudio`, chọn CLI Harness mặc định, nút bấm tạo bài hát đầu tiên với gợi ý mẫu).
- **Cổng nghiệm thu:** Toàn bộ workspace vượt qua `./scripts/repo-gate.sh`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, và `cargo test --workspace --locked` với `0` cảnh báo; đóng gói thành công bundle `isor-studio.app` hoàn chỉnh trên macOS.
