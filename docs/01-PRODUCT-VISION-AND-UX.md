# 01 — Tầm nhìn Sản phẩm, Ranh giới MVP & Thiết kế UX (`GPUI`)

## 1. Định vị Sản phẩm & Triết lý Thiết kế

**`isor-studio`** giải quyết khoảng trống lớn nhất trên thị trường âm nhạc AI hiện nay:
- **Các công cụ sinh sóng âm đám mây (Suno AI / Suno Studio):** Rất nhanh để ra một bản nháp nhưng đóng kín trên trình duyệt, không nạp được kho plugin **CLAP/VST3** hay thư viện **Sample cục bộ**, và tách stem từ âm thanh trộn sẵn nên luôn dính đuôi vang/nhiễu pha khi muốn sửa từng chi tiết.
- **Các DAW chuyên nghiệp truyền thống (Logic Pro, Ableton Live, FL Studio):** Kiểm soát tuyệt đối từng nốt nhạc nhưng làm tê liệt người dùng không chuyên/bán chuyên bằng hàng nghìn menu và tham số DSP phức tạp.

### Ba Trụ cột Trải nghiệm của `isor-studio`
1. **Intent-to-Structure (Từ Ý đồ Cảm xúc đến Cấu trúc Nhạc Thật):** Người dùng mô tả mong muốn bằng ngôn ngữ tự nhiên; đội ngũ `Studio Crew` dựng lên các rãnh nhạc thật (Song Sections, Chord Track, MIDI có Groove tự nhiên, Sample cục bộ, chuỗi hiệu ứng Core Rack / CLAP / VST3).
2. **Progressive Disclosure (Bề mặt Tối giản — Lõi Phòng thu Đầy đủ):** Mặc định chỉ hiển thị bố cục bài hát trực quan và **8 núm Macro ngữ nghĩa** (*Warmth, Brightness, Punch, Space, Drive, Movement, Width, Air*) trên mỗi rãnh; người bán chuyên vẫn mở được Piano Roll và cửa sổ gốc của plugin CLAP/VST3 bất cứ lúc nào.
3. **Non-Destructive Musical Diff (Nghe Thử Đối Chiếu A/B Trước Khi Chốt):** Mọi tác động của AI được gom vào một **Preview Transaction** cho phép gạt nghe tức thì giữa `Bản A (Trước)` và `Bản B (Sau AI sửa)` ngay khi nhạc đang phát, trước khi bấm `Accept` hoặc `Revert`.

---

## 2. Ma trận Ranh giới Phạm vi Khóa Cứng (MVP vs. Hậu MVP)

> [!IMPORTANT]
> Bảng dưới đây là ranh giới phạm vi bất biến cho các Milestone `M0` – `M3` (MVP). Không tự ý mở rộng các tính năng thuộc cột **Ngoài MVP (`M4+`)** vào `contract.md` của các slice giai đoạn đầu.

