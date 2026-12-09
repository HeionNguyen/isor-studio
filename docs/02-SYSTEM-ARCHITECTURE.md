# 02 — Kiến trúc Hệ thống, Hợp đồng Crate & Real-Time Audio Engine

## 1. Bản đồ 14 Crates Không Chu trình (Strict DAG)

Toàn bộ workspace `isor-studio` tuân thủ kiến trúc phân tầng không chu trình (Strict DAG — xem [`AGENTS.md`](../AGENTS.md)):

```mermaid
flowchart TB
    subgraph Shared["<shared-crates> (Shared Core & Protocol)"]
        C1["isor-core\nTime (Tick/BarBeat/Sample), Pitch/Scale, IDs, Error"]
        C2["isor-protocol\nSessionSnapshot, ProjectCommand, Telemetry, Crew Events, Traits"]
    end

    subgraph Backend["<backend-crates> (Backend & Audio Runtime — 0 GPUI Dep)"]
        B1["isor-score\nIsorScore DSL Parser, Music Theory, Groove/Humanizer -> MIDI"]
        B2["isor-session\nImmutable Arc Store, Undo/Redo, A/B Preview, .isor Folder I/O"]
        B3["isor-plugin-host\nCLAP/VST3 Scanner, Shm Master Ring, Crash Watchdog"]
        B4["isor-plugin-bridge\nChild Worker Binary: clack-host, vst3, Floating NSWindow"]
        B5["isor-engine\nCoreAudio RT Graph, CoreMIDI, 4-Inst/5-FX Core Rack, Offline Bounce"]
        B6["isor-catalog\nSQLite WAL + FTS5 Local Sample & Plugin Semantic Indexer"]
        B7["isor-analysis\nEBU R128 LUFS, True-Peak, FFT Spectrum & Low-End Masking"]
        B8["isor-harness\nACP Process Pool, 4-Bot Router, Musical Sieve, Embedded rmcp"]
        B9["isor-cli\nStateless Unix-Socket CLI Client for Shell-First ACP Agents"]
    end

    subgraph UI["<ui-crates> (GPUI Desktop UI — 0 Audio/Plugin/DB Dep)"]
        U1["isor-ui-kit\nMetal Theme, Rotary Knobs, Faders, Peak Meters, Pill Cards"]
        U2["isor-timeline-ui\nSong-Block Ruler, Chord Track, Waveform Mipmap & Piano Roll Elements"]
        U3["isor-mixer-ui\n8-Knob Smart Macro Rack, Device Strip, Mixer Console"]
        U4["isor-chat-ui\nStudio Crew Chat View, @Bot Autocomplete, Musical Diff A/B Bar"]
        U5["isor-workspace\nSingle-Window 4-Zone Shell, Keybindings, Background Bridges"]
    end

    subgraph Glue["<binary-glue> (Thin macOS Entrypoint)"]
        App["isor-app\nThin macOS Entrypoint Wiring Backend Runtime <-> GPUI App"]
    end

    C1 --> C2
    C2 --> B1 & B2 & B3 & B4 & B5 & B6 & B7 & B8 & B9
    B1 --> B2
    B3 --> B5
    B2 & B5 & B6 & B7 --> B8
    C2 --> U1
    U1 --> U2 & U3 & U4
    U2 & U3 & U4 --> U5
    B8 & U5 --> App
```

### Quy tắc Cắt Phụ thuộc Cốt lõi
- `isor-plugin-bridge` biên dịch thành một binary độc lập đi kèm trong `.app/Contents/MacOS/isor-plugin-bridge`, giao tiếp với `isor-plugin-host` qua vùng nhớ chia sẻ POSIX (`shm_open` + `mmap`) và Unix Domain Socket điều khiển.
- Mọi crate trong nhóm `<backend-crates>` phải chạy qua `cargo test` và `cargo clippy` trên môi trường máy chủ CI không có màn hình và không có thiết bị âm thanh vật lý.
- Mọi crate trong nhóm `<ui-crates>` chỉ nhìn thấy `isor-core` và `isor-protocol`, cho phép viết kiểm thử `#[gpui::test]` độc lập 100% bằng `MockStudioBackend`.

---

## 2. Hợp đồng Giao tiếp Trung tâm (`crates/isor-protocol`)

Tầng hợp đồng trung tâm định nghĩa toàn bộ các cấu trúc dữ liệu bất biến và kênh giao tiếp giữa Backend và GPUI tại `isor-protocol`:

