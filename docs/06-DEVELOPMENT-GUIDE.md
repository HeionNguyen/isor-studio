# 06 — Hướng dẫn Phát triển, Biên dịch & Kiểm định trên macOS

Tài liệu này hướng dẫn thiết lập môi trường phát triển cục bộ cho `isor-studio` trên **macOS (Apple Silicon / Intel)**, tối ưu tốc độ biên dịch đa worktree cho `Rust + GPUI + CoreAudio` và chạy trọn bộ cổng kiểm định chất lượng khớp 100% với GitHub Actions CI.

---

## 1. Yêu cầu Hệ thống & Tối ưu Biên dịch trên macOS

- **Hệ điều hành:** macOS 14+ (Xcode Command Line Tools đã cài đặt để cung cấp `Metal`, `CoreAudio`, `CoreMIDI` frameworks).
- **Rust Toolchain:** `rustup` kênh `stable` (Rust Edition `2024`, kèm `clippy` và `rustfmt`).

### Tăng tốc biên dịch với `sccache` và `cargo-nextest`
Khi làm việc trên nhiều nhánh hoặc `git worktree` song song, việc biên dịch lại `gpui` và các thư viện đồ họa/âm thanh từ đầu rất tốn thời gian và dung lượng SSD nếu thiếu bộ nhớ đệm biên dịch dùng chung:

```bash
# 1. Cài đặt công cụ hỗ trợ biên dịch & chạy test tốc độ cao
brew install sccache cargo-nextest jq ripgrep

# 2. Bật sccache làm trình bọc biên dịch dùng chung trong ~/.cargo/config.toml
mkdir -p ~/.cargo
cat << 'EOF' >> ~/.cargo/config.toml
[build]
rustc-wrapper = "sccache"
EOF
```

> [!TIP]
> Giữ thư mục `target/` tách biệt cho từng worktree kết hợp **`sccache`** thay vì dùng chung một biến `CARGO_TARGET_DIR` duy nhất khi biên dịch song song — cách này tránh hoàn toàn hiện tượng tranh chấp khóa `.cargo-lock` mà vẫn tái sử dụng ~95% kết quả biên dịch `.rlib` đã cache.

---

## 2. Quy trình Kiểm định Chất lượng Cục bộ (Local Quality Gates)

Mọi thay đổi trước khi mở Pull Request cần vượt qua đủ **4 cổng kiểm định tất định** sau (không yêu cầu thiết bị âm thanh vật lý hay mở cửa sổ màn hình):

```bash
# 1. Cổng kiến trúc DAG, bất biến Real-Time Audio & đồng bộ trạng thái
./scripts/repo-gate.sh main..HEAD

# 2. Kiểm tra tĩnh Clippy nghiêm ngặt trên toàn bộ 14 crates (0 warnings)
cargo clippy --workspace --all-targets --locked -- -D warnings

# 3. Chạy toàn bộ unit tests, RT assert_no_alloc tests và headless #[gpui::test]
cargo nextest run --workspace --locked --no-fail-fast
# (Hoặc dùng trình chạy mặc định: cargo test --workspace --locked)

# 4. Xác nhận cấu hình Release biên dịch sạch
cargo check --workspace --all-targets --locked --release
```

---

## 3. Chạy Thử Ứng dụng Desktop (`isor-app`)

```bash
# Mở cửa sổ GPUI 1440x900 với dự án mẫu 4 rãnh "Midnight Core Showcase"
cargo run -p isor-app

# Mở cửa sổ và tự động phát nhạc ngay khi khởi động
cargo run -p isor-app -- --autoplay

# Mở một thư mục dự án <name>.isor/ cụ thể trên đĩa
cargo run -p isor-app -- path/to/project.isor

# Kiểm tra khởi động & biên dịch đồ thị âm thanh ở chế độ không cửa sổ (trả mã thoát 0)
cargo run -p isor-app -- --verify-boot
```

---

## 4. Quy chuẩn Đóng góp theo Tầng Kiến trúc

1. **Ranh giới DAG bất biến ([`AGENTS.md`](../AGENTS.md) §1):**
   - `<ui-crates>` (`isor-ui-kit`, `isor-*-ui`, `isor-workspace`) chỉ giao tiếp với `<backend-crates>` thông qua các trait, kênh giới hạn dung lượng và snapshot `Arc` bất biến trong `crates/isor-protocol`.
2. **An toàn Đường nóng Real-Time Audio (`crates/*/src/rt/**`):**
   - Không cấp phát/giải phóng heap, không gọi khóa chặn (`Mutex`, `RwLock`, `Condvar`), không I/O hay syscall ghi log trong luồng callback âm thanh; mọi tính năng DSP mới phải có bài kiểm thử bọc `assert_no_alloc`.
3. **Hiệu năng GPUI 120Hz & Kiểm thử Headless:**
   - Mọi tác vụ I/O chạy trên `cx.background_executor()`; đồng hồ Playhead và Peak/RMS Meter đọc trực tiếp từ `Atomic*` trong pha `Element::paint` mà không phát `cx.notify()` theo từng khung âm thanh; kiểm thử hành vi giao diện qua `#[gpui::test]` với `MockStudioBackend`.
4. **Xác thực DTO & Xử lý Lỗi Sản phẩm:**
   - Không sử dụng `.unwrap()`, `.expect()`, `panic!()`, `todo!()`, `unimplemented!()`, `dbg!()` trong mã nguồn sản phẩm (`crates/*/src/**`); mọi kiểu `pub struct` hỗ trợ `Deserialize` trong `isor-protocol` xác thực bất biến qua `#[serde(try_from = "Raw...")]`.
5. **Tài liệu Tham chiếu Crate (`docs/refs/`):**
   - Khi tích hợp thêm thư viện nền tảng hoặc FFI phức tạp mới, bổ sung tài liệu chữ ký API đã xác minh bằng trình biên dịch tại `docs/refs/<crate>-<version>.md` và cập nhật danh mục trong [`AGENTS.md`](../AGENTS.md) §5.
