//! Fixed-block processing dispatch: bridge between the cpal callback and the mixer.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use rtrb::Consumer;

use crate::midi_output::{MidiOutKind, MidiOutTap};
use crate::realtime::atomic::AtomicF32;
use crate::realtime::automation::MAX_AUTO_TRACKS;
use crate::realtime::capture::CaptureTap;
use crate::realtime::commands::{EngineCommand, NoteEvent, SequencerCommand};
use crate::realtime::context::ProcessContext;
use crate::realtime::events::RtEvent;
use crate::realtime::graph::{GraphLevels, GraphUpdate, NO_EDGE, RtGraph, TIMELINE_IN};
use crate::realtime::metronome::Metronome;
use crate::realtime::sequencer::{RtCtrl, Sequencer, SequencerSink};
use crate::realtime::voice::RecycledNode;

/// Routes sequencer output (notes + controllers) into the live graph.
///
/// A single adapter rather than two closures: both event kinds must reach the
/// **same** `&mut RtGraph`, and two closures capturing it would borrow it
/// mutably twice (P0, spec `roll-multiclip.md` D14).
struct GraphSink<'a> {
    graph: &'a mut RtGraph,
    /// F-058: hardware MIDI output, fed from the same scheduled events — the
    /// graph and the wire must never disagree about what a track played.
    midi_out: &'a mut MidiOutTap,
}

impl SequencerSink for GraphSink<'_> {
    fn note(&mut self, track: usize, channel: u8, event: NoteEvent) {
        self.graph.track_note(track, event);
        self.midi_out.note(track, channel, event);
    }

    fn ctrl(&mut self, track: usize, ctrl: RtCtrl) {
        self.graph.track_ctrl(track, ctrl);
        self.midi_out.ctrl(track, ctrl);
    }

    fn clock(&mut self, _tick: f64) {
        self.midi_out.clock();
    }
}

/// Engine → UI state feedback handle: a set of atomics shared with [`BlockRunner`].
///
/// `BlockRunner` writes at every block boundary; [`crate::engine::AudioEngine`]
/// holds a clone for the UI to read.
#[derive(Clone)]
pub struct Feedback {
    /// Peak level of the master output in the most recent block, both
    /// channels collapsed (kept for single-value readers; the transport
    /// meter reads `level_l` / `level_r`).
    pub level: Arc<AtomicF32>,
    /// Master output peak of the left channel in the most recent block.
    pub level_l: Arc<AtomicF32>,
    /// Master output peak of the right channel in the most recent block.
    pub level_r: Arc<AtomicF32>,
    /// Playback position (samples since the stream started).
    pub position: Arc<AtomicU64>,
    /// Sequencer's current step index.
    pub step: Arc<AtomicU32>,
    /// Sequencer transport state.
    pub playing: Arc<AtomicBool>,
    /// Sequencer musical position (ticks, accumulated from the play start).
    pub position_ticks: Arc<AtomicF32>,
    /// Effective transport BPM of the most recent block (U3b: reflects a
    /// tempo-curve override, so the UI can show that automation is driving
    /// the clock). Equals the base BPM when no curve covers the playhead.
    pub bpm: Arc<AtomicF32>,
    /// Per-track post-fader peak levels (fixed capacity
    /// [`crate::realtime::MAX_MIDI_TRACKS`], unconfigured tracks always 0).
    pub track_levels: [Arc<AtomicF32>; crate::realtime::MAX_MIDI_TRACKS],
}

impl Feedback {
    /// All-zero initial value. **Not RT-safe**; call before starting the audio stream.
    pub fn new() -> Self {
        Self {
            level: Arc::new(AtomicF32::new(0.0)),
            level_l: Arc::new(AtomicF32::new(0.0)),
            level_r: Arc::new(AtomicF32::new(0.0)),
            position: Arc::new(AtomicU64::new(0)),
            step: Arc::new(AtomicU32::new(0)),
            playing: Arc::new(AtomicBool::new(false)),
            position_ticks: Arc::new(AtomicF32::new(0.0)),
            bpm: Arc::new(AtomicF32::new(120.0)),
            track_levels: std::array::from_fn(|_| Arc::new(AtomicF32::new(0.0))),
        }
    }
}

impl Default for Feedback {
    fn default() -> Self {
        Self::new()
    }
}

/// Splits the arbitrarily long interleaved buffer handed over by the host
/// (cpal) into fixed blocks for the node graph to execute, then interleaves
/// and writes back. Instances are constructed before the audio stream starts,
/// then moved into the audio callback thread,
/// exclusively owning the audio thread for their lifetime.
///
/// Execution order for each fixed block (`run_next_block`):
/// 1. At the **block boundary**, consume all pending commands (return
///    immediately if the queue is empty);
/// 2. Apply structure updates (swap plans / attach-detach nodes, recycling via
///    the receipt queue);
/// 3. Automation tracks are evaluated (only while playing) at the block's
///    start position — before scheduling, so a tempo curve governs the block
///    it was sampled for and node parameters are current when the block runs;
/// 4. The sequencer schedules on the sample clock; due note events fan out
///    along the graph's MIDI routing table;
/// 5. The node graph processes one block in precompiled topological order
///    (sum inputs → process in place);
/// 6. Report peak level, playback position, sequencer step, transport state
///    and the effective BPM (atomics).
pub struct BlockRunner {
    fixed_block: usize,
    out_channels: usize,
    sample_rate: f32,
    graph: RtGraph,
    /// Heap-allocated: with per-track clip tables (timeline T2) the struct is
    /// ~200 KB, far too large for the main thread's stack as a plain field
    /// (`AudioEngine::start` would overflow the 1 MB default). Constructed
    /// once on a non-real-time thread; the audio callback only dereferences.
    sequencer: Box<Sequencer>,
    scratch_pos: usize,
    commands: Consumer<EngineCommand>,
    structure: Consumer<GraphUpdate>,
    recycle: rtrb::Producer<RecycledNode>,
    /// Displaced audio clip tables wait here for control-thread
    /// deallocation (U6 D4). Pushed by this thread, drained by
    /// [`crate::engine::AudioEngine`] — the tables are **moved**, never
    /// dropped on the audio thread.
    audio_trash: rtrb::Producer<crate::realtime::audio_track::AudioClipTable>,
    /// A table that did not fit the trash queue last block (queue full);
    /// retried every block before new traffic. Only reachable if the
    /// control thread stops draining for ~64 updates.
    audio_trash_pending: Option<crate::realtime::audio_track::AudioClipTable>,
    /// Displaced MIDI clip tables (D15 revision): same protocol as
    /// `audio_trash` — pushed here by the audio thread, drained and dropped by
    /// [`crate::engine::AudioEngine`]. The boxes own heap allocations, so
    /// dropping them here would deallocate on the real-time thread.
    midi_trash: rtrb::Producer<Box<crate::realtime::sequencer::MidiClipTable>>,
    /// Parked MIDI table that did not fit the trash queue last block.
    midi_trash_pending: Option<Box<crate::realtime::sequencer::MidiClipTable>>,
    /// Displaced control clip tables (F-041 M10): the table itself owns no
    /// heap, but its box does, so it follows the same recycle protocol.
    control_trash: rtrb::Producer<Box<crate::realtime::sequencer::ControlClipTable>>,
    /// Parked control table that did not fit the trash queue last block.
    control_trash_pending: Option<Box<crate::realtime::sequencer::ControlClipTable>>,
    /// Transport metronome (spec `recording.md` D1–D5): synthesized after the
    /// graph has run, so it never becomes a node, never enters automation and
    /// never shows up in the master peak meter. Disabled until the UI sends
    /// `SetMetronome`; the offline export engine never does (D2).
    metronome: Metronome,
    /// Pre-allocated mono click buffer, one block long: `run_next_block` fills
    /// it and [`BlockRunner::sample_at`] adds it to both output channels.
    click: Vec<f32>,
    /// Capture tap (spec `recording.md` D6/D7): while enabled, live input
    /// events are stamped with the transport position and queued back to the
    /// control thread. Off by default; the offline export engine never turns
    /// it on.
    capture: CaptureTap,
    /// Hardware MIDI output tap (F-058): pushes the scheduled events into a
    /// lock-free ring. Disabled (no producer) when the engine has no hub.
    midi_out: MidiOutTap,
    feedback: Feedback,
    played_samples: u64,
}

