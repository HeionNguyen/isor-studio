# 04 — Đặc tả Định dạng Thư mục `<name>.isor/` & Ngôn ngữ `IsorScore` DSL

## 1. Cấu trúc Thư mục Mở `<name>.isor/` (Git & Multi-Bot Friendly)

Mỗi dự án là một thư mục chuẩn trên hệ thống tệp macOS có hậu tố `.isor`, phân tách độc lập thành 4 vùng tệp cấu hình văn bản UTF-8 khớp 1-1 với quyền ghi của 4 Bot trong `Studio Crew`:

```text
midnight-lofi.isor/
├── session.toml              # [Sở hữu độc quyền: @producer]
├── scores/                   # [Sở hữu độc quyền: @composer]
│   ├── trk_drums.score
│   ├── trk_rhodes.score
│   └── trk_bass.score
├── racks/                    # [Sở hữu độc quyền: @sound]
│   ├── trk_drums.rack.toml
│   ├── trk_rhodes.rack.toml
│   └── trk_bass.rack.toml
├── mixer.toml                # [Sở hữu độc quyền: @mixer]
├── assets/                   # Sample/Audio Clip được lưu theo SHA256 (bất biến, deduplicated)
│   ├── sha256-8f14e45f...wav
│   └── manifest.toml         # Ánh xạ asset_id -> tên gốc, BPM, SampleRate, SHA256
└── .isor-cache/              # [Git-ignored] Dữ liệu dẫn xuất tự sinh lại được
    ├── waveforms/            # Mipmap pyramids nhị phân cho GPUI vẽ 120fps
    ├── compiled-midi/        # Bản đệm sự kiện xung nhịp 960 PPQ đã qua Humanizer
    └── preview/              # Nhánh nháp phục vụ gạt nghe thử A/B trước khi Accept
```

### Quy tắc Tuần tự hóa Tất định (`Deterministic Serialization`)
Để `git diff` và thanh `Musical Diff` luôn sạch tuyệt đối:
- Sắp xếp khóa (keys) và danh sách theo thứ tự cố định khi ghi TOML.
- Làm tròn số thực ở mức có nghĩa âm học (`BPM` 2 chữ số thập phân, `dB` 2 chữ số, tham số chuẩn hóa `0.0..=1.0` 4 chữ số).
- Mọi thao tác lưu file dùng mẫu **Atomic Write-Temp-Then-Rename** trong cùng thư mục để không bao giờ tạo file hỏng nếu mất điện hoặc tắt nóng.

---

## 2. Lược đồ Chi tiết các Tệp Cấu hình TOML

### 2.1. `session.toml` (`@producer`)
```toml
schema_version = 1
title = "Midnight Lo-Fi"
bpm = 86.00
time_signature = [4, 4]
ppq = 960

[key_signature]
root = "F"
mode = "aeolian" # natural minor
scale_lock = true

[[sections]]
id = "sec_intro"
name = "Intro"
bar_start = 1
length_bars = 4
color = "#4F6D7A"

[[sections]]
id = "sec_verse1"
name = "Verse 1"
bar_start = 5
length_bars = 8
color = "#56A3A6"

[chords]
# Cú pháp: "<bar>.<beat>: <ChordSymbol>"
events = [
  "1.1: Fm9", "3.1: DbMaj7",
  "5.1: Fm9", "7.1: Cm7", "9.1: DbMaj7", "11.1: C7b9"
]

[[tracks]]
id = "trk_drums"
name = "BoomBap Kit"
kind = "midi"
register_hint = "percussion"
score_file = "scores/trk_drums.score"
rack_file = "racks/trk_drums.rack.toml"

[[tracks]]
id = "trk_rhodes"
name = "Warm Rhodes"
kind = "midi"
register_hint = "C3..C5"
score_file = "scores/trk_rhodes.score"
rack_file = "racks/trk_rhodes.rack.toml"
```

