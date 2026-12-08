//! Hardware MIDI output (F-058, spec `.agents/spec/midi-output.md`).
//!
//! *Split across two threads by construction*: the audio callback only pushes
//! [`MidiOutEvent`]s into a lock-free ring (never a syscall, never a lock),
//! while [`MidiOutputHub`] owns a worker thread that holds the `midir`
//! connections and writes to them. Opening a port therefore happens **inside**
//! that thread — `MidiOutputConnection` is only guaranteed `Send` on some
//! backends, so nothing here may be handed across a thread boundary.
//!
//! Every event is **block-quantized**: [`crate::Sequencer`] fires note ons at
//! the block boundary they fall into, so the tap inherits that resolution.
//! Sub-block timestamps would claim a precision the engine does not have.
//!
//! The document owns the bindings (`MidiTrack::midi_out` and
//! `ProjectMetadata::midi_clock_out`); this module only executes them. Offline
//! engines build a disabled tap, so rendering never waits for hardware.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::Duration;

use midir::{MidiOutput, MidiOutputConnection};

use crate::realtime::commands::NoteEvent;
use crate::realtime::sequencer::{RtCtrl, RtCtrlKind};

/// Ring capacity: a burst of a few chords' worth of notes plus clock ticks.
/// Overflows are counted, never blocked on.
pub const MIDI_OUT_QUEUE_CAPACITY: usize = 512;

/// Clock pulses per quarter note (MIDI wire convention).
const CLOCK_PPQN: f64 = 24.0;

/// Upper bound on clock ticks scheduled per block segment. A 300 BPM
/// 128-frame block carries well under one tick; the guard only keeps a
/// pathological tempo from spinning the scheduling loop.
const MAX_CLOCKS_PER_SEGMENT: usize = 64;

/// How long [`MidiOutputHub::set_bindings`] waits for the worker to open /
/// close ports before giving up.
///
/// This is a guard against a wedged worker, not a per-frame budget: the call
/// only runs when the routing changes, off the audio thread. The first
/// `MidiOutput::new` on macOS starts `MIDIServer` (`MIDIClientCreate`) and can
/// take well over a second on a cold or loaded machine, so a tight 250 ms
/// budget failed the binding pass (and the CI test) instead of opening the
/// port.
const BINDING_TIMEOUT: Duration = Duration::from_secs(2);

/// One message the audio thread hands to the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidiOutKind {
    /// Note on, velocity already in the 1..=127 wire range.
    NoteOn { note: u8, velocity: u8 },
    /// Note off.
    NoteOff { note: u8 },
    /// Control change.
    Cc { number: u8, value: u8 },
    /// Pitch bend, centre 0, range -8192..=8191.
    PitchBend { value: i16 },
    /// Channel pressure (mono aftertouch).
    ChannelPressure { value: u8 },
    /// Polyphonic aftertouch for one pitch.
    PolyPressure { note: u8, value: u8 },
    /// Program change.
    Program { program: u8 },
    /// MIDI clock (`0xF8`), 24 per quarter note.
    Clock,
    /// Start from the beginning (`0xFA`).
    Start,
    /// Continue from the current position (`0xFB`).
    Continue,
    /// Stop (`0xFC`).
    Stop,
    /// Silence every port: CC 120 + CC 123 on all 16 channels.
    AllNotesOff,
}

/// One event with the track that produced it (ignored by the global kinds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MidiOutEvent {
    /// Source MIDI track, 0..=15. Unused by clock / transport kinds.
    pub track: u8,
    /// MIDI channel, 0..=15.
    pub channel: u8,
    /// What to send.
    pub kind: MidiOutKind,
}

impl MidiOutEvent {
    /// A transport-wide message (clock, start, stop, all-notes-off).
    pub fn global(kind: MidiOutKind) -> Self {
        Self {
            track: 0,
            channel: 0,
            kind,
        }
    }

    /// Whether the event goes to every port instead of one track's port.
    pub fn is_global(&self) -> bool {
        matches!(
            self.kind,
            MidiOutKind::Clock
                | MidiOutKind::Start
                | MidiOutKind::Continue
                | MidiOutKind::Stop
                | MidiOutKind::AllNotesOff
        )
    }
}

