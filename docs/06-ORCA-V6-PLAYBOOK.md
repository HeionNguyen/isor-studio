# 06 — Sổ tay Vận hành Đội 5 Bot Orca v6 cho Dự án `isor-studio`

Tài liệu này hướng dẫn cách áp dụng trực tiếp bộ cấu hình chuẩn **Local-First v6 (5 Bot + Bộ nhớ 5 Lớp)** vào việc phát triển `isor-studio` trên máy trạm **macOS** với tốc độ biên dịch nhanh nhất và không tốn dung lượng đĩa thừa.

---

## 1. Tối ưu Môi trường Biên dịch Rust + GPUI trên macOS (Trước khi chạy `Slice 00`)

Vì `@backend` và `@gpui` tạo worktree con mới (`<slug>-be`, `<slug>-ui`) cho từng tính năng, việc biên dịch lại `gpui` và các crate đồ họa/âm thanh từ đầu ở mỗi worktree sẽ rất tốn thời gian và dung lượng SSD nếu không bật bộ nhớ đệm biên dịch dùng chung.

### Chạy 1 lần trên máy Mac phát triển:
```bash
# 1. Cài đặt sccache và cargo-nextest để tăng tốc rust-gate.sh gấp 5-8 lần giữa các worktrees
brew install sccache cargo-nextest jq ripgrep

# 2. Cấu hình ~/.cargo/config.toml dùng chung sccache cho mọi worktree của Orca
mkdir -p ~/.cargo
cat << 'EOF' >> ~/.cargo/config.toml
[build]
rustc-wrapper = "sccache"
EOF
```

> [!TIP]
> Không đặt chung một thư mục `CARGO_TARGET_DIR` duy nhất cho cả `@backend` và `@gpui` chạy song song, vì hai tiến trình `cargo` cùng khóa tệp `.cargo-lock` sẽ bắt nhau xếp hàng chờ! Dùng **`sccache`** giúp mỗi worktree có `target/` độc lập không khóa nhau mà vẫn tái sử dụng 95% kết quả biên dịch `.rlib` đã dịch trước đó, sau khi merge xong `@hygiene` sẽ dọn sạch `target/` của worktree cũ.

---

## 2. Khởi tạo Bộ nhớ Ngữ nghĩa (`Semantic Memory`) cho 4 Bot Chính

Sau khi thêm repo `isor-studio` vào ứng dụng **Orca** (`orca repo list --json` để lấy `<repoId>`), bạn có thể tạo sẵn tệp `~/.orca/bots/lead/memory/isor-studio.md` (sẽ được `context-sieve.sh topology` tự động đóng dấu `manifest_sha256` ngay ở `Slice 00`):

```markdown
<!-- manifest_sha256: pending-slice-00 -->
# Repo Semantic Map: isor-studio
- repo_id: <THAY_REPO_ID_TU_ORCA>
- base_branch: main
- license: GPL-3.0-or-later
- shared_crates (@lead): crates/isor-core, crates/isor-protocol
- binary_glue (@lead at integration): crates/isor-app
- backend_crates (@backend): crates/isor-session, crates/isor-score, crates/isor-engine, crates/isor-plugin-host, crates/isor-plugin-bridge, crates/isor-catalog, crates/isor-analysis, crates/isor-harness, crates/isor-cli
- ui_crates (@gpui): crates/isor-ui-kit, crates/isor-timeline-ui, crates/isor-mixer-ui, crates/isor-chat-ui, crates/isor-workspace
```

---

## 3. Nâng cấp Kiểm toán Chuyên biệt DAW cho `@reviewer` (`Procedural Memory`)

Ngoài quy tắc quét `.unwrap()`, `.expect()`, `panic!()` sẵn có trong `~/.orca/scripts/review-pack.sh` của bộ cấu hình v6, đặc thù **Real-Time Audio & GPUI** của `isor-studio` có 2 quy tắc tĩnh cực kỳ giá trị mà bạn có thể chèn bổ sung vào cuối `review-pack.sh` (hoặc để `@reviewer` thăng cấp khi kiểm toán từ `Slice 03`):

