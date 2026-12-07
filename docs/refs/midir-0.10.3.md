# Verified Crate Reference: `midir` v`0.10.3` (Locked `0.10.4` in `Cargo.lock`, macOS CoreMIDI, Rust 2024 Edition)

Authoritative, compiler-verified API surface extracted from workspace-locked `midir` (`Cargo.toml: "0.10.3"` -> resolved `Cargo.lock: 0.10.4`). Read this sheet instead of scanning `~/.cargo/registry`.

---

## 1. Dependency & Imports

- `Cargo.toml`: `midir = { workspace = true }` (`midir = "0.10.3"`, default features; macOS backend is CoreMIDI via `coremidi 0.8.0`).
- Key imports:

```rust
use midir::{
    ConnectError, ConnectErrorKind, Ignore, InitError, MidiIO, MidiInput,
    MidiInputConnection, MidiInputPort, MidiInputPorts, PortInfoError,
};
```

---

## 2. `MidiInput` Enumeration & Connection Signatures

```rust
impl MidiInput {
    pub fn new(client_name: &str) -> Result<Self, InitError>;
    pub fn ignore(&mut self, flags: Ignore);
    pub fn ports(&self) -> MidiInputPorts; // Vec<MidiInputPort>
    pub fn port_count(&self) -> usize;
    pub fn port_name(&self, port: &MidiInputPort) -> Result<String, PortInfoError>;
    pub fn find_port_by_id(&self, id: String) -> Option<MidiInputPort>;

    pub fn connect<F, T: Send>(
        self,
        port: &MidiInputPort,
        port_name: &str,
        callback: F,
        data: T,
    ) -> Result<MidiInputConnection<T>, ConnectError<MidiInput>>
    where
        F: FnMut(u64, &[u8], &mut T) + Send + 'static;
}

impl<T> MidiInputConnection<T> {
    pub fn close(self) -> (MidiInput, T);
}
```

### `Ignore` Flags (Bitwise OR supported)
```rust
pub enum Ignore {
    None = 0x00,
    Sysex = 0x01,
    Time = 0x02,
    SysexAndTime = 0x03,
    ActiveSense = 0x04,
    SysexAndActiveSense = 0x05,
    TimeAndActiveSense = 0x06,
    All = 0x07,
}
```
Recommended for live DAW note/CC input: `midi_in.ignore(Ignore::Sysex | Ignore::Time | Ignore::ActiveSense)` (or `Ignore::None` if SysEx/clock is needed).

---

## 3. Callback Semantics & Lock-Free Forwarding Pattern

- **Callback signature:** `FnMut(stamp_us: u64, message: &[u8], user_data: &mut T) + Send + 'static`.
  - `stamp_us`: monotonic timestamp in **microseconds** (derived from `AudioConvertHostTimeToNanos` on CoreMIDI) relative to an arbitrary per-connection origin.
  - `message`: raw MIDI 1.0 message bytes (e.g., Note On `0x90..=0x9F` 3 bytes, Note Off `0x80..=0x8F` 3 bytes, CC `0xB0..=0xBF` 3 bytes). Always guard `message.len()` before indexing.
- **Lock-free pattern:** Pass an `rtrb::Producer<LiveMidiEvent>` (which is `Send`) as `data: T` into `connect(...)`. Inside the CoreMIDI callback, parse `message` into a `Copy` event struct and call `let _ = prod.push(ev);` (zero heap allocations, wait-free).

```rust
pub fn connect_first_midi_port(
    tx: rtrb::Producer<[u8; 3]>,
) -> Result<Option<(String, MidiInputConnection<rtrb::Producer<[u8; 3]>>)>, String> {
    let mut midi_in = MidiInput::new("isor-studio-midi-in").map_err(|e| e.to_string())?;
    midi_in.ignore(Ignore::SysexAndTime);
    let ports = midi_in.ports();
    let Some(port) = ports.first() else {
        return Ok(None); // Headless / zero MIDI hardware is normal!
    };
    let name = midi_in
        .port_name(port)
        .unwrap_or_else(|_| "Unknown MIDI Device".to_string());
    let conn = midi_in
        .connect(
            port,
            "isor-in",
            move |_stamp_us: u64, msg: &[u8], prod: &mut rtrb::Producer<[u8; 3]>| {
                if msg.len() >= 3 {
                    let _ = prod.push([msg[0], msg[1], msg[2]]);
                }
            },
            tx,
        )
        .map_err(|e| e.to_string())?;
    Ok(Some((name, conn)))
}
```

---

## 4. Compiler-Verified `Send` / `Sync` Semantics (macOS CoreMIDI)

Verified by `rustc` on `midir 0.10.4` (macOS CoreMIDI):

| Type | `Send` | `Sync` | Notes |
| --- | :---: | :---: | --- |
| `MidiInput` | Yes | Yes | Consumed by `connect(self, ...)`. |
| `MidiInputPort` | Yes | Yes | `Clone + PartialEq`; `port.id() -> String`. |
| `MidiInputConnection<T>` (for `T: Send`) | **Yes** | **Yes** | Wraps `Arc<Mutex<HandlerData<T>>>` internally; safe to store directly in a `Send + Sync` controller struct (unlike `cpal::Stream`). |

---

## 5. Headless / CI Safety & Discovered Quirks

1. **Zero MIDI ports on CI:** `MidiInput::new(...)` may return `Err(InitError)` in restricted sandboxes, or `ports()` may return an empty `Vec`. Treat both gracefully as "no hardware MIDI connected" so `OfflineBounce` and headless tests never fail.
2. **`connect(self, ...)` consumes `MidiInput`:** To connect to **multiple** MIDI input ports simultaneously, instantiate a separate `MidiInput::new(...)` per port (reusing the `MidiInputPort` handles or matching by `port.id()`), and keep all returned `MidiInputConnection<T>` handles alive in a `Vec`. Dropping a `MidiInputConnection` closes the CoreMIDI port automatically.
3. **SPSC constraint with `rtrb`:** If connecting multiple hardware MIDI ports + Computer Keyboard (`Cmd+K`), remember `rtrb` is strictly **single-producer**. Either give each MIDI source its own `rtrb::RingBuffer` (polled in the RT callback) or merge non-RT sources on a single producer thread before pushing into one SPSC `rtrb` queue.
4. **CoreMIDI callback mutex:** Internally on macOS, `midir`'s CoreMIDI backend locks an internal `Mutex<HandlerData<T>>` per incoming packet list on the CoreMIDI thread (not the CoreAudio thread). Keep the callback tiny (`prod.push` + atomic MIDI-activity pulse) and never call back into `isor-engine` control locks from it.
