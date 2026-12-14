//! Node graph (P1–P3): wireable processing graph core, default track
//! topology, timeline routing tables, and the structural update protocol.
//!
//! Replaces the old fixed-topology `Mixer` (spec: `.agents/spec/node-graph.md`):
//!
//! - **One preallocated stereo output buffer per node**; multiple incoming
//!   edges are summed automatically at node inputs (D4); the in-place
//!   processing semantics of `Processor` are unchanged, so all built-in and
//!   CLAP/VST3 nodes plug in without modification.
//! - **Structural update protocol (D5)**: the control-side [`GraphCompiler`]
//!   maintains the topology and compiles the [`ExecPlan`] (topological sort +
//!   in-edge table, Kahn's algorithm, cycles rejected — D10); the audio
//!   thread swaps in whole plans via the [`GraphUpdate`] queue and performs
//!   pointer-level additions/removals; removed nodes (together with their
//!   output buffers) are sent back to the control thread for deallocation
//!   through the recycling receipt queue — the real-time thread **never
//!   drops heap objects**.
//! - **Timeline routing tables (P3, D7)**: timeline nodes exist permanently
//!   but occupy no audio nodes — MIDI tracks fan out to one or more
//!   instrument nodes via [`ExecPlan::midi_targets`] (multi-way fan-out is
//!   allowed); automation tracks deliver through [`ExecPlan::auto_routes`]
//!   with `(node, param)` as the destination; curves themselves carry no
//!   target.
//! - The default topology mirrors the old mixer: `instrument → delay →
//!   channel strip → master output`; the channel strip's gain/pan/mute are
//!   upgraded into a real node [`ChannelStripProcessor`]; each MIDI track is
//!   connected to its own instrument by default.

use rtrb::{Consumer, Producer};

use crate::realtime::DEFAULT_MIDI_TRACKS;
use crate::realtime::MAX_MIDI_TRACKS;
use crate::realtime::automation::MAX_AUTO_TRACKS;
use crate::realtime::buffer::AudioBuffer;
use crate::realtime::commands::{NoteEvent, ParamId};
use crate::realtime::context::ProcessContext;
use crate::realtime::delay::DelayProcessor;
use crate::realtime::effect::Smoothed;
use crate::realtime::effect::descriptor::{ParamSpec, Unit};
use crate::realtime::events::{MAX_EVENT_CABLES, MAX_EVENT_FANOUT, NodeEvents, RtEvent};

/// Bake sources (R7/R8) a graph can watch at once. One per MIDI-effect /
/// control node wired into a recording input; the take matrix is small.
pub const MAX_BAKE_SOURCES: usize = 8;
/// Baked MIDI events a block can carry. Two sources of 32 events already fill
/// it; the UI drains every block, so overflow only loses a pathological burst.
pub const MAX_BAKED_EVENTS: usize = 64;
use crate::realtime::gain::GainProcessor;
use crate::realtime::map::MapSpec;
use crate::realtime::mixer::MixerProcessor;
use crate::realtime::processor::{ChannelWeights, Processor};
use crate::realtime::sequencer::{RtCtrl, RtCtrlKind};
use crate::realtime::synth::SynthProcessor;
use crate::realtime::voice::RecycledNode;

/// Graph capacity limit (D1): node count.
pub const MAX_NODES: usize = 128;
/// Graph capacity limit (D1): cable count (P5f: 256 — a full 32-channel
/// mixer consumes 32 cables on its own).
pub const MAX_CABLES: usize = 512;
/// Graph capacity limit (P5f D14/D15): max in-edges per node — only mixer
/// nodes can reach this; every other node takes ≤ 1 in-edge (D14) and the
/// master output exactly 1 (D16), enforced at compile time via [`NodeKind`].
pub const MAX_IN_EDGES: usize = 32;
/// Sentinel value for "no edge" (empty slot marker in `out_edge` / cable tables).
pub const NO_EDGE: u16 = u16::MAX;
/// Sentinel slot of the Timeline In endpoint (U3b, spec
/// `.agents/spec/tempo-meter.md` §6): an [`AutoRoute`] whose `slot` is this
/// value delivers its curve to the **transport clock** instead of a node
/// parameter. Distinct from [`NO_EDGE`] so "cabled to the conductor" and
/// "not cabled" stay distinguishable. It never indexes `slots`.
pub const TIMELINE_IN: u16 = u16::MAX - 1;
/// Number of external effect slots per track (following the old `TrackStrip` semantics).
pub const EFFECT_SLOTS: usize = 4;
/// Maximum nodes installed in a single structural update (≥ the per-track trio of 3).
pub const MAX_DEPLOYMENTS: usize = 4;
/// Maximum nodes removed in a single structural update (≥ track trio + effects, 7).
pub const MAX_REMOVALS: usize = 8;
/// Maximum instrument nodes a single MIDI track can fan out to simultaneously (D7).
pub const MAX_MIDI_FANOUT: usize = 8;
/// Capacity of the plan-garbage queue (audio thread → control thread).
///
/// F-060 T2: the execution plan travels **boxed** through the structure queue,
/// so a slot is pointer-sized instead of ~48 KiB. The audio thread swaps boxes
/// (no copy, no allocation) and hands the displaced one back here for the
/// control thread to drop; a full queue parks one box in the graph and, in the
/// pathological case, forgets it (the same bounded-leak policy the audio clip
/// trash uses) — never a heap drop on the audio thread.
pub const PLAN_TRASH_CAPACITY: usize = 8;

/// Endpoints of the plan-garbage queue. **Not RT-safe**; constructed before
/// the stream starts.
pub fn plan_trash_channel() -> (Producer<Box<ExecPlan>>, Consumer<Box<ExecPlan>>) {
    rtrb::RingBuffer::new(PLAN_TRASH_CAPACITY)
}

/// Per-node PDC history depth, in frames (S2-3). Every installed node keeps a
/// stereo ring of this length; compensation delays are clamped below it so a
/// pathological plugin latency cannot index out of bounds. 16384 frames is
/// ~341 ms at 48 kHz — comfortably above common lookahead/linear-phase
/// latencies while costing 128 KiB per node.
pub const MAX_PDC_SAMPLES: usize = 16_384;

/// Reserved node_id of the master output (D6: always present, cannot be removed or retyped).
/// Document nodes (glitcherz-model) are allocated from 2; 0 is always the invalid sentinel.
pub const MASTER_NODE_ID: u64 = 1;

/// A single audio cable (compiler side): source slot → destination slot.
///
/// P5b: replaces the old single-out-edge `out_edge: [u16; MAX_NODES]` — one
/// output port can drive multiple cables (§3 "out-edges are unbounded"); the
/// runtime side sums by the in-edge table only, so multi-out fan-out works
/// naturally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cable {
    /// Source node slot.
    pub from: u16,
    /// Destination node slot.
    pub to: u16,
    /// Destination channel (D17): mixer input port index for mixer targets
    /// (drives the per-channel summing weights); 0 for every other target.
    pub in_port: u8,
}

/// Input discipline of a slot (P5f D14/D16): governs the compile-time
/// in-edge limit. Tracked per slot by the compiler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    /// Ordinary node: ≤ 1 audio in-edge (instruments take 0 anyway).
    Plain,
    /// Mixer node: ≤ [`MAX_IN_EDGES`] audio in-edges, unique `in_port` per edge.
    Mixer,
    /// Master output: exactly ≤ 1 audio in-edge (D16).
    Master,
    /// Feedback tap (P6): sums up to [`MAX_IN_EDGES`] in-edges **read from
    /// the previous block**, which is what exempts it from cycle rejection.
    /// Ordering edges into this node are reversed (it runs *before* its
    /// sources), so the tap sources still hold last block's output when the
    /// sum happens — the explicit one-block delay, no extra buffer needed.
    Feedback,
    /// Dual-input effect (Z0): `in_port` 0 = Main, 1 = Mod. Each port takes
    /// at most one in-edge; the Mod edges are summed into the graph's aux
    /// scratch instead of the node's output buffer.
    Dual,
}

impl NodeKind {
    /// Compile-time in-edge limit for this node kind.
    pub fn max_in(self) -> usize {
        match self {
            NodeKind::Mixer | NodeKind::Feedback => MAX_IN_EDGES,
            NodeKind::Dual => 2,
            NodeKind::Plain | NodeKind::Master => 1,
        }
    }

    /// Number of distinct destination input ports (Z0 Z-D6). `in_port`
    /// values at or above this are rejected by `add_cable`; mixer / feedback
    /// keep their historical wide range (the document validator owns their
    /// per-channel rules).
    pub const fn allowed_ports(self) -> u8 {
        match self {
            NodeKind::Dual => 2,
            NodeKind::Plain | NodeKind::Master => 1,
            NodeKind::Mixer | NodeKind::Feedback => MAX_IN_EDGES as u8,
        }
    }
}

/// What one automation cable delivers (U4a, spec `control-tracks.md` D2).
///
/// A curve can drive a node **parameter**, emit a **MIDI CC**, or send a
/// **pitch bend** into the node's MIDI input. These are different channels,
/// not three spellings of the same thing (a plugin's `Cutoff` parameter and
/// CC74 are unrelated), so the route carries the distinction instead of
/// overloading `ParamId`.
///
/// `Eq` is deliberately absent: the bend variant carries a float range.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AutoDest {
    /// Node parameter value (`Processor::set_param`).
    Param(ParamId),
    /// MIDI control change (`Processor::midi_cc`), 7-bit value.
    Cc {
        /// Controller number 0..=127.
        controller: u8,
        /// MIDI channel 0..=15.
        channel: u8,
    },
    /// MIDI pitch bend (`Processor::midi_pitch_bend`), P1 / D9.
    ///
    /// The curve value arrives in **semitones**; the graph divides by
    /// `range_semitones` and quantizes to the 14-bit wire value. Like
    /// [`AutoDest::Cc`] this is an event, never a `set_param` write.
    PitchBend {
        /// MIDI channel 0..=15.
        channel: u8,
        /// Bend range at full scale (semitones, > 0).
        range_semitones: f32,
    },
}

impl Default for AutoDest {
    fn default() -> Self {
        AutoDest::Param(ParamId::MasterGain)
    }
}

/// Destination of one automation cable (D7): target node slot + destination.
///
/// The curve carries no destination; `slot == NO_EDGE` means this automation
/// track is not connected (silent). `slot == TIMELINE_IN` (U3b) means the
/// curve drives the transport clock; `dest` is then unused — v1 has exactly
/// one conductor port (`Tempo`), so the sentinel alone identifies it (a
/// second port such as `Swing` would add a `port` field, see spec §4.2).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutoRoute {
    /// Target node slot.
    pub slot: u16,
    /// What the sampled value is delivered as.
    pub dest: AutoDest,
    /// Mapping of the normalized curve value onto the destination's real axis
    /// (spec `curve-map.md` D2/D4 — resolved with the target, once).
    pub map: MapSpec,
}

impl Default for AutoRoute {
    fn default() -> Self {
        Self {
            slot: NO_EDGE,
            dest: AutoDest::default(),
            map: MapSpec::UNIT,
        }
    }
}

/// Direction of one node-to-node event cable (spec `midi-nodes.md` D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    /// MIDI event stream (`note` / controller) handed to the destination's
    /// `note_event` / `midi_cc` / `midi_pitch_bend`.
    Midi,
    /// Scalar control value delivered as `dest` (parameter / CC / bend).
    Control,
}

/// One node-to-node event or control cable (spec `midi-nodes.md` D4).
///
/// Kept in a separate table from audio [`Cable`]s: event edges join the
/// topological sort, but they must not be spliced/bypassed like audio edges
/// when a node is removed (D9).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EventCable {
    /// Source slot.
    pub from: u16,
    /// Destination slot.
    pub to: u16,
    /// What travels on this cable.
    pub kind: EventKind,
    /// Compiled control destination; ignored for [`EventKind::Midi`].
    pub dest: AutoDest,
    /// Mapping of the normalized control value onto the destination's axis
    /// (spec `curve-map.md` D2/D6). A source node that declares its own map
    /// (`Processor::map_spec`, e.g. a Curve Map node or a MIDI envelope)
    /// overrides this at delivery time — that is D6's "the map node wins".
    pub map: MapSpec,
}

impl EventCable {
    /// Placeholder used by the fixed-capacity plan arrays.
    pub const EMPTY: Self = Self {
        from: NO_EDGE,
        to: NO_EDGE,
        kind: EventKind::Midi,
        dest: AutoDest::Param(ParamId::MasterGain),
        map: MapSpec::UNIT,
    };
}

/// Precompiled execution plan: fully `Copy`; the audio thread traverses only
/// this per block (D5).
///
/// Produced by the control-side [`GraphCompiler::compile`] and swapped whole
/// into [`RtGraph`] via [`GraphUpdate`]; the audio thread reads it only.
#[derive(Debug, Clone, Copy)]
pub struct ExecPlan {
    /// Slot indices in topological order (only the first `order_len` entries are valid).
    pub order: [u16; MAX_NODES],
    /// Length of the valid topological order.
    pub order_len: usize,
    /// Audio in-edges of each slot (source slot indices; only the first
    /// `in_counts[slot]` entries are valid).
    pub in_edges: [[u16; MAX_IN_EDGES]; MAX_NODES],
    /// Per-in-edge destination channel (D17/D20): `in_ports[slot][i]` is the
    /// mixer channel the i-th in-edge lands on (drives the per-channel
    /// summing weights; 0 for non-mixer targets).
    pub in_ports: [[u8; MAX_IN_EDGES]; MAX_NODES],
    /// In-edge count of each slot.
    pub in_counts: [u8; MAX_NODES],
    /// Node ID of each slot (P5b: public addressing key; slots are an
    /// internal implementation detail).
    pub node_ids: [u64; MAX_NODES],
    /// Master output slot (the data source for cpal interleaved writes).
    pub master_slot: u16,
    /// Per-track instrument slot (track addressing for manual
    /// parameters/levels; for note delivery see `midi_targets`).
    pub track_voice: [u16; MAX_MIDI_TRACKS],
    /// Per-track delay effect slot.
    pub track_delay: [u16; MAX_MIDI_TRACKS],
    /// Per-track channel strip slot (the metering point for level reporting).
    pub track_channel: [u16; MAX_MIDI_TRACKS],
    /// Timeline MIDI routing table: destination slots fanned out by each
    /// MIDI track (only the first `midi_target_counts[track]` entries are
    /// valid).
    pub midi_targets: [[u16; MAX_MIDI_FANOUT]; MAX_MIDI_TRACKS],
    /// Valid fan-out count of each MIDI track.
    pub midi_target_counts: [u8; MAX_MIDI_TRACKS],
    /// Timeline automation routing table: delivery destinations indexed by
    /// automation track (D7).
    pub auto_routes: [AutoRoute; MAX_AUTO_TRACKS],
    /// Event/control out-edges per slot (spec `midi-nodes.md` D4). In-degrees
    /// live only on the compiler (they are needed while sorting, not at
    /// runtime).
    pub event_out: [[EventCable; MAX_EVENT_FANOUT]; MAX_NODES],
    /// Valid out-edge count of each slot.
    pub event_out_counts: [u8; MAX_NODES],
    /// Intrinsic latency of each slot in frames (S2-3), captured when the
    /// node was installed. The runtime derives per-edge compensation from
    /// this and [`RtGraph::pdc_delay`] on every topology swap.
    pub slot_latency: [u32; MAX_NODES],
    /// Node kind of each slot: the runtime needs it to leave feedback taps
    /// out of latency alignment.
    pub kinds: [NodeKind; MAX_NODES],
    /// Whether any edge carries a non-zero compensation. `false` keeps the
    /// pre-S2-3 fast path (sum straight from the source output buffer).
    pub pdc_active: bool,
}

impl ExecPlan {
    /// Empty plan (no nodes, silent output, timeline unconnected).
    pub const EMPTY: Self = Self {
        order: [0; MAX_NODES],
        order_len: 0,
        in_edges: [[NO_EDGE; MAX_IN_EDGES]; MAX_NODES],
        in_ports: [[0; MAX_IN_EDGES]; MAX_NODES],
        in_counts: [0; MAX_NODES],
        node_ids: [0; MAX_NODES],
        master_slot: 0,
        track_voice: [NO_EDGE; MAX_MIDI_TRACKS],
        track_delay: [NO_EDGE; MAX_MIDI_TRACKS],
        track_channel: [NO_EDGE; MAX_MIDI_TRACKS],
        midi_targets: [[NO_EDGE; MAX_MIDI_FANOUT]; MAX_MIDI_TRACKS],
        midi_target_counts: [0; MAX_MIDI_TRACKS],
        auto_routes: [AutoRoute {
            map: MapSpec::UNIT,
            slot: NO_EDGE,
            dest: AutoDest::Param(ParamId::MasterGain),
        }; MAX_AUTO_TRACKS],
        event_out: [[EventCable::EMPTY; MAX_EVENT_FANOUT]; MAX_NODES],
        event_out_counts: [0; MAX_NODES],
        slot_latency: [0; MAX_NODES],
        kinds: [NodeKind::Plain; MAX_NODES],
        pdc_active: false,
    };
}

/// Level snapshot after one block of processing (shape follows the old
/// `MixerLevels`, fixed-capacity track side extended to [`MAX_MIDI_TRACKS`],
/// unconfigured tracks are always 0).
#[derive(Debug, Clone, Copy, Default)]
pub struct GraphLevels {
    /// Peak of each track's channel strip output (post-fader, 0 when muted).
    pub tracks: [f32; MAX_MIDI_TRACKS],
    /// Master output peak, both channels collapsed to their maximum (kept
    /// for single-bar call sites; the transport meter reads `master_lr`).
    pub master: f32,
    /// Master output peak per channel, `[L, R]` — the transport's stereo
    /// meter. A mono output leaves `R` at zero rather than duplicating `L`.
    pub master_lr: [f32; 2],
}

/// Runtime node slot: processor + dedicated stereo output buffer + this
/// block's outgoing event bus.
struct NodeSlot {
    node_id: u64,
    processor: Box<dyn Processor>,
    output: AudioBuffer,
    /// PDC history ring (S2-3): `MAX_PDC_SAMPLES` stereo frames,
    /// interleaved `[L0, R0, L1, R1, …]`. Written every block while
    /// [`ExecPlan::pdc_active`]; downstream edges read it at their
    /// compensation offset.
    history: Box<[f32]>,
    /// Next frame index to write in `history` (`0..MAX_PDC_SAMPLES`).
    history_write: usize,
    events: NodeEvents,
}

impl NodeSlot {
    /// Appends this block's stereo output to the PDC history ring (S2-3).
    /// RT-safe: a fixed-length copy, no allocation.
    fn push_history(&mut self, frames: usize) {
        let capacity = self.history.len() / 2;
        if capacity == 0 {
            return;
        }
        let frames = frames.min(capacity);
        let write = self.history_write;
        for channel in 0..2 {
            if let Some(source) = self.output.channel(channel) {
                for (index, &sample) in source.iter().take(frames).enumerate() {
                    let frame = (write + index) % capacity;
                    self.history[frame * 2 + channel] = sample;
                }
            } else {
                for index in 0..frames {
                    let frame = (write + index) % capacity;
                    self.history[frame * 2 + channel] = 0.0;
                }
            }
        }
        self.history_write = (write + frames) % capacity;
    }
}

/// Runtime graph: fixed-capacity slots + the current execution plan.
/// Structural changes only do pointer moves and `Copy` overwrites
/// ([`RtGraph::apply_update`]); the processing path is allocation-free.
pub struct RtGraph {
    /// Node slots. Heap-owned (F-060 T2): at 128 nodes the array is ~61 KiB,
    /// and every move of the graph (construction, `BlockRunner` boxing) would
    /// otherwise copy it on the stack — debug builds overflowed the 1 MB main
    /// thread stack at startup. One control-side allocation before the stream
    /// starts; the audio thread only indexes it.
    slots: Box<[Option<NodeSlot>]>,
    /// Current execution plan (F-060 T2: boxed). A topology swap is a pointer
    /// exchange; the displaced box goes back to the control thread through
    /// [`PLAN_TRASH_CAPACITY`]'s queue so nothing is freed here.
    plan: Box<ExecPlan>,
    /// Displaced plans (audio → control thread). Same protocol as the clip
    /// trash queues; `plan_trash_rx` is taken by the engine and drained there.
    plan_trash: Producer<Box<ExecPlan>>,
    plan_trash_rx: Option<Consumer<Box<ExecPlan>>>,
    /// One plan that did not fit the trash queue (retried on the next swap;
    /// only a control thread that stops draining for ~8 topologies reaches
    /// the bounded-forget fallback).
    plan_parked: Option<Box<ExecPlan>>,
    /// Per-in-edge latency compensation in frames (S2-3), derived from the
    /// plan on every topology swap. Kept out of [`ExecPlan`] so the structural
    /// update payload stays small.
    pdc_delay: [[u16; MAX_IN_EDGES]; MAX_NODES],
    block_size: usize,
    /// Shared Mod-port scratch (Z0 Z-D4): one stereo block, reused by every
    /// dual-input node in a block. `Option` lets `process_block` move it into
    /// a local so summing can borrow the graph's slots at the same time, with
    /// no field-splitting of the rest of `self`. Allocated once on the control
    /// side; never allocated or dropped on the audio thread.
    aux: Option<AudioBuffer>,
    /// Panic sweep cursor (see [`RtGraph::panic`]): `Some(start)` = the next
    /// block must release pitches `start..` and advance; `None` = idle.
    panic_sweep: Option<u8>,
    /// Last 7-bit value emitted per automation track (U4a D4): `-1` = none
    /// yet. A control change is an **absolute** value, so resending an
    /// unchanged one is pure overhead (375 blocks/s otherwise).
    last_cc: [i16; MAX_AUTO_TRACKS],
    /// Last 14-bit bend emitted per automation track (P1): `i32::MIN` = none
    /// yet. Same de-duplication rationale as [`Self::last_cc`] — a bend is an
    /// absolute value, and 375 identical events per second is pure overhead.
    last_bend: [i32; MAX_AUTO_TRACKS],
    /// De-duplication memory for **control cables** (spec `midi-nodes.md`
    /// D6), keyed by destination slot: one target can receive only one
    /// control cable (`GraphDoc::validate` / `connect_event`), so slot keying
    /// is unambiguous.
    last_edge_cc: [i16; MAX_NODES],
    last_edge_bend: [i32; MAX_NODES],
    /// F-069: each automation route's last **manual** value, captured from
    /// node-addressed param writes (`node_set_param`). When a seek lands where
    /// no curve covers the route, the parameter returns to this instead of
    /// freezing at the last automated value. `Param` destinations only.
    auto_base: [f32; MAX_AUTO_TRACKS],
    /// Whether the matching `auto_base` entry was ever captured.
    auto_base_set: [bool; MAX_AUTO_TRACKS],
    /// True while the route already sits at its restored base (one write per
    /// gap, not one per block).
    auto_gap: [bool; MAX_AUTO_TRACKS],
    /// Bake sources (R7/R8): node id + MIDI-track bitmask it records into.
    bake_midi: [(u64, u32); MAX_BAKE_SOURCES],
    bake_midi_len: u8,
    /// Bake sources for curve tracks.
    bake_ctrl: [(u64, u32); MAX_BAKE_SOURCES],
    bake_ctrl_len: u8,
    /// This block's baked events, drained by the block runner.
    baked_notes: [(RtEvent, u32); MAX_BAKED_EVENTS],
    baked_notes_len: u8,
    baked_controls: [(f32, u32); MAX_BAKE_SOURCES],
    baked_controls_len: u8,
}

/// Pitches released per block by a panic sweep. Kept below the plugin hosts'
/// 32-event pending queue (`MAX_PENDING_EVENTS`) so a sweep never crowds out
/// regular events queued in the same block.
const PANIC_SWEEP_BATCH: u8 = 24;

/// Pitch-bend range clamp (semitones), mirroring the document's
/// `glitcherz_model::{MIN_BEND_RANGE, MAX_BEND_RANGE}`. The engine crate
/// deliberately does not depend on the model crate, so the pair is repeated
/// here rather than imported — keep the two in sync.
const BEND_RANGE_MIN: f32 = 0.5;
const BEND_RANGE_MAX: f32 = 24.0;

/// Structural update payload: one topology change = new execution plan +
/// incremental installs + incremental removals.
///
/// Delivered over the structural queue (rtrb, non-`Copy`); the enum values in
/// the queue live in the ring buffer's preallocated storage; after the audio
/// thread `take`s all heap resources, dropping the leftover values performs
/// no heap operations.
// F-060 T2 boxed the plan, which left `SetAudioClips` as the largest variant
// (an inline `AudioClipTable`, ~7 KiB): a slot is sized by it either way (same
// trade-off as `SequencerCommand::SetTrackClips`), and the whole queue costs
// ~1.8 MiB at 256 slots. Boxing that table too would mean the processor stores
// boxes; not worth it until the queue footprint actually matters.
#[allow(clippy::large_enum_variant)]
pub enum GraphUpdate {
    /// Swaps in the whole execution plan and applies incremental
    /// installs/removals (removals first, then installs).
    SetTopology {
        /// New execution plan. Boxed (F-060 T2) so a queue slot stays
        /// pointer-sized: the audio thread swaps the box in and sends the
        /// displaced one back through [`plan_trash_channel`]. Allocated on
        /// the control thread, never on the audio thread.
        plan: Box<ExecPlan>,
        /// Nodes to install (output buffers already allocated on the control side).
        deployments: [NodeDeployment; MAX_DEPLOYMENTS],
        /// Number of valid installs.
        deployment_count: usize,
        /// Slots to remove (node + buffer sent to the recycle queue).
        removed: [u16; MAX_REMOVALS],
        /// Number of valid removals.
        removed_count: usize,
    },
    /// Replaces one audio-track node's clip table (U6, spec
    /// `.agents/spec/audio-track.md` D4). The table carries
    /// `Arc<SampleData>` (not `Copy`), which is exactly why it rides this
    /// queue instead of the command queue. The block runner routes the
    /// displaced old table into the trash queue — never dropped in place.
    SetAudioClips {
        /// Target node ID (the `NodeDoc::AudioTrack`'s engine id).
        node_id: u64,
        /// The new clip table (built on the control thread).
        clips: crate::realtime::audio_track::AudioClipTable,
    },
    /// Replaces one MIDI track's clip table (D15 revision, 2026-10-28).
    ///
    /// The table carries control-side-owned note/controller `Vec`s, so it
    /// cannot ride the `Copy` command queue — this is the "bulk data channel"
    /// the old D15 note anticipated. The block runner peels this variant
    /// before the graph sees it (see [`Self::SetAudioClips`]); the displaced
    /// table is moved to the MIDI trash queue and dropped on the control
    /// thread. There is **no** per-clip note cap any more. The table travels in
    /// a box (F-041 M10) so the variant stays pointer-sized.
    SetMidiClips {
        /// Target track index (the document's `midi_tracks` order).
        track: usize,
        /// The new clip table (built on the control thread).
        clips: Box<crate::realtime::sequencer::MidiClipTable>,
    },
    /// Replace one control track's clip table (D15 revision 2026-10-28).
    ///
    /// D17 note: the delivery endpoint is **not** part of the table — it stays
    /// decided by the automation routing table (`AudioEngine::set_auto_route`).
    /// The table owns no heap, but it travels in a box (F-041 M10) so the variant
    /// stays pointer-sized; the runner swaps the old table into the same box and
    /// recycles it through the control trash channel.
    SetControlClips {
        /// Target automation track index (the document's `control_tracks` order).
        index: usize,
        /// The new clip table (built on the control thread).
        clips: Box<crate::realtime::sequencer::ControlClipTable>,
    },
}

/// A node ready to install: processor + dedicated output buffer + PDC
/// history ring. All three are control-side allocations (S2-3).
pub type PendingNode = (Box<dyn Processor>, AudioBuffer, Box<[f32]>);

/// One node install: control-side-constructed processor + dedicated output
/// buffer (+ PDC history ring, S2-3).
///
/// Everything here must be preallocated on the control side (the real-time
/// thread must not allocate) and moves into the graph together with the node;
/// when a node is removed, its buffer is returned to the control thread for
/// deallocation via [`RecycledNode`].
pub struct NodeDeployment {
    /// Destination slot.
    pub slot: u16,
    /// Node ID monotonically allocated on the control side (used for recycle pairing).
    pub node_id: u64,
    /// `Some` = pending install (processor + output buffer + history); set to
    /// `None` after consumption.
    pub node: Option<PendingNode>,
}

impl RtGraph {
    /// Empty graph (all slots empty, silent output). **Not RT-safe** (the
    /// output/aux buffers are heap-allocated; construction only).
    pub fn new(block_size: usize) -> Self {
        let block_size = block_size.max(1);
        let (plan_trash, plan_trash_rx) = plan_trash_channel();
        Self {
            // Filled straight into the heap (`collect`), never materialised on
            // the stack first.
            slots: (0..MAX_NODES).map(|_| None).collect(),
            plan: Box::new(ExecPlan::EMPTY),
            plan_trash,
            plan_trash_rx: Some(plan_trash_rx),
            plan_parked: None,
            pdc_delay: [[0; MAX_IN_EDGES]; MAX_NODES],
            block_size,
            aux: Some(AudioBuffer::new(2, block_size)),
            panic_sweep: None,
            last_cc: [-1; MAX_AUTO_TRACKS],
            last_bend: [i32::MIN; MAX_AUTO_TRACKS],
            last_edge_cc: [-1; MAX_NODES],
            last_edge_bend: [i32::MIN; MAX_NODES],
            auto_base: [0.0; MAX_AUTO_TRACKS],
            auto_base_set: [false; MAX_AUTO_TRACKS],
            auto_gap: [false; MAX_AUTO_TRACKS],
            bake_midi: [(0, 0); MAX_BAKE_SOURCES],
            bake_midi_len: 0,
            bake_ctrl: [(0, 0); MAX_BAKE_SOURCES],
            bake_ctrl_len: 0,
            baked_notes: [(RtEvent::Note(NoteEvent::Off { note: 0 }), 0); MAX_BAKED_EVENTS],
            baked_notes_len: 0,
            baked_controls: [(0.0, 0); MAX_BAKE_SOURCES],
            baked_controls_len: 0,
        }
    }

