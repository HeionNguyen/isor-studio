# 03 — Đặc tả Tầng `Studio Crew`, Giao thức `ACP` & Công cụ `MCP`/`CLI`

## 1. Kiến trúc Tầng `crates/isor-harness` (Pure ACP CLI ở MVP)

`isor-studio` vận hành như một **ACP Host độc lập**, kết nối trực tiếp tới các tiến trình dòng lệnh tuân thủ **Agent Client Protocol (`agent-client-protocol`)** sẵn có trên máy Mac của người dùng như `antigravity-cli` (`agy acp`), `codex`, `claude-code`.

### 1.1. Trait Trừu tượng hóa `AgentProvider` (Sẵn sàng Mở rộng Hậu MVP)
Mặc dù bản MVP khóa cứng **chỉ cài đặt `AcpCliProvider`**, toàn bộ bộ định tuyến `Studio Crew` giao tiếp qua trait bất đồng bộ gọn nhẹ để giai đoạn `M4+` có thể cắm thêm API Key hoặc Local LLM mà không sửa đổi logic điều phối:

```rust
#[async_trait::async_trait]
pub trait AgentProvider: Send + Sync + 'static {
    fn provider_kind(&self) -> ProviderKind; // MVP: ProviderKind::AcpCli
    async fn spawn_role_session(&self, cfg: RoleSessionConfig) -> Result<Box<dyn RoleSession>, HarnessError>;
}
```

### 1.2. Quản lý Hồ Tiến trình `ACP Session Pool` trên macOS
Để vừa phản hồi tức thì dưới `2–3 giây`, vừa tiết kiệm bộ nhớ thống nhất (Unified Memory) trên MacBook cho các plugin âm thanh:
- **`@producer` (Warm Primary Session):** Khởi tạo sẵn 1 tiến trình ACP ngay khi mở khung Chat dự án; giữ ấm suốt phiên làm việc.
- **`@composer`, `@sound`, `@mixer` (Lazy-Spawn & Idle-Release Pool):**
  - Chỉ khởi chạy tiến trình con khi có yêu cầu điều phối từ `@producer` hoặc khi người dùng gõ trực tiếp `@<bot>` ở đầu câu.
  - Sau khi hoàn thành lượt, giữ ấm trong khoảng chờ `idle_ttl = 180s` (phòng trường hợp người dùng tinh chỉnh liên tiếp), sau đó tự động đóng phiên ACP để trả lại RAM.
- **Quy tắc Vệ sinh Tiến trình Bắt buộc (`Zero Orphan Guarantee`):**
  - Đặt toàn bộ tiến trình CLI con vào nhóm tiến trình được quản lý (`kill_on_drop(true)` + theo dõi PID). Khi người dùng đổi dự án hoặc thoát `isor-studio`, gửi tín hiệu đóng phiên ACP sạch trong `500ms` rồi thu hồi triệt để tiến trình còn sót.
- **Khóa chặt Cấu hình Khởi chạy `ACP` (Scoped MCP Isolation):**
  - Chỉ truyền **duy nhất 1 máy chủ MCP nội bộ** (`mcpServers: [isor-mcp-scoped]`) ứng với đúng vai trò của bot đó; tắt toàn bộ MCP ngoài để không làm phình token hệ thống.
  - Truyền đường dẫn socket cục bộ qua biến môi trường `ISOR_SESSION_SOCKET` và mã vai trò `ISOR_CREW_ROLE` để các CLI agent ưa dùng shell có thể gọi thẳng nhị phân `isor-cli` với cùng tập quyền hạn.

---

## 2. Cơ chế Điều phối 4 Bot `Studio Crew` ("1 Phòng Thu — 2 Chế độ Gọi")

### 2.1. Quy tắc Phân tích Cú pháp Bàn giao An toàn (`AST-Safe Handoff`)
`isor-harness` áp dụng quy tắc phân tách cú pháp chống kích hoạt nhầm giữa văn bản hội thoại và lệnh chuyển tiếp vai trò:
- Mọi tên bot nhắc tới trong câu giải thích cho người dùng phải bọc trong dấu backtick (ví dụ `` `@composer` ``, `` `@sound` ``).
- Bộ điều phối `CrewRouter` của `isor-harness` **chỉ đánh thức bot tiếp theo** khi các dòng văn bản thuần cuối cùng của phản hồi bắt đầu ngay tại **cột 1** bằng `@composer`, `@sound`, hoặc `@mixer` (tối đa `3` vòng chuyển tiếp mỗi lượt chat để chống lặp vô hạn).

### 2.2. Ba Chế độ Vận hành Tự động trong `CrewRouter`