| Nhóm Tính năng | Khóa Trong MVP (`M0` – `M3`) | Để Dành Hậu MVP (`M4+`) |
| :--- | :--- | :--- |
| **Hệ điều hành & Đồ họa** | **macOS Tier-1** (`Apple Silicon`, `GPUI Metal` 120Hz ProMotion, `CoreAudio`) | Bản dựng Linux (`Wayland/PipeWire`) & Windows (`WASAPI/ASIO`) |
| **Nguồn tạo âm thanh** | **100% Symbolic + Local DSP:** `IsorScore` DSL (kèm Groove/Humanizer) + Built-in Core Rack + Sample ổ cứng + CLAP/VST3 | Hybrid Generative Audio (gọi model/API sinh Vocal hoặc tách Stem từ sóng âm) |
| **Kết nối AI Harness** | **Thuần `ACP CLI Harnesses`** (`antigravity-cli` / `agy acp`, `codex`, `claude-code`) qua trait chung `AgentProvider` | Bộ chuyển đổi `DirectApiProvider` (API Key trực tiếp) & Local LLM (`Ollama`/`MLX`) |
| **Đầu vào của Người dùng** | **Đánh/thu MIDI live** (`CoreMIDI` USB Controller + bàn phím gõ chữ Mac) + **Kéo thả file** `.wav`, `.flac`, `.mp3`, `.mid` | **Thu âm trực tiếp từ Micro/Guitar** (`Full-Duplex Live Audio Input`, bù trễ thu âm, Take Lanes) |
| **Định dạng Plugin ngoài** | **CLAP (`.clap`) + VST3 (`.vst3`)** chạy cách ly trong tiến trình `isor-plugin-bridge` | Apple **Audio Units (`.component` / AUv2-AUv3)** |
| **Bố cục Giao diện** | **1 Cửa sổ 4 Vùng cố định kiểu Linear Timeline** (xem Mục 3) | Giao diện lưới phóng loop kiểu Ableton Session Clip Matrix |
| **Định dạng Lưu & Xuất** | Thư mục mở `<name>.isor/`; Xuất **Master WAV/FLAC** (`24-bit` / `32-bit float`), **Multitrack Stems WAV**, và **MIDI (`.mid`)** | Xuất/nhập chuẩn liên thông `.dawproject`, `.als`, `.flp` |

---

## 3. Đặc tả Giao diện 1 Cửa sổ 4 Vùng (`Single-Window 4-Zone Linear Layout`)

Giao diện được thiết kế chuyên biệt cho màn hình MacBook (`>= 1280x800` logical px, tối ưu ở `1440x900+` 120Hz):

```text
+--------------------------------------------------------------------------------------------------+
| [Zone 1: Top Bar - 44px]  [|>][[]] [Loop] | 009.1.00 | 120 BPM | 4/4 | Key: F Min [Lock] | [Exp] |
+------------------------------------------------------------------+-------------------------------+
| [Zone 2: Center Linear Song-Block Timeline (flex-1)]             | [Zone 4: Studio Crew Dock]    |
| +--------------------------------------------------------------+ | [Harness: agy acp v] [Crew]   |
| | Sections: [ Intro (4) ][   Verse 1 (8)   ][   Chorus (8)   ] | | ----------------------------- |
| | Chords:   | Fm9  | Cm7 | DbMaj7 | C7alt  | Fm9  | Ab13 ... | | | User: Tạo nền R&B ấm 8 bars   |
| +----------------+---------------------------------------------+ |                               |
| | 01 Drums  [M|S]| [:::.::..:::.::..][:::.::..:::.::..:::...]  | | [@producer] Khóa hợp âm Fm9   |
| | 02 Rhodes [M|S]| [ ====   ====    ][ ====   ====   ====   ]  | | [@composer] +24 MIDI bars [>] |
| | 03 Sub808 [M|S]| [ __  __   ___   ][ __  __   ___   ___   ]  | | [@sound] Rhodes + DrumKit [>] |
| | 04 Atmos  [M|S]| [ ~~~~~~~~~~~~~~ ][ ~~~~~~~~~~~~~~~~~~~~ ]  | | [@mixer] -14.1 LUFS, Peak OK  |
| +----------------+---------------------------------------------+ |                               |
|                                                                  | +---------------------------+ |
| +--------------------------------------------------------------+ | | [A: Trước] <-> [B: Sau *] | |
| | [Zone 3: Bottom Inspector Drawer - 280px, Cmd+E]             | | | [Revert (Esc)] [Accept]   | |
| | Tabs: [ Piano Roll ]  [ * 8-Macro Rack & Devices ]  [ Mixer ]| | +---------------------------+ |
| |  ( Warmth ) ( Bright ) ( Punch ) ( Space ) ... [+ Add Plugin]| | [ Nhập ý tưởng hoặc @bot... ] |
| +--------------------------------------------------------------+ +-------------------------------+
```

