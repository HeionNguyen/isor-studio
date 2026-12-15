# `isor-studio` — Native macOS Agentic DAW

> **Local-First Symbolic & DSP Music Workstation powered by Rust, GPUI (`Metal`), `CoreAudio`, CLAP/VST3 & Multi-Agent ACP Harnesses.**
> Giấy phép: **GNU GPL v3.0 or later (`GPL-3.0-or-later`)**

---

## 1. Tầm nhìn Dự án

**`isor-studio`** là một **DAW Agent (Agentic Digital Audio Workstation)** chạy bản địa trên **macOS**, được thiết kế dành riêng cho **người dùng không chuyên và bán chuyên âm nhạc**.

Thay vì tạo ra một file âm thanh trộn sẵn kiểu "hộp đen" khó chỉnh sửa như các nền tảng AI đám mây (Suno AI), `isor-studio` sử dụng đội ngũ **4 AI Agent Phòng thu (`Studio Crew`: `@producer` · `@composer` · `@sound` · `@mixer`)** kết nối qua chuẩn mở **ACP (Agent Client Protocol)** để kiến tạo dự án âm nhạc **có cấu trúc thật** (Song Sections, Chord Track, MIDI có Groove/Humanize, Automation, Built-in Core Rack, cùng kho Sample cục bộ và plugin **CLAP / VST3** bên ngoài) — cho phép nghe thử đối chiếu **A/B Musical Diff** và chỉnh sửa linh hoạt từng nốt nhạc, từng nhạc cụ.

---

## 2. Đặc tính Cốt lõi (Khóa phạm vi MVP)

- **Glass-Box Symbolic + Local DSP:** AI sáng tác thông qua ngôn ngữ ký hiệu âm nhạc `IsorScore` (tự động áp dụng *Groove Templates*, *Micro-timing* và *Velocity Humanization* chống tiếng MIDI thô cứng), chạy 100% DSP cục bộ trên `CoreAudio` độ trễ thấp.
- **Built-in Core Rack (Mở App Có Tiếng Ngay):** Đóng gói sẵn 4 nhạc cụ nội bộ (`IsorDrum` 16-pad, `IsorKeys` multi-sampler hỗ trợ tập con `.sfz`, `IsorPoly` 16-voice synth, `IsorLoop` BPM player) và 5 hiệu ứng thiết yếu (`4-Band Parametric EQ`, `Sidechain Compressor`, `Tape Saturation`, `Chorus/Delay`, `Lush Reverb`) kèm gói *Starter Sample Pack*.
- **Khai thác CLAP & VST3 Cách ly An toàn:** Hosting plugin **CLAP** và **VST3** bên ngoài trong tiến trình sandbox riêng (`isor-plugin-bridge`) qua Shared Memory — plugin lỗi không bao giờ làm sập DAW.
- **Kiến trúc Multi-Agent `Studio Crew` ("1 Phòng Thu — 2 Chế độ Gọi"):**
  - *Chế độ Tự nhiên (cho người mới):* Chat bình thường không cần `@`, `@producer` tự xử lý nhanh (`<2s` Fast-Path) hoặc điều phối song song `@composer` + `@sound` và kiểm định âm học tự động qua `@mixer` (`isor-analysis` đo LUFS, True-Peak, xung đột dải tần).
  - *Chế độ Chuyên sâu (cho người bán chuyên):* Gõ trực tiếp `@composer`, `@sound`, `@mixer` (1-hop bypass) để tinh chỉnh tức thì từng khía cạnh.
- **BYO-Harness qua Chuẩn Mở `ACP`:** Tận dụng trực tiếp các CLI Harness mạnh nhất sẵn có trên máy người dùng (`antigravity-cli` / `agy acp`, `codex`, `claude-code`) kết hợp máy chủ `isor-mcp` và `isor-cli` nội bộ.
- **Định dạng Thư mục Mở `<name>.isor/`:** Lưu trữ dưới dạng thư mục văn bản thân thiện với Git và Diff (`session.toml`, `scores/*.score`, `racks/*.rack.toml`, `mixer.toml`, `assets/`), phân vùng quyền ghi độc lập cho từng bot không bao giờ xung đột.
- **Giao diện `GPUI` (`Metal` 120Hz) 1 Cửa sổ 4 Vùng:** Tối giản, mượt mà gồm *Top Transport Bar* · *Center Song-Block Linear Timeline* · *Bottom Piano Roll / 8-Knob Smart Macro Rack / Mixer* · *Right Studio Crew Chat & A/B Diff Dock*.