```rust
// Mẫu kiến trúc cốt lõi trong crates/isor-protocol/src/lib.rs

/// Con trỏ bất biến chia sẻ cấu trúc (clone O(1)) gửi từ Backend sang GPUI.
#[derive(Clone, Debug)]
pub struct SessionViewSnapshot {
    pub revision_id: RevisionId,
    pub active_ab_slot: AbSlot, // AbSlot::OriginalA | AbSlot::PreviewB
    pub has_pending_preview: bool,
    pub transport: TransportMeta, // BPM, TimeSig, KeyScaleLock, LoopRange
    pub sections: Arc<[SongSection]>,
    pub chords: Arc<[ChordEvent]>,
    pub tracks: Arc<[Arc<TrackSnapshot>]>,
    pub pending_diff: Option<Arc<MusicalDiffSummary>>,
}

/// Kênh đo lường tần số cao KHÔNG khóa (đọc trực tiếp trong hàm paint của GPUI Element).
pub trait RealtimeTelemetryReader: Send + Sync + 'static {
    fn playhead_samples(&self) -> u64; // Đọc từ AtomicU64 (Ordering::Relaxed)
    fn sample_rate(&self) -> u32;
    fn read_track_meters(&self, out: &mut [StereoPeakRms]); // Đọc snapshot mới nhất không cấp phát
    fn rt_cpu_load_permille(&self) -> u16;
}

/// Giao diện bất đồng bộ duy nhất để GPUI gửi lệnh xuống tầng Backend trên background_executor.
pub trait StudioBackendHandle: Clone + Send + Sync + 'static {
    fn telemetry(&self) -> Arc<dyn RealtimeTelemetryReader>;
    fn send_command(&self, cmd: ProjectCommand) -> Result<(), ProtocolError>;
    fn submit_chat_turn(&self, req: CrewChatRequest) -> Result<TurnId, ProtocolError>;
    fn subscribe_events(&self) -> async_channel::Receiver<BackendEvent>;
}
```

---

## 3. Mặt phẳng Điều khiển Bất biến & A/B Branching (`crates/isor-session`)

1. **Structural Sharing & O(1) Undo/Redo:**
   - Trạng thái bài hát (`SessionState`) lưu danh sách `Arc<TrackState>`, trong đó mỗi `TrackState` lưu `Arc<ScoreClip>`, `Arc<RackSpec>`, `Arc<WaveformMipmap>` và `MixerStripSpec`.
   - Khi người dùng kéo 1 nốt MIDI trên Track 2, chỉ `TrackState` của Track 2 được tạo bản sao `Arc` mới; toàn bộ dữ liệu âm thanh và các rãnh khác giữ nguyên vùng nhớ.
   - Ngăn xếp `undo_stack: Vec<SessionState>` và `redo_stack: Vec<SessionState>` tốn vài kilobyte cho hàng trăm bước lịch sử.
2. **Cơ chế Nhánh Xem trước Tức thì cho AI (`Atomic A/B Preview`):**
   - Khi một lượt hội thoại trong `Studio Crew` bắt đầu sửa bài nhạc, `isor-session` nhân bản con trỏ `base_state: SessionState` thành `preview_state: SessionState`.
   - Toàn bộ các lệnh MCP/CLI từ `@producer`, `@composer`, `@sound`, `@mixer` chỉ tác động lên `preview_state` (ghi nháp vào `.isor-cache/preview/`).
   - Bộ biên dịch đồ thị biên dịch song song cả `Graph_A` (bản gốc) và `Graph_B` (bản AI sửa). Khi `PreviewB` thay đổi `bpm` hoặc số chỉ nhịp độc lập với `OriginalA`, `SessionBackend::execute_engine_sync` tuần tự hóa nghiêm ngặt theo thứ tự `sync_session_graphs` -> `set_active_ab_slot` -> `apply_transport`, và `AudioEngine::apply_transport` chỉ biên dịch lại bộ nhớ đệm của đúng `active_slot` (giữ nguyên `Graph_A` khi đang ở `PreviewB` và đồng bộ lại dải `LoopRange` mỗi khi chuyển nhánh). Khi người dùng bấm gạt `A <-> B` (`Option + Tab`), luồng Audio thực hiện **vi chuyển mượt đẳng năng lượng (`64-sample equal-power crossfade`, `~1.3ms` ở `48kHz`)** giữa 2 đồ thị mà không dừng nhạc hay phát sinh tiếng *click*!
   - Khi bấm `Accept`: đẩy `base_state` vào `undo_stack`, thăng cấp `preview_state` thành trạng thái chính và tuần tự hóa nguyên tử (atomic write-temp-then-rename) ra các file `.toml`/`.score` trong `<name>.isor/`.

---

## 4. Mặt phẳng Real-Time Audio & Built-in Core Rack (`crates/isor-engine`)

