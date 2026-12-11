# 03 — Đặc tả Tầng `Studio Crew`, Giao thức `ACP` & Công cụ `MCP`/`CLI`

## 1. Kiến trúc Tầng `crates/isor-harness` (Pure ACP CLI ở MVP)

`isor-studio` vận hành như một **ACP Host độc lập**, kết nối trực tiếp tới các tiến trình dòng lệnh tuân thủ **Agent Client Protocol (`agent-client-protocol = "5.8.0"`, `Send + 'static` `Client.v1()` / `ByteStreams` stdio)** sẵn có trên máy Mac của người dùng như `antigravity-cli` (`agy acp`), `codex`, `claude-code`. Backend hợp thành `StudioCrewBackend` (`Clone + StudioBackendHandle`) kết hợp `SessionBackend`, `McpSocketCluster`, `AcpSessionPool` và `CrewRouter` bên dưới `CrewOrchestrator` phi chu trình (`Weak<CrewOrchestratorState>`).

### 1.1. Trait Trừu tượng hóa `AgentProvider` & `RoleSession` (Sẵn sàng Mở rộng Hậu MVP)
Mặc dù bản MVP khóa cứng **chỉ cài đặt `AcpCliProvider`**, toàn bộ bộ định tuyến `Studio Crew` giao tiếp qua cặp trait bất đồng bộ gọn nhẹ để giai đoạn `M4+` có thể cắm thêm API Key hoặc Local LLM mà không sửa đổi logic điều phối:

```rust
#[async_trait::async_trait]
pub trait AgentProvider: Send + Sync + 'static {
    fn provider_kind(&self) -> ProviderKind; // MVP: ProviderKind::AcpCli
    async fn spawn_role_session(
        &self,
        cfg: RoleSessionConfig,
    ) -> Result<Box<dyn RoleSession>, HarnessError>;
}

#[async_trait::async_trait]
pub trait RoleSession: Send + Sync + 'static {
    fn role(&self) -> CrewRole;
    fn pid(&self) -> Option<u32>;
    async fn prompt(
        &self,
        turn_id: TurnId,
        text: String,
        event_tx: async_channel::Sender<RoleSessionUpdate>,
    ) -> Result<RolePromptOutcome, HarnessError>;
    fn cancel(&self) -> Result<(), HarnessError>;
    fn resolve_quick_choice(&self, option_id: &str) -> bool;
    fn is_alive(&self) -> bool;
    async fn shutdown(&mut self) -> Result<(), HarnessError>;
}
```

### 1.2. Quản lý Hồ Tiến trình `AcpSessionPool` trên macOS
Để vừa phản hồi tức thì dưới `2–3 giây`, vừa tiết kiệm bộ nhớ thống nhất (Unified Memory) trên MacBook cho các plugin âm thanh:
- **`@producer` (Warm Primary Session):** Khởi tạo sẵn 1 tiến trình ACP (`warm_producer()`) và giữ ấm xuyên suốt các lượt hội thoại trong phiên làm việc.
- **`@composer`, `@sound`, `@mixer` (Lazy-Spawn & Idle-Release Pool):**
  - Chỉ khởi chạy tiến trình con khi có yêu cầu điều phối từ `@producer` hoặc khi người dùng chọn trực tiếp `@<bot>` (1-Hop Bypass).
  - Sau khi hoàn thành lượt, giữ ấm trong khoảng chờ `idle_ttl_ms` (mặc định `180_000ms` = `180s`, có luồng thu dọn nền), sau đó tự động đóng phiên ACP để trả lại RAM.
  - Khi người dùng đổi CLI Harness ngay trên thanh Zone 4 (`SetAcpHarness`: `agy acp` <-> `codex` <-> `claude-code`), `AcpSessionPool::switch_harness` thu hồi toàn bộ phiên cũ không để sót tiến trình con trước khi áp dụng cấu hình mới.