### 3.1. Chi tiết Tương tác Từng Vùng

1. **Zone 1 — Top Transport & Global Musical Context (`44px` chiều cao cố định):**
   - Cụm điều khiển phát nhạc (`Play/Stop` qua `Space`, `Return to Start`, `Loop Toggle` cho vùng đang chọn).
   - Đồng hồ kép `Bar.Beat.Tick` (ưu tiên) kèm thời gian `mm:ss.ms`.
   - Ô chỉnh `BPM` (kéo chuột hoặc nhập số), `Time Signature` (`4/4`, `3/4`, `6/8`), và **Global Key / Scale Lock** (khi bật, cả Piano Roll lẫn trình biên dịch `IsorScore` tự động cảnh báo hoặc lượng tử hóa nốt lạc khỏi âm giai).
   - Đèn báo tín hiệu `MIDI In`, thanh đo tải DSP thời gian thực (`RT CPU %`), đồng hồ `Master Peak / Short-term LUFS`, và nút mở hộp thoại `Export`.

2. **Zone 2 — Center Linear Song-Block Timeline (`flex-1` trung tâm):**
   - **Song-Block Ruler:** Khác DAW truyền thống chỉ có thước số ô nhịp vô hồn, hàng đầu tiên là các khối cấu trúc (`Intro`, `Verse`, `Pre-Chorus`, `Chorus`, `Bridge`, `Outro`) có màu phân biệt; nhấp đúp để nhân đôi, kéo đổi thứ tự hoặc bấm *"Ask Crew to Fill Section"*.
   - **Global Chord Track:** Hiển thị tiến trình hợp âm chủ đạo chạy dọc theo bài hát; đổi hợp âm tại đây có thể cập nhật đồng bộ xuống các rãnh MIDI liên kết.
   - **Track Header (`200px` bên trái) & Arrangement Lanes (`Custom GPUI Element`):**
     - Mỗi rãnh hiển thị tên, biểu tượng nhạc cụ, nút `Mute` (`M`), `Solo` (`S`), thanh trượt `Gain`/`Pan` thu gọn và cột meter nhỏ.
     - Vùng chứa Clip vẽ bằng GPU: MIDI Clip hiển thị bản thu nhỏ cao độ nốt nhạc; Audio Clip vẽ từ **Waveform Mipmap Pyramid** mượt 120fps ở mọi mức thu phóng (`Cmd + Cuộn chuột`).
     - Đường **Playhead** đọc trực tiếp từ bộ đếm `AtomicU64` của luồng Audio mỗi khung hình màn hình, không kích hoạt cập nhật lại cây `Entity` của GPUI.

3. **Zone 3 — Bottom Collapsible Inspector Drawer (`240px–360px`, đóng/mở `Cmd+E`):**
   - **Tab 1 — Scale-Locked Piano Roll:** Khi chọn 1 MIDI Clip, cho phép kéo/vẽ/xóa nốt nhạc bằng chuột, tô sáng các dòng thuộc âm giai bài hát (*Scale Highlight*), chỉnh lực gõ `Velocity` bên dưới và thanh trượt `Groove / Humanize %`.
   - **Tab 2 — 8-Knob Smart Macro Rack & Device Chain:** Hiển thị 8 núm vặn lớn có tên dễ hiểu do `@sound` tự động ánh xạ vào các tham số quan trọng nhất của Core Rack hoặc plugin CLAP/VST3 đang nạp trên rãnh đó. Có nút `[Open Plugin Window]` để bật cửa sổ giao diện gốc (floating OS window) của plugin CLAP/VST3 bên thứ ba.
   - **Tab 3 — Mixer Console:** Bàn trộn đầy đủ cho toàn bộ các rãnh, kênh Send (`Reverb Bus`, `Delay Bus`), nút chọn nguồn `Sidechain` (ví dụ lấy tín hiệu từ `01 Drums`) và kênh `Master`.