impl BlockRunner {
    /// Constructs. **Not RT-safe** (allocates buffers); must be called before
    /// starting the audio stream.
    // All parameters are queue endpoints/handles wired once at startup; little
    // benefit from bundling them.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        fixed_block: usize,
        out_channels: usize,
        sample_rate: f32,
        graph: RtGraph,
        sequencer: Sequencer,
        commands: Consumer<EngineCommand>,
        structure: Consumer<GraphUpdate>,
        recycle: rtrb::Producer<RecycledNode>,
        audio_trash: rtrb::Producer<crate::realtime::audio_track::AudioClipTable>,
        midi_trash: rtrb::Producer<Box<crate::realtime::sequencer::MidiClipTable>>,
        control_trash: rtrb::Producer<Box<crate::realtime::sequencer::ControlClipTable>>,
        capture: CaptureTap,
        midi_out: MidiOutTap,
        feedback: Feedback,
    ) -> Self {
        Self {
            fixed_block: fixed_block.max(1),
            out_channels: out_channels.max(1),
            sample_rate: if sample_rate > 0.0 {
                sample_rate
            } else {
                48_000.0
            },
            graph,
            sequencer: Box::new(sequencer),
            scratch_pos: 0,
            commands,
            structure,
            recycle,
            audio_trash,
            audio_trash_pending: None,
            midi_trash,
            midi_trash_pending: None,
            control_trash,
            control_trash_pending: None,
            metronome: Metronome::new(sample_rate),
            click: vec![0.0; fixed_block.max(1)],
            capture,
            midi_out,
            feedback,
            played_samples: 0,
        }
    }

    /// Renders the interleaved output buffer provided by the host. **RT-safe**
    /// (called directly from the cpal data callback).
    ///
    /// Channel mapping: the source is stereo (L/R); output channels 0/1 take
    /// L/R, remaining channels are silent;
    /// mono output takes L.
    pub fn render_interleaved(&mut self, out: &mut [f32]) {
        for frame in out.chunks_mut(self.out_channels) {
            if self.scratch_pos >= self.graph_block_len() {
                self.run_next_block();
            }
            let left = self.sample_at(0, self.scratch_pos);
            let right = self.sample_at(1, self.scratch_pos);
            for (ch, slot) in frame.iter_mut().enumerate() {
                *slot = match ch {
                    0 => left,
                    1 => right,
                    _ => 0.0,
                };
            }
            self.scratch_pos += 1;
        }
    }

    /// Active length of the current master buffer.
    fn graph_block_len(&self) -> usize {
        self.graph
            .master_channel(0)
            .map_or(0, |channel| channel.len())
    }

    /// Executes one fixed block. Should only be called within [`BlockRunner::render_interleaved`].
    fn run_next_block(&mut self) {
        // 1. Block boundary: consume all pending structure updates and
        //    commands (lock-free queues, return immediately if empty; swapping
        //    graphs is zero-allocation). Structure runs **first**: a command
        //    queued in the same batch (e.g. `SetNodeParam`, or F-069's base
        //    capture) must see the topology it was written for, not the plan
        //    being replaced.
        while let Ok(update) = self.structure.pop() {
            match update {
                GraphUpdate::SetAudioClips { node_id, clips } => {
                    // U6: displaced (or unconsumed) tables go to the trash
                    // queue — a move, never a drop on this thread.
                    if let Some(trashed) = self.graph.set_audio_clips(node_id, clips) {
                        self.trash_audio_clips(trashed);
                    }
                }
                GraphUpdate::SetMidiClips { track, clips } => {
                    // D15 revision: the sequencer's displaced table owns
                    // `Vec`s — move it to the trash queue, never drop it here.
                    if let Some(trashed) = self.sequencer.set_track_clips(track, clips) {
                        self.trash_midi_clips(trashed);
                    }
                }
                GraphUpdate::SetControlClips { index, clips } => {
                    // F-041 M10: the box owns the allocation even though the
                    // table is `Copy`; recycle it instead of dropping it.
                    if let Some(trashed) = self.sequencer.set_control_clips(index, clips) {
                        self.trash_control_clips(trashed);
                    }
                }
                topology => self.graph.apply_update(topology, &mut self.recycle),
            }
        }
        while let Ok(cmd) = self.commands.pop() {
            self.apply_command(cmd);
        }

        // 2. Automation evaluation (only while playing) **before** the
        //    sequencer advances (U3b D4): a tempo curve must be sampled at the
        //    block's *start* position so the block it governs actually runs at
        //    the sampled rate — evaluating afterwards would always spend one
        //    block at the stale tempo. Note events are scheduled with the
        //    effective BPM in the same step.
        let position_before = self.sequencer.position_ticks();
        if self.sequencer.is_playing() {
            self.evaluate_automation(position_before);
        }

        // 3. This block's context, assembled **after** automation evaluation
        //    so the tick-domain fields (U6) reflect any tempo curve governing
        //    this block: `song_ticks` is the block's start position, the tick
        //    step matches what `advance()` will use, and `transport_active`
        //    silences timeline audio clips while stopped (a frozen position
        //    would otherwise replay the same frames every block).
        let frames = self.fixed_block;
        let ctx = ProcessContext {
            sample_rate: self.sample_rate,
            frames,
            playback_sample_pos: self.played_samples,
            song_ticks: position_before,
            transport_dt_ticks: self.sequencer.transport_dt_ticks(frames),
            transport_active: self.sequencer.is_transport_active(),
            // U11 D2: audio maps ticks↔seconds at the **base** tempo, never
            // the tempo curve — so `effective_bpm` (driving dt_ticks) and
            // `sec_per_tick` are intentionally different sources.
            sec_per_tick: self.sequencer.base_sec_per_tick(),
        };

        // 4. Sequencer scheduling: due note events fan out along the graph's
        //    MIDI routing table to the target instrument nodes (block-boundary
        //    precision). Split field borrows so sequencer and graph can be
        //    mutable at the same time.
        let Self {
            sequencer,
            graph,
            midi_out,
            ..
        } = self;
        sequencer.advance(&ctx, &mut GraphSink { graph, midi_out });

        // 5. The node graph processes one block (topological order: sum inputs → process in place → master output).
        let levels: GraphLevels = self.graph.process_block(&ctx);

        // 5a. Bake taps (R7/R8): events / control values produced *inside* the
        // graph carry the block's transport position. Notes only for R7 —
        // controllers shape a performance but are not part of the take.
        let bake_ticks = self.sequencer.position_ticks();
        for index in 0..self.graph.baked_note_len() {
            let Some((event, tracks)) = self.graph.baked_note(index) else {
                continue;
            };
            if let RtEvent::Note(note) = event {
                // F-060 T3/D16: this mask is keyed by **MIDI** track, not by
                // control track. It used to read `MAX_AUTO_TRACKS.min(16)`,
                // which was harmless only while both limits were 16.
                for track in 0..crate::realtime::MAX_MIDI_TRACKS {
                    if tracks & (1u32 << track) != 0 {
                        self.capture.note(bake_ticks, note, Some(track));
                    }
                }
            }
        }
        for index in 0..self.graph.baked_control_len() {
            let Some((value, tracks)) = self.graph.baked_control(index) else {
                continue;
            };
            for track in 0..MAX_AUTO_TRACKS {
                if tracks & (1u32 << track) != 0 {
                    self.capture.control(bake_ticks, value, track);
                }
            }
        }
        self.graph.clear_baked();

        // 5b. Metronome (spec `recording.md` D1): beat tracking and the click
        // buffer, filled **after** the graph so the click stays outside it.
        // `tick` also owns the beat tracker, which is why it must see the
        // post-advance position. Met M5b: the cached meter segment is
        // re-anchored first so a mid-block meter change clicks on the new
        // segment's first beat.
        self.sequencer.sync_meter_segment();
        {
            let Self {
                metronome,
                sequencer,
                click,
                ..
            } = self;
            metronome.tick(sequencer, click);
        }

        // 6. State feedback.
        self.feedback.level.store(levels.master);
        self.feedback.level_l.store(levels.master_lr[0]);
        self.feedback.level_r.store(levels.master_lr[1]);
        for (slot, value) in self.feedback.track_levels.iter().zip(levels.tracks) {
            slot.store(value);
        }
        self.feedback
            .position
            .store(self.played_samples, Ordering::Relaxed);
        self.feedback
            .step
            .store(self.sequencer.step_index() as u32, Ordering::Relaxed);
        self.feedback
            .playing
            .store(self.sequencer.is_playing(), Ordering::Relaxed);
        self.feedback
            .position_ticks
            .store(self.sequencer.position_ticks() as f32);
        self.feedback.bpm.store(self.sequencer.effective_bpm());

        self.played_samples += frames as u64;
        self.scratch_pos = 0;
    }

    /// Samples and applies all control tracks' clips at `position_ticks`: the
    /// first clip covering the transport position delivers its curve value
    /// (D17: nothing is delivered outside any clip span); the delivery
    /// endpoint is determined by the graph's routing table.
    ///
    /// U3b: a route into the Timeline In sentinel steers the **transport
    /// clock** (tempo override) instead of a node parameter; the override is
    /// cleared first, so a gap between tempo clips drops back to the base BPM
    /// rather than freezing at the last value (D3). Everything is collected
    /// into fixed-size buffers before delivery to keep the sequencer and
    /// graph borrows apart — no allocation (RT rule 1).
    /// RT-safe.
    fn evaluate_automation(&mut self, position_ticks: f64) {
        let Self {
            sequencer, graph, ..
        } = self;
        sequencer.clear_bpm_override();
        let mut tempo: Option<f32> = None;
        let mut node_values = [(0usize, 0.0f32); MAX_AUTO_TRACKS];
        let mut node_count = 0usize;
        // F-069: tracks with a curve at this position deliver; the rest are
        // gaps and return to their manual value below.
        let mut covered = [false; MAX_AUTO_TRACKS];
        for (index, clips) in sequencer.control_clips().iter().enumerate() {
            for clip in clips {
                if let Some(value) = clip.value_at_absolute(position_ticks) {
                    if let Some(flag) = covered.get_mut(index) {
                        *flag = true;
                    }
                    match graph.auto_route(index) {
                        // spec `curve-map.md` D4: the normalized curve becomes
                        // BPM through the route's own map, so a tempo curve and
                        // a cutoff curve are the same shape on different axes.
                        Some(route) if route.slot == TIMELINE_IN => {
                            tempo = Some(route.map.map(value));
                        }
                        Some(route) if route.slot != NO_EDGE => {
                            node_values[node_count] = (index, value);
                            node_count += 1;
                        }
                        _ => {}
                    }
                    break;
                }
            }
        }
        for &(index, value) in &node_values[..node_count] {
            graph.auto_deliver(index, value);
        }
        // F-069 D3/D6: a gap restores the route's manual value instead of
        // freezing at the last automated one (the tempo path already drops
        // back to the base BPM through `clear_bpm_override` above).
        for (index, is_covered) in covered.iter().enumerate() {
            if !is_covered {
                graph.auto_restore(index);
            }
        }
        if let Some(bpm) = tempo {
            sequencer.set_bpm_override(bpm);
        }
    }

    /// Forwards a displaced audio clip table to the trash queue (U6 D4).
    ///
    /// If the queue is momentarily full the table parks in
    /// `audio_trash_pending` and is retried first at the next call — a full
    /// queue never drops anything on this thread. The park slot itself is
    /// single: the only producer of tables is the UI thread, which is also
    /// the only drainer, so 64 slots plus one park cannot all be occupied
    /// while the producer still runs. Should that invariant ever break,
    /// the older parked table is `mem::forget`-ed (a bounded leak) rather
    /// than deallocated here — the RT rule forbids the latter outright.
    /// RT-safe.
    fn trash_audio_clips(&mut self, table: crate::realtime::audio_track::AudioClipTable) {
        // Retry last block's parked table first (the queue may have room now).
        if let Some(parked) = self.audio_trash_pending.take()
            && let Err(rtrb::PushError::Full(parked)) = self.audio_trash.push(parked)
        {
            self.audio_trash_pending = Some(parked);
        }
        if let Err(rtrb::PushError::Full(table)) = self.audio_trash.push(table)
            && let Some(parked) = self.audio_trash_pending.replace(table)
        {
            std::mem::forget(parked);
        }
    }

    /// Forwards a displaced MIDI clip table to the trash queue (D15 revision).
    ///
    /// Same protocol as [`Self::trash_audio_clips`]: park on a full queue and
    /// retry next block; never deallocate here (the tables own `Vec`s).
    /// RT-safe.
    fn trash_midi_clips(&mut self, table: Box<crate::realtime::sequencer::MidiClipTable>) {
        if let Some(parked) = self.midi_trash_pending.take()
            && let Err(rtrb::PushError::Full(parked)) = self.midi_trash.push(parked)
        {
            self.midi_trash_pending = Some(parked);
        }
        if let Err(rtrb::PushError::Full(table)) = self.midi_trash.push(table)
            && let Some(parked) = self.midi_trash_pending.replace(table)
        {
            std::mem::forget(parked);
        }
    }

    /// Forwards a displaced control clip table to its trash queue (F-041 M10).
    /// Same park-and-retry protocol as [`Self::trash_midi_clips`]. RT-safe.
    fn trash_control_clips(&mut self, table: Box<crate::realtime::sequencer::ControlClipTable>) {
        if let Some(parked) = self.control_trash_pending.take()
            && let Err(rtrb::PushError::Full(parked)) = self.control_trash.push(parked)
        {
            self.control_trash_pending = Some(parked);
        }
        if let Err(rtrb::PushError::Full(table)) = self.control_trash.push(table)
            && let Some(parked) = self.control_trash_pending.replace(table)
        {
            std::mem::forget(parked);
        }
    }

    /// Applies one control command at the block boundary.
    fn apply_command(&mut self, cmd: EngineCommand) {
        match cmd {
            EngineCommand::SetParam { id, value } => {
                // Unrecognized parameters are silently dropped (the sender is
                // responsible for sending only valid parameters).
                let _ = self.graph.master_set_param(id, value);
            }
            EngineCommand::SetTrackParam { track, id, value } => {
                self.graph.track_set_param(track, id, value);
            }
            EngineCommand::SetNodeParam { node_id, id, value } => {
                self.graph.node_set_param(node_id, id, value);
            }
            EngineCommand::Note { track, event } => {
                // Capture first: the transport position is read *before* the
                // event is delivered, so a recording and playback of the same
                // event share one block-quantized timestamp.
                let ticks = self.sequencer.position_ticks();
                self.graph.track_note(track, event);
                self.capture.note(ticks, event, Some(track));
            }
            EngineCommand::NoteAtNode { node_id, event } => {
                // G6: virtual-keyboard route — the addressed instrument only.
                // Captured like `Note`: the tap records *what was played*, and
                // the UI decides which track the take lands on.
                let ticks = self.sequencer.position_ticks();
                let _ = self.graph.node_note(node_id, event);
                self.capture.note(ticks, event, None);
            }
            EngineCommand::CtrlAtNode { node_id, ctrl } => {
                // R3: hardware CC / pitch bend reaches the addressed instrument
                // only. Controllers are not captured — a take records notes;
                // automation recording is a separate feature.
                let _ = self.graph.node_ctrl(node_id, ctrl);
            }
            EngineCommand::Ctrl { track, ctrl } => {
                // R6 D31: a device wired into a track input drives the track's
                // routed instruments, so its controllers follow the same path.
                // Not captured (R6 records notes; curve baking is R8).
                let _ = self.graph.track_ctrl(track, ctrl);
            }
            EngineCommand::SetMidiBake { node_id, tracks } => {
                self.graph.set_midi_bake(node_id, tracks);
            }
            EngineCommand::SetCtrlBake { node_id, tracks } => {
                self.graph.set_ctrl_bake(node_id, tracks);
            }
            EngineCommand::ClearBakes => self.graph.clear_bakes(),
            EngineCommand::SetCapture(enabled) => self.capture.configure(enabled),
            EngineCommand::Sequencer(cmd) => self.apply_sequencer_command(cmd),
            EngineCommand::Panic => {
                // Panic = silence, not stop: the transport keeps running and
                // every parameter is left alone. Pending sequencer offs are
                // released first (by pitch), then the graph sweeps the rest.
                self.release_pending_notes();
                self.graph.panic();
                self.midi_out.all_notes_off();
            }
        }
    }

    /// Releases the sequencer's taken pending notes **by note number**
    /// (pitch-matched release; see [`Sequencer::take_pending_offs`]). RT-safe.
    fn release_pending_notes(&mut self) {
        for (track, slots) in self.sequencer.take_pending_offs().into_iter().enumerate() {
            for (_, note, channel) in slots.into_iter().flatten() {
                self.graph.track_note(track, NoteEvent::Off { note });
                // F-058: the same pitch-matched release goes to the hardware,
                // otherwise a stopped note rings on the device.
                self.midi_out.note(track, channel, NoteEvent::Off { note });
            }
        }
    }

    fn apply_sequencer_command(&mut self, cmd: SequencerCommand) {
        match cmd {
            SequencerCommand::Play => {
                // F-058 D8: a run from the top is `Start`; resuming mid-song
                // is `Continue` — slaved gear distinguishes the two.
                let from_top = self.sequencer.position_ticks() <= f64::EPSILON;
                // Release the previous run's still-pending notes **by pitch**
                // (see `take_pending_offs`) *before* `play()` clears the table —
                // release after the call and there is nothing left to release.
                self.release_pending_notes();
                self.sequencer.play();
                self.midi_out.transport(if from_top {
                    MidiOutKind::Start
                } else {
                    MidiOutKind::Continue
                });
                // The click re-anchors to the play position: starting exactly
                // on a beat fires that beat (the bar-one downbeat), a resume
                // mid-beat waits for the next one.
                self.metronome.resync(&self.sequencer);
                // Then a blanket off for the built-in chain — clearing manual
                // notes that may still be held, avoiding overlap with sequencer
                // voices. A blanket `Off { note: 0 }` alone never reaches a
                // pitch-matching plugin, which is why the pass above exists.
                self.graph.note_off_all();
            }
            SequencerCommand::Stop => {
                // Same pitch-matched release as Play, and for the same reason:
                // it has to run before `stop()` empties the pending table.
                self.release_pending_notes();
                self.sequencer.stop();
                self.midi_out.transport(MidiOutKind::Stop);
                self.midi_out.all_notes_off();
                self.metronome.resync(&self.sequencer);
                self.graph.note_off_all();
                // F-069: Stop rewinds to zero — put the automated parameters
                // where tick 0 wants them now, not on the next Play block.
                self.evaluate_automation(self.sequencer.position_ticks());
            }
            SequencerCommand::Pause => {
                // U1: the position stays (resume via Play); sounding notes
                // still fall silent — same release semantics as Stop.
                self.release_pending_notes();
                self.sequencer.pause();
                self.midi_out.transport(MidiOutKind::Stop);
                self.midi_out.all_notes_off();
                self.metronome.resync(&self.sequencer);
                self.graph.note_off_all();
            }
            SequencerCommand::Seek(ticks) => {
                // U1: nothing scheduled relative to the old position may
                // fire at the new one (the sequencer clears its pending
                // offs); sounding notes release like a transport jump. As
                // with Stop, the release has to come before the clear.
                self.release_pending_notes();
                self.sequencer.seek(ticks);
                // A seek silently lands wherever the user clicked: the beat
                // it happened to cross must not click.
                self.metronome.resync(&self.sequencer);
                self.graph.note_off_all();
                // F-069: evaluate once at the landing point so a stopped
                // transport shows (and sounds) that position's automation —
                // the "Home leaves the gain at the song-end value" report.
                self.evaluate_automation(self.sequencer.position_ticks());
            }
            SequencerCommand::SetLoopRange {
                start_ticks,
                end_ticks,
            } => {
                self.sequencer.set_loop_range(start_ticks, end_ticks);
            }
            SequencerCommand::SetAuditionRange {
                start_ticks,
                end_ticks,
            } => {
                self.sequencer.set_audition_range(start_ticks, end_ticks);
            }
            SequencerCommand::SetBpm(bpm) => self.sequencer.set_bpm(bpm),
            SequencerCommand::SetTimeSignature {
                numerator,
                denominator,
            } => self.sequencer.set_time_signature(numerator, denominator),
            SequencerCommand::SetMeterMarkers { count, segs } => {
                self.sequencer.set_meter_markers(count, segs);
                // A meter change re-anchors the click on the new segment's
                // first beat (Met M5b).
                self.metronome.resync(&self.sequencer);
            }
            SequencerCommand::SetMidiTrackCount(count) => {
                self.sequencer.set_track_count(count);
            }
            SequencerCommand::SetRecordMute(bits) => {
                self.sequencer.set_record_mute(bits);
            }
            SequencerCommand::SetMetronome { enabled, gain } => {
                self.metronome.configure(enabled, gain);
            }
            SequencerCommand::SetArrangementFloor(floor) => {
                self.sequencer.set_arrangement_floor(floor);
            }
        }
    }

    /// Reads the sample at `(channel, position)` from the master buffer;
    /// out-of-range is always silent (no panic).
    ///
    /// The metronome click is added here, on top of the graph output and
    /// outside the master bus (`spec/recording.md` D1): muting, effects and
    /// automation cannot silence it, and the peak meter (computed inside the
    /// graph) does not include it.
    fn sample_at(&self, ch: usize, pos: usize) -> f32 {
        let program = self
            .graph
            .master_channel(ch)
            .and_then(|c| c.get(pos))
            .copied()
            .unwrap_or(0.0);
        program + self.click.get(pos).copied().unwrap_or(0.0)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use rtrb::Producer;

    use super::{BlockRunner, Feedback};
    use crate::realtime::automation::{RtAutoPoint, RtAutomation, RtControlClip};
    use crate::realtime::buffer::AudioBuffer;
    use crate::realtime::commands::{
        EngineCommand, NoteEvent, ParamId, SequencerCommand, command_channel,
    };
    use crate::realtime::context::ProcessContext;
    use crate::realtime::graph::{GraphCompiler, GraphUpdate};
    use crate::realtime::map::MapSpec;
    use crate::realtime::processor::Processor;
    use crate::realtime::sequencer::{
        RtMidiClip, RtNote, Sequencer, TICKS_PER_BAR, TICKS_PER_QUARTER, TICKS_PER_STEP,
        empty_midi_clip_table,
    };
    use crate::testing::count_positive_crossings;

    const SR: f32 = 44_100.0;

    /// Test harness: returns (runner, command sender, structure update sender,
    /// feedback handle, graph compiler) with a **disabled** MIDI-out tap.
    fn make_runner(
        fixed_block: usize,
        out_channels: usize,
    ) -> (
        BlockRunner,
        Producer<EngineCommand>,
        Producer<GraphUpdate>,
        Feedback,
        GraphCompiler,
    ) {
        let (runner, tx, graph_tx, feedback, compiler) = build_runner(
            fixed_block,
            out_channels,
            crate::midi_output::MidiOutTap::disabled(),
        );
        (runner, tx, graph_tx, feedback, compiler)
    }

    /// Same harness, but the runner writes into a real MIDI-out ring: returns
    /// the consumer so a test can assert what would have gone out on the wire.
    #[allow(clippy::type_complexity)]
    fn make_runner_with_midi_out(
        fixed_block: usize,
        out_channels: usize,
    ) -> (
        BlockRunner,
        Producer<EngineCommand>,
        Producer<GraphUpdate>,
        Feedback,
        GraphCompiler,
        rtrb::Consumer<crate::midi_output::MidiOutEvent>,
        std::sync::Arc<std::sync::atomic::AtomicU32>,
    ) {
        let (producer, consumer) = rtrb::RingBuffer::new(256);
        let enabled = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0xFFFF));
        let tap = crate::midi_output::MidiOutTap::new(
            producer,
            enabled.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        );
        let (runner, tx, graph_tx, feedback, compiler) =
            build_runner(fixed_block, out_channels, tap);
        (runner, tx, graph_tx, feedback, compiler, consumer, enabled)
    }

    fn build_runner(
        fixed_block: usize,
        out_channels: usize,
        midi_out: crate::midi_output::MidiOutTap,
    ) -> (
        BlockRunner,
        Producer<EngineCommand>,
        Producer<GraphUpdate>,
        Feedback,
        GraphCompiler,
    ) {
        let (tx, rx) = command_channel(64);
        let (graph_tx, graph_rx) = crate::realtime::voice::structure_channel();
        let (_recycle_tx, _recycle_rx) = crate::realtime::voice::recycle_channel();
        let (audio_trash_tx, audio_trash_rx) =
            crate::realtime::audio_track::audio_clip_trash_channel();
        drop(audio_trash_rx);
        let (midi_trash_tx, midi_trash_rx) = crate::realtime::sequencer::midi_clip_trash_channel();
        drop(midi_trash_rx);
        let (control_trash_tx, control_trash_rx) =
            crate::realtime::sequencer::control_clip_trash_channel();
        drop(control_trash_rx);
        let (compiler, graph) = GraphCompiler::default_graph(SR, fixed_block);
        let feedback = Feedback::new();
        let sequencer = Sequencer::new(SR);
        let runner = BlockRunner::new(
            fixed_block,
            out_channels,
            SR,
            graph,
            sequencer,
            rx,
            graph_rx,
            _recycle_tx,
            audio_trash_tx,
            midi_trash_tx,
            control_trash_tx,
            crate::realtime::capture::CaptureTap::detached(),
            midi_out,
            feedback.clone(),
        );
        (runner, tx, graph_tx, feedback, compiler)
    }

    /// Fires an A4 note on track 0 (queue consumed at the next block boundary).
    fn note_on_69(tx: &mut Producer<EngineCommand>) {
        tx.push(EngineCommand::Note {
            track: 0,
            event: NoteEvent::On {
                note: 69,
                velocity: 1.0,
            },
        })
        .expect("queue not full");
    }

    #[test]
    fn phase_continuity_across_arbitrary_host_blocks() {
        let (mut runner, mut tx, _voice_tx, _feedback, _compiler) = make_runner(128, 2);
        note_on_69(&mut tx);
        // Render about 1 second with host buffers not divisible by the fixed
        // block (377), verifying block splitting does not break phase.
        let total_frames = 44_100usize;
        let mut interleaved = vec![0.0f32; total_frames * 2];
        let mut rendered = 0;
        while rendered < total_frames {
            let n = 377.min(total_frames - rendered);
            runner.render_interleaved(&mut interleaved[rendered * 2..(rendered + n) * 2]);
            rendered += n;
        }
        let left: Vec<f32> = interleaved.iter().copied().step_by(2).collect();
        let crossings = count_positive_crossings(&left);
        assert!(
            (crossings as i64 - 440).abs() <= 2,
            "crossings = {crossings}"
        );
    }

    #[test]
    fn channels_beyond_two_are_silent() {
        let (mut runner, mut tx, _voice_tx, _feedback, _compiler) = make_runner(128, 4);
        note_on_69(&mut tx);
        let mut out = vec![7.0f32; 256 * 4]; // pre-filled non-zero, verifying it is overwritten/zeroed
        runner.render_interleaved(&mut out);

        let frame = |i: usize| (out[i * 4], out[i * 4 + 1], out[i * 4 + 2], out[i * 4 + 3]);
        let (l, r, c2, c3) = frame(10);
        assert!(
            c2.abs() < 1e-12 && c3.abs() < 1e-12,
            "extra channels must be silent"
        );
        assert!(
            (l - r).abs() < 1e-9,
            "L/R content should match for a mono source"
        );
        assert!(
            l.abs() > 0.01 || out.iter().any(|s| s.abs() > 0.01),
            "there should be non-silent output"
        );
    }

    #[test]
    fn mono_output_takes_left_channel() {
        let (mut runner, mut tx, _voice_tx, _feedback, _compiler) = make_runner(128, 1);
        note_on_69(&mut tx);
        let mut out = vec![0.0f32; 256];
        runner.render_interleaved(&mut out);
        assert!(
            out.iter().any(|s| s.abs() > 0.01),
            "there should be non-silent output"
        );
    }

    #[test]
    fn command_takes_effect_at_block_boundary() {
        let (mut runner, mut tx, _voice_tx, _feedback, _compiler) = make_runner(128, 2);
        note_on_69(&mut tx);
        let half_frames = 11_025usize; // 0.25 s
        let mut out = vec![0.0f32; 44_100 * 2];

        runner.render_interleaved(&mut out[..half_frames * 2]);
        tx.push(EngineCommand::SetTrackParam {
            track: 0,
            id: ParamId::OscFrequency,
            value: 880.0,
        })
        .expect("queue not full");
        runner.render_interleaved(&mut out[half_frames * 2..]);

        // Second half (0.75 s) should be 880 Hz → 660 positive zero crossings
        // (±4 for transition-block error).
        let second_half: Vec<f32> = out[half_frames * 2..].iter().copied().step_by(2).collect();
        let crossings = count_positive_crossings(&second_half);
        assert!(
            (crossings as f64 - 660.0).abs() <= 4.0,
            "crossings = {crossings}"
        );
    }

    #[test]
    fn reports_level_position_and_transport() {
        let (mut runner, mut tx, _voice_tx, feedback, _compiler) = make_runner(128, 2);
        note_on_69(&mut tx);
        let mut out = vec![0.0f32; 300 * 2];
        runner.render_interleaved(&mut out);

        // 300 frames → consumes 3 blocks; position is the start of the block
        // currently being buffered (block 3 = 256).
        assert_eq!(feedback.position.load(Ordering::Relaxed), 256);
        assert!(
            feedback.level.load() > 0.0,
            "peak level must be positive when signal is output"
        );
        assert!(
            feedback.track_levels[0].load() > 0.0,
            "track 0 level must be positive"
        );
    }

    #[test]
    fn note_off_fades_stream_to_silence() {
        let (mut runner, mut tx, _voice_tx, feedback, _compiler) = make_runner(128, 2);
        note_on_69(&mut tx);
        let mut out = vec![0.0f32; 22_050 * 2];
        runner.render_interleaved(&mut out); // 0.5 s sustain

        tx.push(EngineCommand::Note {
            track: 0,
            event: NoteEvent::Off { note: 69 },
        })
        .expect("queue not full");
        runner.render_interleaved(&mut out); // release 0.2 s + margin

        assert!(
            feedback.level.load() < 0.02,
            "output should decay to silence after NoteOff, got {}",
            feedback.level.load()
        );
    }

    #[test]
    fn silent_until_first_note() {
        let (mut runner, _tx, _voice_tx, feedback, _compiler) = make_runner(128, 2);
        let mut out = vec![0.0f32; 1024 * 2];
        runner.render_interleaved(&mut out);
        assert!(
            feedback.level.load() < 1e-9,
            "should be silent when no note is triggered"
        );
    }

    /// G6 (spec `plugin-gui.md` §8): `NoteAtNode` reaches exactly the
    /// addressed instrument — not the track's MIDI fan-out targets.
    #[test]
    fn note_at_node_reaches_only_the_addressed_instrument() {
        let (mut runner, mut tx, _voice_tx, feedback, compiler) = make_runner(128, 2);
        let node = compiler
            .track_voice_node_id(1)
            .expect("track 1 should carry an instrument node");
        tx.push(EngineCommand::NoteAtNode {
            node_id: node,
            event: NoteEvent::On {
                note: 69,
                velocity: 1.0,
            },
        })
        .expect("queue not full");
        let mut out = vec![0.0f32; 512 * 2];
        runner.render_interleaved(&mut out);

        assert!(
            feedback.track_levels[1].load() > 0.0,
            "the addressed instrument (track 1) should sound"
        );
        assert!(
            feedback.track_levels[0].load() < 1e-9,
            "the track table must not be involved"
        );
    }

    /// G6: an unknown node id is silently dropped (no panic, no audio).
    #[test]
    fn note_at_unknown_node_is_a_dropped_no_op() {
        let (mut runner, mut tx, _voice_tx, feedback, _compiler) = make_runner(128, 2);
        tx.push(EngineCommand::NoteAtNode {
            node_id: 9999,
            event: NoteEvent::On {
                note: 69,
                velocity: 1.0,
            },
        })
        .expect("queue not full");
        let mut out = vec![0.0f32; 512 * 2];
        runner.render_interleaved(&mut out);
        assert!(feedback.level.load() < 1e-9, "no node should sound");
    }

    /// Sequencer end-to-end: command queue sends pattern and transport →
    /// synthesizer sounds → state feedback.
    /// Enqueues a one-clip table for a track: notes at `positions` (16th-note
    /// grid), one bar loop, one bar span.
    fn send_track_clips(tx: &mut Producer<GraphUpdate>, track: usize, notes: &[(u32, u8)]) {
        let mut clip = RtMidiClip {
            span_ticks: TICKS_PER_BAR,
            length_ticks: TICKS_PER_BAR,
            ..RtMidiClip::default()
        };
        for (start, note) in notes {
            clip.push(RtNote {
                start_ticks: *start,
                length_ticks: TICKS_PER_STEP,
                note: *note,
                channel: 0,
                velocity: 100,
            });
        }
        let mut clips = empty_midi_clip_table();
        clips[0] = clip;
        tx.push(GraphUpdate::SetMidiClips {
            track,
            clips: Box::new(clips),
        })
        .expect("queue not full");
    }

    /// F-058: what the sequencer schedules for a track also reaches the
    /// hardware ring, with the clip's channel intact, and stop mirrors its
    /// release plus a blanket all-notes-off.
    #[test]
    fn midi_out_mirrors_scheduled_notes_and_transport() {
        use crate::midi_output::MidiOutKind;

        let (mut runner, mut tx, mut structure_tx, _feedback, _compiler, mut midi_rx, _enabled) =
            make_runner_with_midi_out(128, 2);

        // One note on channel 3 — the wire must carry 0x93, not 0x90.
        let mut clip = RtMidiClip {
            span_ticks: TICKS_PER_BAR,
            length_ticks: TICKS_PER_BAR,
            ..RtMidiClip::default()
        };
        clip.push(RtNote {
            start_ticks: 0,
            length_ticks: TICKS_PER_STEP,
            note: 60,
            channel: 3,
            velocity: 100,
        });
        let mut clips = empty_midi_clip_table();
        clips[0] = clip;
        structure_tx
            .push(GraphUpdate::SetMidiClips {
                track: 0,
                clips: Box::new(clips),
            })
            .expect("queue not full");
        let _ = &mut tx;

        let mut send = |cmd: SequencerCommand| {
            runner_side_tx(&mut tx, cmd);
        };
        send(SequencerCommand::SetBpm(120.0));
        send(SequencerCommand::Play);

        let mut out = vec![0.0f32; 512];
        runner.render_interleaved(&mut out);

        let mut seen = Vec::new();
        while let Ok(event) = midi_rx.pop() {
            seen.push(event);
        }
        assert!(
            seen.iter()
                .any(|e| e.kind == MidiOutKind::Start && e.is_global()),
            "a run from the top must send Start: {seen:?}"
        );
        assert!(
            seen.iter().any(|e| e.track == 0
                && e.channel == 3
                && e.kind
                    == MidiOutKind::NoteOn {
                        note: 60,
                        velocity: 100
                    }),
            "the scheduled note must reach the wire on its own channel: {seen:?}"
        );

        runner_side_tx(&mut tx, SequencerCommand::Stop);
        runner.render_interleaved(&mut out);
        let mut after = Vec::new();
        while let Ok(event) = midi_rx.pop() {
            after.push(event);
        }
        assert!(
            after.iter().any(|e| e.kind == MidiOutKind::Stop),
            "stop must reach the hardware: {after:?}"
        );
        assert!(
            after.iter().any(|e| e.kind == MidiOutKind::AllNotesOff),
            "stop must flush the ports: {after:?}"
        );
        assert!(
            after
                .iter()
                .any(|e| e.channel == 3 && e.kind == MidiOutKind::NoteOff { note: 60 }),
            "the pending note must be released by pitch on its own channel: {after:?}"
        );
    }

    /// `SequencerCommand` needs the engine's command queue, which the harness
    /// hands out as a producer.
    fn runner_side_tx(tx: &mut Producer<EngineCommand>, cmd: SequencerCommand) {
        tx.push(EngineCommand::Sequencer(cmd))
            .expect("queue not full");
    }

    #[test]
    fn sequencer_drives_synth_through_command_queue() {
        let (mut runner, mut tx, mut structure_tx, feedback, _compiler) = make_runner(128, 2);

        // Clip: track 0 fires A4 at ticks 0/48/96; BPM 240.
        send_track_clips(&mut structure_tx, 0, &[(0, 69), (48, 69), (96, 69)]);
        tx.push(EngineCommand::Sequencer(SequencerCommand::SetBpm(240.0)))
            .expect("queue not full");
        tx.push(EngineCommand::Sequencer(SequencerCommand::Play))
            .expect("queue not full");

        let mut out = vec![0.0f32; 44_100]; // 1 s, mono is fine
        runner.render_interleaved(&mut out);

        assert!(
            feedback.playing.load(Ordering::Relaxed),
            "should be playing"
        );
        // Verify the audio content directly (the level atomic only reflects the
        // last block; the end may coincide with a new note attacking from zero
        // phase, making it a poor "is it sounding" criterion).
        let audio_peak = out.iter().fold(0.0f32, |a, s| a.max(s.abs()));
        assert!(
            audio_peak > 0.05,
            "there should be audible output after the sequencer fires, peak {audio_peak}"
        );

        // Stop → transport state feedback flips to false.
        tx.push(EngineCommand::Sequencer(SequencerCommand::Stop))
            .expect("queue not full");
        runner.render_interleaved(&mut out);
        assert!(
            !feedback.playing.load(Ordering::Relaxed),
            "should no longer be playing after stopping"
        );
        assert!(feedback.step.load(Ordering::Relaxed) < 16);
    }

    #[test]
    fn silent_when_sequencer_not_playing() {
        let (mut runner, _tx, mut structure_tx, feedback, _compiler) = make_runner(128, 2);
        send_track_clips(&mut structure_tx, 0, &[(0, 60)]);
        let mut out = vec![0.0f32; 22_050];
        runner.render_interleaved(&mut out);
        assert!(
            feedback.level.load() < 1e-9,
            "the sequencer should not sound when play is not pressed"
        );
    }

    #[test]
    fn automation_drives_mixer_gain_during_playback() {
        let (mut runner, mut tx, mut structure_tx, feedback, mut compiler) = make_runner(128, 2);
        // Gain curve: tick 0 = 1.0 → tick = one quarter note = 0.0
        // (120 BPM / 44.1 kHz ≈ 0.5 s).
        // Control track 0 (one clip covering bar 1, loop one bar) connects to
        // the global mixer's channel 0 gain (addressed by node_id; P5f D18:
        // track 0's chain feeds mixer channel 0 in the default graph).
        let mixer_id = compiler
            .node_id_of_kind(crate::realtime::NodeKind::Mixer)
            .expect("global mixer node_id should exist");
        let mut curve = RtAutomation {
            enabled: true,
            ..RtAutomation::default()
        };
        curve.push(RtAutoPoint {
            tick: 0,
            value: 1.0,
        });
        curve.push(RtAutoPoint {
            tick: TICKS_PER_QUARTER,
            value: 0.0,
        });
        let mut clips = std::array::from_fn(|_| RtControlClip::default());
        clips[0] = RtControlClip {
            start_ticks: 0,
            span_ticks: TICKS_PER_BAR,
            length_ticks: TICKS_PER_BAR,
            curve,
            ..RtControlClip::default()
        };
        structure_tx
            .push(GraphUpdate::SetControlClips {
                index: 0,
                clips: Box::new(clips),
            })
            .expect("structure queue not full");
        let update = compiler
            .set_auto_route(0, mixer_id, ParamId::MixerGain(0), MapSpec::UNIT)
            .expect("automation routing should succeed");
        structure_tx.push(update).expect("structure queue not full");
        tx.push(EngineCommand::Sequencer(SequencerCommand::Play))
            .expect("queue not full");
        // Note: Play clears manual notes, so note events must be enqueued after Play.
        note_on_69(&mut tx);

        let mut chunk = vec![0.0f32; 4410 * 2]; // 0.1 s
        let mut early_max = 0.0f32;
        for _ in 0..2 {
            runner.render_interleaved(&mut chunk);
            early_max = early_max.max(feedback.level.load());
        }
        assert!(
            early_max > 0.3,
            "gain ≈ 1 near the automation start, level should be large: {early_max}"
        );

        // Skip the middle 0.3 s (curve decay segment); afterwards the gain has reached zero.
        for _ in 0..3 {
            runner.render_interleaved(&mut chunk);
        }
        let mut late_max = 0.0f32;
        for _ in 0..5 {
            runner.render_interleaved(&mut chunk);
            late_max = late_max.max(feedback.level.load());
        }
        assert!(
            late_max < 0.02,
            "after 0.5 s the automation gain reaches zero, level should be near-silent: {late_max}"
        );
    }

    /// F-069: a stopped transport must show tick 0's automation, not the
    /// value the curve ended on. The probe is a manual note (audition) played
    /// while stopped: the transport is not running, so only a restored gain
    /// can make it audible.
    #[test]
    fn stopping_restores_the_automated_gain_at_the_top() {
        let (mut runner, mut tx, mut structure_tx, feedback, mut compiler) = make_runner(128, 2);
        let mixer_id = compiler
            .node_id_of_kind(crate::realtime::NodeKind::Mixer)
            .expect("global mixer node_id should exist");
        // Gain curve: tick 0 = 1.0 → one quarter note = 0.0.
        let mut curve = RtAutomation {
            enabled: true,
            ..RtAutomation::default()
        };
        curve.push(RtAutoPoint {
            tick: 0,
            value: 1.0,
        });
        curve.push(RtAutoPoint {
            tick: TICKS_PER_QUARTER,
            value: 0.0,
        });
        let mut clips = std::array::from_fn(|_| RtControlClip::default());
        clips[0] = RtControlClip {
            start_ticks: 0,
            span_ticks: TICKS_PER_BAR,
            length_ticks: TICKS_PER_BAR,
            curve,
            ..RtControlClip::default()
        };
        structure_tx
            .push(GraphUpdate::SetControlClips {
                index: 0,
                clips: Box::new(clips),
            })
            .expect("structure queue not full");
        let update = compiler
            .set_auto_route(0, mixer_id, ParamId::MixerGain(0), MapSpec::UNIT)
            .expect("automation routing should succeed");
        structure_tx.push(update).expect("structure queue not full");

        tx.push(EngineCommand::Sequencer(SequencerCommand::Play))
            .expect("queue not full");
        note_on_69(&mut tx);
        let mut chunk = vec![0.0f32; 4410 * 2]; // 0.1 s
        for _ in 0..5 {
            runner.render_interleaved(&mut chunk);
        }
        assert!(
            feedback.level.load() < 0.02,
            "the curve should have closed the gain by now"
        );

        // Stop rewinds to 0 — the gain must be back at the curve's start.
        tx.push(EngineCommand::Sequencer(SequencerCommand::Stop))
            .expect("queue not full");
        runner.render_interleaved(&mut chunk);
        // Audition note: the transport is stopped, so this is the only sound.
        note_on_69(&mut tx);
        let mut restored = 0.0f32;
        for _ in 0..2 {
            runner.render_interleaved(&mut chunk);
            restored = restored.max(feedback.level.load());
        }
        assert!(
            restored > 0.2,
            "a stopped transport must restore the tick-0 gain, level {restored}"
        );
    }

    /// F-069: a paused seek into a stretch no curve covers returns the param to
    /// its manual value (here: 1.0, written through `SetNodeParam` before the
    /// curve took over) instead of freezing at the curve's last value.
    #[test]
    fn a_paused_seek_into_a_gap_restores_the_manual_gain() {
        let (mut runner, mut tx, mut structure_tx, feedback, mut compiler) = make_runner(128, 2);
        let mixer_id = compiler
            .node_id_of_kind(crate::realtime::NodeKind::Mixer)
            .expect("global mixer node_id should exist");
        let mut curve = RtAutomation {
            enabled: true,
            ..RtAutomation::default()
        };
        curve.push(RtAutoPoint {
            tick: 0,
            value: 1.0,
        });
        curve.push(RtAutoPoint {
            tick: TICKS_PER_QUARTER,
            value: 0.0,
        });
        // One bar of curve, then nothing: a seek past `TICKS_PER_BAR` lands in
        // the gap.
        let mut clips = std::array::from_fn(|_| RtControlClip::default());
        clips[0] = RtControlClip {
            start_ticks: 0,
            span_ticks: TICKS_PER_BAR,
            length_ticks: TICKS_PER_BAR,
            curve,
            ..RtControlClip::default()
        };
        structure_tx
            .push(GraphUpdate::SetControlClips {
                index: 0,
                clips: Box::new(clips),
            })
            .expect("structure queue not full");
        let update = compiler
            .set_auto_route(0, mixer_id, ParamId::MixerGain(0), MapSpec::UNIT)
            .expect("automation routing should succeed");
        structure_tx.push(update).expect("structure queue not full");
        let mut chunk = vec![0.0f32; 4410 * 2];
        // Install the route first: commands are drained *before* structure
        // updates in one block, so a base written in the same batch would miss
        // a route that does not exist yet.
        runner.render_interleaved(&mut chunk);
        // The manual value the gap should restore (F-069 D4 captures it).
        tx.push(EngineCommand::SetNodeParam {
            node_id: mixer_id,
            id: ParamId::MixerGain(0),
            value: 1.0,
        })
        .expect("queue not full");
        runner.render_interleaved(&mut chunk);

        tx.push(EngineCommand::Sequencer(SequencerCommand::Play))
            .expect("queue not full");
        note_on_69(&mut tx);
        for _ in 0..5 {
            runner.render_interleaved(&mut chunk);
        }
        assert!(
            feedback.level.load() < 0.02,
            "the curve should have closed the gain by now"
        );

        // Pause (keeps the position and stops evaluating), then seek into the
        // gap: the seek-time evaluation must restore the manual value.
        tx.push(EngineCommand::Sequencer(SequencerCommand::Pause))
            .expect("queue not full");
        runner.render_interleaved(&mut chunk);
        tx.push(EngineCommand::Sequencer(SequencerCommand::Seek(f64::from(
            TICKS_PER_BAR * 3,
        ))))
        .expect("queue not full");
        runner.render_interleaved(&mut chunk);
        note_on_69(&mut tx);
        let mut restored = 0.0f32;
        for _ in 0..2 {
            runner.render_interleaved(&mut chunk);
            restored = restored.max(feedback.level.load());
        }
        assert!(
            restored > 0.2,
            "a gap must restore the manual gain, level {restored}"
        );
    }

    /// Test external sound source: writes the last received plugin parameter
    /// value into the buffer as a DC level, making it easy to observe whether
    /// parameter bridging works.
    struct ParamEcho {
        value: f32,
    }

    impl Processor for ParamEcho {
        fn process(&mut self, _ctx: &ProcessContext, buffer: &mut AudioBuffer) {
            for ch in 0..buffer.channels() {
                if let Some(channel) = buffer.channel_mut(ch) {
                    channel.fill(self.value);
                }
            }
        }

        fn set_param(&mut self, id: ParamId, value: f32) -> bool {
            if let ParamId::PluginParam(_) = id {
                self.value = value;
                true
            } else {
                false
            }
        }

        fn note_event(&mut self, _event: NoteEvent) -> bool {
            true
        }
    }

    #[test]
    fn voice_swap_and_automation_bridge_to_plugin_params() {
        let (mut runner, mut tx, mut structure_tx, feedback, mut compiler) = make_runner(128, 2);

        // 1. Swap in the external sound source (simulating a CLAP instrument
        // node): initial parameter 0 → silence.
        let (update, _id) = match compiler.set_voice(0, Box::new(ParamEcho { value: 0.0 })) {
            Ok(pair) => pair,
            Err(_) => panic!("swap in external sound source"),
        };
        structure_tx.push(update).expect("structure queue not full");
        let mut chunk = vec![0.0f32; 1024 * 2];
        runner.render_interleaved(&mut chunk);
        assert!(
            feedback.track_levels[0].load() < 1e-6,
            "external source with parameter 0 should output silence"
        );

        // 2. Write the plugin parameter via the command queue → external voice level follows.
        tx.push(EngineCommand::SetTrackParam {
            track: 0,
            id: ParamId::PluginParam(1),
            value: 0.5,
        })
        .expect("queue not full");
        runner.render_interleaved(&mut chunk);
        // metering point = track chain end (delay, dry pass-through; P5f
        // removed the per-track strip) → level = parameter × 1.0.
        assert!(
            (feedback.track_levels[0].load() - 0.5).abs() < 0.01,
            "plugin parameter 0.5 should read 0.5 at the chain end, got {}",
            feedback.track_levels[0].load()
        );

        // 3. Automation bridging: the curve drives PluginParam (0 → 1 over one
        //    bar), automation track 0 connects to track 0's sound source
        //    (ParamEcho, node_id is the ID newly assigned after the swap)'s
        //    plugin parameter 1.
        let voice_id = compiler
            .track_voice_node_id(0)
            .expect("there should be a node_id after the swap");
        let mut curve = RtAutomation {
            enabled: true,
            ..RtAutomation::default()
        };
        curve.push(RtAutoPoint {
            tick: 0,
            value: 0.0,
        });
        curve.push(RtAutoPoint {
            tick: TICKS_PER_BAR,
            value: 1.0,
        });
        let mut clips = std::array::from_fn(|_| RtControlClip::default());
        clips[0] = RtControlClip {
            start_ticks: 0,
            span_ticks: TICKS_PER_BAR,
            length_ticks: TICKS_PER_BAR,
            curve,
            ..RtControlClip::default()
        };
        structure_tx
            .push(GraphUpdate::SetControlClips {
                index: 0,
                clips: Box::new(clips),
            })
            .expect("structure queue not full");
        let update = compiler
            .set_auto_route(0, voice_id, ParamId::PluginParam(1), MapSpec::UNIT)
            .expect("automation routing should succeed");
        structure_tx.push(update).expect("structure queue not full");
        tx.push(EngineCommand::Sequencer(SequencerCommand::Play))
            .expect("queue not full");

        // Loop one bar @120BPM/44.1kHz = 88.2k samples ≈ 2 s.
        // First 5 blocks probe the ramp start, the middle is
        // discarded, and the tail probes the ramp end.
        let mut early = 0.0f32;
        for _ in 0..5 {
            runner.render_interleaved(&mut chunk);
            early = early.max(feedback.track_levels[0].load());
        }
        for _ in 0..77 {
            runner.render_interleaved(&mut chunk);
        }
        let mut late = 0.0f32;
        for _ in 0..5 {
            runner.render_interleaved(&mut chunk);
            late = late.max(feedback.track_levels[0].load());
        }
        assert!(
            late > 0.5 && early < 0.2,
            "automation should drive the plugin parameter ramp (including 0.8 track gain): early={early}, late={late}"
        );

        // 4. Switch back to the built-in sound source: the built-in
        // synthesizer has no notes → silence.
        let update = compiler
            .activate_builtin_voice(0)
            .expect("switch back to built-in sound source");
        structure_tx.push(update).expect("structure queue not full");
        tx.push(EngineCommand::Sequencer(SequencerCommand::Stop))
            .expect("queue not full");
        runner.render_interleaved(&mut chunk);
        assert!(
            feedback.track_levels[0].load() < 1e-6,
            "should be silent when switched back to the built-in source with no notes"
        );
    }

    #[test]
    fn tracks_play_in_parallel() {
        let (mut runner, mut tx, _voice_tx, feedback, _compiler) = make_runner(128, 2);
        // Two tracks fire different notes simultaneously: both track levels should be positive.
        for (track, note) in [(0usize, 60u8), (1usize, 67u8)] {
            tx.push(EngineCommand::Note {
                track,
                event: NoteEvent::On {
                    note,
                    velocity: 1.0,
                },
            })
            .expect("queue not full");
        }
        let mut out = vec![0.0f32; 4096 * 2];
        runner.render_interleaved(&mut out);
        assert!(
            feedback.track_levels[0].load() > 0.0,
            "track 0 should have a level"
        );
        assert!(
            feedback.track_levels[1].load() > 0.0,
            "track 1 should have a level"
        );
        assert!(
            feedback.track_levels[2].load() < 1e-9 && feedback.track_levels[3].load() < 1e-9,
            "unused tracks must be silent"
        );
    }

    /// The tempo axis the transport actually spans (spec `curve-map.md` D2);
    /// curves store normalized values and this is what turns them into BPM.
    const TEMPO: MapSpec = MapSpec::log(20.0, 300.0);

    /// Builds a flat tempo curve control clip for U3b tests. `bpm` is the
    /// audible tempo; the anchor itself is stored normalized.
    fn tempo_clip(start: u32, span: u32, bpm: f32) -> RtControlClip {
        let bpm = TEMPO.unmap(bpm);
        let mut curve = RtAutomation {
            enabled: true,
            ..RtAutomation::default()
        };
        curve.push(RtAutoPoint {
            tick: 0,
            value: bpm,
        });
        curve.push(RtAutoPoint {
            tick: span,
            value: bpm,
        });
        RtControlClip {
            start_ticks: start,
            span_ticks: span,
            length_ticks: span,
            curve,
            ..RtControlClip::default()
        }
    }

    /// U3b D4: a tempo curve sampled at the block start governs that same
    /// block — at 240 BPM the transport covers twice the ticks per block, and
    /// the UI-side `feedback.bpm` reports the effective value.
    #[test]
    fn tempo_curve_overrides_the_transport_clock() {
        let (mut runner, mut tx, mut structure_tx, feedback, mut compiler) = make_runner(128, 2);
        let mut clips = std::array::from_fn(|_| RtControlClip::default());
        clips[0] = tempo_clip(0, TICKS_PER_BAR, 240.0);
        structure_tx
            .push(GraphUpdate::SetControlClips {
                index: 0,
                clips: Box::new(clips),
            })
            .expect("structure queue not full");
        let update = compiler
            .set_timeline_in_route(0, TEMPO)
            .expect("tempo routing should succeed");
        structure_tx.push(update).expect("structure queue not full");
        tx.push(EngineCommand::Sequencer(SequencerCommand::Play))
            .expect("queue not full");

        // 100 blocks × 128 frames. At the base 120 BPM that is half the ticks
        // the 240 BPM curve produces; derive both from the tick maths so the
        // assertion does not depend on the harness sample rate.
        let mut out = vec![0.0f32; 128 * 100 * 2];
        runner.render_interleaved(&mut out);

        let bpm = feedback.bpm.load();
        assert!(
            (bpm - 240.0).abs() < 0.5,
            "effective BPM should be the curve value, got {bpm}"
        );
        let ticks_per_frame = |bpm: f32| bpm / 60.0 * TICKS_PER_QUARTER as f32 / SR;
        let expected = 100.0 * 128.0 * ticks_per_frame(240.0);
        let pos = feedback.position_ticks.load();
        assert!(
            (pos - expected).abs() <= 12.0,
            "transport should advance at the curve rate: expected {expected}, position = {pos}"
        );
        assert!(
            pos > 1.8 * 100.0 * 128.0 * ticks_per_frame(120.0),
            "the curve must roughly double the base advance, position = {pos}"
        );
    }

    /// U3b D3: the override is rebuilt every block, so a gap between tempo
    /// clips drops the transport back to the base BPM instead of freezing at
    /// the last curve value.
    #[test]
    fn tempo_curve_gap_falls_back_to_base() {
        let (mut runner, mut tx, mut structure_tx, feedback, mut compiler) = make_runner(128, 2);
        // Bar 1 at 240 BPM, silence (no clip) during bar 2, bar 3 at 240 again.
        let mut clips = std::array::from_fn(|_| RtControlClip::default());
        clips[0] = tempo_clip(0, TICKS_PER_BAR, 240.0);
        clips[1] = tempo_clip(2 * TICKS_PER_BAR, TICKS_PER_BAR, 240.0);
        structure_tx
            .push(GraphUpdate::SetControlClips {
                index: 0,
                clips: Box::new(clips),
            })
            .expect("structure queue not full");
        let update = compiler
            .set_timeline_in_route(0, TEMPO)
            .expect("tempo routing should succeed");
        structure_tx.push(update).expect("structure queue not full");
        tx.push(EngineCommand::Sequencer(SequencerCommand::Play))
            .expect("queue not full");

        // 450 blocks: bar 1 at 240 BPM takes ~375 blocks, the remaining ~75
        // blocks land in the gap at 120 BPM.
        let mut out = vec![0.0f32; 128 * 450 * 2];
        runner.render_interleaved(&mut out);

        let pos = feedback.position_ticks.load();
        assert!(
            pos > TICKS_PER_BAR as f32 && pos < (2 * TICKS_PER_BAR) as f32,
            "the playhead should sit in the gap, position = {pos}"
        );
        let bpm = feedback.bpm.load();
        assert!(
            (bpm - 120.0).abs() < 0.5,
            "a tempo gap must fall back to the base BPM, got {bpm}"
        );
    }

    /// U3b: with no tempo cable the transport behaves exactly as before (pure
    /// addition, zero regression) — and dropping the route restores the base.
    #[test]
    fn no_tempo_route_keeps_the_base_bpm() {
        let (mut runner, mut tx, mut structure_tx, feedback, mut compiler) = make_runner(128, 2);
        let mut clips = std::array::from_fn(|_| RtControlClip::default());
        clips[0] = tempo_clip(0, TICKS_PER_BAR, 240.0);
        structure_tx
            .push(GraphUpdate::SetControlClips {
                index: 0,
                clips: Box::new(clips),
            })
            .expect("structure queue not full");
        tx.push(EngineCommand::Sequencer(SequencerCommand::Play))
            .expect("queue not full");

        let mut out = vec![0.0f32; 128 * 50 * 2];
        runner.render_interleaved(&mut out);
        let bpm = feedback.bpm.load();
        assert!(
            (bpm - 120.0).abs() < 0.5,
            "an unrouted curve must not touch the clock, got {bpm}"
        );

        // Cable the track to the conductor, then cut it: the override applies
        // while cabled and disappears on disconnect.
        let update = compiler
            .set_timeline_in_route(0, TEMPO)
            .expect("tempo routing should succeed");
        structure_tx.push(update).expect("structure queue not full");
        runner.render_interleaved(&mut out);
        let cabled = feedback.bpm.load();
        assert!(
            (cabled - 240.0).abs() < 0.5,
            "cabled curve should drive the clock, got {cabled}"
        );

        let update = compiler
            .clear_auto_route(0)
            .expect("clearing the route should succeed");
        structure_tx.push(update).expect("structure queue not full");
        runner.render_interleaved(&mut out);
        let cut = feedback.bpm.load();
        assert!(
            (cut - 120.0).abs() < 0.5,
            "cutting the cable restores the base BPM, got {cut}"
        );
    }
}