### 4.1. Kiến trúc Đồ thị Không Khóa (`Zero-Alloc Lock-Free Audio Graph`)
- **Audio Output:** Kết nối `CoreAudio` trên macOS qua `cpal` (mặc định `48.000 Hz`, kích thước buffer thích ứng `128` – `512` frames).
- **Live MIDI Input:** Đọc sự kiện từ `CoreMIDI` (`midir`) và bàn phím máy tính đẩy thẳng vào hàng đợi vòng `rtrb::Producer<TimestampedMidiEvent>` sang luồng Audio để người dùng đánh đàn giám sát trực tiếp với độ trễ `< 8ms`.
- **Biên dịch & Thu gom Rác Đồ thị:**
  1. Trên luồng điều khiển (non-RT): `GraphCompiler` sắp xếp thứ tự topo các Node (Tracks -> Send Buses -> Sidechain Taps -> Master Bus), cấp phát sẵn toàn bộ bộ đệm trung gian cố định (`AudioBlockArena`) và chèn các dòng trễ bù **PDC (Plugin Delay Compensation)** khớp theo độ trễ lớn nhất của chuỗi plugin.
  2. Đẩy `Box<CompiledGraph>` sang luồng Audio qua `rtrb`.
  3. Trên luồng Audio Callback: Nhận đồ thị mới, trỏ tham chiếu hoạt động sang đồ thị mới và đẩy `Box<CompiledGraph>` cũ vào `garbage_tx: rtrb::Producer<RetiredResource>` để một luồng dọn rác nền gọi `drop()` an toàn ngoài callback.
- **Chốt chặn Kiểm thử `assert_no_alloc`:** Mọi bài test của `isor-engine` bọc vòng lặp `process_block()` trong `assert_no_alloc::assert_no_alloc(|| ...)` để cam đoan `0` cấp phát bộ nhớ động.

### 4.2. Đặc tả Bộ `Built-in Core Rack` (4 Nhạc cụ + 5 Hiệu ứng)
Viết thuần bằng Rust an toàn thời gian thực (tận dụng các khối toán học lọc số từ `fundsp` / `rubato` được tiền cấp phát bộ nhớ):

| Mã Thiết bị | Phân loại | Khả năng DSP Cốt lõi cho MVP |
| :--- | :--- | :--- |
| **`core.inst.drum`** (`IsorDrum`) | Nhạc cụ | 16 Pad mẫu âm thanh; hỗ trợ `choke_group` (đóng/mở hi-hat tự ngắt nhau), đường bao `Attack/Hold/Decay`, dịch cao độ `+-24 semitones`, lọc `LPF/HPF` và `Pan` riêng từng pad |
| **`core.inst.keys`** (`IsorKeys`) | Nhạc cụ | Trình phát Multi-Sample đọc tập con chuẩn mở **`.sfz`** (`<region>`, `lokey`/`hikey`, `lovel`/`hivel`, `pitch_keycenter`, `loop_mode`, `ampeg_*`) — mang lại tiếng Piano, Rhodes, Bass mộc, Strings chân thực |
| **`core.inst.poly`** (`IsorPoly`) | Nhạc cụ | Polysynth 16 phức điệu: 2 bộ dao động (Saw/Pulse/Triangle/Wavetable cơ bản + Sub-osc + Noise), bộ lọc cộng hưởng 24dB Ladder/SVF, 2 ADSR, 2 LFO đồng bộ BPM, chế độ Unison Detune |
| **`core.inst.loop`** (`IsorLoop`) | Nhạc cụ | Phát vòng lặp âm thanh khớp nhịp bài hát (time-stretch/pitch-preserve tiền xử lý hoặc nội suy mượt theo BPM), hỗ trợ điểm cắt đầu/cuối và fade chống nổ tiếng |
| **`core.fx.eq4`** | Hiệu ứng | Parametric EQ 4 dải (High-pass, Low-shelf, 2 Peaking Bell, High-shelf/Low-pass) dùng bộ lọc Biquad nối tiếp ổn định khi quét tần số |
| **`core.fx.comp`** | Hiệu ứng | Compressor nhận cả tín hiệu nội tại lẫn **kênh phụ `Sidechain` ngoài** (`Threshold`, `Ratio`, `Attack`, `Release`, `Knee`, `Makeup dB`, `Mix %`) |
| **`core.fx.sat`** | Hiệu ứng | Giả lập độ ấm băng từ / đèn điện tử (`Drive`, `Asymmetry`, `Tone`, `Output Trim`) kèm oversampling 2x khử răng cưa |
| **`core.fx.mod_delay`** | Hiệu ứng | Stereo Chorus kết hợp Ping-Pong Delay khóa theo nốt nhạc (`1/4`, `1/8D`, `1/16`) có lọc dải hồi tiếp (`Feedback Cut`) |
| **`core.fx.reverb`** | Hiệu ứng | Algorithmic Stereo Reverb (Feedback Delay Network 8 nhánh mượt mà: `Pre-Delay`, `Size`, `Decay`, `Damping`, `Width`, `Mix %`) |

