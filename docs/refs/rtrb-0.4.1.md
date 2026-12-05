# Verified Crate Reference: `rtrb` v`0.4.1` (Lock-Free SPSC Ring Buffer, Rust 2024 Edition)

Authoritative, compiler-verified API surface extracted from workspace-locked `rtrb = "0.4.1"` (`Cargo.lock: 0.4.1`). Read this sheet instead of scanning `~/.cargo/registry`.

---

## 1. Dependency & Imports

- `Cargo.toml`: `rtrb = { workspace = true }` (`rtrb = "0.4.1"`, default features `["std"]`).
- Key imports:

```rust
use rtrb::{Consumer, PeekError, PopError, Producer, PushError, RingBuffer};
// Optional batch/chunk API:
use rtrb::chunks::{ChunkError, ReadChunk, WriteChunk, WriteChunkUninit};
use rtrb::CopyToUninit;
```

---

## 2. Core SPSC API (Wait-Free & Zero-Alloc After Construction)

```rust
impl<T> RingBuffer<T> {
    #[must_use]
    pub fn new(capacity: usize) -> (Producer<T>, Consumer<T>);
    pub fn capacity(&self) -> usize;
}

impl<T> Producer<T> {
    pub fn push(&mut self, value: T) -> Result<(), PushError<T>>; // PushError::Full(T)
    pub fn slots(&self) -> usize;                                 // free write slots (atomic Acquire)
    pub fn cached_slots(&self) -> usize;                          // cached without atomic load
    pub fn is_full(&self) -> bool;
    pub fn is_abandoned(&self) -> bool;                           // true if Consumer dropped (sync restored in 0.4)
    pub fn buffer(&self) -> &RingBuffer<T>;

    // Chunked writes (for batch audio/MIDI slices):
    pub fn write_chunk(&mut self, n: usize) -> Result<WriteChunk<'_, T>, ChunkError> where T: Default;
    pub fn write_chunk_uninit(&mut self, n: usize) -> Result<WriteChunkUninit<'_, T>, ChunkError>;
    pub fn push_partial_slice<'a>(&mut self, slice: &'a [T]) -> (&'a [T], &'a [T]) where T: Copy;
    pub fn push_entire_slice(&mut self, slice: &[T]) -> Result<(), ChunkError> where T: Copy;
}

impl<T> Consumer<T> {
    pub fn pop(&mut self) -> Result<T, PopError>;                 // PopError::Empty
    pub fn peek(&self) -> Result<&T, PeekError>;                  // PeekError::Empty
    pub fn slots(&self) -> usize;                                 // readable items (atomic Acquire)
    pub fn cached_slots(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn is_abandoned(&self) -> bool;                           // true if Producer dropped (sync restored in 0.4)
    pub fn buffer(&self) -> &RingBuffer<T>;

    // Chunked reads:
    pub fn read_chunk(&mut self, n: usize) -> Result<ReadChunk<'_, T>, ChunkError>;
    pub fn pop_partial_slice<'a>(&mut self, slice: &'a mut [T]) -> (&'a mut [T], &'a mut [T]) where T: Copy;
    pub fn pop_entire_slice(&mut self, slice: &mut [T]) -> Result<(), ChunkError> where T: Copy;
}
```

---

## 3. Compiler-Verified `Send` / `Sync` Semantics

| Type | `Send` | `Sync` | Notes |
| --- | :---: | :---: | --- |
| `Producer<T>` | `T: Send` | **NO** | Uses `Cell<usize>` for cached head/tail; strictly single-thread producer. |
| `Consumer<T>` | `T: Send` | **NO** | Uses `Cell<usize>` for cached head/tail; strictly single-thread consumer. |

Because `Producer<T>` is `!Sync`, wrapping it in `Arc<Producer<T>>` will **not** compile. On the **control** (non-RT) side, if multiple UI/command threads may push commands, wrap `Producer<T>` in a control-thread-only `Mutex<Producer<T>>` (never touched by the RT thread), while the RT thread exclusively owns `Consumer<T>` with zero locks.

---

## 4. Idiomatic RT-Audio Patterns for `isor-engine`

### A. Lock-Free Graph Swap + Deferred Garbage Collection (Zero `drop()` on RT Thread)

```rust
// Control -> RT: new pre-compiled graphs
let (mut graph_tx, mut graph_rx) = RingBuffer::<Box<CompiledGraph>>::new(16);
// RT -> Collector: retired graphs to be deallocated off-RT
let (mut garbage_tx, mut garbage_rx) = RingBuffer::<Box<CompiledGraph>>::new(64);

// Inside RT callback (0 alloc, 0 drop):
while let Ok(next_graph) = graph_rx.pop() {
    // Only swap if garbage queue has a slot; otherwise keep active graph or
    // stash in a fixed-capacity RT retire slot so `drop()` NEVER runs on RT!
    if !garbage_tx.is_full() {
        let old = std::mem::replace(&mut active_graph, next_graph);
        let _ = garbage_tx.push(old); // guaranteed Ok because !is_full()
    } else {
        // Defer swap or store in fixed-size RT fallback slot; never drop `next_graph` here!
        break;
    }
}

// Background collector thread (non-RT):
while !garbage_rx.is_abandoned() {
    while let Ok(retired) = garbage_rx.pop() {
        drop(retired); // heap deallocation happens safely off-RT
    }
    std::thread::sleep(std::time::Duration::from_millis(16));
}
```

### B. Live MIDI (CoreMIDI & Computer Keyboard `Cmd+K`) -> RT

- Use a `Copy` event struct (e.g., `LiveMidiEvent { status: u8, data1: u8, data2: u8, sample_offset: u32 }`) so `needs_drop::<LiveMidiEvent>() == false`.
- Use separate SPSC queues for separate producer threads (e.g., `kbd_midi_rx` for UI `Cmd+K` keyboard, `hw_midi_rx` for CoreMIDI) and drain both at the top of each RT render block via `while let Ok(ev) = rx.pop() { ... }`.

---

## 5. Discovered Quirks & RT Pitfalls

1. **CRITICAL: Dropping `PushError::Full(val)` on RT deallocates!** If `garbage_tx.push(old_box)` returns `Err(PushError::Full(old_box))` and you write `let _ = garbage_tx.push(old_box);`, `old_box` is **immediately dropped on the RT thread** (triggering `assert_no_alloc` SIGABRT!). Always check `!garbage_tx.is_full()` *before* popping/replacing a heap-owning value, and size the garbage ring generously (e.g., 64–256 slots).
2. **CRITICAL: Never drop the last endpoint (`Producer` or `Consumer`) on the RT thread.** When the second of the pair drops, `RingBuffer<T>::drop` calls `drop_in_place` on remaining items and frees the backing buffer. Always keep the non-RT endpoint alive until after the audio stream has stopped, or drain/drop both on the control thread.
3. **`is_abandoned()` in `0.4.1`:** Synchronizes with `Acquire` ordering (restored in `rtrb 0.4` after Rust 1.74 regression), making `while !garbage_rx.is_abandoned()` reliable for background collector shutdown.