/// Encodes one event into raw MIDI bytes. Returns the buffer and its length
/// (system real-time messages are one byte, everything else is three).
///
/// Pure and allocation-free, so the wire format is testable without a device.
pub fn encode(event: MidiOutEvent) -> ([u8; 3], usize) {
    let channel = event.channel & 0x0F;
    match event.kind {
        MidiOutKind::NoteOn { note, velocity } => {
            ([0x90 | channel, note & 0x7F, velocity.clamp(1, 127)], 3)
        }
        MidiOutKind::NoteOff { note } => ([0x80 | channel, note & 0x7F, 0], 3),
        MidiOutKind::Cc { number, value } => ([0xB0 | channel, number & 0x7F, value & 0x7F], 3),
        MidiOutKind::PitchBend { value } => {
            // 14-bit unsigned, LSB first, centred on 8192.
            let raw = (i32::from(value.clamp(-8192, 8191)) + 8192) & 0x3FFF;
            ([0xE0 | channel, (raw & 0x7F) as u8, (raw >> 7) as u8], 3)
        }
        MidiOutKind::ChannelPressure { value } => ([0xD0 | channel, value & 0x7F, 0], 2),
        MidiOutKind::PolyPressure { note, value } => {
            ([0xA0 | channel, note & 0x7F, value & 0x7F], 3)
        }
        MidiOutKind::Program { program } => ([0xC0 | channel, program & 0x7F, 0], 2),
        MidiOutKind::Clock => ([0xF8, 0, 0], 1),
        MidiOutKind::Start => ([0xFA, 0, 0], 1),
        MidiOutKind::Continue => ([0xFB, 0, 0], 1),
        MidiOutKind::Stop => ([0xFC, 0, 0], 1),
        // Expanded by the worker: 16 channels × (CC 120, CC 123).
        MidiOutKind::AllNotesOff => ([0, 0, 0], 0),
    }
}

/// The audio-thread end: a producer plus the flags the control side publishes.
///
/// Every method is a no-op when the engine has no hub (offline rendering) or
/// when no track is bound, so an unbound project pays one atomic load per
/// event and nothing else.
pub struct MidiOutTap {
    producer: Option<rtrb::Producer<MidiOutEvent>>,
    /// Bit `t` set = track `t` has a hardware port.
    enabled: Arc<AtomicU32>,
    /// Send clock + start/stop (document flag).
    clock: Arc<AtomicBool>,
    /// Events the ring could not hold (reported, never retried).
    dropped: Arc<AtomicU64>,
}

impl MidiOutTap {
    /// The offline / no-hub tap: every method returns immediately.
    pub fn disabled() -> Self {
        Self {
            producer: None,
            enabled: Arc::new(AtomicU32::new(0)),
            clock: Arc::new(AtomicBool::new(false)),
            dropped: Arc::new(AtomicU64::new(0)),
        }
    }

    /// A tap writing into `producer`, gated by the shared flags.
    pub fn new(
        producer: rtrb::Producer<MidiOutEvent>,
        enabled: Arc<AtomicU32>,
        clock: Arc<AtomicBool>,
        dropped: Arc<AtomicU64>,
    ) -> Self {
        Self {
            producer: Some(producer),
            enabled,
            clock,
            dropped,
        }
    }

    /// Whether any track is bound to a port. Cheap enough for a per-event
    /// check and for the clock path.
    pub fn any_bound(&self) -> bool {
        self.producer.is_some() && self.enabled.load(Ordering::Relaxed) != 0
    }