### 2.2. `racks/<track_id>.rack.toml` (`@sound`)
```toml
schema_version = 1
track_id = "trk_rhodes"

[instrument]
kind = "core.inst.keys" # Hoặc "clap:com.u-he.diva" / "vst3:..."
preset = "vintage-mk1-warm"
params = { tine_bell = 0.2800, tremolo_depth = 0.3500, release_ms = 420.0 }

[[fx_chain]]
id = "fx_sat"
kind = "core.fx.sat"
enabled = true
params = { drive = 0.2200, tone = -0.1500, mix = 0.6000 }

[[fx_chain]]
id = "fx_reverb"
kind = "core.fx.reverb"
enabled = true
params = { size = 0.5500, decay = 1.8000, damping = 0.6500, mix = 0.1800 }

# Tối đa 8 núm Smart Macro hiển thị nổi bật trên ngăn kéo đáy GPUI
[[macros]]
slot = 1
label = "Warmth"
value = 0.4500
targets = [
  { device = "fx_sat", param = "drive", min = 0.0500, max = 0.6500 },
  { device = "instrument", param = "tine_bell", min = 0.5000, max = 0.1500 }
]
```

### 2.3. `mixer.toml` (`@mixer`)
```toml
schema_version = 1

[master]
gain_db = 0.00
limiter_ceiling_dbtp = -1.00

[[strips]]
track_id = "trk_drums"
gain_db = -2.50
pan = 0.00
mute = false
solo = false
hpf_hz = 28.0

[[strips]]
track_id = "trk_rhodes"
gain_db = -4.50
pan = -0.12
mute = false
solo = false
hpf_hz = 135.0
sidechain_source = { track_id = "trk_drums", amount_db = -3.50, release_ms = 140.0 }
```

---

## 3. Đặc tả Ngôn ngữ Ký hiệu Âm nhạc `IsorScore v1` (`crates/isor-score`)

### 3.1. Triết lý Thiết kế `IsorScore`
Các LLM giảm mạnh độ chính xác và tốn gấp `10x` lượng token khi phải xuất trực tiếp mảng JSON từng xung MIDI lẻ (`tick: 1920, pitch: 65...`). `IsorScore` cung cấp cú pháp văn bản hướng ô nhịp (`Bar-Oriented`) với **3 chế độ viết tự nhiên**:
1. **`grid` (Dành cho Trống & Bộ gõ):** Ký hiệu lưới bước `16th-note` trực quan (`x` gõ thường, `X` nhấn phách mạnh, `g` ghost note nhẹ, `.` nghỉ, `o` mở hi-hat).
2. **`voicing` (Dành cho Hợp âm Đệm Piano / Guitar / Pad):** Tham chiếu thẳng tới hợp âm hoặc viết chồng nốt kèm thế bấm mượt (*voice-leading*) và kiểu rải hợp âm (`arp`, `strum_ms`).
3. **`notes` (Dành cho Giai điệu Lead & Bassline):** Ký hiệu `<Pitch><Octave>:<StartBeat>:<LengthBeats>` dễ nhẩm tính tuyệt đối đối với LLM.

### 3.2. Ví dụ Thực tế Tệp `scores/*.score`

#### Mẫu Trống (`scores/trk_drums.score`)
```text
@isor-score v1
groove = "boombap-swing-58"
humanize = { timing_ms = 6.0, velocity_pct = 12.0, seed = 42 }

[clip "verse_groove" bars=5..13 loop_bars=2]
grid res=1/16 {
  kick  (C1):  X... .... ..x. X... | X... .... .x.. X..g
  snare (D1):  .... X... .... X... | .... X..g .... X...
  chh   (F#1): x.g. x.g. x.g. x.g. | x.g. x.g. x.g. x.o.
}
```

