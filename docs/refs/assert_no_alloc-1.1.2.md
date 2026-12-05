# Verified Crate Reference: `assert_no_alloc` v`1.1.2` (RT Allocation Guard, Rust 2024 Edition)

Authoritative, compiler- and runtime-verified API & behavior extracted from workspace-locked `assert_no_alloc = "1.1.2"` (`Cargo.lock: 1.1.2`). Read this sheet instead of scanning `~/.cargo/registry`.

---

## 1. Dependency & Default Features

- Workspace `Cargo.toml`: `assert_no_alloc = "1.1.2"` (dev-dependency in `crates/isor-engine/Cargo.toml`).
- **Default features of `1.1.2`:** `default = ["disable_release"]`.
  - `disable_release` (enabled by default): in `--release` (`not(debug_assertions)`), `assert_no_alloc()` and `permit_alloc()` compile to no-ops **AND `pub struct AllocDisabler` is NOT defined**.
  - `warn_debug` / `warn_release` (off by default): switches from aborting to incrementing `violation_count()` + printing to stderr. Note: `disable_release` and `warn_release` are mutually exclusive (`compile_error!`).

---

## 2. Exact Public API

```rust
// Active when NOT (feature = "disable_release" && !debug_assertions):
pub struct AllocDisabler; // unsafe impl GlobalAlloc for AllocDisabler (wraps std::alloc::System)

pub fn assert_no_alloc<T, F: FnOnce() -> T>(func: F) -> T;
pub fn permit_alloc<T, F: FnOnce() -> T>(func: F) -> T;
pub struct PermitDrop<T>(Option<T>); // Deref/DerefMut; runs Drop inside permit_alloc
```

---

## 3. MANDATORY `#[global_allocator]` Registration in Integration Tests

**CRITICAL VERIFIED FACT:** Calling `assert_no_alloc::assert_no_alloc(|| ...)` alone **DOES NOTHING** unless `AllocDisabler` is registered as the binary's `#[global_allocator]`! Without `#[global_allocator]`, `assert_no_alloc` only increments a thread-local counter while `std::alloc::System` still services allocations silently.

### Recommended Pattern for `crates/isor-engine/tests/rt_no_alloc.rs`

Put RT allocation tests in a **dedicated integration test file** (e.g., `crates/isor-engine/tests/rt_no_alloc.rs`), because Cargo compiles each `tests/*.rs` file as its own standalone test binary, isolating `#[global_allocator]` cleanly without polluting `crates/isor-engine/src/lib.rs`:

```rust
// Mandatory: #[cfg(debug_assertions)] ensures `cargo check/test --release` still compiles
// when default feature `disable_release` removes `AllocDisabler`.
#[cfg(debug_assertions)]
#[global_allocator]
static A: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

#[test]
fn offline_bounce_rt_hot_path_zero_alloc() {
    // 1. Setup / pre-allocate outside `assert_no_alloc`
    let mut engine = /* pre-built OfflineBounce / CompiledGraph + AudioBlockArena */;

    // 2. Render blocks inside `assert_no_alloc` — ANY alloc OR dealloc aborts with SIGABRT!
    assert_no_alloc::assert_no_alloc(|| {
        for _ in 0..100 {
            engine.process_block(/* pre-allocated slices */);
        }
    });
}
```

### Unit Tests in `lib.rs` (Alternative, Only If Needed)
If unit tests inside `crates/isor-engine/src/` also call `assert_no_alloc`, you would need:
```rust
#[cfg(all(test, debug_assertions))]
#[global_allocator]
static A: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;
```
Prefer the dedicated integration test binary (`tests/rt_no_alloc.rs`) so library unit tests remain decoupled from custom global allocators.

---

## 4. Runtime Verification Results (macOS, `cargo test` Debug & Release)

Verified directly on `isor-engine` (`Rust 2024`):
1. **Clean RT closure under `cargo test`:** passes (`0` allocs, `0` deallocs).
2. **Violating closure (`Vec::<u8>::with_capacity(64)`) under `cargo test` with `#[global_allocator]`:**
   - Prints `memory allocation of 64 bytes failed`
   - Calls `std::alloc::handle_alloc_error(layout)` -> terminates immediately with **signal 6 (`SIGABRT`)** (Cargo exits `101`).
3. **`cargo check --tests --release`:** compiles cleanly **only** when `#[global_allocator]` is guarded by `#[cfg(debug_assertions)]`. Without that `#[cfg]`, release builds fail with `cannot find struct AllocDisabler in crate assert_no_alloc`.

---

## 5. Discovered Quirks & Pitfalls

1. **Aborts (`SIGABRT`), does NOT unwind/panic:** You **cannot** write a `#[should_panic]` negative test for `assert_no_alloc` violations under default features—`handle_alloc_error` aborts the entire test runner process! If you want a negative self-check proving `AllocDisabler` is wired, run it in a child process (`std::process::Command::new(std::env::current_exe()?)`) or keep an `#[ignore]`d canary test.
2. **Forbids `dealloc` as well as `alloc`:** `AllocDisabler` checks `ALLOC_FORBID_COUNT` in **both** `GlobalAlloc::alloc` and `GlobalAlloc::dealloc`. Dropping a `Box`, `Vec`, `String`, or the last `Arc` inside `assert_no_alloc(|| ...)` aborts with `SIGABRT` — ideal for catching accidental graph/clip drops on the RT thread.
3. **Format/panic macros inside `assert_no_alloc`:** `println!`, `format!`, or `assert_eq!` failure formatting may allocate. Perform assertions (`assert!`, `assert_eq!`) on returned scalar values **after** `assert_no_alloc(|| ...)` returns.
4. **Thread-local scope:** `ALLOC_FORBID_COUNT` is `thread_local!`. Background threads (e.g., `rtrb` garbage collector) can freely allocate/deallocate while the RT test thread is inside `assert_no_alloc`.