| Chế độ | Điều kiện Kích hoạt | Chu trình Xử lý Thực tế | Mục tiêu Độ trễ |
| :--- | :--- | :--- | :--- |
| **1. Fast-Path (1 Bước)** | Người dùng chat thường các thao tác cấp bài hát (*"Đổi sang 92 BPM"*, *"Nhân đôi đoạn Chorus"*, *"Đổi giọng sang Đô thứ"*) | `@producer` gọi trực tiếp tool `session.*` cập nhật `preview_state` và kết thúc lượt (không đánh thức bot phụ) | **`1.5 – 3.5 giây`** |
| **2. Full Crew Orchestration** | Người dùng mô tả ý tưởng đa tầng (*"Dựng đoạn Verse + Chorus Synthwave 80s dày dặn"*) | B1: `@producer` tạo Track Roster & khóa *Musical Contract* trong `session.toml`, xuất dòng cột 1 gọi `@composer` và `@sound` chạy **song song**.<br>B2: Khi cả hai hoàn tất, `CrewRouter` tự động chuyển qua `@mixer` chạy `analysis.bounce_metrics` -> cân chỉnh Gain/EQ/Sidechain -> mở **Musical Diff A/B Bar** | **`8 – 18 giây`** |
| **3. Direct `@bot` Bypass (1-Hop)** | Người bán chuyên gõ đầu câu bằng `@composer`, `@sound`, hoặc `@mixer` | Tin nhắn đi thẳng tới đúng bot chuyên gia đó mà không qua `@producer` (nếu sửa `@composer`/`@sound` làm vượt ngưỡng `0.0 dBTP`, hệ thống tự gắn cảnh báo đỏ trên thanh A/B Diff để người dùng bấm 1 nút gọi `@mixer` cân lại) | **`2.0 – 5.0 giây`** |

### 2.3. Chuẩn `SOUL.md` Mặc định cho 4 Vai trò (`~/.isor-studio/crew/<role>/SOUL.md`)

- **`@producer`:** Sở hữu `session.toml`. Luôn khóa rõ `Key/Scale`, `Chord Progression`, và **Bảng Phân bổ Quãng tám/Dải tần** cho từng rãnh (ví dụ: Sub-Bass `C1–C2`, Chords/Pad `C3–C5`, Lead `C4–C6`) trước khi giao việc để chống đục âm thanh từ gốc. Không bao giờ tự viết nốt MIDI chi tiết hay chỉnh EQ sâu.
- **`@composer`:** Sở hữu `scores/*.score`. Chỉ sáng tác qua ngôn ngữ ký hiệu `IsorScore`; luôn tuân thủ `Key/Scale` và vùng quãng tám do `@producer` chỉ định; luôn chọn `groove` và `humanize` phù hợp thể loại nhạc.
- **`@sound`:** Sở hữu `racks/*.rack.toml`. Ưu tiên tìm sample thực tế của người dùng qua `catalog.search_samples` và plugin CLAP/VST3 sẵn có (hoặc dùng `Built-in Core Rack` chất lượng cao khi không có plugin khớp hơn); luôn gán đủ các núm **Smart Macro** có tên dễ hiểu cho người dùng.
- **`@mixer`:** Sở hữu `mixer.toml`. Luôn gọi `analysis.bounce_metrics` trên đoạn nhạc vừa thay đổi trước khi kết thúc lượt; đảm bảo mức âm lượng tổng thể cân đối (`~ -14` đến `-11 LUFS` cho bản phối đầy đủ), `True-Peak <= -1.0 dBTP`, `0` mẫu vỡ tiếng, và thiết lập `Sidechain` / cắt `HPF` khi phát hiện `low_end_masking_pairs`.

---

## 3. Bộ lọc Ngữ cảnh `Musical Context Sieve` (`<20ms`, `<= 400 Tokens`)

Trước mỗi lượt gọi Agent, `isor-harness` chạy hàm Rust tất định tạo khối ngữ cảnh gọn nhẹ đính kèm vào tin nhắn (tốn `0` LLM token tiền xử lý, giúp Agent nắm toàn cảnh phiên nhạc ngay lập tức mà không phải gọi hàng loạt lệnh đọc file):

```markdown
<!-- isor-musical-sieve v1 -->
[SESSION] name="midnight-lofi" rev=14 bpm=86.0 sig=4/4 key="F Minor (locked)"
[FOCUS] bars=9..17 selected_tracks=["trk_rhodes"] loop=on
[SECTIONS] Intro(1..5) | Verse1(5..13) | Chorus1(13..21) | Outro(21..25)
[CHORDS 9..17] 9:Fm9 | 11:Cm7 | 13:DbMaj7 | 15:C7alt
[TRACKS]
- trk_drums ("BoomBap Kit") | inst=core.inst.drum | score=8bars | gain=-2.5dB pan=C
- trk_rhodes ("Warm Rhodes") | inst=clap:com.u-he.diva | score=16bars | gain=-4.0dB pan=-10%
- trk_bass ("Sub 808") | inst=core.inst.poly | score=8bars | gain=-3.0dB pan=C | sidechain<-trk_drums
[ACOUSTIC_ALERTS]
- WARN low_end_masking(45..110Hz): trk_drums <-> trk_rhodes at bars 13..17 (suggest HPF @ 130Hz on trk_rhodes)
```