    /// Pushes one event unless the track is unbound. RT-safe.
    fn push(&mut self, event: MidiOutEvent) {
        let Some(producer) = self.producer.as_mut() else {
            return;
        };
        if event.is_global() {
            if self.enabled.load(Ordering::Relaxed) == 0 {
                return;
            }
        } else {
            let bit = 1u32 << (event.track & 0x1F);
            if self.enabled.load(Ordering::Relaxed) & bit == 0 {
                return;
            }
        }
        if producer.push(event).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Forwards one scheduled note for `track`. RT-safe.
    pub fn note(&mut self, track: usize, channel: u8, event: NoteEvent) {
        if track >= 16 {
            return;
        }
        let kind = match event {
            NoteEvent::On { note, velocity } => MidiOutKind::NoteOn {
                note,
                // The wire range starts at 1: a 0 velocity is a note off, and
                // a near-silent note must still be a note.
                velocity: (velocity * 127.0).round().clamp(1.0, 127.0) as u8,
            },
            NoteEvent::Off { note } => MidiOutKind::NoteOff { note },
        };
        self.push(MidiOutEvent {
            track: track as u8,
            channel: channel & 0x0F,
            kind,
        });
    }

    /// Forwards one scheduled controller. Every kind the sequencer can produce
    /// has a wire form, so nothing is filtered here. RT-safe.
    pub fn ctrl(&mut self, track: usize, ctrl: RtCtrl) {
        if track >= 16 {
            return;
        }
        let kind = match ctrl.kind {
            RtCtrlKind::Cc(number) => MidiOutKind::Cc {
                number,
                value: ctrl.value_7bit(),
            },
            RtCtrlKind::PitchBend => MidiOutKind::PitchBend {
                value: ctrl.value_i14(),
            },
            RtCtrlKind::ChannelPressure => MidiOutKind::ChannelPressure {
                value: ctrl.value_7bit(),
            },
            RtCtrlKind::PolyPressure(note) => MidiOutKind::PolyPressure {
                note,
                value: ctrl.value_7bit(),
            },
            RtCtrlKind::Program => MidiOutKind::Program {
                program: ctrl.value_7bit(),
            },
        };
        self.push(MidiOutEvent {
            track: track as u8,
            channel: ctrl.channel & 0x0F,
            kind,
        });
    }

    /// One clock pulse, if clock output is on and at least one port exists.
    /// RT-safe.
    pub fn clock(&mut self) {
        if !self.clock.load(Ordering::Relaxed) {
            return;
        }
        self.push(MidiOutEvent::global(MidiOutKind::Clock));
    }

    /// Transport message (start / continue / stop). RT-safe.
    pub fn transport(&mut self, kind: MidiOutKind) {
        self.push(MidiOutEvent::global(kind));
    }

    /// Belt-and-braces silence for stop / panic. RT-safe.
    pub fn all_notes_off(&mut self) {
        self.push(MidiOutEvent::global(MidiOutKind::AllNotesOff));
    }
}

/// Ticks one clock pulse covers: 24 per quarter note, independent of the meter.
pub fn clock_step_ticks() -> f64 {
    f64::from(crate::realtime::sequencer::TICKS_PER_QUARTER) / CLOCK_PPQN
}

/// Clock positions inside the tick window `[t0, t1)`, ascending.
///
/// Absolute indices (not an accumulator) keep the pulse grid from drifting:
/// the position of pulse `k` is always `k · step`.
pub fn clock_ticks_in(t0: f64, t1: f64) -> impl Iterator<Item = f64> {
    let step = clock_step_ticks();
    let mut index = (t0 / step).ceil();
    let mut emitted = 0usize;
    std::iter::from_fn(move || {
        if emitted >= MAX_CLOCKS_PER_SEGMENT || !step.is_finite() || step <= 0.0 {
            return None;
        }
        let tick = index * step;
        // `is_finite` also catches a NaN window start: `NaN >= t1` is false,
        // so a plain comparison would emit forever.
        if !tick.is_finite() || tick >= t1 {
            return None;
        }
        index += 1.0;
        emitted += 1;
        Some(tick)
    })
}

/// MIDI output failure. Every variant is user-visible.
#[derive(Debug, thiserror::Error)]
pub enum MidiOutputError {
    #[error("MIDI output unavailable: {0}")]
    Backend(#[from] midir::InitError),
    #[error("MIDI port '{0}' is no longer present")]
    Port(String),
    #[error("the MIDI output thread is not running")]
    ThreadGone,
    #[error("the MIDI output thread did not answer in time")]
    Timeout,
}

/// One open port: the connection plus the tracks routed into it.
struct OpenPort {
    name: String,
    tracks: Vec<u8>,
    conn: MidiOutputConnection,
}

impl OpenPort {
    /// CC 120 (all sound off) + CC 123 (all notes off) on every channel: the
    /// net that catches whatever the pitch-matched releases missed.
    fn silence(&mut self) {
        for channel in 0..16u8 {
            for controller in [120u8, 123] {
                let _ = self.conn.send(&[0xB0 | channel, controller, 0]);
            }
        }
    }
}

/// Commands the control side sends to the worker thread.
enum WorkerCmd {
    SetPorts {
        bindings: Vec<(String, Vec<u8>)>,
        reply: Sender<Vec<String>>,
    },
    AllNotesOff,
    Quit,
}

/// Owns the sender thread and the published binding flags.
///
/// `set_bindings` is the single entry point (same shape as the input hub): the
/// caller recomputes the desired binding list from the document and only calls
/// this when it changed.
pub struct MidiOutputHub {
    cmd: Option<Sender<WorkerCmd>>,
    enabled: Arc<AtomicU32>,
    clock: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for MidiOutputHub {
    fn drop(&mut self) {
        if let Some(cmd) = self.cmd.take() {
            let _ = cmd.send(WorkerCmd::Quit);
        }
        // Detached on purpose: a wedged driver must not hang the app on quit.
        // The worker exits on the `Quit` above (or when the command channel
        // closes) within one poll interval.
        self.thread.take();
    }
}

impl MidiOutputHub {
    /// Spawns the worker and takes the event ring's consumer end.
    pub fn new(
        events: rtrb::Consumer<MidiOutEvent>,
        enabled: Arc<AtomicU32>,
        clock: Arc<AtomicBool>,
        dropped: Arc<AtomicU64>,
    ) -> Result<Self, MidiOutputError> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("glitcherz-midi-out".to_string())
            .spawn(move || worker(cmd_rx, events))
            .map_err(|_| MidiOutputError::ThreadGone)?;
        Ok(Self {
            cmd: Some(cmd_tx),
            enabled,
            clock,
            dropped,
            thread: Some(thread),
        })
    }