```bash
echo "--- [DAW-RT] Forbidden Locks/Allocs in Real-Time Audio Paths ---"
RT_SCAN="$(git diff -U0 "$DIFF_RANGE" -- 'crates/isor-engine/src/rt/*.rs' 'crates/isor-engine/src/rt/**/*.rs' 'crates/isor-plugin-bridge/src/rt/**/*.rs' 2>/dev/null | awk '
  /^\+\+\+ b\// { file = substr($0, 7); next }
  /^@@ / { s = $0; sub(/^.*\+/, "", s); sub(/[, ].*$/, "", s); line = s + 0; next }
  /^\+/ && $0 !~ /^\+\+\+/ {
    if ($0 ~ /\b(Mutex|RwLock|Vec::new|Box::new|String::from|format!|println!|eprintln!)\b/) {
      printf "%s:%d: %s\n", file, line, substr($0, 2)
    }
    line++
  }
' | head -n 20)"
echo "${RT_SCAN:-(none)}"

echo "--- [DAW-DAG] Cross-Boundary Crate Leak Check ---"
UI_LEAK="$(git diff -U0 "$DIFF_RANGE" -- 'crates/isor-*-ui/Cargo.toml' 'crates/isor-workspace/Cargo.toml' 'crates/isor-ui-kit/Cargo.toml' 2>/dev/null | grep -E '^\+.*(cpal|midir|clack-host|vst3|rusqlite|isor-engine|isor-session|isor-harness)' || true)"
BE_LEAK="$(git diff -U0 "$DIFF_RANGE" -- 'crates/isor-engine/Cargo.toml' 'crates/isor-session/Cargo.toml' 'crates/isor-harness/Cargo.toml' 'crates/isor-score/Cargo.toml' 2>/dev/null | grep -E '^\+.*\bgpui\b' || true)"
[[ -z "$UI_LEAK" && -z "$BE_LEAK" ]] && echo "DAG boundaries clean" || { echo "BOUNDARY LEAK:"; echo "$UI_LEAK"; echo "$BE_LEAK"; }
```

---

## 4. Mẫu Lệnh Mở Màn trong Group Room của Orca (`Kickoff Prompts`)

Khi đã gắn 4 Bot (`@lead`, `@backend`, `@gpui`, `@reviewer`) vào Group Room của dự án `isor-studio` với chế độ `Only when mentioned` và `Full access` (theo đúng bảng thiết lập v6):

### 4.1. Khởi chạy `Slice 00` (Tạo Khung Workspace 14 Crates)
Dán vào Group Room:
```text
Triển khai Slice 00 (feat/workspace-bootstrap) theo đúng đặc tả trong AGENTS.md và docs/05-ORCA-SLICE-ROADMAP.md. Ở slice khởi tạo khung 14 crates lần đầu này, chỉ tạo workspace manifests, crates/isor-core, khung hợp đồng crates/isor-protocol + MockStudioBackend, khóa Cargo.lock, xác minh bằng rust-gate.sh workspace và chuyển kiểm toán trước khi mở PR.
@lead
```

### 4.2. Khởi chạy `Slice 01` trở đi (Chu trình Song song Đầy đủ)
Sau khi PR của `Slice 00` được merge vào `main`, dán lệnh tiếp theo:
```text
Triển khai Slice 01 (feat/isor-session-and-shell) theo đặc tả tại docs/05-ORCA-SLICE-ROADMAP.md, docs/01-PRODUCT-VISION-AND-UX.md và docs/04-ISOR-FORMAT-AND-SCORE-DSL.md. Hãy khóa hợp đồng tại SHA_BASE, tạo Working Memory packs và điều phối song song hai nhánh backend và gpui.
@lead
```

### 4.3. Dọn dẹp Đĩa cứng & Bộ nhớ sau mỗi 2–3 PR (Direct Chat với `@hygiene`)
Mở Direct Chat riêng với `@hygiene`:
```text
Chạy kiểm toán đĩa cứng worktrees và bộ nhớ 5 lớp cho repo isor-studio theo quy trình workspace-hygiene, lập bảng đề xuất các worktree đã merge cần giải phóng target/ và chờ tôi xác nhận.
```