    /// Hands the plan-garbage consumer to the control thread (the engine drains
    /// it every poll). Not taken = the queue fills after
    /// [`PLAN_TRASH_CAPACITY`] swaps and the graph falls back to parking one
    /// box, then to a bounded forget.
    /// **Not RT-safe** (control side, before the stream starts).
    pub fn take_plan_trash(&mut self) -> Option<Consumer<Box<ExecPlan>>> {
        self.plan_trash_rx.take()
    }

    /// Arms / updates one MIDI bake source (R7): every event this node emits is
    /// copied to the bake buffer for the track bitmask. RT-safe.
    pub fn set_midi_bake(&mut self, node_id: u64, tracks: u32) {
        set_bake(
            &mut self.bake_midi,
            &mut self.bake_midi_len,
            node_id,
            tracks,
        );
    }

    /// Arms / updates one control bake source (R8). RT-safe.
    pub fn set_ctrl_bake(&mut self, node_id: u64, tracks: u32) {
        set_bake(
            &mut self.bake_ctrl,
            &mut self.bake_ctrl_len,
            node_id,
            tracks,
        );
    }

    /// Clears every bake source (end of a take). RT-safe.
    pub fn clear_bakes(&mut self) {
        self.bake_midi_len = 0;
        self.bake_ctrl_len = 0;
        self.baked_notes_len = 0;
        self.baked_controls_len = 0;
    }

    /// Number of baked MIDI events in the last block. RT-safe.
    pub fn baked_note_len(&self) -> usize {
        usize::from(self.baked_notes_len)
    }

    /// One baked MIDI event + its track bitmask. RT-safe.
    pub fn baked_note(&self, index: usize) -> Option<(RtEvent, u32)> {
        self.baked_notes.get(index).copied()
    }

    /// Number of baked control values in the last block. RT-safe.
    pub fn baked_control_len(&self) -> usize {
        usize::from(self.baked_controls_len)
    }

    /// One baked control value + its track bitmask. RT-safe.
    pub fn baked_control(&self, index: usize) -> Option<(f32, u32)> {
        self.baked_controls.get(index).copied()
    }

    /// Drops the last block's baked events after the caller consumed them.
    /// RT-safe.
    pub fn clear_baked(&mut self) {
        self.baked_notes_len = 0;
        self.baked_controls_len = 0;
    }

    /// Installs a node directly (used only by default-graph construction
    /// before stream start). **Not RT-safe**.
    fn install(
        &mut self,

        slot: usize,
        node_id: u64,
        processor: Box<dyn Processor>,
        output: AudioBuffer,
    ) {
        self.slots[slot] = Some(NodeSlot {
            node_id,
            processor,
            output,
            history: vec![0.0; MAX_PDC_SAMPLES * 2].into_boxed_slice(),
            history_write: 0,
            events: NodeEvents::default(),
        });
    }

    /// Applies one structural update: remove (into the recycle queue) first,
    /// install second, then swap in the whole new plan.
    /// RT-safe: only pointer moves, `Copy` overwrites, and queue pushes; no
    /// allocation / heap drops.
    pub fn apply_update(&mut self, update: GraphUpdate, recycle: &mut Producer<RecycledNode>) {
        // `SetAudioClips` is intercepted by the block runner before this
        // point; reaching it here would be a wiring bug — refuse it rather
        // than mis-handle the table.
        let GraphUpdate::SetTopology {
            plan,
            mut deployments,
            deployment_count,
            removed,
            removed_count,
        } = update
        else {
            return;
        };
        for &slot in &removed[..removed_count] {
            if let Some(node) = self.slots[slot as usize].take() {
                // If the recycle queue is full, skip the uninstall (keep
                // current state) to avoid dropping on the real-time thread.
                let _ = recycle.push(RecycledNode {
                    node_id: node.node_id,
                    node: node.processor,
                    output: node.output,
                    history: node.history,
                });
            }
        }
        for dep in deployments.iter_mut().take(deployment_count) {
            let Some((processor, output, history)) = dep.node.take() else {
                continue;
            };
            let s = dep.slot as usize;
            if s >= MAX_NODES {
                // The control-side protocol guarantees this never happens;
                // the defensive path also recycles instead of dropping in place.
                let _ = recycle.push(RecycledNode {
                    node_id: dep.node_id,
                    node: processor,
                    output,
                    history,
                });
                continue;
            }
            self.slots[s] = Some(NodeSlot {
                node_id: dep.node_id,
                processor,
                output,
                history,
                history_write: 0,
                events: NodeEvents::default(),
            });
        }
        // F-060 T2: swap the box in and hand the displaced one to the control
        // thread. Never dropped here — the RT rules forbid deallocating.
        let displaced = std::mem::replace(&mut self.plan, plan);
        // F-069: a route that now points somewhere else must not restore the
        // old destination's base next time it hits a gap.
        for index in 0..MAX_AUTO_TRACKS {
            if self.plan.auto_routes[index] != displaced.auto_routes[index] {
                self.auto_base_set[index] = false;
                self.auto_gap[index] = false;
            }
        }
        self.recycle_plan(displaced);
        self.compute_pdc();
        // A new plan may point a curve at a different node: forget the last
        // emitted value so the next sampled block always delivers one (the
        // new target would otherwise wait for the curve to move).
        self.last_cc = [-1; MAX_AUTO_TRACKS];
        self.last_bend = [i32::MIN; MAX_AUTO_TRACKS];
        self.last_edge_cc = [-1; MAX_NODES];
        self.last_edge_bend = [i32::MIN; MAX_NODES];
    }

    /// Parks / forwards one displaced plan box. RT-safe: queue pushes and
    /// `mem::forget` only; the parking slot keeps one box between swaps.
    fn recycle_plan(&mut self, plan: Box<ExecPlan>) {
        // Retry the box parked on the previous swap first (room may be free).
        if let Some(parked) = self.plan_parked.take()
            && let Err(rtrb::PushError::Full(back)) = self.plan_trash.push(parked)
        {
            self.plan_parked = Some(back);
        }
        if let Err(rtrb::PushError::Full(back)) = self.plan_trash.push(plan) {
            if self.plan_parked.is_none() {
                self.plan_parked = Some(back);
            } else {
                // Both the queue and the park slot are full: the control
                // thread has stopped draining. Leak the box (bounded, one per
                // swap) rather than deallocate on the audio thread.
                std::mem::forget(back);
            }
        }
    }

    /// Replaces one node's audio clip table (U6 D4). Returns the table that
    /// must go to the trash queue: the displaced old one on success, or the
    /// unconsumed input when the node is unknown / not an audio-track node.
    /// RT-safe: a linear slot scan (≤ [`MAX_NODES`]) plus a move; nothing
    /// drops here.
    pub fn set_audio_clips(
        &mut self,
        node_id: u64,
        clips: crate::realtime::audio_track::AudioClipTable,
    ) -> Option<crate::realtime::audio_track::AudioClipTable> {
        for slot in self.slots.iter_mut().flatten() {
            if slot.node_id == node_id {
                return slot.processor.swap_audio_clips(clips);
            }
        }
        None
    }

    /// Derives per-edge compensation (S2-3) from the plan.
    ///
    /// `out_latency[slot]` is the accumulated latency at a slot's output. Each
    /// in-edge of a node is delayed by `max_in - out_latency[src]`, aligning
    /// every input to the slowest branch. Feedback taps are excluded: their
    /// one-block lag is the effect itself, not a misalignment.
    ///
    /// RT-safe: fixed-capacity arithmetic, no allocation. Runs once per
    /// topology swap (never per block).
    fn compute_pdc(&mut self) {
        self.pdc_delay = [[0; MAX_IN_EDGES]; MAX_NODES];
        let max_delay = MAX_PDC_SAMPLES.saturating_sub(self.block_size);
        let mut out_latency = [0u32; MAX_NODES];
        let mut active = false;
        for index in 0..self.plan.order_len {
            let slot = self.plan.order[index] as usize;
            let count = self.plan.in_counts[slot] as usize;
            if self.plan.kinds[slot] == NodeKind::Feedback {
                // A feedback node runs before its tap sources; its input lag
                // is intentional, so it contributes no alignment delay.
                out_latency[slot] = self.plan.slot_latency[slot];
                continue;
            }
            let mut max_in = 0u32;
            for edge in 0..count {
                let src = self.plan.in_edges[slot][edge] as usize;
                if self.plan.kinds[src] == NodeKind::Feedback {
                    continue;
                }
                max_in = max_in.max(out_latency[src]);
            }
            for edge in 0..count {
                let src = self.plan.in_edges[slot][edge] as usize;
                let latency = if self.plan.kinds[src] == NodeKind::Feedback {
                    0
                } else {
                    out_latency[src]
                };
                let delay = max_in.saturating_sub(latency);
                let clamped = (delay as usize).min(max_delay) as u16;
                self.pdc_delay[slot][edge] = clamped;
                active |= clamped > 0;
            }
            out_latency[slot] = self.plan.slot_latency[slot].saturating_add(max_in);
        }
        self.plan.pdc_active = active;
    }

    /// Processes one block: in topological order, sum in-edges → consume
    /// events → process in place; returns levels.
    /// RT-safe.
    pub fn process_block(&mut self, ctx: &ProcessContext) -> GraphLevels {
        // A panic started in a previous command boundary continues here
        // (bounded batch per block, see `panic`).
        self.drain_panic_sweep();
        let frames = self.block_size.min(ctx.frames);
        // Z0: move the shared Mod scratch out of `self` for the whole block so
        // summing can borrow the graph's slots and the scratch at once without
        // splitting every other field of `self`. Put back before returning.
        let mut aux = self.aux.take();
        for i in 0..self.plan.order_len {
            let s = self.plan.order[i] as usize;
            // Temporarily take this node out: borrowing the source buffer
            // read-only and this buffer writable is perfectly safe.
            let Some(mut node) = self.slots[s].take() else {
                continue;
            };
            node.output.set_len(frames);
            node.output.clear();
            // Z0 (Z-D5): only `NodeKind::Dual` splits its in-edges. Mixer
            // channel 1 also uses `in_port == 1`, so the kind — not the port
            // number — decides whether a second buffer exists.
            let dual = self.plan.kinds[s] == NodeKind::Dual;
            if dual && let Some(scratch) = aux.as_mut() {
                scratch.set_len(frames);
                scratch.clear();
            }
            let count = self.plan.in_counts[s] as usize;
            // Copy the edge tables out (arrays are `Copy`) so summing does not
            // borrow `self` while `self.slots` is being mutated.
            let edges = self.plan.in_edges[s];
            let ports = self.plan.in_ports[s];
            let pdc_delays = self.pdc_delay[s];
            let pdc_active = self.plan.pdc_active;
            // D20: per-channel weights come from the destination processor
            // (mixer nodes); `None` = unit weights. Split borrow: `processor`
            // is read while `output` is written — disjoint fields of the
            // taken-out node.
            let weights: Option<&ChannelWeights> = node.processor.input_weights();
            for (i, &src) in edges[..count].iter().enumerate() {
                if let Some(src_node) = self.slots[src as usize].as_ref() {
                    let delay = if pdc_active {
                        usize::from(pdc_delays[i])
                    } else {
                        0
                    };
                    let weight = weights.map(|w| w[ports[i] as usize]);
                    if dual && ports[i] == 1 {
                        // Mod port: summed into the shared scratch, never
                        // weighted and never mixed into Main. Both the fast
                        // path and the PDC path honour the same split (Z-D10).
                        let Some(scratch) = aux.as_mut() else {
                            continue;
                        };
                        if delay == 0 {
                            sum_into(scratch, &src_node.output);
                        } else {
                            sum_into_delayed(
                                scratch,
                                &src_node.history,
                                src_node.history_write,
                                delay,
                                None,
                            );
                        }
                    } else if delay == 0 {
                        match weight {
                            Some(w) => sum_into_weighted(&mut node.output, &src_node.output, w),
                            None => sum_into(&mut node.output, &src_node.output),
                        }
                    } else {
                        sum_into_delayed(
                            &mut node.output,
                            &src_node.history,
                            src_node.history_write,
                            delay,
                            weight,
                        );
                    }
                }
            }
            if dual {
                node.processor
                    .process_with_aux(ctx, &mut node.output, aux.as_ref());
            } else {
                node.processor.process(ctx, &mut node.output);
            }
            // S2-3: publish this block into the PDC history. Downstream edges
            // (which run later in topology order) read it at their offset.
            if pdc_active {
                node.push_history(frames);
            }
            // Event/control bus (spec `midi-nodes.md` D4/D5): produce this
            // block's output, then hand it to the already-sorted downstream
            // slots. The topology guarantees they have not run yet, so
            // delivery stays inside the same block.
            node.events.clear();
            node.processor.process_events(ctx, &mut node.events);
            let event_count = self.plan.event_out_counts[s] as usize;
            let event_out = self.plan.event_out[s];
            let control = node.events.control;
            for edge in &event_out[..event_count] {
                if edge.kind != EventKind::Midi {
                    continue;
                }
                let Some(target) = self
                    .slots
                    .get_mut(edge.to as usize)
                    .and_then(|slot| slot.as_mut())
                else {
                    continue;
                };
                for event in node.events.iter() {
                    match event {
                        RtEvent::Note(note) => {
                            let _ = target.processor.note_event(note);
                        }
                        RtEvent::Ctrl(ctrl) => {
                            let _ = dispatch_ctrl(&mut *target.processor, ctrl);
                        }
                    }
                }
            }
            // R7/R8: bake the events this node produced before they reach their
            // targets. The buffer is fixed; a pathological burst is truncated.
            let bake_midi = bake_bits(&self.bake_midi, self.bake_midi_len, node.node_id);
            if bake_midi != 0 {
                for event in node.events.iter() {
                    let index = usize::from(self.baked_notes_len);
                    if index >= MAX_BAKED_EVENTS {
                        break;
                    }
                    self.baked_notes[index] = (event, bake_midi);
                    self.baked_notes_len += 1;
                }
            }
            let bake_ctrl = bake_bits(&self.bake_ctrl, self.bake_ctrl_len, node.node_id);
            if bake_ctrl != 0
                && let Some(value) = control
            {
                let index = usize::from(self.baked_controls_len);
                if index < MAX_BAKE_SOURCES {
                    self.baked_controls[index] = (value, bake_ctrl);
                    self.baked_controls_len += 1;
                }
            }
            self.slots[s] = Some(node);
            // Control values need `&mut self` (de-duplication tables), so they
            // are delivered after the slot goes back.
            if let Some(value) = control {
                // spec `curve-map.md` D6: a control source that declares its
                // own map (MIDI envelope, portamento) overrides the
                // destination's default — that is how "the axis travels with
                // whoever knows it" works without a second resolution pass.
                // `s` is a slot index taken from `plan.order`, in range by construction.
                let source_map = self.slot_map_spec(s as u16);
                for edge in &event_out[..event_count] {
                    if edge.kind == EventKind::Control {
                        // D5: a Curve Map's *input* is the signal, not a
                        // value anybody scaled. The node stores what it is
                        // handed and publishes its own axis for the next hop,
                        // so this hop must stay identity — otherwise an
                        // upstream envelope's scale would be applied twice
                        // (once going in, once coming out through the map).
                        let map = if is_curve_map_in(edge.dest) {
                            MapSpec::UNIT
                        } else {
                            source_map.unwrap_or(edge.map)
                        };
                        self.deliver_dest(edge.to, edge.dest, map, value, DedupKey::Slot(edge.to));
                    }
                }
            }
        }
        self.aux = aux;
        let mut levels = GraphLevels::default();
        for (t, &slot) in self.plan.track_channel.iter().enumerate() {
            levels.tracks[t] = self.slot_peak(slot);
        }
        levels.master_lr = self.slot_peak_lr(self.plan.master_slot);
        levels.master = levels.master_lr[0].max(levels.master_lr[1]);
        levels
    }

    /// Peak of a slot's output (0 for empty slots / out of range). RT-safe.
    fn slot_peak(&self, slot: u16) -> f32 {
        let Some(node) = self.slots.get(slot as usize).and_then(|s| s.as_ref()) else {
            return 0.0;
        };
        let mut peak = 0.0f32;
        for ch in 0..node.output.channels() {
            if let Some(channel) = node.output.channel(ch) {
                for &sample in channel {
                    let abs = sample.abs();
                    if abs > peak {
                        peak = abs;
                    }
                }
            }
        }
        peak
    }

    /// Peak of a slot's output per channel, `[L, R]` (0 for an empty slot;
    /// a mono output reports `[peak, 0]`). RT-safe.
    fn slot_peak_lr(&self, slot: u16) -> [f32; 2] {
        let Some(node) = self.slots.get(slot as usize).and_then(|s| s.as_ref()) else {
            return [0.0; 2];
        };
        let mut peaks = [0.0f32; 2];
        for (ch, peak) in peaks.iter_mut().enumerate() {
            let Some(channel) = node.output.channel(ch) else {
                break;
            };
            for &sample in channel {
                let abs = sample.abs();
                if abs > *peak {
                    *peak = abs;
                }
            }
        }
        peaks
    }

    /// Delivers a note event to a MIDI track: fans out via the routing table
    /// to all connected instrument nodes (shared by timeline sequencing and
    /// keyboard playing; unconnected = silent). RT-safe.
    pub fn track_note(&mut self, track: usize, event: NoteEvent) -> bool {
        if track >= MAX_MIDI_TRACKS {
            return false;
        }
        let count = self.plan.midi_target_counts[track] as usize;
        // Routing table rows are `Copy`: copy out first so the borrow does
        // not conflict with delivery.
        let targets = self.plan.midi_targets[track];
        let mut delivered = false;
        for &slot in &targets[..count] {
            delivered |= self.slot_note(slot, event);
        }
        delivered
    }

    /// Delivers a controller event to a MIDI track: same fan-out and routing
    /// table as [`Self::track_note`] (P0, spec `roll-multiclip.md` D14).
    /// RT-safe.
    pub fn track_ctrl(&mut self, track: usize, ctrl: RtCtrl) -> bool {
        if track >= MAX_MIDI_TRACKS {
            return false;
        }
        let count = self.plan.midi_target_counts[track] as usize;
        let targets = self.plan.midi_targets[track];
        let mut delivered = false;
        for &slot in &targets[..count] {
            delivered |= self.slot_ctrl(slot, ctrl);
        }
        delivered
    }

    /// Fan-out leaf for controllers: resolves the slot and dispatches on the
    /// controller kind.
    ///
    /// P0 delivers CC and pitch bend only. Aftertouch and program change have
    /// no consumer today — SF2 programs go through the `Sf2ProgramChange`
    /// parameter path (spec `sf2-loader.md`), and none of the built-in sources
    /// exposes per-note pressure — so they are dropped rather than guessed at.
    fn slot_ctrl(&mut self, slot: u16, ctrl: RtCtrl) -> bool {
        self.slots
            .get_mut(slot as usize)
            .and_then(|s| s.as_mut())
            .is_some_and(|n| dispatch_ctrl(&mut *n.processor, ctrl))
    }

    /// Releases all connected targets' current notes (call before transport
    /// play/stop). RT-safe.
    pub fn note_off_all(&mut self) {
        for track in 0..MAX_MIDI_TRACKS {
            let count = self.plan.midi_target_counts[track] as usize;
            let targets = self.plan.midi_targets[track];
            for &slot in &targets[..count] {
                let _ = self.slot_note(slot, NoteEvent::Off { note: 0 });
            }
        }
    }

    /// Panic: release **every** sounding voice, transport untouched.
    ///
    /// A blanket `Off { note: 0 }` (what [`Self::note_off_all`] sends) never
    /// reaches a pitch-matching plugin — Dexed keeps its voices forever. So a
    /// panic walks all 128 pitches across every slot in batches of
    /// [`PANIC_SWEEP_BATCH`] per block (≈15 ms at 44.1 kHz / 128 frames): the
    /// plugin hosts' pending event queues hold 32 entries, and a single
    /// 128-event burst would be dropped past the cap.
    ///
    /// RT-safe: fixed loops, no allocation.
    pub fn panic(&mut self) {
        self.panic_sweep = Some(0);
    }

    /// Sends one panic batch to every slot and advances the cursor
    /// (no-op when no panic is in flight). RT-safe.
    fn drain_panic_sweep(&mut self) {
        let Some(start) = self.panic_sweep else {
            return;
        };
        let end = (u16::from(start) + u16::from(PANIC_SWEEP_BATCH)).min(128) as u8;
        for slot in 0..MAX_NODES {
            if self.slots[slot].is_none() {
                continue;
            }
            for note in start..end {
                let _ = self.slot_note(slot as u16, NoteEvent::Off { note });
            }
        }
        self.panic_sweep = (end < 128).then_some(end);
    }

    fn slot_note(&mut self, slot: u16, event: NoteEvent) -> bool {
        self.slots
            .get_mut(slot as usize)
            .and_then(|s| s.as_mut())
            .is_some_and(|n| n.processor.note_event(event))
    }

    /// Targeted note delivery by node_id (G6: the virtual-keyboard route —
    /// one instrument, no track fan-out). Unknown / empty slots are silently
    /// ignored. RT-safe (linear slot scan, no allocation).
    pub fn node_note(&mut self, node_id: u64, event: NoteEvent) -> bool {
        let Some(index) = self
            .slots
            .iter()
            .position(|s| s.as_ref().is_some_and(|n| n.node_id == node_id))
        else {
            return false;
        };
        // `index` comes from the slice itself, so the cast cannot truncate
        // (slot capacity 64 < u16::MAX).
        self.slot_note(index as u16, event)
    }

    /// Controller twin of [`Self::node_note`] (R3: hardware MIDI CC / pitch
    /// bend). Reaches exactly the addressed node; unknown ids and controller
    /// kinds with no consumer are dropped (see [`dispatch_ctrl`]). RT-safe.
    pub fn node_ctrl(&mut self, node_id: u64, ctrl: RtCtrl) -> bool {
        let Some(index) = self
            .slots
            .iter()
            .position(|s| s.as_ref().is_some_and(|n| n.node_id == node_id))
        else {
            return false;
        };
        self.slot_ctrl(index as u16, ctrl)
    }

    /// Automation track delivery: looks up the routing table and hands the
    /// curve value to `(target node, destination)` (fixed at compile time, see
    /// [`AutoRoute`]). Silent when unconnected / out of range. RT-safe.
    ///
    /// The value arrives **normalized** (`-1..1`) and is mapped to the target's
    /// real axis by the route's [`MapSpec`] (spec `curve-map.md` D4).
    pub fn auto_deliver(&mut self, auto_index: usize, value: f32) {
        let Some(&route) = self.plan.auto_routes.get(auto_index) else {
            return;
        };
        if route.slot == NO_EDGE {
            return;
        }
        // U3b: the conductor endpoint is not a node — the block runner reads
        // the routing table itself and steers the transport clock instead.
        if route.slot == TIMELINE_IN {
            return;
        }
        // D5: a curve driving a Curve Map's input stays normalized; the node
        // publishes the axis for the hop after it. (The document's map for
        // that cable is the identity anyway — this keeps a hand-written file
        // from scaling the signal twice.)
        let map = if is_curve_map_in(route.dest) {
            MapSpec::UNIT
        } else {
            route.map
        };
        self.deliver_dest(
            route.slot,
            route.dest,
            map,
            value,
            DedupKey::Auto(auto_index),
        );
        // F-069: the route is under a curve again — a later gap must restore.
        self.auto_gap[auto_index] = false;
    }

    /// F-069: a route with no curve at the new transport position goes back to
    /// its last manual value (spec `automation-restore.md` D3/D6). One write
    /// per gap: `auto_gap` suppresses the repeat on later blocks. RT-safe.
    pub fn auto_restore(&mut self, auto_index: usize) {
        if auto_index >= MAX_AUTO_TRACKS
            || self.auto_gap[auto_index]
            || !self.auto_base_set[auto_index]
        {
            return;
        }
        let route = self.plan.auto_routes[auto_index];
        let AutoDest::Param(id) = route.dest else {
            return;
        };
        if route.slot == NO_EDGE || route.slot == TIMELINE_IN {
            return;
        }
        let value = self.auto_base[auto_index];
        let _ = self.slot_set_param(route.slot, id, value);
        self.auto_gap[auto_index] = true;
    }

    /// Delivers one sampled control value to a node destination (U4a; shared
    /// with node-to-node control cables, spec `midi-nodes.md` D6).
    ///
    /// `value` is normalized (`[-1, 1]`); `map` turns it into the destination's
    /// real units (Hz, gain, semitones, CC...) before dispatch. Parameter
    /// destinations write the value through; CC and bend destinations quantize
    /// to their wire grids and **only emit on change** (U4a D4). `key` selects
    /// the de-duplication memory: one per automation track, or one per
    /// destination slot for control cables.
    fn deliver_dest(&mut self, slot: u16, dest: AutoDest, map: MapSpec, value: f32, key: DedupKey) {
        if !value.is_finite() {
            return;
        }
        let value = map.map(value);
        match dest {
            AutoDest::Param(id) => {
                let _ = self.slot_set_param(slot, id, value);
            }
            AutoDest::Cc {
                controller,
                channel,
            } => {
                if !value.is_finite() {
                    return;
                }
                // MIDI CC is a 7-bit integer: round rather than truncate so a
                // 0.5 anchor lands on 64, not 0.
                let value = value.clamp(0.0, 127.0).round() as i16;
                let last = match key {
                    DedupKey::Auto(index) => self.last_cc.get_mut(index),
                    DedupKey::Slot(slot) => self.last_edge_cc.get_mut(slot as usize),
                };
                let Some(last) = last else {
                    return;
                };
                if *last == value {
                    return;
                }
                *last = value;
                let _ = self.slot_midi_cc(slot, channel, controller, value as u8);
            }
            AutoDest::PitchBend {
                channel,
                range_semitones,
            } => {
                if !value.is_finite() {
                    return;
                }
                // The curve carries semitones (D9). A malformed range (0, NaN,
                // negative) would divide the axis by nothing, so fall back to
                // the GM default instead of emitting garbage.
                let range = if range_semitones.is_finite() && range_semitones > 0.0 {
                    range_semitones
                } else {
                    2.0
                };
                let ratio = (value / range).clamp(-1.0, 1.0);
                // Symmetric around 0 with the wire's asymmetric extremes:
                // +8191 up, -8192 down. Rounding keeps the centre exact.
                let bend = if ratio >= 0.0 {
                    (f64::from(ratio) * 8191.0).round() as i16
                } else {
                    (f64::from(ratio) * 8192.0).round() as i16
                };
                let last = match key {
                    DedupKey::Auto(index) => self.last_bend.get_mut(index),
                    DedupKey::Slot(slot) => self.last_edge_bend.get_mut(slot as usize),
                };
                let Some(last) = last else {
                    return;
                };
                if *last == i32::from(bend) {
                    return;
                }
                *last = i32::from(bend);
                // D10's per-source split, resolved by asking the node instead
                // of keeping a node-kind table on the audio thread: whoever
                // answers `midi_pitch_bend` wants the event (CLAP raw 0xE0,
                // SF2 through its preset bend range). Built-in sources answer
                // `false` because a 14-bit block-rate event is exactly what
                // they must not use — they get the semitone value through
                // `PitchOffset`, which they smooth per sample (D11). A VST3
                // node answers neither and stays silent (documented in the
                // UI, D10).
                if self.slot_midi_pitch_bend(slot, channel, bend) {
                    return;
                }
                // The change detector above quantizes to the wire grid first;
                // for the parameter path that grid is `range/8192` semitones
                // (0.00024 st at the default ±2), i.e. 40× finer than a cent.
                let _ = self.slot_set_param(slot, ParamId::PitchOffset, value);
            }
        }
    }

    /// Routing entry of one automation track (U3b): the block runner needs to
    /// tell a node target from the Timeline In sentinel **before** delivering
    /// the sampled value. RT-safe.
    pub fn auto_route(&self, auto_index: usize) -> Option<AutoRoute> {
        self.plan.auto_routes.get(auto_index).copied()
    }

    /// Targeted parameter delivery by node_id (P5b: the public node-addressed
    /// path; both the patch and patch cables follow this). RT-safe.
    pub fn node_set_param(&mut self, node_id: u64, id: ParamId, value: f32) -> bool {
        for (index, entry) in self.slots.iter_mut().enumerate() {
            let Some(slot) = entry.as_mut() else {
                continue;
            };
            if slot.node_id != node_id {
                continue;
            }
            let ok = slot.processor.set_param(id, value);
            // F-069: this is a manual (UI / document) write — remember it as
            // the route's base, so a later gap restores it rather than the
            // last automated value. Automation itself writes through
            // `slot_set_param`, which never lands here.
            for route_index in 0..MAX_AUTO_TRACKS {
                let route = self.plan.auto_routes[route_index];
                if usize::from(route.slot) == index && route.dest == AutoDest::Param(id) {
                    self.auto_base[route_index] = value;
                    self.auto_base_set[route_index] = true;
                    self.auto_gap[route_index] = false;
                }
            }
            return ok;
        }
        false
    }