- **Quy tắc Vệ sinh Tiến trình Bắt buộc (`Zero Orphan Guarantee`):**
  - Mọi tiến trình ACP con được khởi chạy trong nhóm tiến trình riêng (`Command::process_group(0)` + `.kill_on_drop(true)`) bọc bởi `ProcessGroupGuard` (`libc::killpg(pgid, SIGTERM)` -> chờ `shutdown_grace_ms = 500ms` -> `SIGKILL` nhóm tiến trình và thu dọn qua `Child::try_wait` tránh tranh chấp tái sử dụng PID).
  - Vòng lặp nền của `CrewOrchestrator` chỉ giữ tham chiếu yếu `Weak<CrewOrchestratorState>` trong khi kênh `op_tx` thuộc về handle ngoài, đảm bảo cả lệnh `shutdown().await` tường minh lẫn thao tác `Drop` trực tiếp `StudioCrewBackend` đều dọn sạch `100%` tiến trình con/cháu và socket (`0` orphan processes).
- **Khóa chặt Cấu hình Khởi chạy `ACP` & Phân quyền Không Chặn (`Scoped MCP & Non-Blocking Permissions`):**
  - `AcpSessionPoolConfig` kiểm tra cứng đủ 4 đường dẫn socket phân biệt theo từng vai trò (`p.sock`, `c.sock`, `s.sock`, `m.sock`) ngay khi khởi tạo, tuyệt đối không lùi ngầm về socket của `@producer`.
  - `NewSessionRequest::mcp_servers` chỉ truyền **duy nhất 1 máy chủ MCP stdio nội bộ** tên `"isor-mcp-scoped"` chạy cầu nối hai chiều `isor-cli mcp-stdio --socket <role.sock>`; tắt toàn bộ MCP ngoài để bảo toàn ranh giới quyền hạn và không làm phình token hệ thống.
  - Truyền đường dẫn socket vai trò qua biến môi trường `ISOR_SESSION_SOCKET` và mã vai trò `ISOR_CREW_ROLE` để các CLI agent ưa dùng shell có thể gọi thẳng `isor-cli` với cùng `authoritative_role`.
  - Mọi yêu cầu xin quyền tương tác `RequestPermissionRequest` từ ACP Agent được xử lý không chặn (`cx.spawn` + kênh `oneshot` có biên): chuyển hóa thành sự kiện `QuickChoicePrompt` (`BackendEvent::QuickChoicesReported` + `CrewTurnEvent::QuickChoiceRequested`) hiển thị thành thẻ **Quick-Choice Chips** trên GPUI, chỉ khớp các `option_id` hợp lệ của yêu cầu đang chờ và tự hủy an toàn (`RequestPermissionOutcome::Cancelled`) khi hủy lượt hoặc đóng phiên.

---

## 2. Cơ chế Điều phối 4 Bot `Studio Crew` ("1 Phòng Thu — 2 Chế độ Gọi")