4. **Zone 4 — Right Studio Crew & Musical Diff Dock (`360px` mặc định, đóng/mở `Cmd+J`):**
   - **Thanh chọn Harness:** Cho phép gán CLI Harness mặc định (ví dụ `Antigravity ACP`, `Codex`, `Claude Code`) hoặc mở cài đặt phân bổ Harness riêng cho từng vai trong 4 Bot.
   - **Khung hội thoại 2 Chế độ:**
     - Gõ câu lệnh tự nhiên (ví dụ: *"Làm đoạn Verse nhẹ nhàng chỉ giữ lại Rhodes và trống lofi, tới Chorus mới vào sub-bass"*) -> tự định tuyến tới `@producer`.
     - Gõ ký tự `@` ở đầu câu -> bật menu gợi ý nhanh `@producer`, `@composer`, `@sound`, `@mixer` để người bán chuyên gọi thẳng 1 bước.
   - **Action Pills (Thẻ Thao tác Tương tác):** Thay vì in log kỹ thuật dài dòng, mỗi tool call hiển thị thành một thẻ gọn (ví dụ: `[🎹 @composer: Ghi 8 ô nhịp Rhodes (Bars 9-16) — Nghe thử]`); bấm vào thẻ sẽ dời vùng Loop của Timeline tới đúng ô nhịp `9..16`.
   - **Thanh Neo `Musical Diff A/B Bar`:** Tự động trượt lên ngay khi lượt chạy của `Studio Crew` tạo ra bản xem trước (`PreviewRevision`):
     - Chuyển đổi tức thì không khựng tiếng giữa `[A: Bản Gốc]` và `[B: Bản Mới]` (phím tắt `Tab` khi đang focus khung Diff).
     - Hiển thị chỉ số chênh lệch âm học từ `@mixer` (ví dụ: `-14.2 LUFS · Peak -1.1 dBTP · 0 Clipping`).
     - Nút `Accept (Cmd+Enter)` ghi chính thức vào lịch sử `Undo` và lưu đĩa `<name>.isor/`; nút `Revert (Esc)` hủy sạch nhánh xem trước tức thì.

---

## 4. Quy ước Phím tắt Chuẩn macOS (`GPUI Keybindings`)

| Phím tắt | Hành động (`GPUI Action`) | Phạm vi |
| :--- | :--- | :--- |
| `Space` | Phát / Dừng nhạc (`Transport::TogglePlay`) | Toàn cục (trừ khi đang gõ chữ trong ô Chat) |
| `L` | Bật / Tắt lặp vùng chọn (`Transport::ToggleLoop`) | Timeline / Piano Roll |
| `Cmd + Z` / `Cmd + Shift + Z` | Hoàn tác / Làm lại (`Session::Undo` / `Session::Redo`) | Toàn cục (áp dụng cho cả thao tác tay lẫn lượt AI đã Accept) |
| `Cmd + E` | Đóng / Mở ngăn kéo đáy (`Workspace::ToggleBottomDrawer`) | Toàn cục |
| `Cmd + J` | Đóng / Mở khung Studio Crew & Focus ô nhập Chat (`Workspace::FocusChat`) | Toàn cục |
| `Cmd + K` | Bật / Tắt chế độ dùng bàn phím chữ Mac làm đàn MIDI (`Midi::ToggleComputerKeyboard`) | Toàn cục |
| `Option + Tab` | Gạt nghe đối chiếu nhanh `Bản A` <-> `Bản B` khi đang có Preview (`Diff::ToggleAb`) | Toàn cục khi có Preview |
| `Cmd + Enter` / `Esc` | Chấp nhận (`Diff::Accept`) / Hủy bỏ (`Diff::Revert`) bản sửa của AI | Khi đang có Preview |
| `Cmd + Shift + E` | Mở hộp thoại Xuất nhạc WAV / FLAC / Stems / MIDI (`Session::OpenExportDialog`) | Toàn cục |