    /// Track parameter routing (out of range is ignored): the mixer trio →
    /// channel strip; the delay trio → delay; timbre/envelope/filter/plugin
    /// parameters → instrument. **Transitional path** — after P5b only the
    /// mixer panel's manual parameters still use it (retired when the P5d
    /// patch lands); timeline delivery always goes through the node_id
    /// routing table. RT-safe.
    pub fn track_set_param(&mut self, track: usize, id: ParamId, value: f32) {
        if track >= MAX_MIDI_TRACKS {
            return;
        }
        let slot = route_slot(
            self.plan.track_voice[track],
            self.plan.track_delay[track],
            self.plan.track_channel[track],
            id,
        );
        if slot != NO_EDGE {
            let _ = self.slot_set_param(slot, id, value);
        }
    }

    /// Master output slot parameter (master gain). RT-safe.
    pub fn master_set_param(&mut self, id: ParamId, value: f32) -> bool {
        self.slot_set_param(self.plan.master_slot, id, value)
    }

    fn slot_set_param(&mut self, slot: u16, id: ParamId, value: f32) -> bool {
        self.slots
            .get_mut(slot as usize)
            .and_then(|s| s.as_mut())
            .is_some_and(|n| n.processor.set_param(id, value))
    }

    fn slot_midi_cc(&mut self, slot: u16, channel: u8, controller: u8, value: u8) -> bool {
        self.slots
            .get_mut(slot as usize)
            .and_then(|s| s.as_mut())
            .is_some_and(|n| n.processor.midi_cc(channel, controller, value))
    }

    /// The map a slot's processor declares for its own control output, if any
    /// (spec `curve-map.md` D5/D6). RT-safe (one virtual call, no allocation).
    fn slot_map_spec(&self, slot: u16) -> Option<MapSpec> {
        self.slots
            .get(slot as usize)
            .and_then(|s| s.as_ref())
            .and_then(|n| n.processor.map_spec())
    }

    /// Pitch bend into one slot (P1): same shape as [`Self::slot_midi_cc`].
    /// RT-safe.
    fn slot_midi_pitch_bend(&mut self, slot: u16, channel: u8, value: i16) -> bool {
        self.slots
            .get_mut(slot as usize)
            .and_then(|s| s.as_mut())
            .is_some_and(|n| n.processor.midi_pitch_bend(channel, value))
    }

    /// Read-only access to the master output buffer (for `BlockRunner`
    /// interleaved writes). RT-safe.
    pub fn master_channel(&self, ch: usize) -> Option<&[f32]> {
        self.slots
            .get(self.plan.master_slot as usize)
            .and_then(|s| s.as_ref())
            .and_then(|n| n.output.channel(ch))
    }
}

/// De-duplication memory selector for [`RtGraph::deliver_dest`].
#[derive(Clone, Copy)]
enum DedupKey {
    /// Automation track index (`auto_routes` entry).
    Auto(usize),
    /// Destination slot of a node-to-node control cable.
    Slot(u16),
}

/// Whether a control destination is a Curve Map's normalized input port
/// (spec `curve-map.md` D5). That hop carries the signal itself, so it must
/// never be axis-mapped. RT-safe (pattern match only).
fn is_curve_map_in(dest: AutoDest) -> bool {
    matches!(dest, AutoDest::Param(ParamId::CurveMapIn))
}

/// Dispatches one controller event into a processor (shared by the timeline
/// route table and the node event bus). RT-safe.
fn dispatch_ctrl(processor: &mut dyn Processor, ctrl: RtCtrl) -> bool {
    match ctrl.kind {
        RtCtrlKind::Cc(controller) => {
            processor.midi_cc(ctrl.channel, controller & 0x7F, ctrl.value_7bit())
        }
        RtCtrlKind::PitchBend => processor.midi_pitch_bend(ctrl.channel, ctrl.value_i14()),
        RtCtrlKind::ChannelPressure | RtCtrlKind::PolyPressure(_) | RtCtrlKind::Program => false,
    }
}

/// Adds the active region of `src` into `dst` sample by sample (multi-in-edge
/// summing, D4). RT-safe.
fn sum_into(dst: &mut AudioBuffer, src: &AudioBuffer) {
    for ch in 0..dst.channels().min(src.channels()) {
        if let (Some(d), Some(s)) = (dst.channel_mut(ch), src.channel(ch)) {
            for (d, s) in d.iter_mut().zip(s.iter()) {
                *d += s;
            }
        }
    }
}

/// Weighted variant of [`sum_into`] (D20): channel 0 is scaled by `weight[0]`,
/// channel 1 by `weight[1]` before accumulating. RT-safe (pure FMA loop).
fn sum_into_weighted(dst: &mut AudioBuffer, src: &AudioBuffer, weight: [f32; 2]) {
    for (ch, w) in weight
        .iter()
        .enumerate()
        .take(dst.channels().min(src.channels()))
    {
        if let (Some(d), Some(s)) = (dst.channel_mut(ch), src.channel(ch)) {
            for (d, s) in d.iter_mut().zip(s.iter()) {
                *d += s * w;
            }
        }
    }
}

/// Latency-compensated variant of [`sum_into`] (S2-3): reads the source's
/// history ring `delay` frames behind its newest sample. `history` is
/// interleaved stereo; `write` is the ring's next write frame. RT-safe.
fn sum_into_delayed(
    dst: &mut AudioBuffer,
    history: &[f32],
    write: usize,
    delay: usize,
    weight: Option<[f32; 2]>,
) {
    let capacity = history.len() / 2;
    if capacity == 0 {
        return;
    }
    let delay = delay.min(capacity.saturating_sub(1));
    for channel in 0..dst.channels().min(2) {
        let Some(destination) = dst.channel_mut(channel) else {
            continue;
        };
        let frames = destination.len().min(capacity);
        let gain = weight.map_or(1.0, |w| w[channel]);
        // `write` points past this block's last frame; step back one block
        // (`frames`) and then by the compensation delay.
        let start = (write + capacity * 2 - frames - delay) % capacity;
        for (index, sample) in destination.iter_mut().enumerate() {
            let frame = (start + index) % capacity;
            *sample += history[frame * 2 + channel] * gain;
        }
    }
}

/// Resolves the destination slot within a track by parameter kind: the mixer
/// trio → channel strip; the delay trio → delay; master gain has no track
/// home; the rest (timbre/envelope/filter/plugin) → instrument.
/// Routing semantics shared by the graph runtime and the compiler.
fn route_slot(voice: u16, delay: u16, channel: u16, param: ParamId) -> u16 {
    match param {
        ParamId::TrackGain | ParamId::TrackPan | ParamId::TrackMute => channel,
        ParamId::DelayTime | ParamId::DelayFeedback | ParamId::DelayMix => delay,
        ParamId::MasterGain => NO_EDGE,
        // Built-in effect slots are node-addressed (`SetNodeParam` + the
        // effect's own `node_id`), never part of a track's fixed trio.
        ParamId::BuiltinParam(_) => NO_EDGE,
        _ => voice,
    }
}

/// Channel strip node: gain / pan (linear law) / mute. After graphification
/// the mixer trio becomes real nodes.
///
/// Semantics match the old `TrackStrip` summing stage: muted output is all
/// zeros; pan p=0 → (1,1), p=±1 → one side full scale.
/// Channel strip gain/pan specs (D8: both smoothed — fader moves are where
/// zipper noise is most audible).
const STRIP_GAIN_SPEC: ParamSpec = ParamSpec::gain("gain", Unit::Percent, 0.0, 1.5, 0.8);
const STRIP_PAN_SPEC: ParamSpec = ParamSpec::pan("pan", -1.0, 1.0, 0.0);

pub struct ChannelStripProcessor {
    gain: Smoothed,
    pan: Smoothed,
    muted: bool,
}

impl ChannelStripProcessor {
    /// Default gain 0.8, pan centered, not muted (same as the old
    /// `TrackStrip::new`). Assumes a 48 kHz stream; use
    /// [`ChannelStripProcessor::new_at`] when the rate is known.
    pub fn new() -> Self {
        Self::new_at(48_000.0)
    }

    /// Same as [`ChannelStripProcessor::new`] with an explicit sample rate.
    pub fn new_at(sample_rate: f32) -> Self {
        Self {
            gain: Smoothed::new(&STRIP_GAIN_SPEC, sample_rate),
            pan: Smoothed::new(&STRIP_PAN_SPEC, sample_rate),
            muted: false,
        }
    }
}

impl Default for ChannelStripProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl Processor for ChannelStripProcessor {
    fn process(&mut self, _ctx: &ProcessContext, buffer: &mut AudioBuffer) {
        if self.muted {
            for ch in 0..buffer.channels() {
                if let Some(channel) = buffer.channel_mut(ch) {
                    channel.fill(0.0);
                }
            }
            return;
        }
        let frames = buffer.len();
        for index in 0..frames {
            // One tick per frame: stereo must not double the ramp speed.
            let gain = self.gain.tick();
            let pan = self.pan.tick().clamp(-1.0, 1.0);
            let weights = [(1.0 - pan).clamp(0.0, 1.0), (1.0 + pan).clamp(0.0, 1.0)];
            for (ch, weight) in weights.iter().enumerate() {
                if let Some(channel) = buffer.channel_mut(ch) {
                    channel[index] *= gain * weight;
                }
            }
        }
    }

    fn set_param(&mut self, id: ParamId, value: f32) -> bool {
        match id {
            ParamId::TrackGain => {
                self.gain.set(value);
                true
            }
            ParamId::TrackPan => {
                self.pan.set(value);
                true
            }
            ParamId::TrackMute => {
                self.muted = value >= 0.5;
                true
            }
            _ => false,
        }
    }
}

/// Feedback tap node (P6): the explicit loop breaker.
///
/// Its in-edges are summed from the **previous block's** buffers (the
/// compiler orders it before its tap sources, see [`NodeKind::Feedback`]),
/// so the processor itself only has to scale the sum — the one-block delay
/// lives in the scheduling, not in a buffer. `gain` keeps a bare loop from
/// diverging (default 0.5, clamped to 0..1).
pub struct FeedbackProcessor {
    gain: f32,
}

impl FeedbackProcessor {
    /// Default gain 0.5 (a loop at unity would sustain or blow up).
    pub fn new() -> Self {
        Self { gain: 0.5 }
    }
}

impl Default for FeedbackProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl Processor for FeedbackProcessor {
    fn process(&mut self, _ctx: &ProcessContext, buffer: &mut AudioBuffer) {
        if (self.gain - 1.0).abs() < f32::EPSILON {
            return; // Unity gain: the summed tap is the output
        }
        for ch in 0..buffer.channels() {
            if let Some(channel) = buffer.channel_mut(ch) {
                for sample in channel.iter_mut() {
                    *sample *= self.gain;
                }
            }
        }
    }

    fn set_param(&mut self, id: ParamId, value: f32) -> bool {
        match id {
            ParamId::FeedbackGain => {
                if value.is_finite() {
                    self.gain = value.clamp(0.0, 1.0);
                }
                true
            }
            _ => false,
        }
    }
}

/// Topology compilation/validation errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopologyError {
    /// Destination track out of range (≥ [`MAX_MIDI_TRACKS`]) or unconfigured.
    InvalidTrack,
    /// Destination node invalid (unassigned node_id / slot out of range or empty).
    InvalidSlot,
    /// Destination index out of range (automation track index).
    InvalidIndex,
    /// No free slot (capacity 64 exhausted).
    NoFreeSlot,
    /// No free MIDI track (capacity [`MAX_MIDI_TRACKS`] exhausted).
    NoFreeTrack,
    /// Cable count over capacity (> 128).
    TooManyCables,
    /// Topology contains a cycle (D10: rejected).
    Cycle,
    /// A node exceeds its in-edge limit (> 8).
    FanInOverflow,
    /// MIDI track fan-out exceeds the limit (> [`MAX_MIDI_FANOUT`]).
    MidiFanOutOverflow,
    /// An event destination already has an in-edge of the same kind
    /// (spec `midi-nodes.md`: MIDI in ≤ 1, control in ≤ 1 per node).
    EventFanInOverflow,
    /// An event source exceeds [`MAX_EVENT_FANOUT`] outgoing cables.
    EventFanOutOverflow,
    /// Event/control cable count over capacity (> [`MAX_EVENT_CABLES`]).
    TooManyEventCables,
}

/// Control-side graph state (**non-real-time**): slot occupancy + node_id
/// table + cable list + track routing + timeline routing tables; compiles
/// [`ExecPlan`] and produces [`GraphUpdate`]. Fully `Copy` — the engine can
/// roll back to a whole snapshot when a queue push fails.
#[derive(Debug, Clone, Copy)]
pub struct GraphCompiler {
    sample_rate: f32,
    block_size: usize,
    occupied: [bool; MAX_NODES],
    /// Slot → node_id (P5b public addressing key; empty slots are 0, real
    /// IDs start at 1).
    slot_ids: [u64; MAX_NODES],
    /// Slot → node kind (P5f D14/D16: compile-time in-edge discipline).
    kinds: [NodeKind; MAX_NODES],
    /// Slot → intrinsic processing latency in frames (S2-3), captured from
    /// [`Processor::latency_samples`] when the node is installed (the
    /// compiler never owns the processors, so it cannot ask them later).
    slot_latency: [u32; MAX_NODES],
    /// Audio cable list (`from → to`, deduplicated; P5b replaces the
    /// single-out-edge `out_edge`).
    cables: [Cable; MAX_CABLES],
    cable_count: usize,
    /// Event/control cable list (spec `midi-nodes.md` D4). Kept separate from
    /// audio cables so removal can drop them instead of bypassing (D9).
    event_cables: [EventCable; MAX_EVENT_CABLES],
    event_cable_count: usize,
    master_slot: u16,
    track_voice: [u16; MAX_MIDI_TRACKS],
    track_delay: [u16; MAX_MIDI_TRACKS],
    track_channel: [u16; MAX_MIDI_TRACKS],
    track_effects: [[u16; EFFECT_SLOTS]; MAX_MIDI_TRACKS],
    /// Track occupancy, independent of node slots: a bare (user-built) MIDI
    /// track has no instrument/delay yet but still exists on the timeline.
    track_present: [bool; MAX_MIDI_TRACKS],
    /// Timeline MIDI routing table (fan-out destination slots).
    midi_targets: [[u16; MAX_MIDI_FANOUT]; MAX_MIDI_TRACKS],
    midi_target_counts: [u8; MAX_MIDI_TRACKS],
    /// Timeline automation routing table (destination = (slot, param)).
    auto_routes: [AutoRoute; MAX_AUTO_TRACKS],
    next_node_id: u64,
}

impl GraphCompiler {
    /// Builds an empty graph: master output only (node_id = [`MASTER_NODE_ID`]).
    ///
    /// From P5c on (D13 fully explicit) this is the engine's startup shape:
    /// the project document builds the graph step by step through
    /// `add_node` / `register_track_chain` / `connect_nodes`. **Not RT-safe**
    /// (allocates processors and buffers); call only before the audio stream
    /// starts.
    pub fn empty_graph(sample_rate: f32, block_size: usize) -> (Self, RtGraph) {
        let mut compiler = Self {
            sample_rate,
            block_size: block_size.max(1),
            occupied: [false; MAX_NODES],
            slot_ids: [0; MAX_NODES],
            kinds: [NodeKind::Plain; MAX_NODES],
            slot_latency: [0; MAX_NODES],
            cables: [Cable {
                from: 0,
                to: 0,
                in_port: 0,
            }; MAX_CABLES],
            cable_count: 0,
            event_cables: [EventCable::EMPTY; MAX_EVENT_CABLES],
            event_cable_count: 0,
            master_slot: 0,
            track_voice: [NO_EDGE; MAX_MIDI_TRACKS],
            track_delay: [NO_EDGE; MAX_MIDI_TRACKS],
            track_channel: [NO_EDGE; MAX_MIDI_TRACKS],
            track_effects: [[NO_EDGE; EFFECT_SLOTS]; MAX_MIDI_TRACKS],
            track_present: [false; MAX_MIDI_TRACKS],
            midi_targets: [[NO_EDGE; MAX_MIDI_FANOUT]; MAX_MIDI_TRACKS],
            midi_target_counts: [0; MAX_MIDI_TRACKS],
            auto_routes: [AutoRoute::default(); MAX_AUTO_TRACKS],
            next_node_id: MASTER_NODE_ID,
        };
        let mut graph = RtGraph::new(block_size);

        let master_id = compiler.fresh_id();
        let master = compiler.alloc_slot();
        compiler.master_slot = master;
        compiler.slot_ids[master as usize] = master_id;
        compiler.kinds[master as usize] = NodeKind::Master;
        graph.install(
            master as usize,
            master_id,
            Box::new(GainProcessor::new_at(1.0, compiler.sample_rate)),
            AudioBuffer::new(2, compiler.block_size),
        );

        graph.plan = Box::new(compiler.compile().expect("master-only graph must compile"));
        (compiler, graph)
    }

    /// Builds the reference topology (P5f D18): master output + per-track
    /// `instrument → delay → mixer.ch[i]` + one global mixer → master.
    /// **Not RT-safe** (allocates processors and buffers); call only before
    /// the audio stream starts.
    ///
    /// From P5c on (D13 fully explicit) this is retired as the engine's
    /// test/reference implementation: the production path builds the graph
    /// step by step from the project document (see [`Self::empty_graph`]).
    /// The model layer's `default_graph_doc` is the authoritative generator
    /// for the "new project initial document".
    pub fn default_graph(sample_rate: f32, block_size: usize) -> (Self, RtGraph) {
        let (mut compiler, mut graph) = Self::empty_graph(sample_rate, block_size);
        let bs = compiler.block_size;

        let track_count = DEFAULT_MIDI_TRACKS;
        for t in 0..track_count {
            let slots = compiler.allocate_track_chain(t);
            for (kind, &(slot, id)) in slots.iter().enumerate() {
                graph.install(
                    slot as usize,
                    id,
                    chain_processor(kind, sample_rate),
                    AudioBuffer::new(2, bs),
                );
            }
        }

        // The global mixer (D18): one channel per track.
        let mixer_slot = compiler.alloc_slot();
        compiler.kinds[mixer_slot as usize] = NodeKind::Mixer;
        let mixer_id = compiler.fresh_id();
        compiler.slot_ids[mixer_slot as usize] = mixer_id;
        graph.install(
            mixer_slot as usize,
            mixer_id,
            Box::new(MixerProcessor::new(track_count.max(1))),
            AudioBuffer::new(2, bs),
        );
        for t in 0..track_count {
            compiler
                .add_cable(compiler.track_delay[t], mixer_slot, t as u8)
                .expect("fresh chain cables");
        }
        compiler
            .add_cable(mixer_slot, compiler.master_slot, 0)
            .expect("fresh chain cables");

        // The default topology is acyclic by construction; failure means a
        // startup-time bug, so panicking directly is acceptable.
        graph.plan = Box::new(
            compiler
                .compile()
                .expect("default graph topology must be acyclic"),
        );
        (compiler, graph)
    }

    /// Allocates the default pair for an (unconfigured) MIDI track: the
    /// slots, node_ids, routing table entries and cables of
    /// `instrument → delay` plus the track's MIDI self-connection
    /// (P5f D18: mixing happens on explicit mixer nodes, wired by callers).
    /// Returns `[(slot, node_id); 2]` (order: instrument / delay).
    /// Called only from construction/add-track paths (callers must ensure
    /// capacity first). The metering table (`track_channel`) points at the
    /// delay node — the track's chain end under D18.
    fn allocate_track_chain(&mut self, track: usize) -> [(u16, u64); 2] {
        let voice = self.alloc_slot();
        let delay = self.alloc_slot();
        self.track_voice[track] = voice;
        self.track_delay[track] = delay;
        self.track_channel[track] = delay; // metering point = chain end (P5f)
        self.track_present[track] = true;
        // Cables: instrument → delay (acyclic by construction; panic ok).
        self.add_cable(voice, delay, 0).expect("fresh chain cables");
        // Timeline default wiring: MIDI track t → its own instrument (mirrors
        // the old mixer semantics).
        self.midi_targets[track][0] = voice;
        self.midi_target_counts[track] = 1;

        let mut out = [(0u16, 0u64); 2];
        for (slot, entry) in [voice, delay].into_iter().zip(out.iter_mut()) {
            let id = self.fresh_id();
            self.slot_ids[slot as usize] = id;
            self.kinds[slot as usize] = NodeKind::Plain;
            *entry = (slot, id);
        }
        out
    }

    /// Undoes [`Self::allocate_track_chain`] (the rollback path when compilation fails).
    fn deallocate_track_chain(&mut self, track: usize) {
        let slots = [self.track_voice[track], self.track_delay[track]];
        self.remove_cables_touching(&slots);
        self.remove_event_cables_touching(&slots);
        for slot in slots {
            if slot != NO_EDGE {
                self.occupied[slot as usize] = false;
                self.slot_ids[slot as usize] = 0;
                self.kinds[slot as usize] = NodeKind::Plain;
                self.slot_latency[slot as usize] = 0;
            }
        }
        self.track_voice[track] = NO_EDGE;
        self.track_delay[track] = NO_EDGE;
        self.track_channel[track] = NO_EDGE;
        self.track_effects[track] = [NO_EDGE; EFFECT_SLOTS];
        self.track_present[track] = false;
        self.midi_targets[track] = [NO_EDGE; MAX_MIDI_FANOUT];
        self.midi_target_counts[track] = 0;
    }

    fn fresh_id(&mut self) -> u64 {
        let id = self.next_node_id;
        self.next_node_id += 1;
        id
    }

    /// Allocates the next session-monotonic node_id (used by the document
    /// rebuild path: the UI treats it as the engine-side identity, and the
    /// document id → engine id mapping is maintained by the caller; recycled
    /// ids are never reused within a session so plugin guard pairing is
    /// unambiguous).
    pub fn fresh_node_id(&mut self) -> u64 {
        self.fresh_id()
    }

    /// node_id → slot resolution (returns `None` when unassigned / empty
    /// slot). node_id 0 is always invalid.
    pub fn node_slot(&self, node_id: u64) -> Option<u16> {
        if node_id == 0 {
            return None;
        }
        for (slot, &id) in self.slot_ids.iter().enumerate() {
            if id == node_id && self.occupied[slot] {
                return Some(slot as u16);
            }
        }
        None
    }

    /// node_id of a track's instrument (used by UI / loader to resolve track
    /// coordinates into node addressing).
    pub fn track_voice_node_id(&self, track: usize) -> Option<u64> {
        self.track_table_id(self.track_voice, track)
    }

    /// node_id of a track's delay node.
    pub fn track_delay_node_id(&self, track: usize) -> Option<u64> {
        self.track_table_id(self.track_delay, track)
    }

    /// node_id of a track's channel strip.
    pub fn track_channel_node_id(&self, track: usize) -> Option<u64> {
        self.track_table_id(self.track_channel, track)
    }

    fn track_table_id(&self, table: [u16; MAX_MIDI_TRACKS], track: usize) -> Option<u64> {
        let slot = *table.get(track)?;
        if slot == NO_EDGE {
            return None;
        }
        self.slot_ids
            .get(slot as usize)
            .copied()
            .filter(|&id| id != 0)
    }

    /// node_id of the master output node (always present, D6).
    pub fn master_node_id(&self) -> u64 {
        self.slot_ids[self.master_slot as usize]
    }

    /// node_id of the first occupied slot of the given kind (P5f: the UI
    /// finds the global mixer node this way). Empty when no such node exists.
    pub fn node_id_of_kind(&self, kind: NodeKind) -> Option<u64> {
        self.kinds
            .iter()
            .zip(self.occupied.iter())
            .position(|(&k, &occupied)| k == kind && occupied)
            .and_then(|slot| self.slot_ids.get(slot).copied().filter(|&id| id != 0))
    }

    /// Number of currently configured MIDI tracks (the contiguous run of
    /// [`Self::track_present`]). A bare track counts even when it has no
    /// instrument or delay.
    pub fn midi_track_count(&self) -> usize {
        self.track_present
            .iter()
            .position(|&present| !present)
            .unwrap_or(MAX_MIDI_TRACKS)
    }

    /// Marks the `0..count` track slots as present and the rest as absent.
    /// The UI calls this whenever the project's MIDI-track list changes
    /// (document rebuild, add/remove track): occupancy no longer follows
    /// `track_voice`, so a user-built bare track is still addressable.
    pub fn set_present_track_count(&mut self, count: usize) {
        let count = count.min(MAX_MIDI_TRACKS);
        for (track, present) in self.track_present.iter_mut().enumerate() {
            *present = track < count;
        }
    }

    // ---- cable list primitives ----

    fn has_cable(&self, from: u16, to: u16) -> bool {
        self.cables[..self.cable_count]
            .iter()
            .any(|c| c.from == from && c.to == to)
    }

    /// Appends a cable. Every audio input slot holds exactly one cable
    /// (strict single-input, D14): a new cable onto an occupied `(to,
    /// in_port)` slot disconnects the previous one. Exact duplicates are
    /// idempotent. Returns [`TopologyError::TooManyCables`] when full.
    fn add_cable(&mut self, from: u16, to: u16, in_port: u8) -> Result<(), TopologyError> {
        // Z0 Z-D6: `remove_cables_to_port` guarantees per-port uniqueness but
        // not that the port exists. Reject out-of-range ports here so the
        // engine never silently treats a stray port as Main.
        let allowed = self
            .kinds
            .get(to as usize)
            .map_or(1, |kind| kind.allowed_ports());
        if in_port >= allowed {
            return Err(TopologyError::TooManyCables);
        }
        if self.cables[..self.cable_count]
            .iter()
            .any(|c| c.from == from && c.to == to && c.in_port == in_port)
        {
            return Ok(());
        }
        self.remove_cables_to_port(to, in_port);
        if self.cable_count >= MAX_CABLES {
            return Err(TopologyError::TooManyCables);
        }
        self.cables[self.cable_count] = Cable { from, to, in_port };
        self.cable_count += 1;
        Ok(())
    }

    /// Removes every cable entering the input slot `(to, in_port)` (strict
    /// single-input replacement; returns how many were removed).
    fn remove_cables_to_port(&mut self, to: u16, in_port: u8) -> usize {
        let mut removed = 0;
        let mut i = 0;
        while i < self.cable_count {
            if self.cables[i].to == to && self.cables[i].in_port == in_port {
                self.cables.copy_within(i + 1..self.cable_count, i);
                self.cable_count -= 1;
                removed += 1;
            } else {
                i += 1;
            }
        }
        removed
    }

    /// Removes one cable (idempotent, returns `false` when not connected).
    fn remove_cable(&mut self, from: u16, to: u16) -> bool {
        let Some(pos) = self.cables[..self.cable_count]
            .iter()
            .position(|c| c.from == from && c.to == to)
        else {
            return false;
        };
        self.cables.copy_within(pos + 1..self.cable_count, pos);
        self.cable_count -= 1;
        true
    }

    /// Removes all cables touching any of the given slots (out-edges and
    /// in-edges; called on node/track removal).
    fn remove_cables_touching(&mut self, slots: &[u16]) {
        let mut i = 0;
        while i < self.cable_count {
            if slots.contains(&self.cables[i].from) || slots.contains(&self.cables[i].to) {
                self.cables.copy_within(i + 1..self.cable_count, i);
                self.cable_count -= 1;
            } else {
                i += 1;
            }
        }
    }

    // ---- event cable primitives (spec `midi-nodes.md`) ----

    fn has_event_cable(&self, from: u16, to: u16, kind: EventKind) -> bool {
        self.event_cables[..self.event_cable_count]
            .iter()
            .any(|c| c.from == from && c.to == to && c.kind == kind)
    }

    fn event_in_count(&self, to: u16, kind: EventKind) -> usize {
        self.event_cables[..self.event_cable_count]
            .iter()
            .filter(|c| c.to == to && c.kind == kind)
            .count()
    }

    fn event_out_count(&self, from: u16) -> usize {
        self.event_cables[..self.event_cable_count]
            .iter()
            .filter(|c| c.from == from)
            .count()
    }

    /// Whether a timeline MIDI track already targets `slot` (the timeline
    /// feed counts toward the same "one MIDI source" budget as a node event
    /// cable).
    fn timeline_targets_slot(&self, slot: u16) -> bool {
        (0..MAX_MIDI_TRACKS).any(|track| {
            let count = self.midi_target_counts[track] as usize;
            self.midi_targets[track][..count].contains(&slot)
        })
    }

    /// Removes one event cable (idempotent; returns `false` when absent).
    fn remove_event_cable(&mut self, from: u16, to: u16, kind: EventKind) -> bool {
        let Some(pos) = self.event_cables[..self.event_cable_count]
            .iter()
            .position(|c| c.from == from && c.to == to && c.kind == kind)
        else {
            return false;
        };
        self.event_cables
            .copy_within(pos + 1..self.event_cable_count, pos);
        self.event_cable_count -= 1;
        true
    }