#### Mẫu Hòa âm Đệm (`scores/trk_rhodes.score`)
```text
@isor-score v1
groove = "neo-soul-laidback"
humanize = { timing_ms = 9.0, velocity_pct = 15.0, strum_ms = 18.0, seed = 108 }

[clip "verse_chords" bars=5..13]
# Cú pháp: bar.beat : [nốt hoặc thế bấm] * độ_dài_beats @lực_gõ_cơ_sở
5.1  : [F3 Ab3 C4 Eb4 G4] * 3.5 @78
6.4+ : [E3 Ab3 C4 D4]     * 0.5 @64
7.1  : [C3 G3 Bb3 Eb4]    * 4.0 @74
9.1  : [Db3 F3 Ab3 C4 Eb4]* 4.0 @80
11.1 : [C3 E3 Bb3 Db4]    * 4.0 @76
```

### 3.3. Thuật toán Biên dịch `Groove & Humanizer` Tất định (`960 PPQ`)
Để bài hát nghe có hồn như nhạc công chơi thật nhưng **tái lập kết quả giống hệt 100% giữa các lần mở máy (deterministic)**:
1. **Groove Swing & Pocket Offset:** Áp dụng bảng lệch pha cho các nốt chẵn `1/16` (ví dụ `swing 58%` lùi nốt thứ 2 và thứ 4 của mỗi phách một khoảng `0.08 * beat`) và độ trễ phong cách (ví dụ `laidback` lùi nhẹ tiếng snare/chords `+8ms` sau phách chuẩn của tiếng kick).
2. **Strum Roll (`strum_ms`):** Với các hợp âm nhiều nốt của Rhodes/Guitar/Piano, rải nhẹ thời điểm bắt đầu từ nốt trầm lên nốt cao cách nhau vài mili-giây thay vì đập cứng cùng 1 xung `tick = 0`.
3. **Deterministic Pseudo-Random Jitter (`ChaCha8Rng` khởi tạo bằng `seed` + `bar` + `note_idx`):** Cộng biến thiên nhỏ vào thời điểm gõ và lực gõ (`velocity`), đồng thời tự động nhấn mạnh phách `1` và `3` theo trọng âm nhịp `4/4`.
4. **Kiểm tra Âm giai (`Scale-Lock Validator`):** Nếu `session.toml` bật `scale_lock = true`, mọi nốt MIDI sinh ra nằm ngoài tập hợp âm/âm giai cho phép (trừ các nốt lướt chromatic ngắn `<= 0.5 beat` hoặc hợp âm mượn đã khai báo trên Chord Track) sẽ được báo cảnh báo rõ ràng cho `@composer`.

---

## 4. Quy chuẩn Xuất & Nhập Tệp Âm thanh / MIDI ở MVP

1. **Nhập Tệp (`Import` -> lưu vào `assets/`):**
   - Giải mã `.wav`, `.flac`, `.mp3` bằng `symphonia`; nếu tần số lấy mẫu khác tần số phiên làm việc (ví dụ `44.1kHz` vào dự án `48kHz`), lấy mẫu lại chất lượng cao bằng `rubato` và tạo ngay bộ nhớ đệm `WaveformMipmap` trên luồng nền.
   - Nhập tệp `.mid` qua `midly`: hỗ trợ chuyển đổi tự động từ xung MIDI thô sang cú pháp `notes` của `IsorScore` để `@composer` có thể đọc và chỉnh sửa tiếp!
2. **Xuất Tệp (`Offline Render Export`):**
   - **Master Bounce:** `.wav` (`24-bit PCM` hoặc `32-bit IEEE Float`) và `.flac` (`24-bit`).
   - **Multitrack Stems:** Xuất đồng thời từng rãnh thành tệp `<NN>_<track_name>.wav` khớp độ dài từ ô nhịp `1` đến cuối bài (có tùy chọn bao gồm hoặc bỏ qua chuỗi FX tổng).
   - **Standard MIDI (`.mid` Format 1):** Xuất toàn bộ các rãnh MIDI kèm `TempoMap`, `TimeSignature` và tên rãnh để mở sang bất kỳ DAW chuyên nghiệp nào khác.