---

## 4. Danh mục Công cụ Chuẩn hóa (`isor-mcp` & `isor-cli`)

Mỗi vai trò trong `Studio Crew` **chỉ nhìn thấy nhóm công cụ được cấp quyền của mình**. Cụm máy chủ nhúng `McpSocketCluster` mở 4 Unix Domain Socket riêng biệt theo từng vai trò (`p.sock`, `c.sock`, `s.sock`, `m.sock`, giới hạn đường dẫn `<= 80` bytes để tương thích `sockaddr_un` trên macOS) gắn với `RoleScopedMcpServer` có `authoritative_role` bất biến (cưỡng chế cả ở danh sách `tools/list` của `rmcp`, quyền thực thi `call_tool`, lẫn chốt chặn ghi nháp `.isor-cache/preview/` qua `PreviewFileGuard`). Trình khách phi trạng thái `isor-cli` kết nối qua `--socket` / `ISOR_SESSION_SOCKET` (kèm `--role` / `ISOR_CREW_ROLE` và `--json`) với hai lệnh con `isor-cli list-tools` và `isor-cli call <tool_name> --args '<json>'`:

### 4.1. Công cụ Đọc Dùng chung (`Read-Only` — Cấp cho cả 4 Bot, `3` tools)
1. `session.inspect_range(bar_start, bar_end, track_ids?)` -> Trả về chi tiết hợp âm, cấu trúc `IsorScore` và thông số Rack/Mixer của vùng cần xem.
2. `catalog.list_starter_presets(category?)` -> Liệt kê các preset chuẩn sẵn có của `Built-in Core Rack` và các mẫu `Groove Template`.
3. `session.report_quick_choices(question, options[])` -> Gửi thẻ lựa chọn nhanh không chặn luồng lên khung Chat GPUI khi ý đồ của người dùng quá mơ hồ.

### 4.2. Công cụ Độc quyền của `@producer` (`session.toml` — `4` tools)
1. `session.set_globals(bpm?, time_sig?, key_root?, scale_mode?, scale_lock?)`
2. `section.upsert_map(sections: [{id, name, bar_start, length_bars, energy_hint}])`
3. `chord.set_progression(bar_start, chords_dsl)` — Ví dụ: `"Fm9:2 | Cm7:2 | DbMaj7:2 | C7alt:2"`.
4. `track.manage_roster(ops: [CreateTrack | RenameTrack | ReorderTrack | DeleteTrack | SetRegisterHint])`

### 4.3. Công cụ Độc quyền của `@composer` (`scores/*.score` — `3` tools)
1. `score.write_clip(track_id, clip_id, bar_start, length_bars, isor_score_dsl)` -> Biên dịch `IsorScore` thông qua `isor-score`; nếu sai cú pháp hoặc vi phạm âm giai khóa cứng, trả về lỗi kèm dòng/vị trí cụ thể và gợi ý nốt hợp lệ gần nhất để Agent sửa ngay.
2. `score.transform_clip(track_id, clip_id, transform: Transpose | Quantize | SetGroove | VelocityScale | DuplicateBars)`
3. `score.delete_clip(track_id, clip_id)`

### 4.4. Công cụ Độc quyền của `@sound` (`racks/*.rack.toml` — `4` tools)
1. `catalog.search_samples(query, category?, target_bpm?, target_key?, limit=8)` -> Truy vấn FTS5 + xếp hạng gần đúng BPM/Key trong `<5ms`.
2. `catalog.search_plugins(query, kind: Instrument | Effect, format?: Clap | Vst3)` -> Tìm plugin bên thứ ba đã cài trên máy Mac cùng tóm tắt các tham số chính.
3. `rack.configure_chain(track_id, instrument_spec, fx_chain_specs[])` -> Nạp thiết bị Core Rack hoặc CLAP/VST3, gán sample vào pad `IsorDrum` / vùng `.sfz` của `IsorKeys`.
4. `rack.set_params_and_macros(track_id, param_updates[], macro_bindings[<=8])` -> Tinh chỉnh tham số và đặt tên/biên độ cho 8 núm Smart Macro trên giao diện GPUI.

### 4.5. Công cụ Độc quyền của `@mixer` (`mixer.toml` — `4` tools)
1. `analysis.bounce_metrics(bar_start, bar_end, include_per_track=true)` -> Kết xuất nháp Offline và trả về `AcousticReport` (`LUFS`, `True-Peak`, `Clipping`, `LowEndMasking`).
2. `mixer.set_strips(updates: [{track_id, gain_db?, pan?, mute?, solo?, hpf_hz?}])`
3. `mixer.configure_routing(sends[], sidechain_links: [{source_track, target_track, amount_db}])`
4. `mixer.write_automation(track_id, target_param, curve_points: [{bar_beat, value, shape}])`