    /// Drops every event/control cable touching any of the given slots. No
    /// bypass: a removed MIDI effect rewrites the stream, so rejoining the
    /// endpoints would not restore the original signal (D9).
    fn remove_event_cables_touching(&mut self, slots: &[u16]) {
        let mut i = 0;
        while i < self.event_cable_count {
            if slots.contains(&self.event_cables[i].from)
                || slots.contains(&self.event_cables[i].to)
            {
                self.event_cables
                    .copy_within(i + 1..self.event_cable_count, i);
                self.event_cable_count -= 1;
            } else {
                i += 1;
            }
        }
    }

    fn alloc_slot(&mut self) -> u16 {
        let slot = self
            .occupied
            .iter()
            .position(|&o| !o)
            .expect("graph slot capacity") as u16;
        self.occupied[slot as usize] = true;
        slot
    }

    /// Packs one structural update (control side allocates output buffers;
    /// batch installs allowed).
    /// Non-real-time path: `deployments` carries heap resources in a `Vec`
    /// (≤ [`MAX_DEPLOYMENTS`]).
    #[allow(clippy::type_complexity)]
    fn build_update(
        &self,
        plan: ExecPlan,
        deployments: Vec<(u16, u64, Box<dyn Processor>)>,
        removed: &[u16],
    ) -> GraphUpdate {
        let mut batch = std::array::from_fn(|_| NodeDeployment {
            slot: 0,
            node_id: 0,
            node: None,
        });
        let deployment_count = deployments.len().min(MAX_DEPLOYMENTS);
        for (batch_slot, (slot, node_id, node)) in deployments.into_iter().enumerate() {
            if batch_slot >= MAX_DEPLOYMENTS {
                // Defensive path: installs beyond the single-update capacity
                // are dropped directly (the control thread may drop).
                drop(node);
                continue;
            }
            batch[batch_slot] = NodeDeployment {
                slot,
                node_id,
                node: Some((
                    node,
                    AudioBuffer::new(2, self.block_size),
                    // S2-3: every node carries a PDC ring. Allocating lazily
                    // is not an option (a plan can activate compensation
                    // later without reinstalling the upstream nodes).
                    vec![0.0; MAX_PDC_SAMPLES * 2].into_boxed_slice(),
                )),
            };
        }
        let mut removed_arr = [0u16; MAX_REMOVALS];
        let removed_count = removed.len().min(MAX_REMOVALS);
        removed_arr[..removed_count].copy_from_slice(&removed[..removed_count]);
        GraphUpdate::SetTopology {
            plan: Box::new(plan),
            deployments: batch,
            deployment_count,
            removed: removed_arr,
            removed_count,
        }
    }

    /// Compiles the execution plan: in-edge table (with per-edge destination
    /// channels, D17) + Kahn topological sort. Compile-time input discipline
    /// (P5f D14/D16): plain/master slots take ≤ 1 in-edge, mixer slots ≤
    /// [`MAX_IN_EDGES`] — overflow rejects the whole plan.
    pub fn compile(&self) -> Result<ExecPlan, TopologyError> {
        let mut plan = ExecPlan::EMPTY;
        let mut in_counts = [0u8; MAX_NODES];
        for cable in &self.cables[..self.cable_count] {
            // Defensive: only count cables whose both ends are occupied
            // (dangling cables do not join the topology).
            if !self.occupied[cable.from as usize] || !self.occupied[cable.to as usize] {
                continue;
            }
            let d = cable.to as usize;
            let limit = self.kinds[d].max_in();
            if in_counts[d] as usize >= limit {
                return Err(TopologyError::FanInOverflow);
            }
            plan.in_edges[d][in_counts[d] as usize] = cable.from;
            plan.in_ports[d][in_counts[d] as usize] = cable.in_port;
            in_counts[d] += 1;
        }

        // Ordering degrees (P6): a normal cable constrains `to` after
        // `from`; a cable *into* a feedback node is a tap, so the
        // constraint is reversed (the feedback node runs first and reads
        // the tap source's previous-block buffer). Reversal never creates a
        // new cycle: `F → … → X` on top of `X → F` was already a cycle.
        let mut degree = [0u16; MAX_NODES];
        for (slot, count) in in_counts.iter().enumerate() {
            // A feedback node's in-edges are taps: they never gate the node
            // itself (it is a root by construction).
            if self.kinds[slot] == NodeKind::Feedback {
                continue;
            }
            degree[slot] = u16::from(*count);
        }
        for cable in &self.cables[..self.cable_count] {
            if !self.occupied[cable.from as usize] || !self.occupied[cable.to as usize] {
                continue;
            }
            if self.kinds[cable.to as usize] == NodeKind::Feedback {
                degree[cable.from as usize] += 1;
            }
        }
        // Event/control cables constrain `to` after `from` (spec
        // `midi-nodes.md` D4): an arpeggiator must emit before the instrument
        // that consumes it, otherwise delivery slips by a block. Unlike the
        // audio taps above, event edges are never reversed (a Feedback node
        // has no event port).
        for cable in &self.event_cables[..self.event_cable_count] {
            if !self.occupied[cable.from as usize] || !self.occupied[cable.to as usize] {
                continue;
            }
            degree[cable.to as usize] += 1;
        }
        let mut work = [0u16; MAX_NODES];
        let mut work_len = 0usize;
        let mut head = 0usize;
        for (slot, &occupied) in self.occupied.iter().enumerate() {
            if occupied && degree[slot] == 0 {
                work[work_len] = slot as u16;
                work_len += 1;
            }
        }
        while head < work_len {
            let s = work[head] as usize;
            head += 1;
            plan.order[plan.order_len] = s as u16;
            plan.order_len += 1;
            // Traverse all out-edges of this slot (multi-out fan-out: each
            // downstream in-degree decrements by one). Edges into a
            // feedback node do not constrain their destination (see above).
            for cable in &self.cables[..self.cable_count] {
                if cable.from as usize != s
                    || !self.occupied[cable.from as usize]
                    || !self.occupied[cable.to as usize]
                {
                    continue;
                }
                if self.kinds[cable.to as usize] == NodeKind::Feedback {
                    continue;
                }
                let d = cable.to as usize;
                if degree[d] > 0 {
                    degree[d] -= 1;
                }
                if degree[d] == 0 {
                    work[work_len] = cable.to;
                    work_len += 1;
                }
            }
            // Event/control out-edges release their destinations the same
            // way. Guarded against a destination already released by an
            // audio edge in this same pass (double-push would overflow
            // `work`).
            for cable in &self.event_cables[..self.event_cable_count] {
                if cable.from as usize != s
                    || !self.occupied[cable.from as usize]
                    || !self.occupied[cable.to as usize]
                {
                    continue;
                }
                let d = cable.to as usize;
                if degree[d] == 0 {
                    continue;
                }
                degree[d] -= 1;
                if degree[d] == 0 {
                    work[work_len] = cable.to;
                    work_len += 1;
                }
            }
            // This node's tap edges (only meaningful on a feedback node):
            // releasing their sources is what lets the rest of the graph
            // run after it.
            if self.kinds[s] == NodeKind::Feedback {
                for cable in &self.cables[..self.cable_count] {
                    if cable.to as usize != s
                        || !self.occupied[cable.from as usize]
                        || !self.occupied[cable.to as usize]
                    {
                        continue;
                    }
                    let src = cable.from as usize;
                    let Some(next) = degree[src].checked_sub(1) else {
                        // Self-loop on a feedback node: its own tap can
                        // never be satisfied (a pure delay has no source).
                        return Err(TopologyError::Cycle);
                    };
                    degree[src] = next;
                    if next == 0 {
                        work[work_len] = cable.from;
                        work_len += 1;
                    }
                }
            }
        }

        let occupied_count = self.occupied.iter().filter(|&&o| o).count();
        if plan.order_len != occupied_count {
            return Err(TopologyError::Cycle);
        }
        plan.in_counts = in_counts;
        plan.node_ids = self.slot_ids;
        plan.master_slot = self.master_slot;
        plan.track_voice = self.track_voice;
        plan.track_delay = self.track_delay;
        plan.track_channel = self.track_channel;
        plan.midi_targets = self.midi_targets;
        plan.midi_target_counts = self.midi_target_counts;
        plan.auto_routes = self.auto_routes;
        // Materialize the out-edge table for runtime forwarding. The per-source
        // fan-out cap is checked here as well (the compiler's `connect_event`
        // already enforces it; `compile` must stay sound for hand-built state).
        for cable in &self.event_cables[..self.event_cable_count] {
            if !self.occupied[cable.from as usize] || !self.occupied[cable.to as usize] {
                continue;
            }
            let source = cable.from as usize;
            let count = plan.event_out_counts[source] as usize;
            if count >= MAX_EVENT_FANOUT {
                return Err(TopologyError::EventFanOutOverflow);
            }
            plan.event_out[source][count] = *cable;
            plan.event_out_counts[source] += 1;
        }
        plan.slot_latency = self.slot_latency;
        plan.kinds = self.kinds;
        Ok(plan)
    }

    /// Replaces a track's instrument with the given processor (the old node
    /// is released via the recycle queue).
    /// On failure, hands `node` back unchanged for the caller to release.
    pub fn set_voice(
        &mut self,
        track: usize,
        node: Box<dyn Processor>,
    ) -> Result<(GraphUpdate, u64), Box<dyn Processor>> {
        if track >= MAX_MIDI_TRACKS || self.track_voice[track] == NO_EDGE {
            return Err(node);
        }
        let slot = self.track_voice[track];
        let node_id = self.fresh_id();
        self.slot_ids[slot as usize] = node_id;
        self.slot_latency[slot as usize] = node.latency_samples().min(u32::MAX as usize) as u32;
        let Ok(plan) = self.compile() else {
            return Err(node);
        };
        let update = self.build_update(plan, vec![(slot, node_id, node)], &[slot]);
        Ok((update, node_id))
    }

    /// Restores a track's instrument to the built-in synthesizer (the old
    /// external node is released via the recycle queue).
    ///
    /// Behavior change (relative to the old `TrackStrip` residency
    /// semantics): the external node is removed rather than resident;
    /// switching back to a plugin requires re-instantiation (state is not
    /// preserved). UI guards are released normally, pairing with the
    /// recycled `node_id`.
    pub fn activate_builtin_voice(&mut self, track: usize) -> Result<GraphUpdate, TopologyError> {
        if track >= MAX_MIDI_TRACKS || self.track_voice[track] == NO_EDGE {
            return Err(TopologyError::InvalidTrack);
        }
        let slot = self.track_voice[track];
        let node_id = self.fresh_id();
        let node = Box::new(SynthProcessor::new(self.sample_rate));
        self.slot_ids[slot as usize] = node_id;
        self.slot_latency[slot as usize] = 0;
        let plan = self.compile()?;
        Ok(self.build_update(plan, vec![(slot, node_id, node)], &[slot]))
    }

    /// Appends an effect node at the end of a track's chain: spliced between
    /// the track's delay node and its current downstream target (P5f: the
    /// per-track strip is gone; the chain end feeds a mixer channel or
    /// dangles). When no free slot exists, hands `node` back unchanged.
    pub fn insert_effect(
        &mut self,
        track: usize,
        node: Box<dyn Processor>,
    ) -> Result<(GraphUpdate, u64), Box<dyn Processor>> {
        if track >= MAX_MIDI_TRACKS || self.track_delay[track] == NO_EDGE {
            return Err(node);
        }
        let Some(free_idx) = self.occupied.iter().position(|&o| !o) else {
            return Err(node);
        };
        let delay = self.track_delay[track];
        // The delay's current downstream edge (if any) — the new effect is
        // spliced into it.
        let downstream = self.cables[..self.cable_count]
            .iter()
            .find(|c| c.from == delay)
            .map(|c| (c.to, c.in_port));

        let free = free_idx as u16;
        self.occupied[free as usize] = true;
        self.kinds[free as usize] = NodeKind::Plain;
        self.slot_latency[free as usize] = node.latency_samples().min(u32::MAX as usize) as u32;
        if let Some((to, port)) = downstream {
            self.remove_cable(delay, to);
            if self
                .add_cable(delay, free, 0)
                .and_then(|()| self.add_cable(free, to, port))
                .is_err()
            {
                self.occupied[free as usize] = false;
                self.kinds[free as usize] = NodeKind::Plain;
                self.slot_latency[free as usize] = 0;
                let _ = self.remove_cable(delay, free);
                let _ = self.remove_cable(free, to);
                let _ = self.add_cable(delay, to, port);
                return Err(node);
            }
        } else if self.add_cable(delay, free, 0).is_err() {
            self.occupied[free as usize] = false;
            self.kinds[free as usize] = NodeKind::Plain;
            self.slot_latency[free as usize] = 0;
            return Err(node);
        }
        if let Some(e) = self.track_effects[track]
            .iter_mut()
            .find(|e| **e == NO_EDGE)
        {
            *e = free;
        }
        let plan = match self.compile() {
            Ok(plan) => plan,
            Err(_) => {
                // Rollback: clear the new slot's in-edges and out-edges together.
                self.remove_cables_touching(&[free]);
                self.occupied[free as usize] = false;
                self.slot_ids[free as usize] = 0;
                self.kinds[free as usize] = NodeKind::Plain;
                self.slot_latency[free as usize] = 0;
                if let Some((to, port)) = downstream {
                    let _ = self.add_cable(delay, to, port);
                } else {
                    let _ = self.remove_cable(delay, free);
                }
                if let Some(e) = self.track_effects[track].iter_mut().find(|e| **e == free) {
                    *e = NO_EDGE;
                }
                return Err(node);
            }
        };
        let node_id = self.fresh_id();
        self.slot_ids[free as usize] = node_id;
        let update = self.build_update(plan, vec![(free, node_id, node)], &[]);
        Ok((update, node_id))
    }

    /// Clears all external effects of a track (nodes are released via the
    /// recycle queue).
    pub fn clear_effects(&mut self, track: usize) -> Result<GraphUpdate, TopologyError> {
        if track >= MAX_MIDI_TRACKS {
            return Err(TopologyError::InvalidTrack);
        }
        let delay = self.track_delay[track];
        // Capture the first downstream node outside the effect table (where
        // the chain must re-attach once the effects are gone).
        let mut target = NO_EDGE;
        let mut target_port = 0u8;
        if delay != NO_EDGE {
            let mut cur = delay;
            for _ in 0..MAX_NODES {
                let Some(next) = self.cables[..self.cable_count]
                    .iter()
                    .find(|c| c.from == cur)
                else {
                    break;
                };
                if self.track_effects[track].contains(&next.to) {
                    cur = next.to;
                } else {
                    target = next.to;
                    target_port = next.in_port;
                    break;
                }
            }
        }
        let mut removed = [0u16; MAX_REMOVALS];
        let mut removed_count = 0usize;
        for effect in self.track_effects[track] {
            if effect != NO_EDGE && removed_count < MAX_REMOVALS {
                // Clear in-edges and out-edges together (dangling cables
                // would confuse topology compilation).
                self.remove_cables_touching(&[effect]);
                self.occupied[effect as usize] = false;
                self.slot_ids[effect as usize] = 0;
                self.kinds[effect as usize] = NodeKind::Plain;
                self.slot_latency[effect as usize] = 0;
                removed[removed_count] = effect;
                removed_count += 1;
            }
        }
        self.track_effects[track] = [NO_EDGE; EFFECT_SLOTS];
        if delay != NO_EDGE
            && target != NO_EDGE
            && !self.cables[..self.cable_count]
                .iter()
                .any(|c| c.from == delay)
        {
            self.add_cable(delay, target, target_port)?;
        }
        let plan = self.compile()?;
        Ok(self.build_update(plan, Vec::new(), &removed[..removed_count]))
    }

    /// Adds a MIDI track: installs the default pair (`instrument → delay`)
    /// and writes the track's MIDI self-connection (P5f D18: mixing happens
    /// on explicit mixer nodes — callers wire `delay → mixer.ch[i]`).
    /// Returns `(structural update, [voice, delay] node_ids)`.
    ///
    /// Track capacity full → [`TopologyError::NoFreeTrack`]; not enough slots
    /// → [`TopologyError::NoFreeSlot`]; over-capacity cables →
    /// [`TopologyError::TooManyCables`].
    pub fn add_midi_track(&mut self) -> Result<(GraphUpdate, [u64; 2]), TopologyError> {
        let Some(track) = self.track_present.iter().position(|&present| !present) else {
            return Err(TopologyError::NoFreeTrack);
        };
        self.track_present[track] = true;
        // Precheck capacity (alloc_slot panics when full, so it must be
        // blocked early).
        if self.occupied.iter().filter(|&&o| !o).count() < 2 {
            return Err(TopologyError::NoFreeSlot);
        }
        if self.cable_count + 1 > MAX_CABLES {
            return Err(TopologyError::TooManyCables);
        }
        let slots = self.allocate_track_chain(track);
        let Ok(plan) = self.compile() else {
            // Rollback the allocation.
            self.deallocate_track_chain(track);
            return Err(TopologyError::FanInOverflow);
        };
        let ids = [slots[0].1, slots[1].1];
        let deployments: Vec<(u16, u64, Box<dyn Processor>)> = slots
            .into_iter()
            .enumerate()
            .map(|(kind, (slot, id))| (slot, id, chain_processor(kind, self.sample_rate)))
            .collect();
        Ok((self.build_update(plan, deployments, &[]), ids))
    }

    /// Tears down a MIDI track: the trio plus all its effects are removed
    /// (cable cleanup + slot release + routing table cleared), nodes released
    /// via the recycle queue. A bare track (present but no instrument / delay
    /// / effects) is torn down just as successfully.
    pub fn remove_midi_track(&mut self, track: usize) -> Result<GraphUpdate, TopologyError> {
        if track >= MAX_MIDI_TRACKS || !self.track_present[track] {
            return Err(TopologyError::InvalidTrack);
        }
        let mut slots = [NO_EDGE; 3 + EFFECT_SLOTS];
        let mut count = 0usize;
        for slot in [
            self.track_voice[track],
            self.track_delay[track],
            self.track_channel[track],
        ] {
            if slot != NO_EDGE {
                slots[count] = slot;
                count += 1;
            }
        }
        for effect in self.track_effects[track] {
            if effect != NO_EDGE && count < slots.len() {
                slots[count] = effect;
                count += 1;
            }
        }
        self.remove_cables_touching(&slots[..count]);
        self.remove_event_cables_touching(&slots[..count]);
        for &slot in &slots[..count] {
            self.occupied[slot as usize] = false;
            self.slot_ids[slot as usize] = 0;
            self.slot_latency[slot as usize] = 0;
        }
        self.track_voice[track] = NO_EDGE;
        self.track_delay[track] = NO_EDGE;
        self.track_channel[track] = NO_EDGE;
        self.track_effects[track] = [NO_EDGE; EFFECT_SLOTS];
        self.track_present[track] = false;
        self.midi_targets[track] = [NO_EDGE; MAX_MIDI_FANOUT];
        self.midi_target_counts[track] = 0;
        let plan = self.compile()?;
        Ok(self.build_update(plan, Vec::new(), &slots[..count]))
    }

    /// Timeline wiring: connects MIDI track `track` to a target node
    /// (**node_id addressing**, P5b) — duplicate connections return
    /// idempotently; the target node must already exist. The routing table
    /// does not participate in audio topological sorting, so this can only
    /// fail on fan-out overflow.
    pub fn connect_midi(
        &mut self,
        track: usize,
        node_id: u64,
    ) -> Result<GraphUpdate, TopologyError> {
        if track >= MAX_MIDI_TRACKS {
            return Err(TopologyError::InvalidTrack);
        }
        let slot = self.node_slot(node_id).ok_or(TopologyError::InvalidSlot)?;
        if self.midi_targets[track][..self.midi_target_counts[track] as usize].contains(&slot) {
            // Idempotent: duplicate connections count as success (returns the
            // current plan).
            return Ok(self.build_update(self.compile()?, Vec::new(), &[]));
        }
        // One MIDI source per destination (spec `midi-nodes.md` §7): a node
        // already fed by an event cable cannot also take a track feed.
        if self.event_in_count(slot, EventKind::Midi) > 0 {
            return Err(TopologyError::EventFanInOverflow);
        }
        let count = self.midi_target_counts[track] as usize;
        if count >= MAX_MIDI_FANOUT {
            return Err(TopologyError::MidiFanOutOverflow);
        }
        self.midi_targets[track][count] = slot;
        self.midi_target_counts[track] += 1;
        Ok(self.build_update(self.compile()?, Vec::new(), &[]))
    }

    /// Timeline wiring: disconnects MIDI track `track` from a target node
    /// (idempotent when unconnected).
    pub fn disconnect_midi(
        &mut self,
        track: usize,
        node_id: u64,
    ) -> Result<GraphUpdate, TopologyError> {
        if track >= MAX_MIDI_TRACKS {
            return Err(TopologyError::InvalidTrack);
        }
        let slot = self.node_slot(node_id).ok_or(TopologyError::InvalidSlot)?;
        let count = self.midi_target_counts[track] as usize;
        let Some(pos) = self.midi_targets[track][..count]
            .iter()
            .position(|&s| s == slot)
        else {
            return Ok(self.build_update(self.compile()?, Vec::new(), &[]));
        };
        self.midi_targets[track].copy_within(pos + 1..count, pos);
        self.midi_targets[track][count - 1] = NO_EDGE;
        self.midi_target_counts[track] -= 1;
        Ok(self.build_update(self.compile()?, Vec::new(), &[]))
    }

    /// Connects a node-to-node event or control cable (spec `midi-nodes.md`
    /// D4, **node_id addressing**).
    ///
    /// `kind` decides the traffic (`Midi` events or one `Control` value per
    /// block delivered as `dest`). MIDI destinations take at most one source
    /// — a timeline / keyboard feed counts too — and control destinations at
    /// most one source; duplicates are idempotent. Cycles are rejected by the
    /// compile pass and the new cable is rolled back.
    pub fn connect_event(
        &mut self,
        from_id: u64,
        to_id: u64,
        kind: EventKind,
        dest: AutoDest,
        map: MapSpec,
    ) -> Result<GraphUpdate, TopologyError> {
        let from = self.node_slot(from_id).ok_or(TopologyError::InvalidSlot)?;
        let to = self.node_slot(to_id).ok_or(TopologyError::InvalidSlot)?;
        if from == to {
            return Err(TopologyError::Cycle);
        }
        if self.has_event_cable(from, to, kind) {
            return Ok(self.build_update(self.compile()?, Vec::new(), &[]));
        }
        match kind {
            EventKind::Midi => {
                if self.event_in_count(to, EventKind::Midi) > 0 || self.timeline_targets_slot(to) {
                    return Err(TopologyError::EventFanInOverflow);
                }
            }
            EventKind::Control => {
                if self.event_in_count(to, EventKind::Control) > 0 {
                    return Err(TopologyError::EventFanInOverflow);
                }
            }
        }
        if self.event_out_count(from) >= MAX_EVENT_FANOUT {
            return Err(TopologyError::EventFanOutOverflow);
        }
        if self.event_cable_count >= MAX_EVENT_CABLES {
            return Err(TopologyError::TooManyEventCables);
        }
        self.event_cables[self.event_cable_count] = EventCable {
            from,
            to,
            kind,
            dest,
            map,
        };
        self.event_cable_count += 1;
        match self.compile() {
            Ok(plan) => Ok(self.build_update(plan, Vec::new(), &[])),
            Err(err) => {
                self.remove_event_cable(from, to, kind);
                Err(err)
            }
        }
    }

    /// Disconnects a node-to-node event/control cable (idempotent success when
    /// unconnected).
    pub fn disconnect_event(
        &mut self,
        from_id: u64,
        to_id: u64,
        kind: EventKind,
    ) -> Result<GraphUpdate, TopologyError> {
        let from = self.node_slot(from_id).ok_or(TopologyError::InvalidSlot)?;
        let to = self.node_slot(to_id).ok_or(TopologyError::InvalidSlot)?;
        self.remove_event_cable(from, to, kind);
        Ok(self.build_update(self.compile()?, Vec::new(), &[]))
    }

    /// Timeline wiring: sets the delivery destination of automation track
    /// `auto_index`.
    ///
    /// The destination is expressed as a **node_id** (P5b: replaces the
    /// transitional semantics of guessing the destination by parameter kind;
    /// the UI resolves addressing based on the node chosen in the
    /// patch/panel). Setting again simply redirects.
    pub fn set_auto_route(
        &mut self,
        auto_index: usize,
        node_id: u64,
        param: ParamId,
        map: MapSpec,
    ) -> Result<GraphUpdate, TopologyError> {
        if auto_index >= MAX_AUTO_TRACKS {
            return Err(TopologyError::InvalidIndex);
        }
        let slot = self.node_slot(node_id).ok_or(TopologyError::InvalidSlot)?;
        self.auto_routes[auto_index] = AutoRoute {
            slot,
            dest: AutoDest::Param(param),
            map,
        };
        Ok(self.build_update(self.compile()?, Vec::new(), &[]))
    }

    /// Timeline wiring: routes automation track `auto_index` to a **MIDI CC**
    /// on `node_id` (U4a). Same node-addressed path as [`Self::set_auto_route`];
    /// the destination kind tells `RtGraph` to emit an event instead of
    /// setting a parameter.
    pub fn set_auto_cc_route(
        &mut self,
        auto_index: usize,
        node_id: u64,
        channel: u8,
        controller: u8,
        map: MapSpec,
    ) -> Result<GraphUpdate, TopologyError> {
        if auto_index >= MAX_AUTO_TRACKS {
            return Err(TopologyError::InvalidIndex);
        }
        let slot = self.node_slot(node_id).ok_or(TopologyError::InvalidSlot)?;
        self.auto_routes[auto_index] = AutoRoute {
            slot,
            dest: AutoDest::Cc {
                controller: controller.min(127),
                channel: channel.min(15),
            },
            map,
        };
        Ok(self.build_update(self.compile()?, Vec::new(), &[]))
    }

    /// Timeline wiring: routes automation track `auto_index` to a **pitch
    /// bend** on `node_id` (P1, D9). The curve stores semitones; the graph
    /// converts with `range_semitones` at delivery time, so re-ranging does
    /// not rewrite a single anchor.
    pub fn set_auto_pitch_bend_route(
        &mut self,
        auto_index: usize,
        node_id: u64,
        channel: u8,
        range_semitones: f32,
        map: MapSpec,
    ) -> Result<GraphUpdate, TopologyError> {
        if auto_index >= MAX_AUTO_TRACKS {
            return Err(TopologyError::InvalidIndex);
        }
        let slot = self.node_slot(node_id).ok_or(TopologyError::InvalidSlot)?;
        let range = if range_semitones.is_finite() && range_semitones > 0.0 {
            range_semitones.clamp(BEND_RANGE_MIN, BEND_RANGE_MAX)
        } else {
            2.0
        };
        self.auto_routes[auto_index] = AutoRoute {
            slot,
            dest: AutoDest::PitchBend {
                channel: channel.min(15),
                range_semitones: range,
            },
            map,
        };
        Ok(self.build_update(self.compile()?, Vec::new(), &[]))
    }

    /// Timeline wiring: connects automation track `auto_index` to the
    /// **Timeline In** endpoint (U3b): the sampled curve overrides the
    /// transport BPM for the next block instead of setting a node parameter.
    /// No node lookup happens here — the sentinel never enters `slots`.
    pub fn set_timeline_in_route(
        &mut self,
        auto_index: usize,
        map: MapSpec,
    ) -> Result<GraphUpdate, TopologyError> {
        if auto_index >= MAX_AUTO_TRACKS {
            return Err(TopologyError::InvalidIndex);
        }
        // `param` is unused for the conductor route (v1 has one port); keep
        // the default so the table stays `Copy` and comparable. The map is
        // what turns the normalized curve into BPM.
        self.auto_routes[auto_index] = AutoRoute {
            slot: TIMELINE_IN,
            dest: AutoDest::Param(ParamId::MasterGain),
            map,
        };
        Ok(self.build_update(self.compile()?, Vec::new(), &[]))
    }

    /// Timeline wiring: disconnects automation track `auto_index` (idempotent
    /// when unconnected).
    pub fn clear_auto_route(&mut self, auto_index: usize) -> Result<GraphUpdate, TopologyError> {
        if auto_index >= MAX_AUTO_TRACKS {
            return Err(TopologyError::InvalidIndex);
        }
        self.auto_routes[auto_index] = AutoRoute::default();
        Ok(self.build_update(self.compile()?, Vec::new(), &[]))
    }

    // ---- incremental document-based graph building API (P5c, D13 fully
    // explicit: the loader rebuilds the graph from the document) ----

    /// Installs a document node (**explicit node_id**, D11: persisted with
    /// the file).
    ///
    /// node_id 0 (invalid sentinel) or 1 (master output reserved) →
    /// [`TopologyError::InvalidSlot`]; duplicate ids or full slots error out
    /// as well. `next_node_id` advances regardless of success or failure
    /// (guaranteeing later fresh allocations never collide with document ids).
    /// `kind` sets the node's compile-time input discipline (P5f D14/D16).
    pub fn add_node(
        &mut self,
        node_id: u64,
        kind: NodeKind,
        node: Box<dyn Processor>,
    ) -> Result<GraphUpdate, TopologyError> {
        if node_id <= MASTER_NODE_ID {
            return Err(TopologyError::InvalidSlot);
        }
        self.next_node_id = self.next_node_id.max(node_id + 1);
        if self.node_slot(node_id).is_some() {
            return Err(TopologyError::InvalidSlot);
        }
        let Some(free_idx) = self.occupied.iter().position(|&o| !o) else {
            return Err(TopologyError::NoFreeSlot);
        };
        let free = free_idx as u16;
        self.occupied[free as usize] = true;
        self.slot_ids[free as usize] = node_id;
        self.kinds[free as usize] = kind;
        // S2-3: capture the intrinsic latency while the processor is still
        // here (the compiler only keeps slot metadata, not the nodes).
        self.slot_latency[free as usize] = node.latency_samples().min(u32::MAX as usize) as u32;
        let plan = match self.compile() {
            Ok(plan) => plan,
            Err(_) => {
                self.occupied[free as usize] = false;
                self.slot_ids[free as usize] = 0;
                self.kinds[free as usize] = NodeKind::Plain;
                self.slot_latency[free as usize] = 0;
                return Err(TopologyError::Cycle);
            }
        };
        Ok(self.build_update(plan, vec![(free, node_id, node)], &[]))
    }