---

## 5. Sandbox Cách ly Plugin `CLAP + VST3` (`isor-plugin-host` & `isor-plugin-bridge`)

```mermaid
sequenceDiagram
    participant RT as Luồng CoreAudio (isor-engine)
    participant Shm as POSIX Shared Memory (mmap)
    participant Bridge as Tiến trình Con (isor-plugin-bridge)
    participant UI as Cửa sổ Nổi macOS (NSWindow)

    RT->>Shm: Ghi khối Input f32 + Sự kiện MIDI/Param + Bật cờ Atomic Ready
    Shm->>Bridge: Đánh thức qua semaphore / futex nhẹ
    Bridge->>Bridge: Gọi CLAP (clack-host) hoặc VST3 process()
    alt Xử lý kịp trong hạn mức Buffer (< 2.0ms)
        Bridge->>Shm: Ghi khối Output f32 + Latency PDC + Báo Atomic Done
        Shm-->>RT: Đọc Output f32 trộn vào đồ thị
    else Plugin treo / Crash (SIGSEGV)
        RT->>RT: Hết hạn chờ ngắn -> Tự động Dry-Bypass (0 giật tiếng!)
        RT-->>UI: Đẩy cờ Atomic PluginFault -> Hiện nút [Reload Plugin] trên GPUI
    end
```

1. **Chiến lược Nhóm Tiến trình:** Mặc định chạy chế độ **1 tiến trình `isor-plugin-bridge` cho mỗi nhà cung cấp plugin (Per-Vendor Sandbox)** hoặc **Per-Plugin** đối với plugin bị đánh dấu kém ổn định — cân bằng giữa độ an toàn cách ly lỗi và chi phí chuyển ngữ cảnh CPU trên macOS.
2. **Tự động Ánh xạ 8 Núm Macro (`Smart Macro Binding`):** Khi nạp một plugin CLAP/VST3 mới, `isor-plugin-host` trích xuất danh sách tham số chuẩn hóa (`0.0..=1.0`) kèm tên/đơn vị thực (`Hz`, `dB`, `ms`) lưu vào `isor-catalog`, giúp bot `@sound` đọc hiểu và gán chính xác 8 núm Macro ngữ nghĩa mà không cần nhìn giao diện đồ họa của plugin.

---

## 6. Bộ Lập chỉ mục Cục bộ & Phân tích Âm học (`isor-catalog` & `isor-analysis`)

### 6.1. Cơ sở dữ liệu Ngữ nghĩa `isor-catalog` (SQLite WAL + FTS5)
Lưu tại `~/Library/Application Support/isor-studio/catalog.db`:
- **Bảng `samples` + `samples_fts`:** Lưu đường dẫn, mã băm `sha256`, thời lượng, `sample_rate`, ước lượng `bpm`, `root_midi_note`, `integrated_lufs`, `spectral_centroid_hz` (độ sáng/tối của tiếng), `crest_factor_db` (độ nảy transient để phân biệt trống gõ đanh hay pad mượt), và thẻ phân loại (`kick`, `snare`, `hihat`, `clap`, `bass`, `keys`, `loop`, `fx`).
- **Bảng `plugins` + `plugin_params`:** Lưu định danh `plugin_id` (`clap:...` / `vst3:...`), tên, hãng sản xuất, phân loại (`instrument` / `effect`), độ trễ mẫu mặc định và danh mục tham số tìm kiếm được bằng văn bản.

### 6.2. Báo cáo Kiểm định Âm học Đóng Vòng lặp (`isor-analysis`)
Khi `@mixer` yêu cầu kiểm tra đoạn nhạc (ví dụ ô nhịp `9..17`), hệ thống chạy kết xuất Offline tốc độ cao (`~50–100x` thời gian thực) và trả về cấu trúc `AcousticReport` gọn nhẹ:
- `integrated_lufs` & `short_term_max_lufs` (theo chuẩn EBU R128).
- `true_peak_dbtp` & `clipped_samples` (cảnh báo đỏ nếu `true_peak_dbtp > -0.3 dBTP`).
- `track_peaks_db`: Đỉnh âm lượng của từng rãnh riêng lẻ để phát hiện rãnh bị câm (`< -60 dB`) hoặc quá lớn.
- `low_end_masking_pairs`: So sánh năng lượng phổ FFT dải trầm (`40 Hz – 160 Hz`) theo từng khung thời gian giữa các rãnh (ví dụ cảnh báo `01_drums` và `03_sub_bass` chồng lấn mạnh khi chưa bật Sidechain hoặc cắt EQ).