---

## 3. Kiến trúc & Bản đồ Tài liệu Kỹ thuật

| Tài liệu | Nội dung Chính |
| :--- | :--- |
| [`AGENTS.md`](AGENTS.md) | **Hiến pháp Kỹ thuật:** Phân vùng Crate DAG, bất biến `P0` cho Real-Time Audio & GPUI, quy tắc kiểm thử headless & an toàn kiểu dữ liệu |
| [`docs/01-PRODUCT-VISION-AND-UX.md`](docs/01-PRODUCT-VISION-AND-UX.md) | Định vị sản phẩm, ranh giới trong/ngoài MVP, thiết kế chi tiết cửa sổ 4 vùng GPUI và luồng UX A/B Musical Diff |
| [`docs/02-SYSTEM-ARCHITECTURE.md`](docs/02-SYSTEM-ARCHITECTURE.md) | Kiến trúc kỹ thuật 14 Crates, hợp đồng `isor-protocol`, đồ thị âm thanh `CoreAudio` không khóa, Core Rack & Sandbox CLAP/VST3 |
| [`docs/03-STUDIO-CREW-ACP-MCP-SPEC.md`](docs/03-STUDIO-CREW-ACP-MCP-SPEC.md) | Cơ chế điều phối 4 vai trò `Studio Crew`, quản lý tiến trình `ACP`, bộ lọc *Musical Context Sieve* (`<20ms`) và danh mục MCP/CLI Tools |
| [`docs/04-ISOR-FORMAT-AND-SCORE-DSL.md`](docs/04-ISOR-FORMAT-AND-SCORE-DSL.md) | Đặc tả cấu trúc thư mục `<name>.isor/`, ngữ pháp `IsorScore` v1, thuật toán Groove/Humanizer và luồng Xuất/Nhập WAV/FLAC/Stems/MIDI |
| [`docs/05-ARCHITECTURE-ROADMAP.md`](docs/05-ARCHITECTURE-ROADMAP.md) | Lộ trình 13 Vertical Slices kiến trúc (`Slice 00` -> `Slice 12`) và tiêu chí nghiệm thu kỹ thuật cho từng cột mốc |
| [`docs/06-DEVELOPMENT-GUIDE.md`](docs/06-DEVELOPMENT-GUIDE.md) | Hướng dẫn thiết lập môi trường biên dịch macOS (`sccache`, `cargo-nextest`), kiểm thử headless và quy trình kiểm định chất lượng |
| [`CHANGELOG.md`](CHANGELOG.md) | Nhật ký thay đổi kỹ thuật theo từng lát cắt kiến trúc (`Slice 00` – `Slice 09`) |

---

## 4. Tiến độ Triển khai & Chạy Thử (macOS)