    /// Assembles the track addressing tables (P5c): maps a track's trio of
    /// node_ids from the document into `track_voice` / `track_delay` /
    /// `track_channel` so that the legacy track-coordinate APIs (manual
    /// parameters, level reporting, keyboard playing) keep working. Pass
    /// `None` for any role absent from the document; the corresponding entry
    /// is cleared. The track effects table is cleared.
    pub fn register_track_chain(
        &mut self,
        track: usize,
        voice: Option<u64>,
        delay: Option<u64>,
        channel: Option<u64>,
    ) -> Result<GraphUpdate, TopologyError> {
        if track >= MAX_MIDI_TRACKS {
            return Err(TopologyError::InvalidTrack);
        }
        let resolve = |compiler: &Self, id: Option<u64>| -> Result<u16, TopologyError> {
            match id {
                None => Ok(NO_EDGE),
                Some(id) => compiler.node_slot(id).ok_or(TopologyError::InvalidSlot),
            }
        };
        self.track_voice[track] = resolve(self, voice)?;
        self.track_delay[track] = resolve(self, delay)?;
        self.track_channel[track] = resolve(self, channel)?;
        self.track_effects[track] = [NO_EDGE; EFFECT_SLOTS];
        self.track_present[track] = true;
        Ok(self.build_update(self.compile()?, Vec::new(), &[]))
    }

    /// Audio cable between nodes (**node_id addressing**, the engine landing
    /// point of document cables). `in_port` is the destination mixer channel
    /// (D17; 0 for non-mixer targets).
    /// Duplicate connections are idempotent; destination in-edge overflow /
    /// cycles / over-capacity error out (rollback on failure).
    pub fn connect_nodes(
        &mut self,
        from_id: u64,
        to_id: u64,
        in_port: u8,
    ) -> Result<GraphUpdate, TopologyError> {
        let from = self.node_slot(from_id).ok_or(TopologyError::InvalidSlot)?;
        let to = self.node_slot(to_id).ok_or(TopologyError::InvalidSlot)?;
        if self.add_cable(from, to, in_port).is_err() {
            return Err(TopologyError::TooManyCables);
        }
        match self.compile() {
            Ok(plan) => Ok(self.build_update(plan, Vec::new(), &[])),
            Err(err) => {
                let _ = self.remove_cable(from, to);
                Err(err)
            }
        }
    }

    /// Disconnects an audio cable between nodes (idempotent success when
    /// unconnected).
    pub fn disconnect_nodes(
        &mut self,
        from_id: u64,
        to_id: u64,
    ) -> Result<GraphUpdate, TopologyError> {
        let from = self.node_slot(from_id).ok_or(TopologyError::InvalidSlot)?;
        let to = self.node_slot(to_id).ok_or(TopologyError::InvalidSlot)?;
        self.remove_cable(from, to);
        Ok(self.build_update(self.compile()?, Vec::new(), &[]))
    }

    /// Replaces a node's processor in place (**keeps the node_id**, D11:
    /// node identity unchanged; the old processor is released via the
    /// recycle queue). Shared by built-in/plugin instrument and effect swaps.
    pub fn replace_node(
        &mut self,
        node_id: u64,
        node: Box<dyn Processor>,
    ) -> Result<(GraphUpdate, u64), Box<dyn Processor>> {
        let Some(slot) = self.node_slot(node_id) else {
            return Err(node);
        };
        // S2-3: the swap keeps the slot, so the latency table must follow the
        // new processor — and roll back if the plan refuses it.
        let old_latency = self.slot_latency[slot as usize];
        self.slot_latency[slot as usize] = node.latency_samples().min(u32::MAX as usize) as u32;
        let Ok(plan) = self.compile() else {
            self.slot_latency[slot as usize] = old_latency;
            return Err(node);
        };
        // apply_update removes first, installs second: the old node in the
        // same slot dequeues, the new node enqueues.
        Ok((
            self.build_update(plan, vec![(slot, node_id, node)], &[slot]),
            node_id,
        ))
    }

    /// Inserts a node between an existing cable `from_id → to_id` (the engine
    /// landing point of document external effects). On failure, hands `node`
    /// back unchanged and restores the original cable.
    pub fn insert_node_between(
        &mut self,
        new_id: u64,
        from_id: u64,
        to_id: u64,
        node: Box<dyn Processor>,
    ) -> Result<GraphUpdate, Box<dyn Processor>> {
        if new_id <= MASTER_NODE_ID {
            return Err(node);
        }
        self.next_node_id = self.next_node_id.max(new_id + 1);
        let Some(from) = self.node_slot(from_id) else {
            return Err(node);
        };
        let Some(to) = self.node_slot(to_id) else {
            return Err(node);
        };
        if self.node_slot(new_id).is_some() {
            return Err(node);
        }
        let Some(free_idx) = self.occupied.iter().position(|&o| !o) else {
            return Err(node);
        };
        let free = free_idx as u16;
        self.occupied[free as usize] = true;
        self.slot_ids[free as usize] = new_id;
        self.kinds[free as usize] = NodeKind::Plain;
        self.slot_latency[free as usize] = node.latency_samples().min(u32::MAX as usize) as u32;
        // Preserve the original cable's destination channel when splicing:
        // `from → (mixer, ch)` becomes `from → new → (mixer, ch)`.
        let old_port = self.cables[..self.cable_count]
            .iter()
            .find(|c| c.from == from && c.to == to)
            .map(|c| c.in_port)
            .unwrap_or(0);
        self.remove_cable(from, to);
        if self
            .add_cable(from, free, 0)
            .and_then(|()| self.add_cable(free, to, old_port))
            .is_err()
        {
            self.rollback_splice(free, from, to, old_port);
            return Err(node);
        }
        match self.compile() {
            Ok(plan) => Ok(self.build_update(plan, vec![(free, new_id, node)], &[])),
            Err(_) => {
                self.rollback_splice(free, from, to, old_port);
                Err(node)
            }
        }
    }

    /// Rollback for [`Self::insert_node_between`]: removes the new slot's
    /// cables and restores the original one (with its destination channel).
    fn rollback_splice(&mut self, free: u16, from: u16, to: u16, old_port: u8) {
        self.remove_cables_touching(&[free]);
        self.occupied[free as usize] = false;
        self.slot_ids[free as usize] = 0;
        self.kinds[free as usize] = NodeKind::Plain;
        self.slot_latency[free as usize] = 0;
        let _ = self.add_cable(from, to, old_port);
    }

    /// Removes a node (**bypass semantics**: all its in-edge sources and
    /// out-edge destinations are reconnected directly, so the signal path
    /// restores naturally — removing an external effect bypasses it). Entries
    /// in the automation routing table and MIDI fan-out tables pointing to it
    /// are cleaned up as well. The master output cannot be removed (D6).
    pub fn remove_node(&mut self, node_id: u64) -> Result<GraphUpdate, TopologyError> {
        let Some(slot) = self.node_slot(node_id) else {
            return Err(TopologyError::InvalidSlot);
        };
        if slot == self.master_slot {
            return Err(TopologyError::InvalidSlot);
        }
        // D19 bypass semantics: only nodes with ≤ 1 in-edge are bypassed
        // (in-edge sources × out-edge destinations become direct pairs).
        // Multi-input nodes (mixers) have no meaningful bypass — their cables
        // are simply dropped.
        let mut in_count = 0usize;
        let mut mod_edges = 0usize;
        for cable in &self.cables[..self.cable_count] {
            if cable.to == slot {
                in_count += 1;
                if cable.in_port != 0 {
                    mod_edges += 1;
                }
            }
        }
        let mut bypass = [Cable {
            from: 0,
            to: 0,
            in_port: 0,
        }; MAX_NODES];
        let mut bypass_count = 0usize;
        // P6: a feedback node's cables are taps — bypassing it would turn
        // the loop into a direct edge and, usually, into a rejected cycle;
        // its cables are dropped instead (mixer-like).
        // Z0 Z-D9: a dual-input node's single in-edge may be the Mod port;
        // bypassing it would wire a modulator straight into the main signal.
        // Z1 merge revision: when a dual node's only in-edge sits on Main
        // (port 0) and the Mod port is unwired, bypassing is safe again —
        // this keeps the pre-dual delete behaviour of single-port effects.
        let bypassable = in_count <= 1
            && self.kinds[slot as usize] != NodeKind::Feedback
            && (self.kinds[slot as usize] != NodeKind::Dual || mod_edges == 0);
        if bypassable {
            for cable in &self.cables[..self.cable_count] {
                if cable.to == slot {
                    for out in &self.cables[..self.cable_count] {
                        if out.from == slot
                            && !self.has_cable(cable.from, out.to)
                            && !bypass[..bypass_count]
                                .iter()
                                .any(|b| b.from == cable.from && b.to == out.to)
                        {
                            bypass[bypass_count] = Cable {
                                from: cable.from,
                                to: out.to,
                                in_port: out.in_port,
                            };
                            bypass_count += 1;
                        }
                    }
                }
            }
        }
        self.remove_cables_touching(&[slot]);
        // Spec `midi-nodes.md` D9: event/control cables are dropped, never
        // bypassed (a MIDI effect rewrites the stream).
        self.remove_event_cables_touching(&[slot]);
        for bypass_cable in &bypass[..bypass_count] {
            let _ = self.add_cable(bypass_cable.from, bypass_cable.to, bypass_cable.in_port);
        }
        for track in 0..MAX_MIDI_TRACKS {
            // Remove within the MIDI fan-out table row.
            let mut count = self.midi_target_counts[track] as usize;
            let mut i = 0;
            while i < count {
                if self.midi_targets[track][i] == slot {
                    self.midi_targets[track].copy_within(i + 1..count, i);
                    self.midi_targets[track][count - 1] = NO_EDGE;
                    self.midi_target_counts[track] -= 1;
                    count -= 1;
                } else {
                    i += 1;
                }
            }
            // Track addressing tables and the effects table.
            if self.track_voice[track] == slot {
                self.track_voice[track] = NO_EDGE;
            }
            if self.track_delay[track] == slot {
                self.track_delay[track] = NO_EDGE;
            }
            if self.track_channel[track] == slot {
                self.track_channel[track] = NO_EDGE;
            }
            for effect in &mut self.track_effects[track] {
                if *effect == slot {
                    *effect = NO_EDGE;
                }
            }
        }
        for route in &mut self.auto_routes {
            if route.slot == slot {
                *route = AutoRoute::default();
            }
        }
        self.occupied[slot as usize] = false;
        self.slot_ids[slot as usize] = 0;
        self.kinds[slot as usize] = NodeKind::Plain;
        self.slot_latency[slot as usize] = 0;
        let plan = self.compile()?;
        Ok(self.build_update(plan, Vec::new(), &[slot]))
    }
}

/// Processor constructor for the track trio (`kind`: 0 = instrument /
/// 1 = delay / 2 = channel strip).
fn chain_processor(kind: usize, sample_rate: f32) -> Box<dyn Processor> {
    match kind {
        0 => Box::new(SynthProcessor::new(sample_rate)),
        1 => Box::new(DelayProcessor::new(sample_rate)),
        _ => Box::new(ChannelStripProcessor::new_at(sample_rate)),
    }
}

/// Inserts or updates one bake source; a full table drops the newest. RT-safe.
fn set_bake(table: &mut [(u64, u32); MAX_BAKE_SOURCES], len: &mut u8, node_id: u64, tracks: u32) {
    if tracks == 0 {
        // Clearing one source: compact the table.
        let count = usize::from(*len);
        let mut write = 0;
        for read in 0..count {
            if table[read].0 != node_id {
                table[write] = table[read];
                write += 1;
            }
        }
        *len = write as u8;
        return;
    }
    let count = usize::from(*len);
    for entry in table.iter_mut().take(count) {
        if entry.0 == node_id {
            entry.1 = tracks;
            return;
        }
    }
    if count < MAX_BAKE_SOURCES {
        table[count] = (node_id, tracks);
        *len += 1;
    }
}

