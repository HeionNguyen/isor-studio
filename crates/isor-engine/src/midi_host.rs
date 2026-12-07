//! CoreMIDI hardware input manager (`midir`) with per-port lock-free SPSC `rtrb` queues.

use std::sync::Arc;
use isor_protocol::{AtomicTelemetryBank, LiveMidiMessage, LiveMidiSource, RtMidiEvent};
use midir::{Ignore, MidiInput, MidiInputConnection};
use rtrb::{Consumer, Producer, RingBuffer};

/// Maximum hardware MIDI input ports simultaneously connected by [`MidiHost`].
pub const MAX_HARDWARE_MIDI_PORTS: usize = 8;

/// Default per-port SPSC queue capacity for incoming hardware MIDI events.
pub const DEFAULT_MIDI_QUEUE_CAPACITY: usize = 512;

struct PortCallbackState {
    tx: Producer<RtMidiEvent>,
    telemetry: Arc<AtomicTelemetryBank>,
}

/// Manages active CoreMIDI input connections (`Send + Sync`), degrading gracefully on headless CI.
pub struct MidiHost {
    port_names: Vec<String>,
    connections: Vec<MidiInputConnection<PortCallbackState>>,
}

impl std::fmt::Debug for MidiHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MidiHost")
            .field("port_names", &self.port_names)
            .field("connection_count", &self.connections.len())
            .finish()
    }
}

impl MidiHost {
    /// Connects up to [`MAX_HARDWARE_MIDI_PORTS`] available CoreMIDI input ports.
    ///
    /// Missing CoreMIDI permissions, sandbox `InitError`, or `0` attached controllers all return
    /// cleanly with an empty connection list so CI and headless bounces never fail.
    #[must_use]
    pub fn connect_available(
        telemetry: &Arc<AtomicTelemetryBank>,
        queue_capacity: usize,
    ) -> (Self, Vec<Consumer<RtMidiEvent>>) {
        let cap = queue_capacity.max(16);
        let Ok(mut scanner) = MidiInput::new("isor-studio-midi-scan") else {
            return (
                Self {
                    port_names: Vec::new(),
                    connections: Vec::new(),
                },
                Vec::new(),
            );
        };
        scanner.ignore(Ignore::SysexAndTime);

        let discovered_ports = scanner.ports();
        let mut port_names = Vec::new();
        let mut connections = Vec::new();
        let mut consumers = Vec::new();

        for (idx, port) in discovered_ports
            .iter()
            .take(MAX_HARDWARE_MIDI_PORTS)
            .enumerate()
        {
            let human_name = scanner
                .port_name(port)
                .unwrap_or_else(|_| "Hardware MIDI Port".to_owned());
            let port_id = port.id();

            let Ok(mut port_input) = MidiInput::new("isor-studio-midi-in") else {
                continue;
            };
            port_input.ignore(Ignore::SysexAndTime);
            let Some(matched_port) = port_input.find_port_by_id(port_id) else {
                continue;
            };

            let (tx, rx) = RingBuffer::<RtMidiEvent>::new(cap);
            let state = PortCallbackState {
                tx,
                telemetry: Arc::clone(telemetry),
            };
            let conn_label = if idx == 0 {
                "isor-midi-in-0"
            } else {
                "isor-midi-in"
            };

            let Ok(conn) = port_input.connect(
                &matched_port,
                conn_label,
                move |_stamp_us: u64, raw_bytes: &[u8], cb_state: &mut PortCallbackState| {
                    if let Some(message) = LiveMidiMessage::from_midi1_bytes(raw_bytes) {
                        cb_state.telemetry.record_midi_message(message);
                        let _ = cb_state.tx.push(RtMidiEvent {
                            message,
                            target_track_index: None,
                            source: LiveMidiSource::HardwarePort,
                            sample_offset: 0,
                        });
                    }
                },
                state,
            ) else {
                continue;
            };

            port_names.push(human_name);
            connections.push(conn);
            consumers.push(rx);
        }

        (
            Self {
                port_names,
                connections,
            },
            consumers,
        )
    }

    /// Names of currently connected hardware MIDI input ports.
    #[must_use]
    pub fn port_names(&self) -> &[String] {
        &self.port_names
    }

    /// Explicitly closes all CoreMIDI input connections.
    pub fn close(&mut self) {
        for conn in self.connections.drain(..) {
            let _ = conn.close();
        }
        self.port_names.clear();
    }
}

impl Drop for MidiHost {
    fn drop(&mut self) {
        self.close();
    }
}