- **Đã hoàn thành (`Slice 00` – `Slice 09`, `259/259` workspace tests xanh, hoàn tất M1, M2 & mở màn M3 — Kho Sample Ngữ nghĩa `SQLite WAL + FTS5`):**
  - Khung 14 crates chuẩn DAG (`isor-core`, `isor-protocol`), lưu trữ thư mục `<name>.isor/` kèm `Undo/Redo` & nhánh `Preview A/B` (`isor-session`), trình biên dịch `IsorScore v1` + Piano Roll (`isor-score`, `isor-timeline-ui`).
  - Đồ thị `CoreAudio`/`CoreMIDI` không cấp phát heap (`assert_no_alloc`) kèm trọn bộ **Built-in Core Rack** 4 nhạc cụ (`IsorDrum`, `IsorKeys`, `IsorPoly`, `IsorLoop`), 5 FX (`ParametricEq4`, `SidechainComp`, `TapeSaturator`, `ChorusDelay`, `LushReverb`), định tuyến Sidechain không chu trình, **8-Knob Smart Macro Rack**, và **120Hz Mixer Console** (`isor-engine`, `isor-mixer-ui`, `isor-workspace`).
  - **Nhập/Xuất Media & Sóng âm GPU (`Slice 05`):** Nhập file `.wav`/`.flac`/`.mp3` (`symphonia`) kèm lấy mẫu lại chất lượng cao (`rubato`), lưu trữ `assets/` định địa chỉ nội dung `SHA-256`, tháp sóng âm 4 mức `WaveformMipmap` vẽ GPU theo độ thu phóng trên Timeline (`isor-timeline-ui`), phát lại Audio Clip 0-alloc trên luồng RT (`isor-engine`), chuyển đổi hai chiều MIDI SMF Format 0/1 <-> `IsorScore` (`midly`), và hộp thoại **Export** (`Cmd+Shift+E`) hỗ trợ xuất **Master WAV (24/32-bit)**, **FLAC 24-bit** (`flacenc`), **Multitrack Stems WAV** khớp pha `< 1e-6`, **Standard MIDI Format 1** với thanh tiến trình trực tiếp và hủy tác vụ không chặn (`isor-session`, `isor-workspace`, `isor-app`).
  - **Bộ lọc `Musical Context Sieve`, Máy chủ `isor-mcp` / `isor-cli` & Khung `Studio Crew` (`Slice 06`):** Khóa toàn bộ 18 schema công cụ MCP/CLI phân quyền cứng theo 4 vai trò (`isor-protocol`); cài đặt bộ lọc tất định `Musical Context Sieve` (`<= 400 tokens`), cụm 4 Unix Domain Socket phân quyền `McpSocketCluster` (`p.sock`, `c.sock`, `s.sock`, `m.sock` qua `rmcp`), chốt chặn ghi nháp `.isor-cache/preview/` (`PreviewFileGuard`) và trình khách `isor-cli` (`list-tools`, `call <tool> --args`, `--json`); tích hợp khung **Zone 4 Studio Crew Chat Dock** (`CrewChatDockView`) với thẻ nghe thử **Action Pills**, thẻ **Quick-Choice** không chặn và thanh **Sticky Musical Diff A/B Bar** (`A <-> B`, `Accept`, `Revert`) cách ly biên dịch lại `bpm`/nhịp giữa hai nhánh `OriginalA` và `PreviewB` (`isor-harness`, `isor-cli`, `isor-chat-ui`, `isor-workspace`, `isor-app`).
  - **Hồ Tiến trình `ACP` & Điều phối 4 Bot `Studio Crew` (`Slice 07`):** Tích hợp `agent-client-protocol` (`v5.8.0`) qua `AcpCliProvider` và hồ tiến trình `AcpSessionPool` (giữ ấm `@producer`, khởi chạy lười & thu hồi `idle_ttl` cho `@composer`/`@sound`/`@mixer`, bảo vệ nhóm tiến trình `ProcessGroupGuard` đảm bảo `0` tiến trình mồ côi khi đóng hoặc `Drop`); bổ sung cầu nối stdio <-> Unix socket `isor-cli mcp-stdio` cô lập cứng `mcpServers: [isor-mcp-scoped]`; cài đặt bộ phân tích bàn giao cột 1 `AST-Safe`, bộ định tuyến 3 chế độ `CrewRouter` (*Fast-Path*, *Parallel Crew*, *Direct `@bot` 1-Hop*) và `StudioCrewBackend` nối dây gọn trong `crates/isor-app/src/main.rs` (`147L`); hoàn thiện **Zone 4 Studio Crew Dock** với menu thả xuống chọn CLI Harness (`agy acp`, `codex`, `claude-code`), luồng hội thoại & tiến độ trực tiếp, nút hủy lượt không chặn, hộp gợi ý `@bot` và thẻ `Quick-Choice Chips` phản hồi `RequestPermissionRequest` không chặn, kiểm chứng E2E thực tế qua `mock-acp-agent`.
  - **Đôi tai Kiểm định Âm học Đóng Vòng lặp cho `@mixer` (`Slice 08`):** Cài đặt bộ phân tích âm học thuần Rust không thêm crate ngoài (`isor-analysis`, gỡ bỏ `fundsp`) gồm đo độ to chuẩn ITU-R BS.1770-4 / EBU R128 (`LUFS`), True-Peak 4x oversampled 48-tap polyphase FIR (`> -0.3 dBTP`) và phát hiện chồng lấn dải trầm STFT/FFT Radix-2 (`40–160Hz`, lọc trừ Bus/Mute/HPF/Sidechain); ủy quyền trọn gói `analysis.bounce_metrics` về `isor-analysis` trong `spawn_blocking` có so sánh A/B, tự động chèn `[ACOUSTIC_ALERTS]` (`<= 400 tokens`, `< 5ms` trên 32 rãnh) vào `Musical Context Sieve` kèm bộ đệm gắn chặt `revision_id` (`isor-session`, `isor-harness`); hiển thị chênh lệch `Δ LUFS / Δ dBTP` và cảnh báo `CLIP` / `LOW-END` / Master `TP!` đồng bộ giữa **Zone 4 Musical Diff Bar** (`isor-chat-ui`) và **Zone 3 Mixer Console** (`isor-mixer-ui`, `0` `cx.notify()` ở 120Hz), kiểm chứng E2E vòng sửa tự động `@mixer` thực tế (`isor-workspace`, `isor-app`).
  - **Kho Sample Ngữ nghĩa Cục bộ `SQLite WAL + FTS5` (`Slice 09`):** Xây dựng cơ sở dữ liệu mẫu âm thanh cục bộ trên `rusqlite` (`SQLite 3.54.1` WAL + FTS5 `bm25()`, chuẩn bị sẵn bảng `plugins`/`plugin_params`), trình quét nền đa luồng gia tăng tự trích xuất `LUFS`, độ sáng phổ tần, hệ số đỉnh, `BPM`, cao độ gốc và phân loại nhạc cụ (`isor-catalog`, truy vấn Top-8 `< 5ms` trên `10.000` bản ghi); bổ sung ghi đè PCM 16 pad `IsorDrum` và kênh nghe thử 1-shot không khóa qua `rtrb` (`isor-engine`, kiểm chứng `0` cấp phát heap dưới `assert_no_alloc`); nối dây lưu trữ `[[instrument.drum_pads]]`, hoàn tác/A/B Preview (`isor-session`) và chia sẻ trực tiếp cho công cụ `catalog.search_samples` độc quyền `@sound` (`isor-harness`); tích hợp bảng **Sample Browser & Folder Manager** (`isor-workspace`, nút `[Samples]` trên Zone 1, tìm kiếm FTS5 thời gian thực, lọc danh mục, nghe thử, kéo thả / gán nhanh) đồng bộ với lưới **16-pad `IsorDrum`** trong Zone 3 (`isor-mixer-ui`, `0` `cx.notify()` ở 120Hz), kiểm chứng E2E toàn ngăn xếp (`isor-app`, `main.rs` giữ nguyên `147L`).

### Chạy ứng dụng bản địa macOS

```bash
# Mở cửa sổ GPUI với dự án mẫu 4 rãnh "Midnight Core Showcase" (CoreAudio, tự lùi về headless nếu thiếu thiết bị âm thanh)
cargo run -p isor-app

# Mở ứng dụng và phát nhạc mẫu ngay lập tức
cargo run -p isor-app -- --autoplay

# Mở một thư mục dự án <name>.isor/ có sẵn
cargo run -p isor-app -- path/to/project.isor

# Kiểm tra khởi động & biên dịch đồ thị âm thanh không cần cửa sổ (CI / headless, trả về mã thoát 0)
cargo run -p isor-app -- --verify-boot
# Hoặc ép chế độ engine headless bằng cờ --headless / biến môi trường ISOR_HEADLESS=1
```

---

## 5. Giấy phép

Dự án được phát hành dưới giấy phép **GNU General Public License v3.0 or later (`GPL-3.0-or-later`)** — xem chi tiết tại [`LICENSE`](LICENSE).