/// Track bitmask for one node in a bake table. RT-safe.
fn bake_bits(table: &[(u64, u32); MAX_BAKE_SOURCES], len: u8, node_id: u64) -> u32 {
    table
        .iter()
        .take(usize::from(len))
        .find_map(|(id, tracks)| (*id == node_id).then_some(*tracks))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{
        AutoDest, ChannelStripProcessor, DEFAULT_MIDI_TRACKS, EventKind, GraphCompiler,
        GraphUpdate, MAX_AUTO_TRACKS, MAX_CABLES, MAX_MIDI_FANOUT, MAX_MIDI_TRACKS, NO_EDGE,
        NodeKind, RtGraph, TopologyError, chain_processor,
    };
    use crate::realtime::buffer::AudioBuffer;
    use crate::realtime::commands::{NoteEvent, ParamId};
    use crate::realtime::compressor::{self, CompressorProcessor};
    use crate::realtime::context::ProcessContext;
    use crate::realtime::events::NodeEvents;
    use crate::realtime::gain::GainProcessor;
    use crate::realtime::map::MapSpec;
    use crate::realtime::mixer::MixerProcessor;
    use crate::realtime::modulator::ModulatorProcessor;
    use crate::realtime::processor::Processor;
    use crate::realtime::sequencer::{RtCtrl, RtCtrlKind};
    use crate::realtime::synth::SynthProcessor;
    use crate::realtime::voice::{RecycledNode, recycle_channel};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    const SR: f32 = 48_000.0;
    const BLOCK: usize = 128;

    /// The Err payloads of `set_voice` / `insert_effect` are
    /// `Box<dyn Processor>` (no `Debug`); tests use this helper to assert
    /// success.
    fn expect_swap(
        result: Result<(GraphUpdate, u64), Box<dyn Processor>>,
        msg: &str,
    ) -> (GraphUpdate, u64) {
        match result {
            Ok(pair) => pair,
            Err(_) => panic!("{msg}"),
        }
    }

    /// The Err payload of `insert_node_between` is `Box<dyn Processor>` (no
    /// `Debug`); tests use this helper to assert success.
    fn expect_update(result: Result<GraphUpdate, Box<dyn Processor>>, msg: &str) -> GraphUpdate {
        match result {
            Ok(update) => update,
            Err(_) => panic!("{msg}"),
        }
    }

    fn ctx() -> ProcessContext {
        ProcessContext {
            sample_rate: SR,
            frames: BLOCK,
            playback_sample_pos: 0,
            song_ticks: 0.0,
            transport_dt_ticks: 0.0,
            transport_active: true,
            sec_per_tick: 60.0 / (120.0 * 960.0),
        }
    }

    fn note_on(note: u8) -> NoteEvent {
        NoteEvent::On {
            note,
            velocity: 1.0,
        }
    }

    fn default_graph() -> RtGraph {
        GraphCompiler::default_graph(SR, BLOCK).1
    }

    fn drain_recycle(recycle: &mut rtrb::Consumer<RecycledNode>) -> Vec<u64> {
        let mut ids = Vec::new();
        while let Ok(n) = recycle.pop() {
            ids.push(n.node_id);
        }
        ids
    }

    // ---- default topology equivalence (ported from the old mixer tests) ----

    /// The default graph's global mixer node_id (P5f D18).
    fn default_mixer_id(compiler: &GraphCompiler) -> u64 {
        compiler
            .node_id_of_kind(NodeKind::Mixer)
            .expect("default graph should carry a global mixer")
    }

    #[test]
    fn note_plays_through_track_to_master() {
        let mut graph = default_graph();
        assert!(graph.track_note(0, note_on(69)));
        let levels = graph.process_block(&ctx());
        assert!(
            levels.master > 0.05,
            "master output should carry a signal after track 0 is triggered"
        );
        assert!(levels.tracks[0] > 0.05);
        for level in &levels.tracks[1..DEFAULT_MIDI_TRACKS] {
            assert!(level.abs() < 1e-9, "untriggered tracks should be silent");
        }
        // In the fixed-capacity 32 tracks (MAX_MIDI_TRACKS, F-060), unconfigured
        // tracks (beyond the default 4) are always 0.
        for level in levels.tracks[DEFAULT_MIDI_TRACKS..].iter() {
            assert!(level.abs() < 1e-12, "unconfigured track levels should be 0");
        }
    }

    /// G6 (spec `plugin-gui.md` §8): node-addressed note delivery — exactly
    /// the addressed instrument sounds, the track table stays untouched.
    #[test]
    fn node_note_reaches_only_the_addressed_slot() {
        let (compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let node = compiler
            .track_voice_node_id(1)
            .expect("track 1 should carry an instrument node");
        assert!(graph.node_note(node, note_on(69)));
        let levels = graph.process_block(&ctx());
        assert!(levels.tracks[1] > 0.05, "the addressed instrument sounds");
        assert!(
            levels.tracks[0].abs() < 1e-9,
            "the track fan-out table must not be involved"
        );
        assert!(
            !graph.node_note(u64::MAX, note_on(69)),
            "unknown node ids are dropped"
        );
    }

    /// R3 (spec `recording.md` §3.2): hardware CC / pitch bend reach the
    /// addressed node only — the controller twin of
    /// [`RtGraph::node_note`], with no track fan-out involved.
    #[test]
    fn node_ctrl_reaches_only_the_addressed_slot() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let ccs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let bends = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (update, _) = expect_swap(
            compiler.set_voice(
                1,
                Box::new(CtrlRecorder {
                    ccs: std::sync::Arc::clone(&ccs),
                    bends: std::sync::Arc::clone(&bends),
                }),
            ),
            "swap in the controller recorder",
        );
        graph.apply_update(update, &mut recycle_tx);
        // Read the id **after** the swap: `set_voice` re-addresses the slot.
        let node = compiler
            .track_voice_node_id(1)
            .expect("track 1 should carry an instrument node");

        assert!(graph.node_ctrl(node, RtCtrl::new(0, 5, RtCtrlKind::Cc(7), 64)));
        assert!(graph.node_ctrl(node, RtCtrl::new(0, 5, RtCtrlKind::PitchBend, 4096)));
        assert!(
            !graph.node_ctrl(u64::MAX, RtCtrl::new(0, 5, RtCtrlKind::Cc(7), 64)),
            "unknown node ids are dropped"
        );

        assert_eq!(
            *ccs.lock().expect("recorder lock"),
            vec![(5, 7, 64)],
            "the CC reached the addressed instrument once"
        );
        assert_eq!(
            *bends.lock().expect("recorder lock"),
            vec![(5, 4096)],
            "pitch bend reached the same instrument"
        );
    }

    #[test]
    fn invalid_track_index_is_ignored() {
        let mut graph = default_graph();
        assert!(!graph.track_note(MAX_MIDI_TRACKS, note_on(60)));
        assert!(!graph.track_note(usize::MAX, note_on(60)));
        graph.track_set_param(MAX_MIDI_TRACKS, ParamId::TrackGain, 1.0);
        let levels = graph.process_block(&ctx());
        assert!(levels.master.abs() < 1e-9);
    }

    #[test]
    fn mixer_gain_scales_the_mix() {
        let (compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let mixer = default_mixer_id(&compiler);
        graph.track_note(0, note_on(69));
        for _ in 0..20 {
            graph.process_block(&ctx());
        }
        let full = graph.process_block(&ctx());
        // Node-addressed fader (P5f: the mixer panel drives mixer channels
        // through the parameter path, never a topology rebuild).
        assert!(graph.node_set_param(mixer, ParamId::MixerGain(0), 0.4));
        let attenuated = graph.process_block(&ctx());
        let ratio = attenuated.master / full.master;
        assert!(
            (ratio - (0.4 / 0.8)).abs() < 0.1,
            "master output should be roughly halved after halving the channel gain, ratio = {ratio}"
        );
    }

    #[test]
    fn mute_silences_a_channel_but_pre_fader_still_runs() {
        let (compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let mixer = default_mixer_id(&compiler);
        graph.track_note(0, note_on(60));
        for _ in 0..20 {
            graph.process_block(&ctx());
        }
        assert!(graph.node_set_param(mixer, ParamId::MixerMute(0), 1.0));
        let levels = graph.process_block(&ctx());
        assert!(
            levels.master.abs() < 1e-9,
            "muted channel should not reach the master output"
        );
        assert!(
            levels.tracks[0] > 0.05,
            "the track's metering point (chain end) sits pre-mixer and still runs"
        );
        assert!(graph.node_set_param(mixer, ParamId::MixerMute(0), 0.0));
        let levels = graph.process_block(&ctx());
        assert!(levels.master > 0.05, "unmuting restores the signal");
    }

    #[test]
    fn channel_pan_hard_left_puts_mono_source_only_in_left() {
        let (compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let mixer = default_mixer_id(&compiler);
        graph.track_note(0, note_on(69));
        assert!(graph.node_set_param(mixer, ParamId::MixerPan(0), -1.0));
        graph.process_block(&ctx());
        let levels = graph.process_block(&ctx());
        assert!(levels.master > 0.05);

        let left = graph.master_channel(0).unwrap();
        let right = graph.master_channel(1).unwrap();
        assert!(
            left.iter().any(|s| s.abs() > 0.05),
            "left channel should carry signal"
        );
        assert!(
            right.iter().all(|s| s.abs() < 1e-9),
            "right channel should be silent at hard-left pan"
        );
    }

    #[test]
    fn master_gain_applies_after_summing() {
        let mut graph = default_graph();
        graph.track_note(0, note_on(69));
        for _ in 0..20 {
            graph.process_block(&ctx());
        }
        let before = graph.process_block(&ctx());
        graph.master_set_param(ParamId::MasterGain, 0.25);
        // Smoothing (D9): the 10 ms ramp has to settle before the ratio means
        // anything. 100 blocks ≈ 27 time constants.
        for _ in 0..100 {
            graph.process_block(&ctx());
        }
        let after = graph.process_block(&ctx());
        let ratio = after.master / before.master;
        assert!(
            (ratio - 0.25).abs() < 0.1,
            "master gain 0.25 should reduce output to about 1/4, ratio = {ratio}"
        );
    }

    /// Records every note-off pitch it receives (no audio) — a stand-in for
    /// a pitch-matching plugin, where a blanket `Off { note: 0 }` is useless.
    struct PitchRecorder {
        offs: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl Processor for PitchRecorder {
        fn process(&mut self, _ctx: &ProcessContext, _buffer: &mut AudioBuffer) {}
        fn note_event(&mut self, event: NoteEvent) -> bool {
            if let NoteEvent::Off { note } = event {
                self.offs.lock().expect("recorder lock").push(note);
            }
            true
        }
    }

    #[test]
    fn panic_sweeps_every_pitch_across_bounded_batches() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (update, _) = expect_swap(
            compiler.set_voice(
                0,
                Box::new(PitchRecorder {
                    offs: std::sync::Arc::clone(&seen),
                }),
            ),
            "swap in the pitch recorder",
        );
        graph.apply_update(update, &mut recycle_tx);

        graph.panic();
        // 128 pitches / 24 per block = 6 blocks; one spare block to confirm
        // the sweep stops instead of running forever.
        for _ in 0..7 {
            graph.process_block(&ctx());
        }

        let mut pitches = seen.lock().expect("recorder lock").clone();
        pitches.sort_unstable();
        pitches.dedup();
        assert_eq!(
            pitches.len(),
            128,
            "panic must release every pitch, got {} distinct",
            pitches.len()
        );
        assert_eq!(pitches.first(), Some(&0));
        assert_eq!(pitches.last(), Some(&127));
    }

    #[test]
    fn master_meter_reports_both_channels() {
        let (compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let mixer = default_mixer_id(&compiler);
        // Track 0 panned hard left: the stereo meter must show L only.
        graph.track_note(0, note_on(69));
        assert!(graph.node_set_param(mixer, ParamId::MixerPan(0), -1.0));
        for _ in 0..20 {
            graph.process_block(&ctx());
        }
        let levels = graph.process_block(&ctx());
        assert!(
            levels.master_lr[0] > 0.01,
            "left channel should carry the signal, got {:?}",
            levels.master_lr
        );
        assert!(
            levels.master_lr[1] < 1e-6,
            "right channel should be silent at hard-left pan, got {:?}",
            levels.master_lr
        );
        assert!(
            (levels.master - levels.master_lr[0]).abs() < 1e-6,
            "the collapsed peak must equal the loudest channel"
        );
    }

    #[test]
    fn note_off_all_releases_every_track() {
        let mut graph = default_graph();
        graph.track_note(0, note_on(60));
        graph.track_note(1, note_on(64));
        for _ in 0..20 {
            graph.process_block(&ctx());
        }
        graph.note_off_all();
        for _ in 0..100 {
            graph.process_block(&ctx());
        }
        let levels = graph.process_block(&ctx());
        assert!(
            levels.master < 0.01,
            "should be silent after all notes released, got {}",
            levels.master
        );
    }

    #[test]
    fn track_params_route_to_chain_nodes() {
        let mut graph = default_graph();
        graph.track_set_param(0, ParamId::FilterCutoff, 500.0);
        graph.track_set_param(0, ParamId::DelayMix, 0.5);
        graph.track_set_param(0, ParamId::DelayTime, 0.1);
        graph.track_set_param(0, ParamId::Attack, 0.0);
        graph.track_note(0, note_on(69));
        let out = graph.process_block(&ctx());
        assert!(out.master.is_finite());
    }

    // ---- graph-specific: multi-in-edge summing ----

    /// DC source (writes a constant), for deterministically verifying the
    /// summing math.
    struct DcSource {
        value: f32,
    }

    impl Processor for DcSource {
        fn process(&mut self, _ctx: &ProcessContext, buffer: &mut AudioBuffer) {
            for ch in 0..buffer.channels() {
                if let Some(channel) = buffer.channel_mut(ch) {
                    channel.fill(self.value);
                }
            }
        }
    }

    /// Emits a single one-frame pulse at `pulse_at` and reports the same
    /// value as its intrinsic latency, so the PDC can align it.
    struct PulseSource {
        position: usize,
        pulse_at: usize,
    }

    impl Processor for PulseSource {
        fn process(&mut self, _ctx: &ProcessContext, buffer: &mut AudioBuffer) {
            let frames = buffer.channel(0).map_or(0, |channel| channel.len());
            for ch in 0..buffer.channels() {
                if let Some(channel) = buffer.channel_mut(ch) {
                    for (index, sample) in channel.iter_mut().enumerate() {
                        *sample = if self.position + index == self.pulse_at {
                            1.0
                        } else {
                            0.0
                        };
                    }
                }
            }
            self.position += frames;
        }

        fn latency_samples(&self) -> usize {
            self.pulse_at
        }
    }

    /// Builds a two-branch graph: `fast → delayed → mixer.ch0` and
    /// `fast2 → mixer.ch1`, mixer → master.
    fn pdc_compiler(
        delayed_pulse_at: usize,
    ) -> (GraphCompiler, RtGraph, rtrb::Producer<RecycledNode>) {
        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let mut apply =
            |graph: &mut RtGraph, update: GraphUpdate| graph.apply_update(update, &mut recycle_tx);

        apply(
            &mut graph,
            compiler
                .add_node(2, NodeKind::Mixer, Box::new(MixerProcessor::new(2)))
                .expect("add mixer"),
        );
        apply(
            &mut graph,
            compiler
                .add_node(
                    3,
                    NodeKind::Plain,
                    Box::new(PulseSource {
                        position: 0,
                        pulse_at: 0,
                    }),
                )
                .expect("add fast source"),
        );
        apply(
            &mut graph,
            compiler
                .add_node(
                    4,
                    NodeKind::Plain,
                    Box::new(PulseSource {
                        position: 0,
                        pulse_at: delayed_pulse_at,
                    }),
                )
                .expect("add delayed node"),
        );
        apply(
            &mut graph,
            compiler
                .add_node(
                    5,
                    NodeKind::Plain,
                    Box::new(PulseSource {
                        position: 0,
                        pulse_at: 0,
                    }),
                )
                .expect("add second source"),
        );
        apply(&mut graph, compiler.connect_nodes(3, 4, 0).expect("3 → 4"));
        apply(
            &mut graph,
            compiler.connect_nodes(4, 2, 0).expect("4 → mixer ch0"),
        );
        apply(
            &mut graph,
            compiler.connect_nodes(5, 2, 1).expect("5 → mixer ch1"),
        );
        apply(
            &mut graph,
            compiler
                .connect_nodes(2, super::MASTER_NODE_ID, 0)
                .expect("mixer → master"),
        );
        (compiler, graph, recycle_tx)
    }

    #[test]
    fn pdc_aligns_a_fast_branch_to_a_latency_node() {
        const DELAY: usize = 10;
        let (compiler, mut graph, _tx) = pdc_compiler(DELAY);

        assert!(graph.plan.pdc_active, "a latency node must activate PDC");
        let mixer = compiler.node_slot(2).expect("mixer slot");
        assert_eq!(
            &graph.pdc_delay[mixer as usize][..2],
            &[0, DELAY as u16],
            "the delayed branch is untouched, the fast one is shifted"
        );

        graph.process_block(&ctx());
        let master = graph.plan.master_slot as usize;
        let output = graph.slots[master]
            .as_ref()
            .expect("master installed")
            .output
            .channel(0)
            .expect("master left channel");
        assert!(
            output[..DELAY].iter().all(|sample| sample.abs() < 1e-9),
            "both branches must be silent before the delayed pulse"
        );
        assert!(
            output[DELAY] > 0.1,
            "both pulses should land together at frame {DELAY}, got {}",
            output[DELAY]
        );
        assert!(
            output[DELAY + 1..].iter().all(|sample| sample.abs() < 1e-9),
            "nothing may follow the aligned pulse"
        );
    }

    #[test]
    fn graph_without_latency_keeps_the_fast_path() {
        let graph = default_graph();
        assert!(!graph.plan.pdc_active, "no latency node → no PDC work");
        assert!(
            graph
                .pdc_delay
                .iter()
                .all(|delays| delays.iter().all(|&delay| delay == 0)),
            "no edge may carry a compensation delay"
        );
    }

    #[test]
    fn pdc_clamps_to_the_history_ring() {
        let huge = super::MAX_PDC_SAMPLES * 2;
        let (compiler, graph, _tx) = pdc_compiler(huge);
        let mixer = compiler.node_slot(2).expect("mixer slot");
        let max_delay = super::MAX_PDC_SAMPLES - BLOCK;
        assert_eq!(
            usize::from(graph.pdc_delay[mixer as usize][1]),
            max_delay,
            "a latency beyond the ring is clamped to the usable depth"
        );
    }

    #[test]
    fn fan_in_sums_multiple_sources() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        // Swap each track to a DC source of 0.25: master output should sum
        // linearly with in-edge count (Σ 0.25 × 0.8).
        let mut expected = 0.0f32;
        for track in 0..3 {
            let (update, _) = expect_swap(
                compiler.set_voice(track, Box::new(DcSource { value: 0.25 })),
                "swap voice",
            );
            let (mut tx, mut rx) = recycle_channel();
            graph.apply_update(update, &mut tx);
            assert_eq!(
                drain_recycle(&mut rx).len(),
                1,
                "old built-in instrument should be recycled"
            );
            expected += 0.25 * 0.8;
            let levels = graph.process_block(&ctx());
            assert!(
                (levels.master - expected).abs() < 1e-6,
                "after track {} connects, master output should be {}, got {}",
                track + 1,
                expected,
                levels.master
            );
        }
    }

    // ---- Z0: dual audio input ports (spec `dual-audio-input.md`) ----

    /// DC source that *declares* a latency without delaying its own signal,
    /// used to make PDC compensate the opposite in-edge of a dual node.
    struct LatentDc {
        value: f32,
        latency: usize,
    }

    impl Processor for LatentDc {
        fn process(&mut self, _ctx: &ProcessContext, buffer: &mut AudioBuffer) {
            for ch in 0..buffer.channels() {
                if let Some(channel) = buffer.channel_mut(ch) {
                    channel.fill(self.value);
                }
            }
        }

        fn latency_samples(&self) -> usize {
            self.latency
        }
    }

    /// Builds `main(2) → dual(4).Main`, `mod(3) → dual(4).Mod`,
    /// `dual(4) → master`, and returns the running graph plus the dual slot.
    fn dual_rig(
        main: Box<dyn Processor>,
        modulator: Box<dyn Processor>,
    ) -> (GraphCompiler, RtGraph, u16) {
        dual_rig_with(main, modulator, Box::new(ModulatorProcessor::new(SR)))
    }

    /// Same rig with an arbitrary two-input effect at node 4.
    fn dual_rig_with(
        main: Box<dyn Processor>,
        modulator: Box<dyn Processor>,
        effect: Box<dyn Processor>,
    ) -> (GraphCompiler, RtGraph, u16) {
        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let mut apply =
            |graph: &mut RtGraph, update: GraphUpdate| graph.apply_update(update, &mut recycle_tx);
        apply(
            &mut graph,
            compiler
                .add_node(2, NodeKind::Plain, main)
                .expect("add Main source"),
        );
        apply(
            &mut graph,
            compiler
                .add_node(3, NodeKind::Plain, modulator)
                .expect("add Mod source"),
        );
        apply(
            &mut graph,
            compiler
                .add_node(4, NodeKind::Dual, effect)
                .expect("add dual-input effect"),
        );
        apply(
            &mut graph,
            compiler.connect_nodes(2, 4, 0).expect("Main → port 0"),
        );
        apply(
            &mut graph,
            compiler.connect_nodes(3, 4, 1).expect("Mod → port 1"),
        );
        apply(
            &mut graph,
            compiler
                .connect_nodes(4, super::MASTER_NODE_ID, 0)
                .expect("dual → master"),
        );
        let dual = compiler.node_slot(4).expect("dual slot");
        (compiler, graph, dual)
    }

    /// Reads the dual node's own output buffer (before the master gain stage,
    /// whose smoothing is irrelevant to the port math).
    fn dual_output(graph: &RtGraph, dual: u16) -> &[f32] {
        graph.slots[dual as usize]
            .as_ref()
            .expect("dual node installed")
            .output
            .channel(0)
            .expect("left channel")
    }

    #[test]
    fn dual_input_effect_splits_main_and_mod() {
        let (_compiler, mut graph, dual) = dual_rig(
            Box::new(DcSource { value: 0.5 }),
            Box::new(DcSource { value: -0.25 }),
        );
        assert_eq!(graph.plan.kinds[dual as usize], NodeKind::Dual);
        assert_eq!(graph.plan.in_counts[dual as usize], 2);
        let ports = &graph.plan.in_ports[dual as usize][..2];
        assert!(ports.contains(&0) && ports.contains(&1), "both ports wired");

        graph.process_block(&ctx());

        // Z-D11: mix defaults to 1.0 → out = main × mod = 0.5 × -0.25.
        // If the two ports were summed into one buffer, the result would be
        // 0.75 × 0 (missing modulator) instead.
        assert!(
            dual_output(&graph, dual)
                .iter()
                .all(|s| (s + 0.125).abs() < 1e-6)
        );
        // The shared scratch carries the Mod source only — Main must not leak.
        let aux = graph.aux.as_ref().expect("aux scratch installed");
        assert_eq!(aux.len(), BLOCK);
        for ch in 0..2 {
            assert!(
                aux.channel(ch)
                    .expect("aux channel")
                    .iter()
                    .all(|s| (s + 0.25).abs() < 1e-6)
            );
        }
    }

    #[test]
    fn dual_input_with_only_one_port_connected_is_silent() {
        // Z-D12: a missing Mod means an all-zero modulator; a missing Main
        // means an all-zero carrier. Both must be silent — and primed scratch
        // data from an earlier block must not survive the disconnect.
        for drop_source in [2u64, 3u64] {
            let (mut compiler, mut graph, dual) = dual_rig(
                Box::new(DcSource { value: 0.5 }),
                Box::new(DcSource { value: -0.25 }),
            );
            graph.process_block(&ctx());
            let (mut recycle_tx, _recycle_rx) = recycle_channel();
            let update = compiler
                .disconnect_nodes(drop_source, 4)
                .expect("drop one in-edge");
            graph.apply_update(update, &mut recycle_tx);
            graph.process_block(&ctx());
            assert!(
                dual_output(&graph, dual).iter().all(|s| s.abs() < 1e-6),
                "dropping source {drop_source} must silence the Ring Mod"
            );
            let aux = graph.aux.as_ref().expect("aux scratch installed");
            assert_eq!(aux.len(), BLOCK, "a dual node always activates the scratch");
            // Dropping the Mod source must leave a cleared scratch; dropping
            // the Main source leaves the Mod edge intact in the scratch.
            let expected_mod = if drop_source == 3 { 0.0 } else { -0.25 };
            assert!(
                aux.channel(0)
                    .expect("aux left")
                    .iter()
                    .all(|s| (s - expected_mod).abs() < 1e-6),
                "dropping source {drop_source}: the scratch must carry only the Mod edge"
            );
        }
    }

    #[test]
    fn shared_aux_scratch_is_cleared_between_dual_nodes() {
        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let mut apply =
            |graph: &mut RtGraph, update: GraphUpdate| graph.apply_update(update, &mut recycle_tx);
        for (id, value) in [(2, 0.5), (3, 0.25)] {
            apply(
                &mut graph,
                compiler
                    .add_node(id, NodeKind::Plain, Box::new(DcSource { value }))
                    .expect("add source"),
            );
        }
        for id in [4u64, 5u64] {
            apply(
                &mut graph,
                compiler
                    .add_node(id, NodeKind::Dual, Box::new(ModulatorProcessor::new(SR)))
                    .expect("add dual effect"),
            );
        }
        apply(&mut graph, compiler.connect_nodes(2, 4, 0).expect("main"));
        apply(&mut graph, compiler.connect_nodes(3, 4, 1).expect("mod"));
        apply(&mut graph, compiler.connect_nodes(4, 5, 0).expect("chain"));
        apply(
            &mut graph,
            compiler
                .connect_nodes(5, super::MASTER_NODE_ID, 0)
                .expect("to master"),
        );
        let first = compiler.node_slot(4).expect("first dual slot");
        let second = compiler.node_slot(5).expect("second dual slot");

        graph.process_block(&ctx());
        assert!(
            dual_output(&graph, first)
                .iter()
                .all(|s| (s - 0.125).abs() < 1e-6),
            "the first dual node receives both ports"
        );
        assert!(
            dual_output(&graph, second).iter().all(|s| s.abs() < 1e-6),
            "the second dual node has no Mod edge: stale aux must be cleared"
        );
    }

    #[test]
    fn dual_input_pdc_delays_the_mod_port_to_match_the_slow_main_branch() {
        const DELAY: usize = 10;
        let (_compiler, mut graph, dual) = dual_rig(
            Box::new(LatentDc {
                value: 0.5,
                latency: DELAY,
            }),
            Box::new(PulseSource {
                position: 0,
                pulse_at: 0,
            }),
        );
        assert!(graph.plan.pdc_active, "a latency node must activate PDC");
        let ports = &graph.plan.in_ports[dual as usize][..2];
        let main_edge = ports.iter().position(|&p| p == 0).expect("Main edge");
        let mod_edge = ports.iter().position(|&p| p == 1).expect("Mod edge");
        assert_eq!(graph.pdc_delay[dual as usize][main_edge], 0);
        assert_eq!(
            usize::from(graph.pdc_delay[dual as usize][mod_edge]),
            DELAY,
            "the fast Mod branch is shifted to the slow Main branch"
        );

        graph.process_block(&ctx());
        let output = dual_output(&graph, dual);
        assert!(
            output[..DELAY].iter().all(|s| s.abs() < 1e-6),
            "nothing may precede the aligned pulse"
        );
        assert!(
            (output[DELAY] - 0.5).abs() < 1e-6,
            "0.5 × 1.0 must land at frame {DELAY}, got {}",
            output[DELAY]
        );
        assert!(
            output[DELAY + 1..].iter().all(|s| s.abs() < 1e-6),
            "nothing may follow the aligned pulse"
        );
        let aux = graph.aux.as_ref().expect("aux scratch").channel(0).unwrap();
        assert!(
            aux[0].abs() < 1e-6 && (aux[DELAY] - 1.0).abs() < 1e-6,
            "the Mod pulse itself must travel through sum_into_delayed"
        );
    }

    /// Z1: the compressor's detector must follow the graph's Mod port, not its
    /// own input. Same topology in both runs — only the key source differs.
    #[test]
    fn sidechain_compressor_is_keyed_by_the_mod_port() {
        let mut tails = Vec::new();
        for key_value in [0.0f32, 0.5] {
            // Keying is off by default, so the test arms it explicitly.
            let mut comp = CompressorProcessor::new(SR);
            comp.set_param(ParamId::BuiltinParam(compressor::SLOT_SIDECHAIN), 1.0);
            let (_compiler, mut graph, dual) = dual_rig_with(
                Box::new(DcSource { value: 0.5 }),
                Box::new(DcSource { value: key_value }),
                Box::new(comp),
            );
            assert_eq!(graph.plan.kinds[dual as usize], NodeKind::Dual);
            // Descriptor defaults: −18 dB threshold, 4:1, 10 ms attack. A
            // constant source needs a few blocks for the one-pole to settle.
            for _ in 0..96 {
                graph.process_block(&ctx());
            }
            tails.push(*dual_output(&graph, dual).last().expect("frames"));
        }
        assert!(
            (tails[0] - 0.5).abs() < 1e-6,
            "a silent key must not compress the programme, got {}",
            tails[0]
        );
        assert!(
            tails[1] < 0.4,
            "a loud key must compress the programme, got {}",
            tails[1]
        );
    }

    #[test]
    fn dual_input_rejects_out_of_range_ports_and_keeps_per_port_uniqueness() {
        let (mut compiler, _graph) = GraphCompiler::empty_graph(SR, BLOCK);
        for id in 2..=4 {
            compiler
                .add_node(id, NodeKind::Plain, Box::new(DcSource { value: 0.25 }))
                .expect("add source");
        }
        compiler
            .add_node(5, NodeKind::Dual, Box::new(ModulatorProcessor::new(SR)))
            .expect("add dual effect");
        let dual = compiler.node_slot(5).expect("dual slot");

        assert!(matches!(
            compiler.connect_nodes(2, 5, 2),
            Err(TopologyError::TooManyCables)
        ));
        assert!(matches!(
            compiler.connect_nodes(2, 5, u8::MAX),
            Err(TopologyError::TooManyCables)
        ));
        compiler.connect_nodes(2, 5, 0).expect("Main port");
        compiler.connect_nodes(3, 5, 1).expect("Mod port");
        assert_eq!(
            compiler.cables[..compiler.cable_count]
                .iter()
                .filter(|c| c.to == dual)
                .count(),
            2
        );
        // A third source onto the Mod port replaces the old cable instead of
        // creating a third in-edge (per-port uniqueness, Z-D1).
        compiler.connect_nodes(4, 5, 1).expect("replace Mod cable");
        let edges: Vec<_> = compiler.cables[..compiler.cable_count]
            .iter()
            .filter(|c| c.to == dual)
            .collect();
        assert_eq!(edges.len(), 2);
        assert!(edges.iter().any(|c| c.in_port == 0));
        assert_eq!(edges.iter().filter(|c| c.in_port == 1).count(), 1);
        assert!(compiler.compile().is_ok());
    }

    #[test]
    fn plain_and_master_nodes_reject_port_one() {
        let (mut compiler, _graph) = GraphCompiler::empty_graph(SR, BLOCK);
        compiler
            .add_node(2, NodeKind::Plain, Box::new(DcSource { value: 0.25 }))
            .expect("add source");
        compiler
            .add_node(3, NodeKind::Plain, Box::new(DcSource { value: 0.25 }))
            .expect("add plain effect");
        assert!(matches!(
            compiler.connect_nodes(2, 3, 1),
            Err(TopologyError::TooManyCables)
        ));
        compiler.connect_nodes(2, 3, 0).expect("port 0 only");
        assert!(matches!(
            compiler.connect_nodes(3, super::MASTER_NODE_ID, 1),
            Err(TopologyError::TooManyCables)
        ));
        compiler
            .connect_nodes(3, super::MASTER_NODE_ID, 0)
            .expect("master port 0 only");
        assert!(compiler.compile().is_ok());
    }

    #[test]
    fn mixer_channel_one_stays_in_the_main_path() {
        // Z-D5 regression: port 1 on a *mixer* is channel 1, not the Mod
        // port. Only `NodeKind::Dual` may divert an in-edge into the aux
        // scratch.
        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let mut apply =
            |graph: &mut RtGraph, update: GraphUpdate| graph.apply_update(update, &mut recycle_tx);
        apply(
            &mut graph,
            compiler
                .add_node(2, NodeKind::Plain, Box::new(DcSource { value: 0.25 }))
                .expect("channel 0 source"),
        );
        apply(
            &mut graph,
            compiler
                .add_node(3, NodeKind::Plain, Box::new(DcSource { value: 0.5 }))
                .expect("channel 1 source"),
        );
        apply(
            &mut graph,
            compiler
                .add_node(
                    4,
                    NodeKind::Mixer,
                    Box::new(MixerProcessor::with_channels(
                        &[
                            crate::realtime::mixer::MixerChannel {
                                gain: 1.0,
                                ..Default::default()
                            },
                            crate::realtime::mixer::MixerChannel {
                                gain: 1.0,
                                ..Default::default()
                            },
                        ],
                        0.0,
                        false,
                    )),
                )
                .expect("add mixer"),
        );
        apply(
            &mut graph,
            compiler.connect_nodes(2, 4, 0).expect("mixer ch0"),
        );
        apply(
            &mut graph,
            compiler.connect_nodes(3, 4, 1).expect("mixer ch1"),
        );
        apply(
            &mut graph,
            compiler
                .connect_nodes(4, super::MASTER_NODE_ID, 0)
                .expect("mixer → master"),
        );
        let mixer = compiler.node_slot(4).expect("mixer slot");

        graph.process_block(&ctx());
        let output = graph.slots[mixer as usize]
            .as_ref()
            .expect("mixer installed")
            .output
            .channel(0)
            .expect("left channel");
        assert!(
            output.iter().all(|s| (s - 0.75).abs() < 1e-6),
            "both mixer channels must still be summed into the Main buffer"
        );
        assert_eq!(
            graph.aux.as_ref().expect("aux scratch").len(),
            0,
            "no dual node in the graph → the scratch is never activated"
        );
    }

    #[test]
    fn removing_a_dual_input_node_drops_both_cables_without_bypass() {
        // Z-D9: with a Mod edge present, a dual node must not be bypassed —
        // the modulator has no meaningful main-path target.
        let (mut compiler, mut graph, _dual) = dual_rig(
            Box::new(DcSource { value: 0.5 }),
            Box::new(DcSource { value: 0.25 }),
        );
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let update = compiler.remove_node(4).expect("remove dual node");
        graph.apply_update(update, &mut recycle_tx);
        assert_eq!(
            compiler.cable_count, 0,
            "all three cables touched the removed node and none may be rewired"
        );
        assert!(
            compiler.cables[..compiler.cable_count]
                .iter()
                .all(|c| c.to != compiler.master_slot),
            "no modulator or carrier may be bypassed straight into master"
        );
        assert!(compiler.compile().is_ok());
    }

    #[test]
    fn removing_a_dual_node_with_only_main_wired_bypasses_again() {
        // Z1 merge revision: a dual node whose only in-edge sits on Main (the
        // pre-dual shape of every plain compressor) keeps the bypass delete —
        // the source reconnects straight to the master.
        let (mut compiler, mut graph, _dual) = dual_rig(
            Box::new(DcSource { value: 0.5 }),
            Box::new(DcSource { value: 0.25 }),
        );
        // Drop the Mod edge: node 3 → dual(4).Mod.
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let update = compiler.disconnect_nodes(3, 4).expect("remove Mod edge");
        graph.apply_update(update, &mut recycle_tx);

        let main_slot = compiler.node_slot(2).expect("Main source slot");
        let update = compiler.remove_node(4).expect("remove dual node");
        graph.apply_update(update, &mut recycle_tx);
        assert!(
            compiler.cables[..compiler.cable_count]
                .iter()
                .any(|c| c.from == main_slot && c.to == compiler.master_slot),
            "the Main source must be bypassed straight into master"
        );
        assert!(compiler.compile().is_ok());
    }

    // ---- structural update protocol ----

    /// Test effect: gain 0.5 (verifies signal halved after insertion).
    struct HalfGain;

    impl Processor for HalfGain {
        fn process(&mut self, _ctx: &ProcessContext, buffer: &mut AudioBuffer) {
            for ch in 0..buffer.channels() {
                if let Some(channel) = buffer.channel_mut(ch) {
                    for sample in channel.iter_mut() {
                        *sample *= 0.5;
                    }
                }
            }
        }
    }

    #[test]
    fn insert_effect_attenuates_then_clear_restores_and_recycles() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, mut recycle_rx) = recycle_channel();
        graph.track_note(0, note_on(69));
        for _ in 0..20 {
            graph.process_block(&ctx());
        }
        let before = graph.process_block(&ctx());

        // Insert a 0.5-gain effect (between the delay and the channel strip).
        let (update, effect_id) = expect_swap(
            compiler.insert_effect(0, Box::new(HalfGain)),
            "insert effect",
        );
        graph.apply_update(update, &mut recycle_tx);
        assert!(
            drain_recycle(&mut recycle_rx).is_empty(),
            "insertion should not trigger recycling"
        );
        for _ in 0..3 {
            graph.process_block(&ctx());
        }
        let after = graph.process_block(&ctx());
        let ratio = after.master / before.master;
        assert!(
            (ratio - 0.5).abs() < 0.05,
            "the effect should halve the output, ratio = {ratio}"
        );

        // Clear effects → node + node_id return via the recycle queue.
        let update = compiler.clear_effects(0).expect("clear effects");
        graph.apply_update(update, &mut recycle_tx);
        assert_eq!(
            drain_recycle(&mut recycle_rx),
            vec![effect_id],
            "removed effect node should be recycled with its node_id"
        );
        for _ in 0..3 {
            graph.process_block(&ctx());
        }
        let restored = graph.process_block(&ctx());
        let ratio = restored.master / before.master;
        assert!(
            (ratio - 1.0).abs() < 0.05,
            "output should be restored after clearing, ratio = {ratio}"
        );
    }

    #[test]
    fn set_voice_recycles_old_processor() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, mut recycle_rx) = recycle_channel();
        let (update, _id) =
            expect_swap(compiler.set_voice(0, Box::new(HalfGain)), "swap instrument");
        graph.apply_update(update, &mut recycle_tx);
        let recycled = drain_recycle(&mut recycle_rx);
        assert_eq!(
            recycled.len(),
            1,
            "old built-in instrument should be recycled"
        );
        assert_ne!(recycled[0], 0);
        // After the swap the track should still work (HalfGain has no notes
        // → silent).
        let levels = graph.process_block(&ctx());
        assert!(levels.tracks[0].abs() < 1e-9);
    }

    #[test]
    fn removed_voice_slot_stays_silent() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let (update, _id) =
            expect_swap(compiler.set_voice(1, Box::new(HalfGain)), "swap instrument");
        graph.apply_update(update, &mut recycle_tx);
        graph.track_note(1, note_on(60));
        let levels = graph.process_block(&ctx());
        assert!(
            levels.tracks[1].abs() < 1e-9,
            "external source without notes should be silent"
        );
    }

    // ---- compiler validation ----

    #[test]
    fn compile_rejects_cycle() {
        let (mut compiler, _graph) = GraphCompiler::default_graph(SR, BLOCK);
        // Artificially create a cycle: master output → track 0 instrument
        // (private fields, reachable only in tests).
        compiler
            .add_cable(compiler.master_slot, compiler.track_voice[0], 0)
            .expect("should be able to add a cable within capacity");
        assert!(matches!(compiler.compile(), Err(TopologyError::Cycle)));
    }

    // ---- P6 feedback tap ----

    /// Builds `DC → mixer[0]`, `feedback → mixer[1]`, `mixer → feedback`
    /// (the tap) and `mixer → master`; returns the compiler and a running
    /// graph. The mixer output therefore satisfies `y[n] = 1 + gain·y[n-1]`.
    fn feedback_rig(gain: f32) -> (GraphCompiler, RtGraph) {
        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let mut feedback = super::FeedbackProcessor::new();
        assert!(feedback.set_param(ParamId::FeedbackGain, gain));
        for update in [
            compiler
                .add_node(10, NodeKind::Plain, Box::new(DcSource { value: 1.0 }))
                .expect("source node"),
            compiler
                .add_node(
                    11,
                    NodeKind::Mixer,
                    Box::new(MixerProcessor::with_channels(
                        &[
                            crate::realtime::mixer::MixerChannel {
                                gain: 1.0,
                                ..Default::default()
                            },
                            crate::realtime::mixer::MixerChannel {
                                gain: 1.0,
                                ..Default::default()
                            },
                        ],
                        0.0,
                        false,
                    )),
                )
                .expect("mixer node"),
            compiler
                .add_node(12, NodeKind::Feedback, Box::new(feedback))
                .expect("feedback node"),
            compiler.connect_nodes(10, 11, 0).expect("source → mixer"),
            compiler.connect_nodes(12, 11, 1).expect("feedback → mixer"),
            // The tap: mixer output feeds the feedback node one block late.
            compiler.connect_nodes(11, 12, 0).expect("mixer → feedback"),
            compiler
                .connect_nodes(11, super::MASTER_NODE_ID, 0)
                .expect("mixer → master"),
        ] {
            graph.apply_update(update, &mut recycle_tx);
        }
        (compiler, graph)
    }

    #[test]
    fn feedback_tap_is_exempt_from_cycle_rejection() {
        let (compiler, _graph) = feedback_rig(0.5);
        let plan = compiler.compile().expect("feedback loop must compile");
        assert_eq!(plan.order_len, 4, "all four nodes must be ordered");
        // The feedback node is ordered before its tap source (the mixer),
        // which is what keeps the read one block stale.
        let feedback_slot = compiler.node_slot(12).expect("feedback slot");
        let mixer_slot = compiler.node_slot(11).expect("mixer slot");
        let pos = |slot: u16| plan.order[..plan.order_len].iter().position(|&s| s == slot);
        assert!(pos(feedback_slot) < pos(mixer_slot));
    }

    #[test]
    fn feedback_tap_delays_one_block_and_applies_gain() {
        let (_compiler, mut graph) = feedback_rig(0.5);
        // y[n] = 1 + 0.5·y[n-1], y[-1] = 0.
        let expected = [1.0f32, 1.5, 1.75, 1.875];
        for (block, want) in expected.iter().enumerate() {
            let levels = graph.process_block(&ctx());
            assert!(
                (levels.master - want).abs() < 1e-6,
                "block {block}: expected {want}, got {}",
                levels.master
            );
        }
    }

    #[test]
    fn feedback_tap_without_a_cycle_still_delays() {
        // X → F with no return path: the node still reads X one block late
        // (the ordering reversal is unconditional), and F drives master.
        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let mut feedback = super::FeedbackProcessor::new();
        assert!(feedback.set_param(ParamId::FeedbackGain, 1.0));
        for update in [
            compiler
                .add_node(10, NodeKind::Plain, Box::new(DcSource { value: 1.0 }))
                .expect("source node"),
            compiler
                .add_node(11, NodeKind::Feedback, Box::new(feedback))
                .expect("feedback node"),
            compiler
                .connect_nodes(10, 11, 0)
                .expect("source → feedback"),
            compiler
                .connect_nodes(11, super::MASTER_NODE_ID, 0)
                .expect("feedback → master"),
        ] {
            graph.apply_update(update, &mut recycle_tx);
        }
        assert_eq!(
            graph.process_block(&ctx()).master,
            0.0,
            "first block is stale"
        );
        assert!((graph.process_block(&ctx()).master - 1.0).abs() < 1e-6);
    }

    #[test]
    fn feedback_self_loop_is_rejected() {
        let (mut compiler, _graph) = GraphCompiler::empty_graph(SR, BLOCK);
        compiler
            .add_node(
                10,
                NodeKind::Feedback,
                Box::new(super::FeedbackProcessor::new()),
            )
            .expect("feedback node");
        let slot = compiler.node_slot(10).expect("slot");
        compiler.add_cable(slot, slot, 0).expect("self cable");
        assert!(matches!(compiler.compile(), Err(TopologyError::Cycle)));
    }

    #[test]
    fn removing_a_feedback_node_drops_its_cables() {
        let (mut compiler, _graph) = feedback_rig(0.5);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let update = compiler.remove_node(12).expect("feedback node removal");
        // No bypass rewiring: both cables touching the node are gone and the
        // loop is broken (a bypass would have recreated the cycle).
        assert!(
            compiler.cables[..compiler.cable_count]
                .iter()
                .all(|c| c.to != 12 || c.from != 12)
        );
        assert!(compiler.compile().is_ok());
        let _ = update;
        let _ = &mut recycle_tx;
    }

    #[test]
    fn add_cable_replaces_occupied_input_slot() {
        let (mut compiler, _graph) = GraphCompiler::default_graph(SR, BLOCK);
        // Strict single-input (D14): a new cable onto an occupied input slot
        // disconnects the old one instead of failing at compile time.
        let delay = compiler.track_delay[0];
        compiler
            .add_cable(compiler.track_voice[1], delay, 0)
            .expect("add cable");
        assert!(compiler.compile().is_ok());
        // The slot carries exactly one in-edge now (from track 1's voice).
        let in_edges: Vec<_> = compiler.cables[..compiler.cable_count]
            .iter()
            .filter(|c| c.to == delay)
            .collect();
        assert_eq!(in_edges.len(), 1);
        assert_eq!(in_edges[0].from, compiler.track_voice[1]);
        // Exact duplicates are idempotent (no second edge).
        compiler
            .add_cable(compiler.track_voice[1], delay, 0)
            .expect("idempotent");
        assert_eq!(
            compiler.cables[..compiler.cable_count]
                .iter()
                .filter(|c| c.to == delay)
                .count(),
            1
        );
    }

    #[test]
    fn compile_accepts_multi_input_mixer_and_single_input_master() {
        let (compiler, _graph) = GraphCompiler::default_graph(SR, BLOCK);
        // D18 default graph: the mixer carries one in-edge per track (4) and
        // the master exactly one (mixer → master) — both must compile.
        assert!(compiler.compile().is_ok());
        let mixer_in_count = compiler.cables[..compiler.cable_count]
            .iter()
            .filter(|c| compiler.kinds[c.to as usize] == NodeKind::Mixer)
            .count();
        assert_eq!(mixer_in_count, DEFAULT_MIDI_TRACKS);
    }

    #[test]
    fn default_plan_order_is_topological() {
        let (_compiler, graph) = GraphCompiler::default_graph(SR, BLOCK);
        let plan = graph.plan;
        // Every node must come after its in-edge sources.
        for i in 0..plan.order_len {
            let s = plan.order[i] as usize;
            for &src in &plan.in_edges[s][..plan.in_counts[s] as usize] {
                let pos = plan.order[..plan.order_len]
                    .iter()
                    .position(|&o| o == src)
                    .expect("in-edge source must be in the topological order");
                assert!(
                    pos < i,
                    "topological order violated: slot {s} precedes its source {src}"
                );
            }
        }
    }

    #[test]
    fn empty_graph_outputs_silence() {
        let mut graph = RtGraph::new(BLOCK);
        let levels = graph.process_block(&ctx());
        assert!(levels.master.abs() < 1e-9);
        assert!(graph.master_channel(0).is_none());
    }

    // ---- ChannelStripProcessor unit ----

    #[test]
    fn channel_strip_applies_gain_pan_and_mute() {
        let fill = |buf: &mut AudioBuffer| {
            buf.channel_mut(0).unwrap().fill(0.5);
            buf.channel_mut(1).unwrap().fill(0.5);
        };
        let mut buf = AudioBuffer::new(2, 8);
        buf.set_len(8);

        // Default: gain 0.8, pan centered (pan gain 1) → both channels × 0.8.
        let mut strip = ChannelStripProcessor::new();
        fill(&mut buf);
        strip.process(&ctx(), &mut buf);
        assert!(
            buf.channel(0)
                .unwrap()
                .iter()
                .all(|s| (*s - 0.4).abs() < 1e-6)
        );
        assert!(
            buf.channel(1)
                .unwrap()
                .iter()
                .all(|s| (*s - 0.4).abs() < 1e-6)
        );

        // Hard left: right channel zeroed, left channel still 0.5 × 0.8.
        // A fresh strip with the pan set *before* the first render (the
        // smoother snaps pre-start; a live pan move ramps by design).
        let mut strip = ChannelStripProcessor::new();
        strip.set_param(ParamId::TrackPan, -1.0);
        fill(&mut buf);
        strip.process(&ctx(), &mut buf);
        assert!(
            buf.channel(0)
                .unwrap()
                .iter()
                .all(|s| (*s - 0.4).abs() < 1e-6)
        );
        assert!(buf.channel(1).unwrap().iter().all(|s| s.abs() < 1e-9));

        // Muted: all zeros.
        let mut strip = ChannelStripProcessor::new();
        strip.set_param(ParamId::TrackMute, 1.0);
        fill(&mut buf);
        strip.process(&ctx(), &mut buf);
        assert!(buf.channel(0).unwrap().iter().all(|s| s.abs() < 1e-12));
        assert!(buf.channel(1).unwrap().iter().all(|s| s.abs() < 1e-12));

        // A runtime fader move must ramp, not jump (D8).
        let mut strip = ChannelStripProcessor::new();
        fill(&mut buf);
        strip.process(&ctx(), &mut buf);
        strip.set_param(ParamId::TrackGain, 0.0);
        fill(&mut buf);
        strip.process(&ctx(), &mut buf);
        let first = buf.channel(0).unwrap()[0];
        assert!(
            first > 0.3 && first < 0.4,
            "a runtime gain move must ramp, got {first}"
        );
    }

    // ---- smoke tests stressing capacity limits ----

    #[test]
    fn effect_slots_per_track_capped() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, mut recycle_rx) = recycle_channel();
        // 4 slots per track + capacity headroom: 8 consecutive insertions
        // should all succeed (default graph uses 13/128 slots).
        for _ in 0..8 {
            let (update, _) = expect_swap(
                compiler.insert_effect(0, Box::new(HalfGain)),
                "insertion should succeed with slots available",
            );
            graph.apply_update(update, &mut recycle_tx);
        }
        assert!(drain_recycle(&mut recycle_rx).is_empty());
        // 64 - 13 = 51 free slots: continuing to fill should eventually fail
        // and hand the node back.
        while let Ok((update, _)) = compiler.insert_effect(1, Box::new(HalfGain)) {
            graph.apply_update(update, &mut recycle_tx);
        }
        // The graph should still process normally.
        let levels = graph.process_block(&ctx());
        assert!(levels.master.is_finite());
    }

    // ---- timeline routing tables (P3, D7) ----

    #[test]
    fn midi_fanout_delivers_to_all_connected_targets() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, mut recycle_rx) = recycle_channel();
        // Fan MIDI track 0 out to track 1's instrument (node_id addressing):
        // one note sounds on two tracks.
        let target_id = compiler
            .track_voice_node_id(1)
            .expect("track 1 instrument should exist");
        let update = compiler
            .connect_midi(0, target_id)
            .expect("fan-out cable should succeed");
        graph.apply_update(update, &mut recycle_tx);
        assert!(drain_recycle(&mut recycle_rx).is_empty());
        assert_eq!(graph.plan.midi_target_counts[0], 2);

        graph.track_note(0, note_on(69));
        let levels = graph.process_block(&ctx());
        assert!(
            levels.tracks[0] > 0.05,
            "own track's instrument should sound"
        );
        assert!(
            levels.tracks[1] > 0.05,
            "fan-out target instrument should also sound"
        );

        // After disconnecting, the routing table returns to a single target.
        let update = compiler
            .disconnect_midi(0, target_id)
            .expect("disconnect should succeed");
        graph.apply_update(update, &mut recycle_tx);
        assert_eq!(graph.plan.midi_target_counts[0], 1);
        assert_eq!(graph.plan.midi_targets[0][0], compiler.track_voice[0]);
    }

    /// F-060 T2: the execution plan travels boxed, so a topology swap must
    /// hand the displaced box back to the control thread — the graph never
    /// frees it (RT rule 1). The engine drains `take_plan_trash` every poll.
    #[test]
    fn a_topology_swap_hands_the_old_plan_back() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let mut plan_trash = graph
            .take_plan_trash()
            .expect("a fresh graph owns the consumer end");
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        assert!(plan_trash.pop().is_err(), "nothing recycled before a swap");

        let before = graph.plan.order_len;
        let update = compiler
            .add_node(9_000, NodeKind::Plain, Box::new(SynthProcessor::new(SR)))
            .expect("node fits");
        graph.apply_update(update, &mut recycle_tx);

        assert_eq!(graph.plan.order_len, before + 1, "the new plan is live");
        let recycled = plan_trash
            .pop()
            .expect("the displaced plan must be handed back for the control thread to drop");
        assert_eq!(
            recycled.order_len, before,
            "the recycled box is the plan that was replaced"
        );
        drop(recycled); // control-thread deallocation
        assert!(plan_trash.pop().is_err(), "exactly one plan was displaced");
    }

    #[test]
    fn midi_fanout_is_capped_and_validated() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        // Track 0 already feeds its own instrument; fill the rest of the
        // fan-out with fresh instrument nodes (the reference topology only
        // builds a few tracks, the cap is 8 since F-060 T2).
        for i in 0..(MAX_MIDI_FANOUT - 1) {
            let id = 1_000 + i as u64;
            let update = compiler
                .add_node(id, NodeKind::Plain, Box::new(SynthProcessor::new(SR)))
                .expect("graph has room for the fan-out targets");
            graph.apply_update(update, &mut recycle_tx);
            let update = compiler
                .connect_midi(0, id)
                .expect("should succeed within the cap");
            graph.apply_update(update, &mut recycle_tx);
        }
        assert_eq!(graph.plan.midi_target_counts[0], MAX_MIDI_FANOUT as u8);
        // One past the cap is rejected: track 0 is full, any valid target
        // should trigger fan-out overflow.
        let ch0 = compiler
            .track_channel_node_id(0)
            .expect("channel strip should exist");
        assert!(matches!(
            compiler.connect_midi(0, ch0),
            Err(TopologyError::MidiFanOutOverflow)
        ));
        // Unassigned node_id rejected.
        assert!(matches!(
            compiler.connect_midi(0, u64::MAX),
            Err(TopologyError::InvalidSlot)
        ));
        assert!(matches!(
            compiler.connect_midi(0, 0),
            Err(TopologyError::InvalidSlot)
        ));
        // Out-of-range track rejected.
        assert!(matches!(
            compiler.connect_midi(MAX_MIDI_TRACKS, ch0),
            Err(TopologyError::InvalidTrack)
        ));
        // Duplicate connection idempotent — even at the cap (one of the
        // existing targets is simply reconnected, not added).
        let own = compiler
            .track_voice_node_id(0)
            .expect("instrument should exist");
        let update = compiler
            .connect_midi(0, own)
            .expect("duplicate connection idempotent");
        graph.apply_update(update, &mut recycle_tx);
        assert_eq!(graph.plan.midi_target_counts[0], MAX_MIDI_FANOUT as u8);
    }

    #[test]
    fn auto_route_delivers_curve_values_to_target_param() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, mut recycle_rx) = recycle_channel();
        // Swap track 0's instrument to a DC source of 0.25; automation track
        // 0 connects to the global mixer's channel 0 gain (node_id addressing;
        // P5f D18: track 0's chain feeds mixer channel 0 by default).
        let (update, _) = expect_swap(
            compiler.set_voice(0, Box::new(DcSource { value: 0.25 })),
            "swap voice",
        );
        graph.apply_update(update, &mut recycle_tx);
        assert_eq!(
            drain_recycle(&mut recycle_rx).len(),
            1,
            "old instrument should be recycled"
        );
        let mixer_id = default_mixer_id(&compiler);
        let update = compiler
            .set_auto_route(0, mixer_id, ParamId::MixerGain(0), MapSpec::UNIT)
            .expect("automation cable should succeed");
        graph.apply_update(update, &mut recycle_tx);

        // Curve value 0.5 → channel strip gain 0.5 → master output = 0.25 × 0.5.
        graph.auto_deliver(0, 0.5);
        let levels = graph.process_block(&ctx());
        assert!(
            (levels.master - 0.125).abs() < 1e-6,
            "automation should drive the channel strip gain, got {}",
            levels.master
        );

        // Unconnected automation tracks are silent.
        graph.auto_deliver(1, 1.5);
        let levels = graph.process_block(&ctx());
        assert!((levels.master - 0.125).abs() < 1e-6);

        // After disconnecting, delivery stops and the gain keeps its last value.
        let update = compiler
            .clear_auto_route(0)
            .expect("disconnect should succeed");
        graph.apply_update(update, &mut recycle_tx);
        graph.auto_deliver(0, 1.5);
        let levels = graph.process_block(&ctx());
        assert!(
            (levels.master - 0.125).abs() < 1e-6,
            "parameter should not change after disconnect"
        );

        // Unassigned node_id rejected for connection (original cable untouched).
        assert!(matches!(
            compiler.set_auto_route(1, u64::MAX, ParamId::TrackGain, MapSpec::UNIT),
            Err(TopologyError::InvalidSlot)
        ));
    }

    /// U4a: records the control changes an automation route emits.
    struct CcRecorder {
        seen: std::sync::Arc<std::sync::Mutex<Vec<(u8, u8, u8)>>>,
    }

    impl Processor for CcRecorder {
        fn process(&mut self, _ctx: &ProcessContext, _buffer: &mut AudioBuffer) {}
        fn midi_cc(&mut self, channel: u8, controller: u8, value: u8) -> bool {
            self.seen
                .lock()
                .expect("recorder lock")
                .push((channel, controller, value));
            true
        }
    }

    /// Records controllers as the processor sees them (P0 delivery tests).
    struct CtrlRecorder {
        ccs: std::sync::Arc<std::sync::Mutex<Vec<(u8, u8, u8)>>>,
        bends: std::sync::Arc<std::sync::Mutex<Vec<(u8, i16)>>>,
    }

    impl Processor for CtrlRecorder {
        fn process(&mut self, _ctx: &ProcessContext, _buffer: &mut AudioBuffer) {}

        fn midi_cc(&mut self, channel: u8, controller: u8, value: u8) -> bool {
            self.ccs
                .lock()
                .expect("recorder lock")
                .push((channel, controller, value));
            true
        }

        fn midi_pitch_bend(&mut self, channel: u8, value: i16) -> bool {
            self.bends
                .lock()
                .expect("recorder lock")
                .push((channel, value));
            true
        }
    }

    /// P0: clip controller events reach the track's instrument through the
    /// same routing table as notes, with their domains clamped at delivery.
    #[test]
    fn track_ctrl_delivers_cc_and_pitch_bend() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let ccs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let bends = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (update, _) = expect_swap(
            compiler.set_voice(
                0,
                Box::new(CtrlRecorder {
                    ccs: std::sync::Arc::clone(&ccs),
                    bends: std::sync::Arc::clone(&bends),
                }),
            ),
            "swap in the controller recorder",
        );
        graph.apply_update(update, &mut recycle_tx);

        assert!(graph.track_ctrl(0, RtCtrl::new(0, 3, RtCtrlKind::Cc(11), 200)));
        assert!(graph.track_ctrl(0, RtCtrl::new(0, 3, RtCtrlKind::PitchBend, -8191)));
        // Out-of-range values clamp instead of reaching the wire raw.
        assert!(graph.track_ctrl(0, RtCtrl::new(0, 3, RtCtrlKind::PitchBend, 99_999)));

        assert_eq!(
            *ccs.lock().expect("recorder lock"),
            vec![(3, 11, 127)],
            "CC values clamp to 7 bits"
        );
        assert_eq!(
            *bends.lock().expect("recorder lock"),
            vec![(3, -8191), (3, 8191)],
            "bend keeps its 14-bit range"
        );
    }

    #[test]
    fn track_ctrl_rejects_unknown_tracks() {
        let mut graph = default_graph();
        assert!(
            !graph.track_ctrl(MAX_MIDI_TRACKS, RtCtrl::new(0, 0, RtCtrlKind::Cc(1), 1)),
            "a track beyond the fixed table is refused"
        );
    }

    #[test]
    fn auto_cc_route_quantizes_and_dedupes() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (update, _) = expect_swap(
            compiler.set_voice(
                0,
                Box::new(CcRecorder {
                    seen: std::sync::Arc::clone(&seen),
                }),
            ),
            "swap in the CC recorder",
        );
        graph.apply_update(update, &mut recycle_tx);
        let voice_id = compiler
            .track_voice_node_id(0)
            .expect("instrument should exist");
        // The CC axis (spec `curve-map.md` D2): the curve is normalized, this
        // is the mapping that turns it into a 7-bit value.
        let cc_map = MapSpec::linear(0.0, 127.0);
        let update = compiler
            .set_auto_cc_route(0, voice_id, 3, 74, cc_map)
            .expect("CC route should succeed");
        graph.apply_update(update, &mut recycle_tx);

        // 50.8 → 51: rounds rather than truncates (the wire grid is integer).
        graph.auto_deliver(0, cc_map.unmap(50.8));
        // Same quantized value: a CC is absolute, so it must not be resent.
        graph.auto_deliver(0, cc_map.unmap(50.9));
        // Out-of-range input clamps into the axis ends (127), and the second
        // one is still a duplicate of the clamped result.
        graph.auto_deliver(0, cc_map.unmap(900.0));
        graph.auto_deliver(0, cc_map.unmap(127.0));
        // A real move gets through.
        graph.auto_deliver(0, cc_map.unmap(12.0));

        let events = seen.lock().expect("recorder lock").clone();
        assert_eq!(
            events,
            vec![(3, 74, 51), (3, 74, 127), (3, 74, 12)],
            "quantized, change-only, channel-carrying CC stream"
        );
    }

    #[test]
    fn auto_cc_route_requires_a_live_node() {
        let (mut compiler, _graph) = GraphCompiler::default_graph(SR, BLOCK);
        assert!(matches!(
            compiler.set_auto_cc_route(0, u64::MAX, 0, 74, MapSpec::UNIT),
            Err(TopologyError::InvalidSlot)
        ));
        assert!(matches!(
            compiler.set_auto_cc_route(MAX_AUTO_TRACKS, 1, 0, 74, MapSpec::UNIT),
            Err(TopologyError::InvalidIndex)
        ));
    }

    /// P1: a semitone curve becomes a 14-bit bend at the **route's** range,
    /// delivered once per change, and an out-of-range curve value saturates
    /// instead of wrapping.
    #[test]
    fn auto_pitch_bend_route_scales_semitones_into_14_bits() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let bends = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (update, _) = expect_swap(
            compiler.set_voice(
                0,
                Box::new(CtrlRecorder {
                    ccs: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                    bends: std::sync::Arc::clone(&bends),
                }),
            ),
            "swap in the bend recorder",
        );
        graph.apply_update(update, &mut recycle_tx);
        let voice_id = compiler
            .track_voice_node_id(0)
            .expect("instrument should exist");
        // A ±2 st axis: `-1..1` spans two semitones each way.
        let bend_map = MapSpec::linear(-2.0, 2.0);
        let update = compiler
            .set_auto_pitch_bend_route(0, voice_id, 2, 2.0, bend_map)
            .expect("bend route should succeed");
        graph.apply_update(update, &mut recycle_tx);

        graph.auto_deliver(0, 0.0); // centre
        graph.auto_deliver(0, 0.0); // unchanged → not resent
        graph.auto_deliver(0, bend_map.unmap(1.0)); // half of ±2 st
        graph.auto_deliver(0, bend_map.unmap(-1.0)); // the other half
        graph.auto_deliver(0, bend_map.unmap(2.0)); // full up
        graph.auto_deliver(0, 99.0); // saturates to the same full-up value
        graph.auto_deliver(0, f32::NAN); // ignored

        let seen = bends.lock().expect("recorder lock").clone();
        assert_eq!(
            seen,
            vec![(2, 0), (2, 4096), (2, -4096), (2, 8191)],
            "semitones → 14-bit at the route's range, change-only, ch carried"
        );

        // Re-ranging rescales the same curve without touching the anchors.
        let wide = MapSpec::linear(-12.0, 12.0);
        let update = compiler
            .set_auto_pitch_bend_route(0, voice_id, 2, 12.0, wide)
            .expect("re-range should succeed");
        graph.apply_update(update, &mut recycle_tx);
        graph.auto_deliver(0, wide.unmap(6.0));
        let seen = bends.lock().expect("recorder lock").clone();
        assert_eq!(
            seen.last(),
            Some(&(2, 4096)),
            "6 st is half of a ±12 st range, i.e. the same wire value"
        );
    }

    /// A node that answers `false` to a bend but accepts `PitchOffset` — the
    /// built-in sources' shape (D10/D11).
    struct OffsetRecorder {
        seen: std::sync::Arc<std::sync::Mutex<Vec<f32>>>,
    }

    impl Processor for OffsetRecorder {
        fn process(&mut self, _ctx: &ProcessContext, _buffer: &mut AudioBuffer) {}

        fn set_param(&mut self, id: ParamId, value: f32) -> bool {
            if id != ParamId::PitchOffset {
                return false;
            }
            self.seen.lock().expect("recorder lock").push(value);
            true
        }
    }

    /// P1/D10: the same curve reaches a built-in source as a **semitone
    /// parameter**, not as a quantized event — no node-kind table involved,
    /// the delivery path just asks the node which one it accepts.
    #[test]
    fn bend_falls_back_to_the_pitch_offset_parameter() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (update, _) = expect_swap(
            compiler.set_voice(
                0,
                Box::new(OffsetRecorder {
                    seen: std::sync::Arc::clone(&seen),
                }),
            ),
            "swap in the offset recorder",
        );
        graph.apply_update(update, &mut recycle_tx);
        let voice_id = compiler
            .track_voice_node_id(0)
            .expect("instrument should exist");
        let bend_map = MapSpec::linear(-2.0, 2.0);
        let update = compiler
            .set_auto_pitch_bend_route(0, voice_id, 0, 2.0, bend_map)
            .expect("bend route should succeed");
        graph.apply_update(update, &mut recycle_tx);

        graph.auto_deliver(0, bend_map.unmap(0.75));
        graph.auto_deliver(0, bend_map.unmap(-1.5));

        let seen = seen.lock().expect("recorder lock").clone();
        assert_eq!(
            seen,
            vec![0.75, -1.5],
            "the parameter path gets semitones, not a re-quantized ratio"
        );
    }

    #[test]
    fn auto_pitch_bend_route_requires_a_live_node() {
        let (mut compiler, _graph) = GraphCompiler::default_graph(SR, BLOCK);
        assert!(matches!(
            compiler.set_auto_pitch_bend_route(0, u64::MAX, 0, 2.0, MapSpec::UNIT),
            Err(TopologyError::InvalidSlot)
        ));
        assert!(matches!(
            compiler.set_auto_pitch_bend_route(MAX_AUTO_TRACKS, 1, 0, 2.0, MapSpec::UNIT),
            Err(TopologyError::InvalidIndex)
        ));
    }

    /// Spec `curve-map.md` D3/D4: the route's map is what turns the normalized
    /// curve into real units, so the same `+0.5` means +12 st on a ±24 st axis
    /// and 600 Hz on a log cutoff axis.
    #[test]
    fn route_map_turns_normalized_values_into_real_units() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (update, _) = expect_swap(
            compiler.set_voice(
                0,
                Box::new(OffsetRecorder {
                    seen: std::sync::Arc::clone(&seen),
                }),
            ),
            "swap in the offset recorder",
        );
        graph.apply_update(update, &mut recycle_tx);
        let voice_id = compiler
            .track_voice_node_id(0)
            .expect("instrument should exist");
        let update = compiler
            .set_auto_route(
                0,
                voice_id,
                ParamId::PitchOffset,
                MapSpec::linear(-24.0, 24.0),
            )
            .expect("pitch route should succeed");
        graph.apply_update(update, &mut recycle_tx);

        graph.auto_deliver(0, 0.5); // three quarters up a ±24 st axis
        graph.auto_deliver(0, -1.0); // the bottom
        graph.auto_deliver(0, 4.0); // clamps to the top

        let delivered = seen.lock().expect("recorder lock").clone();
        assert_eq!(delivered, vec![12.0, -24.0, 24.0]);

        // A log axis is geometric: the centre of 20..18000 Hz is 600 Hz.
        let update = compiler
            .set_auto_route(
                0,
                voice_id,
                ParamId::PitchOffset,
                MapSpec::log(20.0, 18_000.0),
            )
            .expect("log route should succeed");
        graph.apply_update(update, &mut recycle_tx);
        graph.auto_deliver(0, 0.0);
        let latest = seen.lock().expect("recorder lock").last().copied();
        let value = latest.expect("one delivery");
        assert!((value - 600.0).abs() < 1.0, "log centre = {value}");
    }

    /// Spec `curve-map.md` D5/D6: a control source that declares its own map
    /// wins over the destination's default — that is the whole point of the
    /// Curve Map node, expressed through the `Processor::map_spec` hook.
    #[test]
    fn control_source_map_overrides_the_cable_map() {
        use crate::realtime::midi_envelope::MidiEnvelopeProcessor;

        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let params = Arc::new(AtomicUsize::new(0));
        let value = Arc::new(AtomicU32::new(0));

        let mut envelope = MidiEnvelopeProcessor::new();
        // Instant attack, full sustain: the first block already outputs +1.
        envelope.set_param(ParamId::EnvAttack, 0.0);
        envelope.set_param(ParamId::EnvDecay, 0.0);
        envelope.set_param(ParamId::EnvSustain, 1.0);
        // The node's own scale (10..20) is the map it declares.
        envelope.set_param(ParamId::EnvMin, 10.0);
        envelope.set_param(ParamId::EnvMax, 20.0);

        let update = compiler
            .add_node(2, NodeKind::Plain, Box::new(envelope))
            .expect("envelope node");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler
            .add_node(
                3,
                NodeKind::Plain,
                Box::new(EventSink {
                    notes: Arc::new(AtomicUsize::new(0)),
                    ccs: Arc::new(AtomicUsize::new(0)),
                    params: Arc::clone(&params),
                    last_param: Arc::clone(&value),
                }),
            )
            .expect("param sink");
        graph.apply_update(update, &mut recycle_tx);
        // The cable's own map is 0..200 — the envelope's 10..20 must win.
        let update = compiler
            .connect_event(
                2,
                3,
                EventKind::Control,
                AutoDest::Param(ParamId::PitchOffset),
                MapSpec::linear(0.0, 200.0),
            )
            .expect("control cable");
        graph.apply_update(update, &mut recycle_tx);

        assert!(graph.node_note(
            2,
            NoteEvent::On {
                note: 60,
                velocity: 1.0,
            }
        ));
        graph.process_block(&ctx());
        assert_eq!(params.load(Ordering::Relaxed), 1, "one delivery");
        // 20 is the top of the envelope's own scale, i.e. normalized +1 — the
        // cable's 0..200 map never got a say.
        let seen = f32::from_bits(value.load(Ordering::Relaxed));
        assert!((seen - 20.0).abs() < 1e-3, "delivered {seen}");
    }

    /// Spec `curve-map.md` D5/D6, end to end: envelope → Curve Map → target.
    ///
    /// Two things have to hold at once. The map node's *input* stays identity
    /// (a scaled value must not be re-scaled), and its *output* axis overrides
    /// both the cable's map and the destination's default — that is what makes
    /// the node a mapping card rather than another scaler.
    #[test]
    fn a_curve_map_replaces_the_axis_of_the_hop_after_it() {
        use crate::realtime::curve_map::CurveMapProcessor;
        use crate::realtime::map::MapMode;
        use crate::realtime::midi_envelope::MidiEnvelopeProcessor;

        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let params = Arc::new(AtomicUsize::new(0));
        let value = Arc::new(AtomicU32::new(0));

        // Envelope parked at its top (+1 normalized) with a *wide* own scale;
        // that scale must not survive the map node.
        let mut envelope = MidiEnvelopeProcessor::new();
        envelope.set_param(ParamId::EnvAttack, 0.0);
        envelope.set_param(ParamId::EnvDecay, 0.0);
        envelope.set_param(ParamId::EnvSustain, 1.0);
        envelope.set_param(ParamId::EnvMin, -24.0);
        envelope.set_param(ParamId::EnvMax, 24.0);

        let update = compiler
            .add_node(2, NodeKind::Plain, Box::new(envelope))
            .expect("envelope node");
        graph.apply_update(update, &mut recycle_tx);

        let mut curve_map = CurveMapProcessor::new();
        curve_map.apply_params(20.0, 18_000.0, MapMode::Log);
        let update = compiler
            .add_node(3, NodeKind::Plain, Box::new(curve_map))
            .expect("curve map node");
        graph.apply_update(update, &mut recycle_tx);

        let update = compiler
            .add_node(
                4,
                NodeKind::Plain,
                Box::new(EventSink {
                    notes: Arc::new(AtomicUsize::new(0)),
                    ccs: Arc::new(AtomicUsize::new(0)),
                    params: Arc::clone(&params),
                    last_param: Arc::clone(&value),
                }),
            )
            .expect("param sink");
        graph.apply_update(update, &mut recycle_tx);

        // Into the map: the normalized port. The graph keeps it identity even
        // though the envelope declares -24..24 (D6 "the map node wins").
        let update = compiler
            .connect_event(
                2,
                3,
                EventKind::Control,
                AutoDest::Param(ParamId::CurveMapIn),
                MapSpec::UNIT,
            )
            .expect("control cable into the map");
        graph.apply_update(update, &mut recycle_tx);
        // Out of the map: the cable says 0..200, the node's own axis wins.
        let update = compiler
            .connect_event(
                3,
                4,
                EventKind::Control,
                AutoDest::Param(ParamId::PitchOffset),
                MapSpec::linear(0.0, 200.0),
            )
            .expect("control cable out of the map");
        graph.apply_update(update, &mut recycle_tx);

        assert!(graph.node_note(
            2,
            NoteEvent::On {
                note: 60,
                velocity: 1.0,
            }
        ));
        graph.process_block(&ctx());
        assert_eq!(params.load(Ordering::Relaxed), 1, "one delivery");
        let seen = f32::from_bits(value.load(Ordering::Relaxed));
        assert!(
            (seen - 18_000.0).abs() < 1.0,
            "the map's log axis must drive the target, got {seen}"
        );

        // Pulling the map's axis down to -1..1 makes the same +1 arrive as 1.0
        // — the identity it defaults to.
        assert!(graph.node_set_param(3, ParamId::CurveMapMin, -1.0));
        assert!(graph.node_set_param(3, ParamId::CurveMapMax, 1.0));
        assert!(graph.node_set_param(3, ParamId::CurveMapMode, 0.0));
        graph.process_block(&ctx());
        let seen = f32::from_bits(value.load(Ordering::Relaxed));
        assert!((seen - 1.0).abs() < 1e-3, "identity axis, got {seen}");
    }

    /// Spec `lfo.md` M4: a free-running LFO reaches a parameter destination
    /// through the same control bus as a curve / envelope, and stops
    /// delivering while the transport is inactive.
    #[test]
    fn lfo_drives_a_parameter_destination_and_stops_when_parked() {
        use crate::realtime::lfo::LfoProcessor;

        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let params = Arc::new(AtomicUsize::new(0));
        let value = Arc::new(AtomicU32::new(0));

        let mut lfo = LfoProcessor::new(1);
        // 40 Hz sine at 48 kHz / 128 frames: the phase moves visibly block to
        // block, so two consecutive deliveries must differ.
        lfo.apply_params(0, 40.0, false, 2, 1.0);
        let update = compiler
            .add_node(2, NodeKind::Plain, Box::new(lfo))
            .expect("lfo node");
        graph.apply_update(update, &mut recycle_tx);

        let update = compiler
            .add_node(
                4,
                NodeKind::Plain,
                Box::new(EventSink {
                    notes: Arc::new(AtomicUsize::new(0)),
                    ccs: Arc::new(AtomicUsize::new(0)),
                    params: Arc::clone(&params),
                    last_param: Arc::clone(&value),
                }),
            )
            .expect("param sink");
        graph.apply_update(update, &mut recycle_tx);

        let update = compiler
            .connect_event(
                2,
                4,
                EventKind::Control,
                AutoDest::Param(ParamId::PitchOffset),
                MapSpec::linear(-24.0, 24.0),
            )
            .expect("control cable");
        graph.apply_update(update, &mut recycle_tx);

        graph.process_block(&ctx());
        let first = f32::from_bits(value.load(Ordering::Relaxed));
        assert_eq!(params.load(Ordering::Relaxed), 1, "one delivery");
        assert!(
            first.is_finite() && first.abs() <= 24.0,
            "axis mapped: {first}"
        );

        for _ in 0..8 {
            graph.process_block(&ctx());
        }
        let later = f32::from_bits(value.load(Ordering::Relaxed));
        assert!(
            (later - first).abs() > 1e-4,
            "the LFO must move the target ({first} -> {later})"
        );

        let stopped = ProcessContext {
            transport_active: false,
            ..ctx()
        };
        let before = params.load(Ordering::Relaxed);
        graph.process_block(&stopped);
        assert_eq!(
            params.load(Ordering::Relaxed),
            before,
            "a parked LFO must not overwrite the parameter"
        );
    }

    // ---- P5b: node_id addressing / dynamic track count / multi-out fan-out ----

    #[test]
    fn node_id_param_via_master() {
        let (compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let master_id = compiler.master_node_id();
        assert_ne!(
            master_id, 0,
            "master output node_id should be allocated at construction"
        );
        graph.track_note(0, note_on(69));
        for _ in 0..10 {
            graph.process_block(&ctx());
        }
        let before = graph.process_block(&ctx());
        assert!(graph.node_set_param(master_id, ParamId::MasterGain, 0.25));
        // Let the 10 ms smoother settle (D9) before comparing levels.
        for _ in 0..100 {
            graph.process_block(&ctx());
        }
        let after = graph.process_block(&ctx());
        let ratio = after.master / before.master;
        assert!(
            (ratio - 0.25).abs() < 0.1,
            "node_id-addressed master gain should take effect, ratio = {ratio}"
        );
    }

    #[test]
    fn add_and_remove_midi_track_roundtrip() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, mut recycle_rx) = recycle_channel();
        assert_eq!(compiler.midi_track_count(), DEFAULT_MIDI_TRACKS);

        // Adding a track: returns two new node_ids; the new track can sound.
        let (update, [voice_id, delay_id]) =
            compiler.add_midi_track().expect("add track should succeed");
        graph.apply_update(update, &mut recycle_tx);
        assert!(
            drain_recycle(&mut recycle_rx).is_empty(),
            "no recycling when adding a track"
        );
        assert_eq!(compiler.midi_track_count(), DEFAULT_MIDI_TRACKS + 1);
        assert_ne!(voice_id, 0);
        assert_ne!(delay_id, 0);
        assert_eq!(
            compiler.track_voice_node_id(DEFAULT_MIDI_TRACKS),
            Some(voice_id),
            "new track's routing table should point to the new instrument"
        );
        graph.track_note(DEFAULT_MIDI_TRACKS, note_on(69));
        let levels = graph.process_block(&ctx());
        assert!(
            levels.tracks[DEFAULT_MIDI_TRACKS] > 0.05,
            "new track should be able to sound"
        );

        // Removing a track: the pair is recycled and the routing table cleared.
        let update = compiler
            .remove_midi_track(DEFAULT_MIDI_TRACKS)
            .expect("remove track should succeed");
        graph.apply_update(update, &mut recycle_tx);
        assert_eq!(
            drain_recycle(&mut recycle_rx).len(),
            2,
            "the whole pair should be recycled"
        );
        assert_eq!(compiler.midi_track_count(), DEFAULT_MIDI_TRACKS);
        assert_eq!(compiler.track_voice_node_id(DEFAULT_MIDI_TRACKS), None);
        graph.track_note(DEFAULT_MIDI_TRACKS, note_on(69));
        let levels = graph.process_block(&ctx());
        assert!(levels.tracks[DEFAULT_MIDI_TRACKS].abs() < 1e-12);
        assert!(
            levels.master.is_finite(),
            "graph should still process normally after track removal"
        );
    }

    #[test]
    fn add_track_fills_capacity_then_fails() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        // P5f D18: adding tracks no longer touches the master (mixing happens
        // on mixer nodes) — tracks can fill the whole 16-track capacity.
        while compiler.midi_track_count() < MAX_MIDI_TRACKS {
            let (update, _) = compiler
                .add_midi_track()
                .expect("should succeed within the track capacity");
            graph.apply_update(update, &mut recycle_tx);
        }
        assert_eq!(compiler.midi_track_count(), MAX_MIDI_TRACKS);
        // The 17th track → NoFreeTrack.
        assert!(matches!(
            compiler.add_midi_track(),
            Err(TopologyError::NoFreeTrack)
        ));
        // The graph still processes normally.
        graph.track_note(0, note_on(69));
        let levels = graph.process_block(&ctx());
        assert!(levels.master > 0.05);
    }

    #[test]
    fn multi_out_fanout_sums_into_two_sinks() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        // Multi-out edges: track 0's instrument additionally connects to the
        // global mixer on channel 1 (two cables from one output port; only
        // the mixer accepts a second in-edge — D14).
        let voice0 = compiler
            .track_voice_node_id(0)
            .expect("instrument should exist");
        let slot0 = compiler.node_slot(voice0).expect("slot should exist");
        let mixer_slot = compiler
            .kinds
            .iter()
            .position(|&k| k == NodeKind::Mixer)
            .expect("mixer slot") as u16;
        compiler
            .add_cable(slot0, mixer_slot, 1)
            .expect("second out-cable should succeed");
        compiler.compile().expect("topology should remain acyclic");

        // DC source 0.25 → mixer ch0 (via delay) and ch1 (direct), each
        // channel × 0.8 → master output 0.25 × 0.8 × 2.
        let (update, _) = expect_swap(
            compiler.set_voice(0, Box::new(DcSource { value: 0.25 })),
            "swap voice",
        );
        graph.apply_update(update, &mut recycle_tx);
        let levels = graph.process_block(&ctx());
        assert!(
            (levels.master - 0.25 * 0.8 * 2.0).abs() < 1e-6,
            "multi-out fan-out should send the signal into both channel strips, got {}",
            levels.master
        );
    }

    #[test]
    fn cable_capacity_is_capped() {
        let (mut compiler, mut graph) = GraphCompiler::default_graph(SR, BLOCK);
        // Fill the cable list (the compiler does not validate endpoint
        // occupancy, focusing on capacity semantics).
        let mut i = 0u16;
        while compiler.cable_count < MAX_CABLES {
            compiler
                .add_cable(60, 100 + i, 0)
                .expect("should succeed within capacity");
            i += 1;
        }
        assert_eq!(compiler.cable_count, MAX_CABLES);
        // Adding one more unique cable when full → TooManyCables (target 999
        // is beyond the filler range 100..346).
        assert!(matches!(
            compiler.add_cable(60, 999, 0),
            Err(TopologyError::TooManyCables)
        ));
        // Duplicate connections remain idempotent (dedup takes precedence
        // over the capacity check).
        assert!(compiler.add_cable(60, 100, 0).is_ok());
        let levels = graph.process_block(&ctx());
        assert!(levels.master.is_finite());
    }

    // ---- P5c: incremental document-based graph building API ----

    #[test]
    fn document_rebuild_end_to_end() {
        // D13: master-only empty graph → rebuilt from the document via
        // add_node / register / connect.
        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, mut recycle_rx) = recycle_channel();
        let apply = |graph: &mut RtGraph, recycle_tx: &mut rtrb::Producer<RecycledNode>, update| {
            graph.apply_update(update, recycle_tx);
        };

        let master = compiler.master_node_id();
        // 2 = instrument, 3 = delay, 4 = global mixer (D18).
        let update = compiler
            .add_node(2, NodeKind::Plain, chain_processor(0, SR))
            .expect("document node should install");
        apply(&mut graph, &mut recycle_tx, update);
        let update = compiler
            .add_node(3, NodeKind::Plain, chain_processor(1, SR))
            .expect("document node should install");
        apply(&mut graph, &mut recycle_tx, update);
        let update = compiler
            .add_node(4, NodeKind::Mixer, Box::new(MixerProcessor::new(2)))
            .expect("document node should install");
        apply(&mut graph, &mut recycle_tx, update);
        assert!(drain_recycle(&mut recycle_rx).is_empty());

        // Track addressing tables + audio cables + MIDI self-connection (all
        // node_id addressed). The metering point is the chain end (delay).
        apply(
            &mut graph,
            &mut recycle_tx,
            compiler
                .register_track_chain(0, Some(2), Some(3), Some(3))
                .expect("assemble track tables"),
        );
        apply(
            &mut graph,
            &mut recycle_tx,
            compiler.connect_nodes(2, 3, 0).expect("document cable"),
        );
        apply(
            &mut graph,
            &mut recycle_tx,
            compiler.connect_nodes(3, 4, 0).expect("document cable"),
        );
        apply(
            &mut graph,
            &mut recycle_tx,
            compiler
                .connect_nodes(4, master, 0)
                .expect("document cable"),
        );
        apply(
            &mut graph,
            &mut recycle_tx,
            compiler.connect_midi(0, 2).expect("MIDI self-connection"),
        );

        // End to end: track 0 note → instrument → delay → mixer ch0 →
        // master output.
        assert!(graph.track_note(0, note_on(69)));
        let levels = graph.process_block(&ctx());
        assert!(
            levels.master > 0.05,
            "the rebuilt-from-document graph should sound"
        );
        assert!(levels.tracks[0] > 0.05);
    }

    #[test]
    fn add_node_rejects_reserved_and_duplicate_ids() {
        let (mut compiler, _graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (_recycle_tx, mut recycle_rx) = recycle_channel();
        // 0 = invalid sentinel; 1 = master output reserved (D6).
        assert!(
            compiler
                .add_node(0, NodeKind::Plain, chain_processor(2, SR))
                .is_err()
        );
        assert!(
            compiler
                .add_node(1, NodeKind::Plain, chain_processor(2, SR))
                .is_err()
        );
        assert!(drain_recycle(&mut recycle_rx).is_empty());

        let update = compiler
            .add_node(5, NodeKind::Plain, chain_processor(2, SR))
            .expect("first install should succeed");
        let _ = update;
        assert!(
            compiler
                .add_node(5, NodeKind::Plain, chain_processor(2, SR))
                .is_err(),
            "duplicate node_id should be rejected"
        );
        // Even a failed add_node advanced next_node_id: fresh allocations
        // will not collide with 5.
        assert!(compiler.fresh_id() > 5);
    }

    #[test]
    fn replace_node_keeps_identity_and_recycles_old() {
        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, mut recycle_rx) = recycle_channel();
        let master = compiler.master_node_id();
        let update = compiler
            .add_node(2, NodeKind::Plain, chain_processor(0, SR))
            .expect("install");
        graph.apply_update(update, &mut recycle_tx);
        // Channel strip + cables (the DC source goes straight into the master
        // output for easy assertions).
        let update = compiler
            .add_node(3, NodeKind::Plain, chain_processor(2, SR))
            .expect("install");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler.connect_nodes(2, 3, 0).expect("cable");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler.connect_nodes(3, master, 0).expect("cable");
        graph.apply_update(update, &mut recycle_tx);

        // In-place replacement with a DC source: node_id 2 stays unchanged.
        let (update, kept) = expect_swap(
            compiler.replace_node(2, Box::new(DcSource { value: 0.25 })),
            "in-place replacement",
        );
        graph.apply_update(update, &mut recycle_tx);
        assert_eq!(kept, 2);
        // The old processor (built-in synthesizer) dequeues for recycling
        // under the same node_id.
        assert_eq!(drain_recycle(&mut recycle_rx), vec![2]);
        let levels = graph.process_block(&ctx());
        assert!(
            (levels.master - 0.25 * 0.8).abs() < 1e-6,
            "after replacement the DC source should pass through (channel strip default gain 0.8)"
        );

        // node_id-addressed parameters still work after replacement.
        assert!(graph.node_set_param(3, ParamId::TrackGain, 0.5));
        // The channel strip gain is smoothed (D8): settle the 10 ms ramp.
        for _ in 0..100 {
            graph.process_block(&ctx());
        }
        let levels = graph.process_block(&ctx());
        assert!(
            (levels.master - 0.125).abs() < 1e-6,
            "expected 0.125 after settling, got {}",
            levels.master
        );
    }

    #[test]
    fn insert_and_remove_node_splices_cables() {
        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, mut recycle_rx) = recycle_channel();
        let master = compiler.master_node_id();
        for (id, kind) in [(2u64, 0usize), (3, 1), (4, 2)] {
            let update = compiler
                .add_node(id, NodeKind::Plain, chain_processor(kind, SR))
                .expect("install");
            graph.apply_update(update, &mut recycle_tx);
        }
        for (from, to) in [(2, 3), (3, 4), (4, master)] {
            let update = compiler.connect_nodes(from, to, 0).expect("cable");
            graph.apply_update(update, &mut recycle_tx);
        }

        // Insert an external effect node (5) between the instrument (2) and
        // the delay (3).
        let update = expect_update(
            compiler.insert_node_between(5, 2, 3, Box::new(DcSource { value: 0.0 })),
            "insert effect",
        );
        graph.apply_update(update, &mut recycle_tx);
        assert!(
            compiler.compile().is_ok(),
            "topology should be valid after insertion"
        );
        // Topology: 2 → 5 → 3 → 4 → master (has_cable takes slots; resolve first).
        let s2 = compiler.node_slot(2).expect("instrument slot");
        let s3 = compiler.node_slot(3).expect("delay slot");
        let s5 = compiler.node_slot(5).expect("effect slot");
        assert!(compiler.has_cable(s2, s5) && compiler.has_cable(s5, s3));
        assert!(!compiler.has_cable(s2, s3));

        // Removing node 5: cables restored to 2 → 3, recycling dequeues.
        let update = compiler.remove_node(5).expect("remove");
        graph.apply_update(update, &mut recycle_tx);
        assert_eq!(drain_recycle(&mut recycle_rx), vec![5]);
        assert!(compiler.has_cable(s2, s3));
        assert!(!compiler.has_cable(s2, s5));

        // Removing the master output is rejected (D6).
        assert!(compiler.remove_node(master).is_err());

        // Automation routing table entries are cleaned up with the removed node.
        let update = compiler
            .set_auto_route(0, 2, ParamId::TrackGain, MapSpec::UNIT)
            .expect("cable");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler.remove_node(2).expect("remove instrument");
        graph.apply_update(update, &mut recycle_tx);
        assert_eq!(
            compiler.compile().expect("plan").auto_routes[0].slot,
            NO_EDGE,
            "automation cables pointing to the removed node should be cleaned up"
        );
    }

    // ---- M1: node event/control bus (spec `midi-nodes.md`) ----

    /// Emits one note-on plus an optional controller / control value every
    /// block. Stands in for a MIDI effect until M3 lands.
    struct EventSource {
        note: u8,
        ctrl: Option<RtCtrl>,
        control: Option<f32>,
    }

    impl Processor for EventSource {
        fn process(&mut self, _ctx: &ProcessContext, _buffer: &mut AudioBuffer) {}
        fn process_events(&mut self, _ctx: &ProcessContext, out: &mut NodeEvents) {
            out.push_note(note_on(self.note));
            if let Some(ctrl) = self.ctrl {
                out.push_ctrl(ctrl);
            }
            out.control = self.control;
        }
    }

    /// Records deliveries in atomics (the processor lives inside the graph).
    struct EventSink {
        notes: Arc<AtomicUsize>,
        ccs: Arc<AtomicUsize>,
        params: Arc<AtomicUsize>,
        last_param: Arc<AtomicU32>,
    }

    impl Processor for EventSink {
        fn process(&mut self, _ctx: &ProcessContext, _buffer: &mut AudioBuffer) {}
        fn note_event(&mut self, _event: NoteEvent) -> bool {
            self.notes.fetch_add(1, Ordering::Relaxed);
            true
        }
        fn midi_cc(&mut self, _channel: u8, _controller: u8, _value: u8) -> bool {
            self.ccs.fetch_add(1, Ordering::Relaxed);
            true
        }
        fn set_param(&mut self, _id: ParamId, value: f32) -> bool {
            self.params.fetch_add(1, Ordering::Relaxed);
            self.last_param.store(value.to_bits(), Ordering::Relaxed);
            true
        }
    }

    fn empty_with_nodes(ids: &[(u64, u8)]) -> (GraphCompiler, RtGraph) {
        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        for &(id, note) in ids {
            let update = compiler
                .add_node(
                    id,
                    NodeKind::Plain,
                    Box::new(EventSource {
                        note,
                        ctrl: None,
                        control: None,
                    }),
                )
                .expect("source node");
            graph.apply_update(update, &mut recycle_tx);
        }
        (compiler, graph)
    }

    #[test]
    fn event_cable_propagates_within_the_same_block() {
        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let notes = Arc::new(AtomicUsize::new(0));
        let ccs = Arc::new(AtomicUsize::new(0));
        let params = Arc::new(AtomicUsize::new(0));
        let last_param = Arc::new(AtomicU32::new(0));

        let source = 2;
        let sink = 3;
        let update = compiler
            .add_node(
                source,
                NodeKind::Plain,
                Box::new(EventSource {
                    note: 60,
                    ctrl: Some(RtCtrl {
                        tick_ticks: 0,
                        channel: 0,
                        kind: RtCtrlKind::Cc(74),
                        value: 99,
                    }),
                    control: None,
                }),
            )
            .expect("source node");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler
            .add_node(
                sink,
                NodeKind::Plain,
                Box::new(EventSink {
                    notes: notes.clone(),
                    ccs: ccs.clone(),
                    params: params.clone(),
                    last_param: last_param.clone(),
                }),
            )
            .expect("sink node");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler
            .connect_event(
                source,
                sink,
                EventKind::Midi,
                AutoDest::default(),
                MapSpec::UNIT,
            )
            .expect("event cable");
        graph.apply_update(update, &mut recycle_tx);

        let source_slot = compiler.node_slot(source).expect("source slot");
        let sink_slot = compiler.node_slot(sink).expect("sink slot");
        let order = &graph.plan.order[..graph.plan.order_len];
        let source_pos = order
            .iter()
            .position(|&s| s == source_slot)
            .expect("source in plan");
        let sink_pos = order
            .iter()
            .position(|&s| s == sink_slot)
            .expect("sink in plan");
        assert!(
            source_pos < sink_pos,
            "the event source must run before its consumer"
        );

        graph.process_block(&ctx());
        assert_eq!(notes.load(Ordering::Relaxed), 1, "note arrives this block");
        assert_eq!(
            ccs.load(Ordering::Relaxed),
            1,
            "controller arrives this block"
        );
        assert_eq!(
            params.load(Ordering::Relaxed),
            0,
            "no control value emitted"
        );
    }

    #[test]
    fn event_cycle_and_second_midi_source_are_rejected() {
        let (mut compiler, mut graph) = empty_with_nodes(&[(2, 60), (3, 62), (4, 64)]);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let update = compiler
            .connect_event(2, 3, EventKind::Midi, AutoDest::default(), MapSpec::UNIT)
            .expect("forward cable");
        graph.apply_update(update, &mut recycle_tx);
        assert!(matches!(
            compiler.connect_event(3, 2, EventKind::Midi, AutoDest::default(), MapSpec::UNIT),
            Err(TopologyError::Cycle)
        ));
        assert!(matches!(
            compiler.connect_event(4, 3, EventKind::Midi, AutoDest::default(), MapSpec::UNIT),
            Err(TopologyError::EventFanInOverflow)
        ));
        assert_eq!(
            compiler.event_cable_count, 1,
            "failed attempts must roll back"
        );
        assert!(compiler.compile().is_ok());
    }

    #[test]
    fn timeline_feed_and_event_cable_share_the_midi_source_budget() {
        let (mut compiler, mut graph) = empty_with_nodes(&[(2, 60), (3, 62), (4, 64)]);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        // Timeline first: an event cable into the same node is rejected.
        let update = compiler.connect_midi(0, 2).expect("timeline feed");
        graph.apply_update(update, &mut recycle_tx);
        assert!(matches!(
            compiler.connect_event(3, 2, EventKind::Midi, AutoDest::default(), MapSpec::UNIT),
            Err(TopologyError::EventFanInOverflow)
        ));
        // Event cable first: a timeline feed into the same node is rejected.
        let update = compiler
            .connect_event(4, 3, EventKind::Midi, AutoDest::default(), MapSpec::UNIT)
            .expect("event cable");
        graph.apply_update(update, &mut recycle_tx);
        assert!(matches!(
            compiler.connect_midi(1, 3),
            Err(TopologyError::EventFanInOverflow)
        ));
    }

    #[test]
    fn control_cable_writes_params_and_dedups_cc() {
        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let cc_count = Arc::new(AtomicUsize::new(0));
        let param_count = Arc::new(AtomicUsize::new(0));
        let last_param = Arc::new(AtomicU32::new(0));

        let update = compiler
            .add_node(
                2,
                NodeKind::Plain,
                Box::new(EventSource {
                    note: 60,
                    ctrl: None,
                    // Centre of the normalized domain (spec `curve-map.md` D1).
                    control: Some(0.0),
                }),
            )
            .expect("control source");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler
            .add_node(
                3,
                NodeKind::Plain,
                Box::new(EventSink {
                    notes: Arc::new(AtomicUsize::new(0)),
                    ccs: cc_count.clone(),
                    params: param_count.clone(),
                    last_param: last_param.clone(),
                }),
            )
            .expect("cc sink");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler
            .connect_event(
                2,
                3,
                EventKind::Control,
                AutoDest::Cc {
                    controller: 74,
                    channel: 0,
                },
                MapSpec::linear(0.0, 127.0),
            )
            .expect("cc cable");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler
            .add_node(
                4,
                NodeKind::Plain,
                Box::new(EventSink {
                    notes: Arc::new(AtomicUsize::new(0)),
                    ccs: Arc::new(AtomicUsize::new(0)),
                    params: param_count.clone(),
                    last_param: last_param.clone(),
                }),
            )
            .expect("param sink");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler
            .connect_event(
                2,
                4,
                EventKind::Control,
                AutoDest::Param(ParamId::PitchOffset),
                // Centre of 0..200 is 100 — what the sink asserts.
                MapSpec::linear(0.0, 200.0),
            )
            .expect("param cable");
        graph.apply_update(update, &mut recycle_tx);

        graph.process_block(&ctx());
        assert_eq!(cc_count.load(Ordering::Relaxed), 1);
        assert_eq!(param_count.load(Ordering::Relaxed), 1);
        graph.process_block(&ctx());
        assert_eq!(
            cc_count.load(Ordering::Relaxed),
            1,
            "an unchanged CC is not resent"
        );
        assert_eq!(
            param_count.load(Ordering::Relaxed),
            2,
            "parameter values are absolute, so they are written every block"
        );
        assert!(
            (f32::from_bits(last_param.load(Ordering::Relaxed)) - 100.0).abs() < 1e-6,
            "the sampled control value reaches set_param unchanged"
        );
    }

    #[test]
    fn removing_an_event_node_drops_cables_without_touching_audio_bypass() {
        let (mut compiler, mut graph) = GraphCompiler::empty_graph(SR, BLOCK);
        let (mut recycle_tx, _recycle_rx) = recycle_channel();
        let master = compiler.master_node_id();
        let update = compiler
            .add_node(
                2,
                NodeKind::Plain,
                Box::new(EventSource {
                    note: 60,
                    ctrl: None,
                    control: None,
                }),
            )
            .expect("audio source");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler
            .add_node(
                3,
                NodeKind::Plain,
                Box::new(EventSource {
                    note: 64,
                    ctrl: None,
                    control: None,
                }),
            )
            .expect("midi effect");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler
            .add_node(4, NodeKind::Plain, Box::new(GainProcessor::new(1.0)))
            .expect("audio effect");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler.connect_nodes(2, 4, 0).expect("audio in");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler.connect_nodes(4, master, 0).expect("audio out");
        graph.apply_update(update, &mut recycle_tx);
        let update = compiler
            .connect_event(3, 4, EventKind::Midi, AutoDest::default(), MapSpec::UNIT)
            .expect("event cable");
        graph.apply_update(update, &mut recycle_tx);
        assert_eq!(compiler.event_cable_count, 1);

        let update = compiler.remove_node(3).expect("remove midi effect");
        graph.apply_update(update, &mut recycle_tx);
        assert_eq!(
            compiler.event_cable_count, 0,
            "event cables are dropped, never bypassed"
        );
        let s2 = compiler.node_slot(2).expect("source slot");
        let s4 = compiler.node_slot(4).expect("effect slot");
        let s_master = compiler.node_slot(master).expect("master slot");
        assert!(compiler.has_cable(s2, s4), "audio input survives");

        let update = compiler.remove_node(4).expect("remove audio effect");
        graph.apply_update(update, &mut recycle_tx);
        assert!(
            compiler.has_cable(s2, s_master),
            "audio bypass still rejoins the chain"
        );
    }

    #[test]
    fn bake_tables_upsert_clear_and_share_a_source() {
        use super::{MAX_BAKE_SOURCES, bake_bits, set_bake};
        let mut table = [(0u64, 0u32); MAX_BAKE_SOURCES];
        let mut len = 0u8;
        set_bake(&mut table, &mut len, 7, 0b011);
        assert_eq!(bake_bits(&table, len, 7), 0b011);
        // A second call for the same source updates the bitmask in place.
        set_bake(&mut table, &mut len, 7, 0b101);
        assert_eq!(len, 1);
        assert_eq!(bake_bits(&table, len, 7), 0b101);
        // F-060 T3: the mask is 32 bits now — track 31 must survive, which a
        // `u16` could not even express.
        set_bake(&mut table, &mut len, 7, 1 << 31);
        assert_eq!(bake_bits(&table, len, 7), 1 << 31);
        // A zero bitmask removes the entry.
        set_bake(&mut table, &mut len, 7, 0);
        assert_eq!(len, 0);
        assert_eq!(bake_bits(&table, len, 7), 0);

        let mut graph = RtGraph::new(128);
        graph.set_midi_bake(9, 0b001);
        graph.set_ctrl_bake(9, 0b010);
        graph.clear_bakes();
        assert_eq!(graph.baked_note_len(), 0);
        assert_eq!(graph.baked_control_len(), 0);
    }
}