### 2.1. Quy tắc Phân tích Cú pháp Bàn giao An toàn (`AST-Safe Handoff`)
Mô-đun `isor_harness::handoff` (`parse_column1_handoffs` và `parse_user_direct_target`) áp dụng quy tắc phân tách cú pháp chống kích hoạt nhầm giữa văn bản hội thoại và lệnh chuyển tiếp vai trò:
- Mọi tên bot nhắc tới trong câu giải thích cho người dùng bọc trong dấu backtick (ví dụ `` `@composer` ``, `` `@sound` ``, `` `@mixer` ``), nằm trong khối mã rào ```` ``` ```` / `~~~`, nằm giữa dòng, hoặc có khoảng trắng thụt đầu dòng đều bị bỏ qua hoàn toàn.
- Bộ điều phối `CrewRouter` **chỉ đánh thức bot tiếp theo** từ khối các dòng văn bản thuần liên tiếp ở cuối phản hồi bắt đầu ngay tại **cột 1** (chỉ số cột `0`) bằng `@composer`, `@sound`, hoặc `@mixer` (khử trùng lặp mục tiêu theo thứ tự xuất hiện, từ chối tự bàn giao vòng lặp về `@producer`, và giới hạn tối đa `max_handoff_hops = 3` vòng chuyển tiếp mỗi lượt chat).

### 2.2. Ba Chế độ Vận hành Tự động trong `CrewRouter`

Xuyên suốt cả 3 chế độ, `CrewRouter` phát luồng sự kiện thời gian thực `CrewTurnEvent` (`TurnRouted` -> `RoleSpawned` -> `RoleMessageChunk` / `RoleToolActivity` -> `HandoffTriggered` -> `RoleCompleted` -> `TurnFinished` / `TurnFailed`) lên **Zone 4 Studio Crew Dock** mà không làm nghẽn luồng giao diện GPUI:

| Chế độ (`CrewRoutingMode`) | Điều kiện Kích hoạt | Chu trình Xử lý Thực tế | Mục tiêu Độ trễ |
| :--- | :--- | :--- | :--- |
| **1. Fast-Path (`FastPath`)** | Người dùng chat thường các thao tác cấp bài hát (*"Đổi sang 92 BPM"*, *"Nhân đôi đoạn Chorus"*, *"Đổi giọng sang Đô thứ"*) | `@producer` nhận `MusicalContextSieve` (`<= 400` tokens), gọi trực tiếp tool `session.*` cập nhật `preview_state` và kết thúc lượt không kèm dòng bàn giao cột 1 | **`1.5 – 3.5 giây`** |
| **2. Full Crew (`ParallelCrew`)** | Người dùng mô tả ý tưởng đa tầng (*"Dựng đoạn Verse + Chorus Synthwave 80s dày dặn"*) | B1: `@producer` tạo Track Roster & khóa *Musical Contract* trong `session.toml`, xuất khối dòng cột 1 gọi `@composer` và `@sound` chạy **đồng thời**.<br>B2: Khi cả hai hoàn tất, `CrewRouter` chuyển qua `@mixer` chạy `analysis.bounce_metrics` -> cân chỉnh Gain/EQ/Sidechain -> bật **Musical Diff A/B Bar** (`Accept` / `Revert`) | **`8 – 18 giây`** |
| **3. Direct `@bot` (`DirectBypass`)** | Người bán chuyên chọn mục tiêu hoặc gõ đầu câu bằng `@composer`, `@sound`, hoặc `@mixer` | Tin nhắn đi thẳng tới đúng bot chuyên gia đó mà không đánh thức `@producer` (1-Hop bypass, vẫn tôn trọng bàn giao cột 1 hợp lệ trong ngưỡng `max_handoff_hops`) | **`2.0 – 5.0 giây`** |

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

Mỗi vai trò trong `Studio Crew` **chỉ nhìn thấy nhóm công cụ được cấp quyền của mình**. Cụm máy chủ nhúng `McpSocketCluster` mở 4 Unix Domain Socket riêng biệt theo từng vai trò (`p.sock`, `c.sock`, `s.sock`, `m.sock`, giới hạn đường dẫn `<= 80` bytes để tương thích `sockaddr_un` trên macOS) gắn với `RoleScopedMcpServer` có `authoritative_role` bất biến (cưỡng chế cả ở danh sách `tools/list` của `rmcp`, quyền thực thi `call_tool`, lẫn chốt chặn ghi nháp `.isor-cache/preview/` qua `PreviewFileGuard`). Nhị phân `isor-cli` kết nối tới socket vai trò qua `--socket` / `ISOR_SESSION_SOCKET` (kèm `--role` / `ISOR_CREW_ROLE` và `--json`) với ba lệnh con: `isor-cli mcp-stdio` (cầu nối JSON-RPC hai chiều stdio <-> Unix Domain Socket cho `McpServer::Stdio` `"isor-mcp-scoped"`), `isor-cli list-tools`, và `isor-cli call <tool_name> --args '<json>'`:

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