    /// Output ports the backend reports right now. Allocates (driver query):
    /// a menu action, not a per-frame call.
    pub fn list_ports() -> Result<Vec<String>, MidiOutputError> {
        let output = MidiOutput::new("GlitcherZ")?;
        let mut names = Vec::new();
        for port in output.ports() {
            if let Ok(name) = output.port_name(&port) {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    /// How many events the audio thread could not enqueue (diagnostics).
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Turns clock output on / off without touching the ports.
    pub fn set_clock(&mut self, on: bool) {
        self.clock.store(on, Ordering::Relaxed);
    }

    /// Applies the desired `(port, tracks)` list: opens what appeared, closes
    /// what left, republishes the routing of what stayed.
    ///
    /// Ports that cannot be opened are **reported**, not fatal — one missing
    /// device must not take the others down (same policy as the input hub).
    pub fn set_bindings(
        &mut self,
        bindings: &[(String, Vec<usize>)],
    ) -> Result<Vec<String>, MidiOutputError> {
        let mut mask = 0u32;
        let mut wire: Vec<(String, Vec<u8>)> = Vec::with_capacity(bindings.len());
        for (port, tracks) in bindings {
            let mut list: Vec<u8> = Vec::new();
            for &track in tracks {
                if track < 16 {
                    mask |= 1u32 << track;
                    let track = track as u8;
                    if !list.contains(&track) {
                        list.push(track);
                    }
                }
            }
            wire.push((port.clone(), list));
        }
        // Publish before opening: the audio thread may already have notes for
        // a track whose port is about to come up, and a dropped first block is
        // cheaper than a note held forever by a port that is not there yet.
        self.enabled.store(mask, Ordering::Relaxed);

        let Some(cmd) = self.cmd.as_ref() else {
            return Err(MidiOutputError::ThreadGone);
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        cmd.send(WorkerCmd::SetPorts {
            bindings: wire,
            reply: reply_tx,
        })
        .map_err(|_| MidiOutputError::ThreadGone)?;
        reply_rx
            .recv_timeout(BINDING_TIMEOUT)
            .map_err(|_| MidiOutputError::Timeout)
    }

    /// Silences every port now (the panic button / transport stop).
    pub fn all_notes_off(&mut self) {
        if let Some(cmd) = self.cmd.as_ref() {
            let _ = cmd.send(WorkerCmd::AllNotesOff);
        }
    }
}

/// The worker thread: owns every `midir` object, so nothing crosses a thread
/// boundary. Polls at ~1 ms, which bounds the send latency (the events are
/// already block-quantized, so a finer poll buys nothing).
fn worker(cmd_rx: Receiver<WorkerCmd>, mut events: rtrb::Consumer<MidiOutEvent>) {
    let mut ports: Vec<OpenPort> = Vec::new();
    loop {
        loop {
            match cmd_rx.try_recv() {
                Ok(WorkerCmd::SetPorts { bindings, reply }) => {
                    let missing = apply_bindings(&mut ports, bindings);
                    let _ = reply.send(missing);
                }
                Ok(WorkerCmd::AllNotesOff) => {
                    for port in &mut ports {
                        port.silence();
                    }
                }
                Ok(WorkerCmd::Quit) | Err(TryRecvError::Disconnected) => {
                    for port in &mut ports {
                        port.silence();
                    }
                    return;
                }
                Err(TryRecvError::Empty) => break,
            }
        }

        let mut drained = 0usize;
        while let Ok(event) = events.pop() {
            dispatch(&mut ports, event);
            drained += 1;
            if drained >= 256 {
                break;
            }
        }
        if drained == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Sends one event to its port (or to every port for the global kinds).
fn dispatch(ports: &mut [OpenPort], event: MidiOutEvent) {
    if event.kind == MidiOutKind::AllNotesOff {
        for port in ports.iter_mut() {
            port.silence();
        }
        return;
    }
    let (bytes, len) = encode(event);
    if len == 0 {
        return;
    }
    if event.is_global() {
        for port in ports.iter_mut() {
            let _ = port.conn.send(&bytes[..len]);
        }
        return;
    }
    if let Some(port) = ports
        .iter_mut()
        .find(|port| port.tracks.contains(&event.track))
    {
        let _ = port.conn.send(&bytes[..len]);
    }
}

/// Diffs the desired bindings against the open ports. Returns the names that
/// could not be opened.
fn apply_bindings(ports: &mut Vec<OpenPort>, bindings: Vec<(String, Vec<u8>)>) -> Vec<String> {
    // 1. Close ports that are no longer wanted (silencing them first: their
    //    notes would otherwise hang on the device forever).
    ports.retain_mut(|port| {
        let keep = bindings.iter().any(|(name, _)| name == &port.name);
        if !keep {
            port.silence();
        }
        keep
    });

    let mut missing = Vec::new();
    for (name, tracks) in bindings {
        if let Some(open) = ports.iter_mut().find(|port| port.name == name) {
            open.tracks = tracks;
            continue;
        }
        match open_port(&name) {
            Ok(conn) => ports.push(OpenPort { name, tracks, conn }),
            Err(_) => missing.push(name),
        }
    }
    missing
}

/// Opens one output port by name.
fn open_port(name: &str) -> Result<MidiOutputConnection, MidiOutputError> {
    let output = MidiOutput::new("GlitcherZ")?;
    let port = output
        .ports()
        .into_iter()
        .find(|port| output.port_name(port).is_ok_and(|n| n == name));
    match port {
        Some(port) => output
            .connect(&port, "glitcherz-out")
            .map_err(|_| MidiOutputError::Port(name.to_string())),
        None => Err(MidiOutputError::Port(name.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::{MidiOutEvent, MidiOutKind, MidiOutTap, clock_step_ticks, clock_ticks_in, encode};
    use crate::realtime::commands::NoteEvent;
    use crate::realtime::sequencer::{RtCtrl, RtCtrlKind};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

    fn event(channel: u8, kind: MidiOutKind) -> MidiOutEvent {
        MidiOutEvent {
            track: 0,
            channel,
            kind,
        }
    }

    #[test]
    fn note_bytes_carry_the_channel_and_the_wire_range() {
        assert_eq!(
            encode(event(
                0,
                MidiOutKind::NoteOn {
                    note: 60,
                    velocity: 100
                }
            )),
            ([0x90, 60, 100], 3)
        );
        assert_eq!(
            encode(event(
                3,
                MidiOutKind::NoteOn {
                    note: 61,
                    velocity: 127
                }
            )),
            ([0x93, 61, 127], 3)
        );
        assert_eq!(
            encode(event(15, MidiOutKind::NoteOff { note: 61 })),
            ([0x8F, 61, 0], 3)
        );
    }

    #[test]
    fn controllers_map_to_their_status_bytes() {
        assert_eq!(
            encode(event(
                1,
                MidiOutKind::Cc {
                    number: 7,
                    value: 100
                }
            )),
            ([0xB1, 7, 100], 3)
        );
        assert_eq!(
            encode(event(0, MidiOutKind::Program { program: 42 })),
            ([0xC0, 42, 0], 2)
        );
        assert_eq!(
            encode(event(0, MidiOutKind::ChannelPressure { value: 64 })),
            ([0xD0, 64, 0], 2)
        );
        assert_eq!(
            encode(event(
                0,
                MidiOutKind::PolyPressure {
                    note: 72,
                    value: 30
                }
            )),
            ([0xA0, 72, 30], 3)
        );
    }

    #[test]
    fn pitch_bend_is_fourteen_bit_and_centred() {
        assert_eq!(
            encode(event(0, MidiOutKind::PitchBend { value: 0 })),
            ([0xE0, 0x00, 0x40], 3)
        );
        assert_eq!(
            encode(event(0, MidiOutKind::PitchBend { value: 8191 })),
            ([0xE0, 0x7F, 0x7F], 3)
        );
        assert_eq!(
            encode(event(0, MidiOutKind::PitchBend { value: -8192 })),
            ([0xE0, 0x00, 0x00], 3)
        );
    }

    #[test]
    fn transport_and_clock_are_single_bytes() {
        assert_eq!(encode(event(0, MidiOutKind::Clock)), ([0xF8, 0, 0], 1));
        assert_eq!(encode(event(0, MidiOutKind::Start)), ([0xFA, 0, 0], 1));
        assert_eq!(encode(event(0, MidiOutKind::Continue)), ([0xFB, 0, 0], 1));
        assert_eq!(encode(event(0, MidiOutKind::Stop)), ([0xFC, 0, 0], 1));
        // All-notes-off is expanded by the worker, not encoded.
        assert_eq!(encode(event(0, MidiOutKind::AllNotesOff)).1, 0);
    }

    #[test]
    fn clock_grid_is_24_per_quarter_and_does_not_drift() {
        // 960 PPQ / 24 = 40 ticks per pulse, regardless of the meter.
        assert!((clock_step_ticks() - 40.0).abs() < 1e-9);
        let ticks: Vec<f64> = clock_ticks_in(0.0, 385.0).collect();
        assert_eq!(
            ticks,
            vec![
                0.0, 40.0, 80.0, 120.0, 160.0, 200.0, 240.0, 280.0, 320.0, 360.0
            ]
        );
        // A window starting mid-pulse emits the next grid point, not an
        // offset one: the grid is absolute.
        let later: Vec<f64> = clock_ticks_in(41.0, 121.0).collect();
        assert_eq!(later, vec![80.0, 120.0]);
    }

    /// A tap wired to a real ring, so the gating rules can be asserted.
    fn tap(mask: u32, clock: bool) -> (MidiOutTap, rtrb::Consumer<MidiOutEvent>, Arc<AtomicU32>) {
        let (producer, consumer) = rtrb::RingBuffer::new(64);
        let enabled = Arc::new(AtomicU32::new(mask));
        let tap = MidiOutTap::new(
            producer,
            enabled.clone(),
            Arc::new(AtomicBool::new(clock)),
            Arc::new(AtomicU64::new(0)),
        );
        (tap, consumer, enabled)
    }

    #[test]
    fn only_bound_tracks_reach_the_ring() {
        let (mut tap, mut rx, enabled) = tap(0b10, false);
        tap.note(0, 0, NoteEvent::Off { note: 60 });
        assert!(rx.pop().is_err(), "track 0 is unbound");
        tap.note(1, 2, NoteEvent::Off { note: 60 });
        let event = rx.pop().expect("track 1 is bound");
        assert_eq!(event.track, 1);
        assert_eq!(event.channel, 2);
        assert_eq!(event.kind, MidiOutKind::NoteOff { note: 60 });

        // Binding is published through the shared mask, read per event.
        enabled.store(0, Ordering::Relaxed);
        tap.note(1, 0, NoteEvent::Off { note: 60 });
        assert!(rx.pop().is_err(), "unbinding stops the stream at once");
    }

    #[test]
    fn velocity_is_quantized_and_never_zero() {
        let (mut tap, mut rx, _) = tap(1, false);
        tap.note(
            0,
            0,
            NoteEvent::On {
                note: 60,
                velocity: 1.0,
            },
        );
        assert_eq!(
            rx.pop().unwrap().kind,
            MidiOutKind::NoteOn {
                note: 60,
                velocity: 127
            }
        );
        // A near-silent note is still a note: MIDI 0 would mean note-off.
        tap.note(
            0,
            0,
            NoteEvent::On {
                note: 60,
                velocity: 0.0,
            },
        );
        assert_eq!(
            rx.pop().unwrap().kind,
            MidiOutKind::NoteOn {
                note: 60,
                velocity: 1
            }
        );
    }

    #[test]
    fn controllers_keep_their_kind_and_channel() {
        let (mut tap, mut rx, _) = tap(1, false);
        tap.ctrl(0, RtCtrl::new(0, 9, RtCtrlKind::PitchBend, 4096));
        let event = rx.pop().unwrap();
        assert_eq!(event.channel, 9);
        assert_eq!(event.kind, MidiOutKind::PitchBend { value: 4096 });

        tap.ctrl(0, RtCtrl::new(0, 0, RtCtrlKind::Cc(64), 200));
        assert_eq!(
            rx.pop().unwrap().kind,
            MidiOutKind::Cc {
                number: 64,
                value: 127
            },
            "the 7-bit clamp keeps a bad value inside the wire range"
        );
    }

    #[test]
    fn clock_follows_the_project_flag() {
        let (mut on, mut on_rx, _) = tap(1, true);
        on.clock();
        assert_eq!(on_rx.pop().unwrap().kind, MidiOutKind::Clock);

        let (mut off, mut off_rx, _) = tap(1, false);
        off.clock();
        assert!(off_rx.pop().is_err(), "clock off must not reach the ring");
    }

    /// The worker answers a binding request — proves the command / reply
    /// round-trip does not deadlock. Ports are not touched, so this runs
    /// without any MIDI hardware.
    #[test]
    fn the_worker_answers_an_empty_binding_list() {
        let mut hub = hub();
        assert_eq!(
            hub.set_bindings(&[]).expect("the worker must answer"),
            Vec::<String>::new()
        );
    }

    /// A port nobody has is reported back, never fatal: one unplugged device
    /// must not take the whole feature down.
    #[test]
    fn a_missing_port_is_reported_not_fatal() {
        let mut hub = hub();
        let missing = hub
            .set_bindings(&[("glitcherz-no-such-port".to_string(), vec![0])])
            .expect("the worker must answer");
        assert_eq!(missing, vec!["glitcherz-no-such-port".to_string()]);
    }

    /// A hub over a real ring, with nothing bound.
    fn hub() -> super::MidiOutputHub {
        let (producer, consumer) = rtrb::RingBuffer::new(super::MIDI_OUT_QUEUE_CAPACITY);
        let _tap = MidiOutTap::new(
            producer,
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
        );
        super::MidiOutputHub::new(
            consumer,
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
        )
        .expect("the worker thread must start")
    }

    #[test]
    fn a_bound_track_can_still_be_silent_when_nothing_is_bound() {
        let (mut tap, mut rx, _) = tap(0, true);
        tap.clock();
        assert!(
            rx.pop().is_err(),
            "no ports means no clock either: there is nowhere to send it"
        );
    }
}