/// F-060 D11: capacity has a memory budget. These are the ceilings the
/// capacity feature promised; a change that blows one of them is a design
/// change, not a refactor — see `.agents/spec/capacity-budget.md` §2.
#[cfg(test)]
mod budget {
    use super::*;
    use crate::realtime::automation::{RtAutomation, RtControlClip};
    use crate::realtime::sequencer::ControlClipTable;
    use crate::realtime::voice::STRUCTURE_QUEUE_CAPACITY;

    const MIB: usize = 1 << 20;

    /// The structure queue is preallocated once, and every slot is as large as
    /// the biggest [`GraphUpdate`] variant. F-060 T2 boxed the plan; the audio
    /// clip table is now the largest variant, so this stays a couple of MiB
    /// rather than the ~12 MiB an inline plan would have cost at 128 nodes.
    #[test]
    fn structure_queue_stays_within_its_budget() {
        let footprint = STRUCTURE_QUEUE_CAPACITY * std::mem::size_of::<GraphUpdate>();
        assert!(
            footprint <= 4 * MIB,
            "structure queue is {footprint} bytes ({STRUCTURE_QUEUE_CAPACITY} x {}), budget 4 MiB",
            std::mem::size_of::<GraphUpdate>()
        );
    }

    /// The plan is bigger now that the graph holds 128 nodes; it is boxed, so
    /// its size costs one allocation, not one per queue slot.
    #[test]
    fn the_exec_plan_stays_within_its_budget() {
        let size = std::mem::size_of::<ExecPlan>();
        assert!(size <= 64 * 1024, "ExecPlan is {size} bytes, budget 64 KiB");
    }

    /// F-060 D1/D3: control clips carry a heap anchor list, so a 128-clip
    /// table is kilobytes — never the ~70 KiB a fixed 512-anchor array would
    /// make it.
    #[test]
    fn control_clip_tables_stay_small() {
        let clip = std::mem::size_of::<RtControlClip>();
        assert!(clip <= 64, "RtControlClip is {clip} bytes, budget 64");
        let table = std::mem::size_of::<ControlClipTable>();
        assert!(
            table <= 16 * 1024,
            "ControlClipTable is {table} bytes, budget 16 KiB"
        );
        let curve = std::mem::size_of::<RtAutomation>();
        assert!(curve <= 48, "RtAutomation is {curve} bytes, budget 48");
    }
}
