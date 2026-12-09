//! Timeline clip scheduling (audio thread side, block-boundary sample clock,
//! multi-track) — timeline spec T2 (D14-D16).
//!
//! The scheduling model is **pure window scanning**: the sequencer only keeps
//! a musical position (in ticks) and the per-track clip tables; each block
//! schedules in one pass all note occurrences falling due within the absolute
//! tick window `[t0, t1)`. Clips are placed at absolute positions
//! (`start_ticks`), stay audible for `span_ticks`, and their note content
//! repeats every `loop_ticks` within the span (D14 tiling semantics — the
//! UI presents one period for now).
//!
//! BPM changes only affect future rates (the position is counted in ticks, so
//! the musical position is naturally preserved); no incremental clock
//! bookkeeping is kept.
//!
//! Arrangement end (D16): the latest clip end rounded up to a bar; playback
//! stops automatically when the transport reaches it (pending note offs keep
//! draining so the last notes release naturally). An empty arrangement
//! (no clips at all) is unbounded and free-runs. An active song loop (U1)
//! suppresses the auto-stop: the transport wraps from the loop end back to
//! the loop start forever, and a block that straddles the wrap point
//! schedules both segments of itself.
//!
//! Transport semantics (U1): `play` resumes from the current position,
//! `stop` rewinds to zero, `pause` keeps the position, `seek` moves it.

use crate::realtime::MAX_MIDI_TRACKS;
use crate::realtime::automation::{MAX_AUTO_TRACKS, RtControlClip};
use crate::realtime::commands::{MAX_METER_SEGS, MeterSeg, NoteEvent};
use crate::realtime::context::ProcessContext;

/// Note time base: ticks per quarter note.
///
/// The engine crate deliberately does **not** depend on `glitcherz-model` (the
/// audio thread must stay independent of the document layer), so this mirrors
/// `glitcherz_model::TICKS_PER_QUARTER`. The workspace test
/// `glitcherz-ui/tests/tick_base_consistency.rs` locks the two in step — 960
/// PPQ is the Standard MIDI File convention and divides evenly for 1/64
/// triplets.
pub const TICKS_PER_QUARTER: u32 = 960;

/// Ticks per step (a sixteenth note).
pub const TICKS_PER_STEP: u32 = TICKS_PER_QUARTER / 4;

/// Ticks per bar in **4/4** — the default clip span/loop length and the
/// fallback meter. The live bar length is [`Sequencer::bar_ticks`] (U3a).
pub const TICKS_PER_BAR: u32 = TICKS_PER_STEP * 16;

/// Largest beats-per-bar the engine accepts (`TimeSignature`'s mirror).
pub const MAX_TIME_SIGNATURE_NUMERATOR: u8 = 16;

/// Lowest transport BPM (mirrors the UI's `BPM_RANGE`; U3b keeps the tempo
/// curve inside the same bounds so a curve can never demand a rate the
/// transport itself would reject).
pub const MIN_BPM: f32 = 20.0;
/// Highest transport BPM.
pub const MAX_BPM: f32 = 300.0;

/// Bar length in ticks for a meter: `TICKS_PER_QUARTER × 4 / denominator ×
/// numerator`.
///
/// Mirrors `glitcherz_model::TimeSignature::ticks_per_bar` (the engine crate
/// cannot depend on the model); `tick_base_consistency.rs` keeps the two
/// formulas in step. Both fields are clamped: a malformed value must never
/// yield a zero-length bar (that would make `div_ceil` panic-free but every
/// arrangement end zero).
pub fn ticks_per_bar_of(numerator: u8, denominator: u8) -> u32 {
    let numerator = u32::from(numerator.clamp(1, MAX_TIME_SIGNATURE_NUMERATOR));
    let denominator = u32::from(denominator.clamp(1, 32).next_power_of_two().min(32));
    TICKS_PER_QUARTER * 4 / denominator * numerator
}

/// Ticks per beat (one denominator note) for `denominator`: 4/4 → 960,
/// 6/8 → 480, 12/16 → 240.
///
/// Kept beside [`ticks_per_bar_of`] so both derive from the same denominator
/// clamp — the metronome (`spec/recording.md` D5) must not invent a second
/// rounding rule.
pub fn ticks_per_beat_of(denominator: u8) -> u32 {
    let denominator = u32::from(denominator.clamp(1, 32).next_power_of_two().min(32));
    (TICKS_PER_QUARTER * 4 / denominator).max(1)
}

/// Lowest note-on velocity (a note-off; silence).
pub const MIN_VELOCITY: u8 = 1;

/// Maximum number of clips per track (D15 revision 2026-10-28; mirrors
/// `glitcherz_model::MAX_CLIPS_PER_TRACK`).
///
/// 128 since F-041 M10 (2026-11-12): both clip tables now travel as
/// `Box<[...]>` payloads, so the structure queue stores pointers rather than
/// full tables. A control table at this size would otherwise dwarf the queue's
/// one-time pre-allocation; the audio thread recycles the box through its
/// trash channel instead of dropping it.
pub const MAX_TRACK_CLIPS: usize = 128;

/// One control track's clip table (D15 revision 2026-10-28).
///
/// Unlike [`MidiClipTable`] this owns **no heap** — every curve is a
/// fixed-capacity `Copy` array. It still travels as a `Box` payload on the
/// structure queue (F-041 M10: at 128 clips a table is too large to copy
/// through the queue), and the displaced box is recycled through the control
/// trash channel so the audio thread never deallocates it.
pub type ControlClipTable = [RtControlClip; MAX_TRACK_CLIPS];

/// Trash-queue capacity for displaced MIDI clip tables (D15 revision,
/// 2026-10-28). The control thread drains it every UI frame; 64 slots absorb
/// an edit storm before updates start parking.
pub const MIDI_CLIP_TRASH_CAPACITY: usize = 64;

/// Creates the MIDI-clip trash channel pair (D15 revision): the producer end
/// goes to the block runner (the audio thread pushes displaced tables), the
/// consumer end to the engine (the control thread drains and drops them).
/// **Not RT-safe**; call only before the stream starts.
pub fn midi_clip_trash_channel() -> (
    rtrb::Producer<Box<MidiClipTable>>,
    rtrb::Consumer<Box<MidiClipTable>>,
) {
    rtrb::RingBuffer::new(MIDI_CLIP_TRASH_CAPACITY)
}

/// Creates the control-clip trash channel pair (F-041 M10): same protocol as
/// [`midi_clip_trash_channel`], but the displaced box is normally small. The
/// audio thread pushes the recycled allocation; the control thread drops it.
/// **Not RT-safe**; call only before the stream starts.
pub fn control_clip_trash_channel() -> (
    rtrb::Producer<Box<ControlClipTable>>,
    rtrb::Consumer<Box<ControlClipTable>>,
) {
    rtrb::RingBuffer::new(MIDI_CLIP_TRASH_CAPACITY)
}

/// Audio-thread-side controller kind (mirrors `glitcherz_model::CtrlKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtCtrlKind {
    /// Control change number 0..=127.
    Cc(u8),
    /// Pitch bend, value -8192..=8191 (0 = no bend).
    PitchBend,
    /// Channel (mono) aftertouch, value 0..=127.
    ChannelPressure,
    /// Polyphonic aftertouch for the given pitch, value 0..=127.
    PolyPressure(u8),
    /// Program change, value 0..=127.
    Program,
}

impl Default for RtCtrlKind {
    /// CC 0 — what a zeroed [`RtCtrl`] slot holds. `#[default]` cannot be used
    /// here: the first variant carries a payload.
    fn default() -> Self {
        Self::Cc(0)
    }
}

/// Audio-thread-side controller event (mirrors `glitcherz_model::CtrlEvent`).
///
/// A controller is an **event**, not a parameter: it must be delivered through
/// the `midi_*` channels of [`Processor`](crate::realtime::Processor), never
/// through `set_param` (spec `control-tracks.md` D3).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RtCtrl {
    /// Position within the clip (ticks, relative to the clip start).
    pub tick_ticks: u32,
    /// MIDI channel 0..=15.
    pub channel: u8,
    /// Which controller this drives.
    pub kind: RtCtrlKind,
    /// Value in the controller's own range (see [`RtCtrlKind`]).
    pub value: i32,
}

impl RtCtrl {
    /// Builds the audio-thread form from raw document values, clamping the
    /// tick range and the MIDI domains the same way [`RtNote::new`] does.
    pub fn new(tick_ticks: i64, channel: u8, kind: RtCtrlKind, value: i32) -> Self {
        Self {
            tick_ticks: tick_ticks.clamp(0, i64::from(u32::MAX)) as u32,
            channel: channel.min(15),
            kind,
            value,
        }
    }

    /// Value clamped into the 7-bit controller range.
    pub fn value_7bit(&self) -> u8 {
        self.value.clamp(0, 127) as u8
    }

    /// Value clamped into the centred 14-bit pitch-bend range.
    pub fn value_i14(&self) -> i16 {
        self.value.clamp(-8192, 8191) as i16
    }
}

/// Receives the events [`Sequencer::advance`] produces.
///
/// Notes and controllers travel side by side but must not share one enum: a
/// note carries pitch+velocity semantics, a controller carries a controller id
/// in its own domain (spec `control-tracks.md` D3). A trait — rather than two
/// closures — lets both kinds reach the graph through **one** `&mut` borrow,
/// which two closures capturing the same graph could not do.
pub trait SequencerSink {
    /// Note on/off for `track`. `channel` is the clip note's MIDI channel
    /// (0..=15): the internal graph addresses instruments by track and ignores
    /// it, but hardware MIDI output (F-058) must send it on the wire.
    fn note(&mut self, track: usize, channel: u8, event: NoteEvent);

    /// Controller event for `track` (default: dropped, so note-only sinks stay
    /// single-method implementations).
    fn ctrl(&mut self, _track: usize, _ctrl: RtCtrl) {}

    /// One MIDI clock pulse at absolute tick `tick` (F-058 D8: 24 per quarter
    /// note). Default: dropped — only the hardware output cares.
    fn clock(&mut self, _tick: f64) {}
}

/// Audio-thread-side representation of a piano-roll note (mirrors `glitcherz_model::Note`).
///
/// Unsigned ticks and a normalized velocity: the audio thread never sees the
/// signed drag intermediates, and clamping happens once at the document edge.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RtNote {
    /// Start position (in ticks, relative to the clip start).
    pub start_ticks: u32,
    /// Length (in ticks), always `>= 1`.
    pub length_ticks: u32,
    /// MIDI note number.
    pub note: u8,
    /// MIDI channel.
    pub channel: u8,
    /// Velocity, 1..=127 (MIDI wire range).
    pub velocity: u8,
}

impl RtNote {
    /// Builds the audio-thread form from raw document values, clamping the
    /// signed tick range and validating the MIDI ranges. The caller (the UI
    /// layer, which does see `glitcherz_model`) converts types; the audio thread
    /// only ever sees non-negative, in-range values.
    pub fn new(start_ticks: i64, length_ticks: i64, note: u8, channel: u8, velocity: u8) -> Self {
        Self {
            start_ticks: start_ticks.clamp(0, i64::from(u32::MAX)) as u32,
            length_ticks: length_ticks.clamp(1, i64::from(u32::MAX)) as u32,
            note: note.min(127),
            channel: channel.min(15),
            velocity: velocity.clamp(MIN_VELOCITY, 127),
        }
    }

    /// Velocity normalized to 0.0..=1.0 for the synthesizer.
    pub fn velocity_f32(&self) -> f32 {
        f32::from(self.velocity.clamp(MIN_VELOCITY, 127)) / 127.0
    }
}

/// Audio-thread-side representation of a MIDI clip placed on the arrangement
/// timeline (mirrors `glitcherz_model::MidiClip`; D15 as revised 2026-10-28).
///
/// **Ownership protocol (D15 revision)**: note and controller collections are
/// `Vec`s *owned by the control side*. A table is built on the control thread
/// (where allocation is allowed), travels through the **structure queue** (not
/// the fixed-size command queue), and is swapped in on the audio thread with
/// `mem::replace`; the displaced table travels back through the trash queue and
/// is dropped on the control thread. The audio thread only ever **reads** these
/// vectors — no allocation, no deallocation, no locks.
///
/// This is why there is no per-clip note cap any more: the old design capped
/// clips at 64 notes so a whole clip table fit in a `Copy` command slot.
#[derive(Debug, Clone, PartialEq)]
pub struct RtMidiClip {
    /// Absolute start position on the arrangement (in ticks).
    pub start_ticks: u32,
    /// Window start inside the shared content (in ticks; may be negative).
    pub source_offset: i64,
    /// How long the clip stays active (in ticks).
    pub span_ticks: u32,
    /// Content length (in ticks); a plain window goes silent past it
    /// (F-041 revision: a plain T stretch leaves the tail silent).
    pub length_ticks: u32,
    /// Explicit loop period (F-041 M10): `None` plays the window once,
    /// `Some(p)` repeats with period `p` (>= 1).
    pub loop_ticks: Option<u32>,
    /// Temporarily muted (B2): the clip keeps its span — the arrangement
    /// length does not shrink — but scheduling skips it entirely.
    pub muted: bool,
    /// Notes, relative to the content start.
    pub notes: Vec<RtNote>,
    /// Controller events, relative to the content start (P0).
    pub ctrls: Vec<RtCtrl>,
}

impl Default for RtMidiClip {
    fn default() -> Self {
        Self {
            start_ticks: 0,
            source_offset: 0,
            // span 0 = inactive: an all-default clip table is an EMPTY track
            // (the scheduler skips span-0 clips); every real clip carries its
            // own placement.
            span_ticks: 0,
            length_ticks: TICKS_PER_BAR,
            loop_ticks: None,
            muted: false,
            notes: Vec::new(),
            ctrls: Vec::new(),
        }
    }
}

impl RtMidiClip {
    /// Appends a note.
    ///
    /// **Control thread only** — this may grow the vector, which the real-time
    /// rules forbid on the audio thread.
    pub fn push(&mut self, note: RtNote) {
        self.notes.push(note);
    }

    /// Appends a controller event. **Control thread only** (see [`Self::push`]).
    pub fn push_ctrl(&mut self, ctrl: RtCtrl) {
        self.ctrls.push(ctrl);
    }

    /// Whether the clip carries no content at all.
    pub fn is_empty(&self) -> bool {
        self.notes.is_empty() && self.ctrls.is_empty()
    }
}

/// Clip table of one MIDI track: at most [`MAX_TRACK_CLIPS`] clips, indexed
/// exactly like the document's `MidiTrack::clips` order (D15).
pub type MidiClipTable = [RtMidiClip; MAX_TRACK_CLIPS];

/// An empty table (no clips — silent track).
pub fn empty_midi_clip_table() -> MidiClipTable {
    std::array::from_fn(|_| RtMidiClip::default())
}

/// Multi-track sequencer over the arrangement timeline: one global transport
/// clock (BPM / musical position), per-track clip tables and gate tails,
/// converting due events into `(MIDI track, NoteEvent)` at block boundaries on
/// the sample clock.
///
/// Control (automation) clips are independent entities parallel to MIDI
/// tracks (D7/D17): [`Sequencer`] only holds their placements and curves; the
/// delivery target is determined by the node graph's automation routing table
/// and the delivery window by the clip span — this struct knows nothing about
/// either.
///
/// The clock is counted in ticks (musical position), converted to the sample
/// clock via BPM; note offs are recorded as absolute sample positions and
/// emitted at the block boundary containing them.
///
/// Precision note: events are emitted uniformly at the **block boundary**
/// containing their moment (≤ 1 block ≈ 2.7 ms jitter @48 kHz / 128-block),
/// per-sample offsets are left for a future version.
///
/// All methods RT-safe: no allocation, no locks, no panics (`advance` events
/// are sent through a callback, never collected or heap-allocated).
/// Max simultaneously-gated note-offs tracked per MIDI track (a chord): each
/// sounding note keeps its own slot so no pending off overwrites another.
///
/// F-060 T1: 16 → 64 (1 KiB per track at 16 B a slot). The old table had no
/// overflow policy beyond "fall back to slot 0", which silently *replaced*
/// another note's off — that note then hung until the next panic / All Notes
/// Off. 64 covers any keyboard span a person can hold down; beyond that
/// [`set_pending_off`] now keeps the earliest-due offs and releases the
/// displaced note immediately instead of leaving it hanging.
pub const MAX_PENDING_OFFS_PER_TRACK: usize = 64;

pub struct Sequencer {
    sample_rate: f32,
    playing: bool,
    /// The BPM the user set (transport field). U3b splits this from
    /// [`Sequencer::bpm_override`] so a tempo curve can override it per block
    /// and cleanly fall back outside the curve (D3).
    base_bpm: f32,
    /// Per-block tempo override sampled from a Timeline In curve (U3b). `None`
    /// = no curve covers the current position, use `base_bpm`. Rebuilt every
    /// block by the block runner before `advance` (D4).
    bpm_override: Option<f32>,
    /// Ticks per bar for the document's meter (U3a). Everything that measures
    /// in bars — arrangement-end rounding, loop snapping on the control side —
    /// reads this instead of the 4/4 [`TICKS_PER_BAR`] constant. Set by
    /// `SetTimeSignature`; changing it never moves the transport.
    bar_ticks: u32,
    /// Meter numerator (beats per bar), mirrored so the metronome can mark the
    /// downbeat (`spec/recording.md` D5). Clamped like `bar_ticks`.
    numerator: u8,
    /// Meter denominator; [`ticks_per_beat_of`] turns it into the beat length.
    denominator: u8,
    /// Meter-change table (Met M5b, spec `meter-map.md` D6):
    /// `meter_segs[..meter_len]` is the whole table, ascending, segment 0 at
    /// tick 0. Fixed capacity — no allocation on the audio thread.
    meter_segs: [MeterSeg; MAX_METER_SEGS],
    /// Number of live segments (`>= 1`).
    meter_len: u8,
    /// Index of the segment cached in `bar_ticks` / `numerator` /
    /// `denominator`; advanced/rewound by `sync_meter_segment`.
    meter_index: usize,
    position_ticks: f64,
    /// Active MIDI track count (D12 dynamic tracks: sent from the control side
    /// via `SetMidiTrackCount`, scheduling only scans `0..track_count`;
    /// unconfigured tracks have default-empty clip tables).
    track_count: usize,
    /// Per-track clip tables (D15 revision: ≤ [`MAX_TRACK_CLIPS`] clips each,
    /// replaced one track at a time through the structure queue). Heap-owned:
    /// at 128 clips a table is several KB, so 16 inline tables would make every
    /// `Sequencer` move a large stack copy.
    clips: Box<[MidiClipTable]>,
    /// Per-control-track clip tables (D15/D17).
    ///
    /// **Heap-owned, and filled straight into the heap allocation**: at 128
    /// clips a table is ~8 KiB (F-060), so 16 tracks inline would be ~128 KB, and
    /// every `Sequencer` move would be a 128 KB stack copy (debug builds
    /// overflowed a 1 MB main-thread stack at startup with the older layout). Note that
    /// `Box::new([...])` is *not* enough — it materialises the whole array on
    /// the stack first and then copies it into the heap, which costs the same
    /// ~550 KB peak. Hence `Box<[T]>` built through a `Vec` (`collect`),
    /// which writes each element directly into the heap buffer.
    ///
    /// One allocation at construction, on the control thread, before the
    /// stream starts — never again. RT-safe to read and overwrite.
    control_clips: Box<[ControlClipTable]>,
    /// Arrangement end in ticks (D16: the latest clip end rounded up to a
    /// bar); `0` = unbounded (empty arrangement, free run).
    arrangement_end_ticks: u32,
    /// Arrangement-end **floor** (U7: the offline export sets it to the
    /// latest clip end across ALL track kinds — audio clips are not
    /// sequencer content, so the auto-stop would otherwise cut audio that
    /// ends past the MIDI/control arrangement end). The live engine never
    /// sets it (`0` = no floor).
    arrangement_floor_ticks: u32,
    /// Song loop range (U1). Invariant: `loop_end == 0 || loop_end >
    /// loop_start` — anything else means looping is disabled.
    loop_start_ticks: u32,
    loop_end_ticks: u32,
    /// One-shot audition range (Aud series): a clip preview that stops at
    /// `audition_end` and rewinds to `audition_start` (never wraps). While
    /// active it takes priority over the song loop. Invariant:
    /// `audition_end == 0 || audition_end > audition_start`.
    audition_start_ticks: u32,
    audition_end_ticks: u32,
    /// Per-track pending NoteOffs (absolute sample position where the length
    /// ends + note + MIDI channel), several slots per track so a chord's notes
    /// each keep their own off (a single slot orphans all but the last note).
    /// The channel rides along for hardware MIDI output (F-058): the internal
    /// graph ignores it, the wire needs it.
    pending_offs: [[Option<(u64, u8, u8)>; MAX_PENDING_OFFS_PER_TRACK]; MAX_MIDI_TRACKS],
    /// Recording monitor mute (R6 D29): bit `n` set = track `n`'s sequenced
    /// note-ons are dropped. Note-offs still fire (they were scheduled before
    /// the mask changed), so flipping the mask never leaves a hanging voice.
    record_mute: u32,
}

impl Sequencer {
    /// Falls back to 48 kHz when `sample_rate <= 0` (construction-time tolerance).
    pub fn new(sample_rate: f32) -> Self {
        Self {
            sample_rate: if sample_rate > 0.0 {
                sample_rate
            } else {
                48_000.0
            },
            playing: false,
            base_bpm: 120.0,
            bpm_override: None,
            bar_ticks: TICKS_PER_BAR,
            numerator: 4,
            denominator: 4,
            meter_segs: [MeterSeg::DEFAULT; MAX_METER_SEGS],
            meter_len: 1,
            meter_index: 0,
            position_ticks: 0.0,
            track_count: crate::realtime::DEFAULT_MIDI_TRACKS,
            // `collect` fills the heap buffer element by element (same reason
            // as `control_clips` below): no full-size stack temporary.
            clips: (0..MAX_MIDI_TRACKS)
                .map(|_| empty_midi_clip_table())
                .collect(),
            // `collect::<Box<[T]>>` fills the heap buffer element by element —
            // no full-size stack temporary (see the field docs).
            control_clips: (0..MAX_AUTO_TRACKS)
                .map(|_| std::array::from_fn(|_| RtControlClip::default()))
                .collect(),
            arrangement_end_ticks: 0,
            arrangement_floor_ticks: 0,
            loop_start_ticks: 0,
            loop_end_ticks: 0,
            audition_start_ticks: 0,
            audition_end_ticks: 0,
            pending_offs: [[None; MAX_PENDING_OFFS_PER_TRACK]; MAX_MIDI_TRACKS],
            record_mute: 0,
        }
    }

    /// Sets the recording monitor mute bitmap (R6 D29). Bit `n` drops track
    /// `n`'s sequenced note-ons. RT-safe.
    pub fn set_record_mute(&mut self, bits: u32) {
        self.record_mute = bits;
    }

    /// Whether track `n` is muted for recording monitoring (R6 D29). RT-safe.
    pub fn track_record_muted(&self, track: usize) -> bool {
        track < 32 && (self.record_mute & (1 << track)) != 0
    }

    /// Whether playing. RT-safe.
    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// Current step index (`⌊musical position / step length⌋ mod 16`, used by
    /// the UI as a coarse playhead hint).
    /// RT-safe.
    pub fn step_index(&self) -> usize {
        (self.position_ticks / f64::from(TICKS_PER_STEP)).floor() as usize % 16
    }

    /// Musical position (in ticks, accumulated from the play start). RT-safe.
    pub fn position_ticks(&self) -> f64 {
        self.position_ticks
    }

    /// Tick width of a block of `frames` samples at the current effective
    /// tempo (U6): the same step `advance()` uses, exposed so the block
    /// runner can stamp it into [`crate::realtime::context::ProcessContext`]
    /// **after** automation evaluation (a tempo curve governing this block
    /// must already be applied). RT-safe.
    pub fn transport_dt_ticks(&self, frames: usize) -> f64 {
        frames as f64 * self.ticks_per_sample()
    }

    /// Whether the transport is playing (U6: audio clips stay silent
    /// otherwise). RT-safe.
    pub fn is_transport_active(&self) -> bool {
        self.playing
    }

    /// Seconds per tick at the **base** tempo (U11 D2): audio clips map their
    /// seconds-domain trim window onto the tick grid with this and do **not**
    /// follow the tempo curve. `base_bpm` is always clamped to a sane range
    /// by [`Self::set_base_bpm`], so this never divides by zero. RT-safe.
    pub fn base_sec_per_tick(&self) -> f64 {
        60.0 / (f64::from(self.base_bpm) * f64::from(TICKS_PER_QUARTER))
    }

    /// Ticks per sample (f64 intermediate computation).
    fn ticks_per_sample(&self) -> f64 {
        // ticks/second = BPM/60 × TPQN; divide by the sample rate to get ticks/sample.
        f64::from(self.effective_bpm()) / 60.0 * f64::from(TICKS_PER_QUARTER)
            / f64::from(self.sample_rate)
    }

    /// The BPM actually in force this block (U3b D3): the curve override when
    /// one was sampled, otherwise the user's base value. Clamped to
    /// [`MIN_BPM`]..=[`MAX_BPM`]; non-finite values fall back to 120.
    /// RT-safe.
    pub fn effective_bpm(&self) -> f32 {
        let bpm = self.bpm_override.unwrap_or(self.base_bpm);
        if bpm.is_finite() {
            bpm.clamp(MIN_BPM, MAX_BPM)
        } else {
            120.0
        }
    }

    /// Sets the curve override for the current block (U3b). Values outside
    /// [`MIN_BPM`]..=[`MAX_BPM`] are clamped, non-finite values ignored.
    /// RT-safe.
    pub fn set_bpm_override(&mut self, bpm: f32) {
        if bpm.is_finite() {
            self.bpm_override = Some(bpm.clamp(MIN_BPM, MAX_BPM));
        }
    }

    /// Drops the curve override: the transport returns to the user's base BPM
    /// (U3b D3 — outside every tempo clip, and while stopped). The block
    /// runner calls this once per block before re-sampling, so a curve that
    /// stops covering the playhead cannot leave the tempo stuck at its last
    /// value. RT-safe.
    pub fn clear_bpm_override(&mut self) {
        self.bpm_override = None;
    }

    /// Play from the **current** transport position (resume semantics, U1).
    /// Fresh-from-zero playback is `Stop` followed by `Play` (or `Seek(0)`).
    /// Pending offs from the previous run are cleared: the block runner
    /// releases them by pitch before this takes effect. RT-safe.
    pub fn play(&mut self) {
        self.playing = true;
        self.bpm_override = None;
        self.pending_offs = [[None; MAX_PENDING_OFFS_PER_TRACK]; MAX_MIDI_TRACKS];
    }

    /// Stops scheduling and rewinds to zero. The caller should send
    /// `NoteOff` to all tracks to release envelopes. A tempo override is
    /// dropped so the stopped transport reads the user's base BPM (U3b).
    /// RT-safe.
    pub fn stop(&mut self) {
        self.playing = false;
        self.bpm_override = None;
        self.position_ticks = 0.0;
        // Stop ends any audition: the next Play is a normal song playback.
        self.audition_start_ticks = 0;
        self.audition_end_ticks = 0;
        self.pending_offs = [[None; MAX_PENDING_OFFS_PER_TRACK]; MAX_MIDI_TRACKS];
    }

    /// Pauses: stops scheduling but **keeps the transport position** (U1);
    /// resume with [`Sequencer::play`]. Pending offs are cleared — the block
    /// runner releases them by pitch (sounding notes fall silent). The tempo
    /// override is cleared too: automation is only evaluated while playing
    /// (U3b D3).
    /// RT-safe.
    pub fn pause(&mut self) {
        self.playing = false;
        self.bpm_override = None;
        self.pending_offs = [[None; MAX_PENDING_OFFS_PER_TRACK]; MAX_MIDI_TRACKS];
    }

    /// Moves the transport to `ticks` (clamped to ≥ 0; non-finite values
    /// are ignored). Pending offs are cleared: nothing scheduled relative to
    /// the old position may fire at the new one. RT-safe.
    pub fn seek(&mut self, ticks: f64) {
        if ticks.is_finite() {
            self.position_ticks = ticks.max(0.0);
            self.pending_offs = [[None; MAX_PENDING_OFFS_PER_TRACK]; MAX_MIDI_TRACKS];
        }
    }

    /// Sets the song loop range (U1). While playing, the transport wraps
    /// from `end` back to `start`; `end == 0` or `end <= start` disables
    /// looping (a stale position beyond the new range keeps playing — the
    /// wrap only triggers once the transport re-enters it). RT-safe.
    pub fn set_loop_range(&mut self, start_ticks: u32, end_ticks: u32) {
        if end_ticks == 0 || end_ticks <= start_ticks {
            self.loop_start_ticks = 0;
            self.loop_end_ticks = 0;
        } else {
            self.loop_start_ticks = start_ticks;
            self.loop_end_ticks = end_ticks;
        }
    }

    /// Whether the song loop is active. RT-safe.
    fn loop_active(&self) -> bool {
        self.loop_end_ticks > 0
    }

    /// Sets the one-shot audition range (Aud series). `end == 0` or `end <=
    /// start` disables it. While active it wins over the song loop: the
    /// transport stops at `end` and rewinds to `start` instead of wrapping.
    /// RT-safe.
    pub fn set_audition_range(&mut self, start_ticks: u32, end_ticks: u32) {
        if end_ticks == 0 || end_ticks <= start_ticks {
            self.audition_start_ticks = 0;
            self.audition_end_ticks = 0;
        } else {
            self.audition_start_ticks = start_ticks;
            self.audition_end_ticks = end_ticks;
        }
    }

    /// Whether the one-shot audition range is active. RT-safe.
    fn audition_active(&self) -> bool {
        self.audition_end_ticks > 0
    }

    /// Takes the pending note offs (clearing them). The caller must release
    /// these **by note number**: external plugins match note-offs by pitch
    /// (Dexed's `keyup` looks up `midi_note == pitch`), so a blanket
    /// `Off { note: 0 }` never reaches them and leaves the voice hanging.
    /// RT-safe.
    pub fn take_pending_offs(
        &mut self,
    ) -> [[Option<(u64, u8, u8)>; MAX_PENDING_OFFS_PER_TRACK]; MAX_MIDI_TRACKS] {
        std::mem::replace(
            &mut self.pending_offs,
            [[None; MAX_PENDING_OFFS_PER_TRACK]; MAX_MIDI_TRACKS],
        )
    }

    /// Sets the active MIDI track count (clamped to [`MAX_MIDI_TRACKS`]; when
    /// shrinking, gate tails of higher-numbered tracks are cleared too). RT-safe.
    pub fn set_track_count(&mut self, count: usize) {
        self.track_count = count.min(MAX_MIDI_TRACKS);
        if self.pending_offs.len() > self.track_count {
            for slots in self.pending_offs[self.track_count..].iter_mut() {
                *slots = [None; MAX_PENDING_OFFS_PER_TRACK];
            }
        }
    }

    /// Current active MIDI track count. RT-safe.
    pub fn track_count(&self) -> usize {
        self.track_count
    }

    /// Sets the user's base BPM (20..300, non-finite values ignored). The
    /// musical position is counted in ticks, so tempo changes do not affect
    /// already-played content, only the subsequent rate. A curve override
    /// (U3b) still wins until the next block clears it. RT-safe.
    pub fn set_bpm(&mut self, bpm: f32) {
        if bpm.is_finite() {
            self.base_bpm = bpm.clamp(MIN_BPM, MAX_BPM);
        }
    }

    /// The user's base BPM (what the transport field shows; unaffected by a
    /// tempo curve, U3b). RT-safe.
    pub fn base_bpm(&self) -> f32 {
        self.base_bpm
    }

    /// Sets the document's meter (U3a): only the bar length changes, and the
    /// arrangement end is re-rounded to whole bars of the new length. The
    /// transport position is untouched — a meter is notation, not a data
    /// transform (no event moves).
    ///
    /// RT-safe: arithmetic only, no allocation.
    pub fn set_time_signature(&mut self, numerator: u8, denominator: u8) {
        self.numerator = numerator.clamp(1, MAX_TIME_SIGNATURE_NUMERATOR);
        self.denominator = denominator.clamp(1, 32).next_power_of_two().min(32);
        // Met M5b: the base meter lives in segment 0 of the table, so a
        // `SetTimeSignature` followed by `SetMeterMarkers` stays consistent
        // regardless of arrival order.
        self.meter_segs[0].tick = 0;
        self.meter_segs[0].bar = 0;
        self.meter_segs[0].numerator = self.numerator;
        self.meter_segs[0].denominator = self.denominator;
        if self.meter_len == 0 {
            self.meter_len = 1;
        }
        let bar_ticks = ticks_per_bar_of(self.numerator, self.denominator);
        if bar_ticks != self.bar_ticks {
            self.bar_ticks = bar_ticks;
            self.refresh_arrangement_end();
        }
    }

    /// Replaces the meter-change table (Met M5b; spec `meter-map.md` D6).
    ///
    /// RT-safe: the table is a fixed `Copy` array; the method only normalizes
    /// it (segment 0 pinned to tick 0, ticks strictly ascending — later
    /// out-of-order entries are dropped) and refreshes the cached current
    /// segment plus the arrangement end. Never allocates.
    pub fn set_meter_markers(&mut self, count: u8, segs: [MeterSeg; MAX_METER_SEGS]) {
        let count = usize::from(count).clamp(1, MAX_METER_SEGS);
        self.meter_segs = segs;
        self.meter_segs[0].tick = 0;
        self.meter_segs[0].bar = 0;
        let base_numerator = self.meter_segs[0]
            .numerator
            .clamp(1, MAX_TIME_SIGNATURE_NUMERATOR);
        let base_denominator = self.meter_segs[0]
            .denominator
            .clamp(1, 32)
            .next_power_of_two()
            .min(32);
        let mut len = 1;
        for index in 1..count {
            let seg = self.meter_segs[index];
            let numerator = seg.numerator.clamp(1, MAX_TIME_SIGNATURE_NUMERATOR);
            let denominator = seg.denominator.clamp(1, 32).next_power_of_two().min(32);
            if seg.tick <= self.meter_segs[len - 1].tick {
                break;
            }
            self.meter_segs[len] = MeterSeg {
                tick: seg.tick,
                bar: seg.bar,
                numerator,
                denominator,
            };
            len += 1;
        }
        self.meter_segs[0].numerator = base_numerator;
        self.meter_segs[0].denominator = base_denominator;
        self.meter_len = len as u8;
        self.meter_index = 0;
        self.sync_meter_segment();
        self.refresh_arrangement_end();
    }

    /// Re-anchors the cached current segment to the transport position (Met
    /// M5b). Called once per block before the metronome reads the cache, and
    /// after any meter-table change. RT-safe: at most `meter_len` steps.
    pub fn sync_meter_segment(&mut self) {
        let tick = self.position_ticks.max(0.0) as u32;
        let len = usize::from(self.meter_len).clamp(1, MAX_METER_SEGS);
        let mut index = self.meter_index.min(len - 1);
        while index + 1 < len && tick >= self.meter_segs[index + 1].tick {
            index += 1;
        }
        while index > 0 && tick < self.meter_segs[index].tick {
            index -= 1;
        }
        self.meter_index = index;
        let seg = self.meter_segs[index];
        self.numerator = seg.numerator;
        self.denominator = seg.denominator;
        self.bar_ticks = ticks_per_bar_of(seg.numerator, seg.denominator).max(1);
    }

    /// Tick of the segment containing the transport (Met M5b): the metronome
    /// re-anchors its beat count on it so a 6/8 section starts on beat 1.
    /// RT-safe.
    pub fn meter_segment_tick(&self) -> u32 {
        self.meter_segs[self.meter_index.min(self.meter_segs.len() - 1)].tick
    }

    /// Tick of the segment containing `tick` (Met M5b). RT-safe.
    fn meter_segment_tick_at(&self, tick: u32) -> u32 {
        let len = usize::from(self.meter_len).clamp(1, MAX_METER_SEGS);
        let mut index = 0;
        while index + 1 < len && tick >= self.meter_segs[index + 1].tick {
            index += 1;
        }
        self.meter_segs[index].tick
    }

    /// The first bar line strictly after `tick` (Met M5b): arrangement-end
    /// rounding follows the segment the end lands in. RT-safe.
    fn next_bar(&self, tick: u32) -> u32 {
        let seg_start = self.meter_segment_tick_at(tick);
        let len = usize::from(self.meter_len).clamp(1, MAX_METER_SEGS);
        let mut index = 0;
        while index + 1 < len && tick >= self.meter_segs[index + 1].tick {
            index += 1;
        }
        let seg = self.meter_segs[index];
        let bar = ticks_per_bar_of(seg.numerator, seg.denominator).max(1);
        let offset = tick.saturating_sub(seg_start);
        seg_start.saturating_add((offset / bar + 1) * bar)
    }

    /// Meter numerator (beats per bar). RT-safe.
    pub fn numerator(&self) -> u8 {
        self.numerator
    }

    /// Length of one beat in ticks, derived from the meter denominator
    /// (`spec/recording.md` D5). Always `>= 1`, so callers may divide. RT-safe.
    pub fn beat_ticks(&self) -> u32 {
        ticks_per_beat_of(self.denominator)
    }

    /// The live bar length in ticks (U3a). RT-safe.
    pub fn bar_ticks(&self) -> u32 {
        self.bar_ticks
    }

    /// Replaces one MIDI track's clip table in one block (D15 revision; the
    /// displaced table is returned in the same box so the caller can move it
    /// to the trash queue — the audio thread must never drop it). Out-of-range
    /// tracks are ignored and return `None`. Also refreshes the arrangement
    /// end. RT-safe: no allocation, the incoming box is reused.
    pub fn set_track_clips(
        &mut self,
        track: usize,
        mut clips: Box<MidiClipTable>,
    ) -> Option<Box<MidiClipTable>> {
        let slot = self.clips.get_mut(track)?;
        // Move the new table out of the box and the old one back in.
        let displaced = std::mem::replace(slot, *clips);
        *clips = displaced;
        self.refresh_arrangement_end();
        Some(clips)
    }

    /// Replaces one control track's clip table in one block (D15 revision;
    /// out-of-range indices ignored). Returns the recycled box for the trash
    /// channel, or `None` when the index is out of range. Also refreshes the
    /// arrangement end. RT-safe: the box allocation is reused.
    pub fn set_control_clips(
        &mut self,
        index: usize,
        mut clips: Box<ControlClipTable>,
    ) -> Option<Box<ControlClipTable>> {
        let slot = self.control_clips.get_mut(index)?;
        let displaced = std::mem::replace(slot, *clips);
        *clips = displaced;
        self.refresh_arrangement_end();
        Some(clips)
    }

    /// Read-only access to all control clip tables (for the block runner to
    /// sample per the routing table). RT-safe.
    pub fn control_clips(&self) -> &[ControlClipTable] {
        &self.control_clips
    }

    /// Arrangement end in ticks (D16; `0` = unbounded). RT-safe.
    pub fn arrangement_end_ticks(&self) -> u32 {
        self.arrangement_end_ticks
    }

    /// D16: arrangement end = the latest clip end (`start + span`) across all
    /// MIDI and control clips, rounded up to a whole bar of the **current**
    /// meter (U3a). The export floor (U7) keeps the end at least as far out
    /// as the caller demanded, so audio-track material ending past the
    /// MIDI content is not cut by the auto-stop.
    fn refresh_arrangement_end(&mut self) {
        let mut latest: u32 = 0;
        for track in &self.clips {
            for clip in track {
                latest = latest.max(clip.start_ticks.saturating_add(clip.span_ticks));
            }
        }
        for track in &self.control_clips {
            for clip in track {
                latest = latest.max(clip.start_ticks.saturating_add(clip.span_ticks));
            }
        }
        latest = latest.max(self.arrangement_floor_ticks);
        // Met M5b: round up to the next bar line of the segment holding the
        // end (`next_bar(latest - 1)` keeps an end already on a line).
        self.arrangement_end_ticks = if latest == 0 {
            0
        } else {
            self.next_bar(latest - 1)
        };
    }

    /// Sets the arrangement-end floor (U7): the auto-stop never fires
    /// before this tick. `0` clears it (the live engine's state). RT-safe;
    /// the end refreshes immediately.
    pub fn set_arrangement_floor(&mut self, floor_ticks: u32) {
        self.arrangement_floor_ticks = floor_ticks;
        self.refresh_arrangement_end();
    }

    /// Advances one block: sends note offs and note ons falling due within the
    /// `[t0, t1)` (tick) window via `sink` (offs before ons within the same
    /// block; controller events fire at the block containing their tick).
    /// The window is clamped at the arrangement end
    /// (D16): when the transport reaches it, scheduling stops and the
    /// transport auto-stops; pending offs keep draining afterwards so the
    /// last notes release naturally.
    /// RT-safe.
    pub fn advance(&mut self, ctx: &ProcessContext, sink: &mut dyn SequencerSink) {
        let tps = self.ticks_per_sample();
        let samples_per_tick = 1.0 / tps;
        let block_start = ctx.playback_sample_pos;

        // 1. Due note offs — always processed, even after an auto-stop, so
        //    the arrangement's final notes still release (offs before ons,
        //    keeping each track's handoff clean).
        for (track, slots) in self.pending_offs.iter_mut().enumerate() {
            for pending in slots.iter_mut() {
                if let Some((time, note, channel)) = *pending {
                    if time < block_start + ctx.frames as u64 {
                        sink.note(track, channel, NoteEvent::Off { note });
                        *pending = None;
                    }
                }
            }
        }

        if !self.playing {
            return;
        }

        // 2. This block's window, split into segments at the song loop wrap
        //    (U1). A block that crosses the loop end schedules both the tail
        //    `[t0, loop_end)` and the wrapped head `[loop_start, ...)`. The
        //    window is clamped at the arrangement end (D16) — but only when
        //    the song loop is inactive: an active loop never auto-stops.
        let dt_ticks = ctx.frames as f64 * tps;
        let mut budget = dt_ticks;
        let mut t = self.position_ticks;
        let mut stop_at_end = false;
        // Set when the audition window ends: the transport rewinds to its
        // start instead of the song loop's wrap or the arrangement's 0.
        let mut rewind_to: Option<f64> = None;
        while budget > 0.0 {
            if self.audition_active() {
                let aus = f64::from(self.audition_start_ticks);
                let aue = f64::from(self.audition_end_ticks);
                // A stale position outside the range starts at its beginning.
                if t >= aue {
                    t = aus;
                }
                let seg_end = (t + budget).min(aue);
                if seg_end <= t {
                    break;
                }
                for track in 0..self.track_count {
                    self.schedule_track_clips(
                        track,
                        t,
                        seg_end,
                        block_start,
                        samples_per_tick,
                        sink,
                    );
                }
                self.emit_clocks(t, seg_end, sink);
                budget -= (seg_end - t).min(budget);
                if seg_end >= aue {
                    stop_at_end = true;
                    rewind_to = Some(aus);
                    t = aue;
                    break;
                }
                t = seg_end;
            } else if self.loop_active() {
                let ls = f64::from(self.loop_start_ticks);
                let le = f64::from(self.loop_end_ticks);
                if t >= le {
                    t = ls;
                }
                let seg_end = (t + budget).min(le);
                // Float-progress guard: at extreme positions `t + budget`
                // can round back to `t`; without this the loop would spin.
                if seg_end <= t {
                    break;
                }
                for track in 0..self.track_count {
                    self.schedule_track_clips(
                        track,
                        t,
                        seg_end,
                        block_start,
                        samples_per_tick,
                        sink,
                    );
                }
                self.emit_clocks(t, seg_end, sink);
                budget -= (seg_end - t).min(budget);
                t = if seg_end >= le { ls } else { seg_end };
            } else {
                let mut seg_end = t + budget;
                if self.arrangement_end_ticks > 0 {
                    let end = f64::from(self.arrangement_end_ticks);
                    if t >= end {
                        stop_at_end = true;
                        break;
                    }
                    if seg_end >= end {
                        seg_end = end;
                        stop_at_end = true;
                    }
                }
                if seg_end <= t {
                    break;
                }
                for track in 0..self.track_count {
                    self.schedule_track_clips(
                        track,
                        t,
                        seg_end,
                        block_start,
                        samples_per_tick,
                        sink,
                    );
                }
                self.emit_clocks(t, seg_end, sink);
                budget -= (seg_end - t).min(budget);
                t = seg_end;
                if stop_at_end {
                    break;
                }
            }
        }

        if let Some(start) = rewind_to {
            t = start;
        }
        self.position_ticks = t;
        if stop_at_end {
            // Keep the pending offs: they drain in the following blocks and
            // release the arrangement's last notes.
            self.playing = false;
        }
    }

    /// Emits one MIDI clock pulse per 24 ppqn grid point inside `[t0, t1)`
    /// (F-058 D8). Absolute grid indices, so a long song never accumulates
    /// drift; the sink decides whether anyone is listening.
    fn emit_clocks(&self, t0: f64, t1: f64, sink: &mut dyn SequencerSink) {
        for tick in crate::midi_output::clock_ticks_in(t0, t1) {
            sink.clock(tick);
        }
    }

    /// One track's clip table: for every clip audible in the window, note
    /// occurrences (`start + m·loop + note.start`, strictly before the clip
    /// end) starting within the window fire an On + a length-based pending Off.
    /// Controller events (P0) tile the same way, yet carry no length: they
    /// fire once and need no pending-off bookkeeping.
    #[allow(clippy::too_many_arguments)]
    fn schedule_track_clips(
        &mut self,
        track: usize,
        t0: f64,
        t1: f64,
        block_start: u64,
        samples_per_tick: f64,
        sink: &mut dyn SequencerSink,
    ) {
        // Disjoint field borrows: the clip table is read-only while scheduling,
        // the pending-offs table is written as notes are triggered.
        let muted = self.track_record_muted(track);
        let clips = &self.clips[track];
        let pending = &mut self.pending_offs[track];
        for clip in clips {
            if clip.is_empty() || clip.length_ticks == 0 || clip.span_ticks == 0 || clip.muted {
                continue;
            }
            let start = f64::from(clip.start_ticks);
            let clip_end = start + f64::from(clip.span_ticks);
            let length_ticks = f64::from(clip.length_ticks.max(1));
            let offset = clip.source_offset as f64;
            let looping = clip.loop_ticks.is_some();
            let period = f64::from(clip.loop_ticks.unwrap_or(clip.length_ticks).max(1));
            // The end the content actually reaches: a looping clip fills the
            // whole span, a plain window goes silent after `length_ticks`
            // (F-041 revision — a T stretch adds silence, not repeats).
            let content_end = if looping {
                clip_end
            } else {
                (start + (length_ticks - offset).max(0.0)).min(clip_end)
            };
            // Controller occurrences come **before** the notes of the same
            // block: a pitch bend or program change sets the state a note
            // starts in, so it must land first (mirrors the SMF export's
            // off → controller → on ordering). The instance at content phase
            // `(offset + local) mod length` is a point event — no length, no
            // pending off, no retrigger guard.
            for ctrl in &clip.ctrls {
                let base = f64::from(ctrl.tick_ticks) - offset;
                let mut m = if looping {
                    (-base / period).ceil()
                } else {
                    0.0
                };
                loop {
                    let local = base + m * period;
                    let at = start + local;
                    if at >= t1 || at >= content_end {
                        break; // past the window or past the content
                    }
                    if at >= t0 && local >= 0.0 && (looping || m == 0.0) {
                        sink.ctrl(track, *ctrl);
                    }
                    if !looping {
                        break; // one pass over the content
                    }
                    m += 1.0;
                }
            }
            for note in &clip.notes {
                let base = f64::from(note.start_ticks) - offset;
                let length = f64::from(note.length_ticks.max(1));
                let velocity = note.velocity_f32();
                // A note whose onset lies before the window start keeps
                // sounding its remaining tail from the window edge (F-041
                // head trim): one truncated instance, never a duplicate.
                let head_tail = base + length;
                if base < 0.0
                    && head_tail > 0.0
                    && content_end > start
                    && start >= t0
                    && start < t1
                    && !muted
                {
                    for slot in pending.iter_mut() {
                        if let Some((_, pending_note, _)) = *slot
                            && pending_note == note.note
                        {
                            *slot = None;
                            sink.note(track, note.channel, NoteEvent::Off { note: note.note });
                        }
                    }
                    sink.note(
                        track,
                        note.channel,
                        NoteEvent::On {
                            note: note.note,
                            velocity,
                        },
                    );
                    let off_tick = if looping {
                        start + head_tail
                    } else {
                        (start + head_tail).min(content_end)
                    };
                    if let Some((cut_note, cut_channel)) = set_pending_off(
                        pending,
                        off_tick,
                        t0,
                        block_start,
                        samples_per_tick,
                        note.note,
                        note.channel,
                    ) {
                        // F-060 D5: the table was full — this note lost its
                        // slot, so release it now rather than let it hang.
                        sink.note(track, cut_channel, NoteEvent::Off { note: cut_note });
                    }
                }
                // Every instance at or after the window start. A looping clip
                // keeps the tail's natural length past the window end, exactly
                // like a long note across a loop wrap always did; a plain
                // window truncates it at the content end.
                let mut m = 0.0;
                loop {
                    let local = base + m * period;
                    let on_tick = start + local;
                    if on_tick >= content_end {
                        break; // past the window or past the content
                    }
                    if on_tick >= start
                        && on_tick >= t0
                        && on_tick < t1
                        && !muted
                        && (looping || m == 0.0)
                    {
                        // Retrigger guard: a previous occurrence of this note
                        // may still be sounding (its off was scheduled past
                        // the clip end by the loop) — the new occurrence
                        // would overwrite the single pending-off slot,
                        // leaving the old voice hanging forever on
                        // pitch-matching plugins. Release it first instead.
                        for slot in pending.iter_mut() {
                            if let Some((_, pending_note, _)) = *slot {
                                if pending_note == note.note {
                                    *slot = None;
                                    sink.note(
                                        track,
                                        note.channel,
                                        NoteEvent::Off { note: note.note },
                                    );
                                }
                            }
                        }
                        sink.note(
                            track,
                            note.channel,
                            NoteEvent::On {
                                note: note.note,
                                velocity,
                            },
                        );
                        let off_tick = if looping {
                            on_tick + length
                        } else {
                            (on_tick + length).min(content_end)
                        };
                        if let Some((cut_note, cut_channel)) = set_pending_off(
                            pending,
                            off_tick,
                            t0,
                            block_start,
                            samples_per_tick,
                            note.note,
                            note.channel,
                        ) {
                            // F-060 D5: see the head-tail branch above.
                            sink.note(track, cut_channel, NoteEvent::Off { note: cut_note });
                        }
                    }
                    if !looping {
                        break; // one pass over the content
                    }
                    m += 1.0;
                }
            }
        }
    }
}

/// Records a note off: converted to an absolute sample position, landing at
/// least in the next block (guaranteeing the off comes after the on already
/// emitted in the same block). The sample clock is continuous across a
/// song-loop wrap, so an off whose tick lands beyond the loop end still fires
/// at `on + length` — no wrap mapping needed (U1).
///
/// Returns the pitch whose off could **not** be tracked and must be released
/// immediately by the caller (F-060 D5). Slots are kept for the
/// earliest-due offs: when all [`MAX_PENDING_OFFS_PER_TRACK`] slots are busy,
/// a new off that is due *earlier* than the latest tracked one displaces it
/// (that note gets cut short now, instead of the new note hanging), and a new
/// off that is due later than everything tracked is dropped the same way.
/// Either way the error is "a long note ends a little early", never a hanging
/// voice.
///
/// A free function (not a `Sequencer` method) so the caller can hold the clip
/// table and the pending-off table as disjoint borrows. RT-safe.
#[allow(clippy::too_many_arguments)]
fn set_pending_off(
    slots: &mut [Option<(u64, u8, u8)>; MAX_PENDING_OFFS_PER_TRACK],
    off_tick: f64,
    t0: f64,
    block_start: u64,
    samples_per_tick: f64,
    note: u8,
    channel: u8,
) -> Option<(u8, u8)> {
    let offset_samples = ((off_tick - t0) * samples_per_tick).max(1.0);
    let at = block_start + offset_samples as u64;
    // Reuse the slot already holding this pitch, else take the first free one.
    let mut target = None;
    let mut latest: Option<(usize, u64)> = None;
    for (i, slot) in slots.iter().enumerate() {
        match slot {
            Some((time, held, _)) => {
                if *held == note {
                    target = Some(i);
                    break;
                }
                if latest.is_none_or(|(_, worst)| *time > worst) {
                    latest = Some((i, *time));
                }
            }
            None if target.is_none() => target = Some(i),
            _ => {}
        }
    }
    match target {
        Some(i) => {
            slots[i] = Some((at, note, channel));
            None
        }
        None => {
            // Every slot is busy: keep the earliest-due offs.
            let (worst_index, worst_time) = latest.unwrap_or((0, 0));
            if at < worst_time {
                let (_, displaced_note, displaced_channel) =
                    slots[worst_index].unwrap_or((0, note, channel));
                slots[worst_index] = Some((at, note, channel));
                Some((displaced_note, displaced_channel))
            } else {
                Some((note, channel))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_BPM, MAX_PENDING_OFFS_PER_TRACK, MAX_TRACK_CLIPS, RtCtrl, RtCtrlKind, RtMidiClip,
        RtNote, Sequencer, SequencerSink, TICKS_PER_BAR, TICKS_PER_QUARTER, TICKS_PER_STEP,
        empty_midi_clip_table, set_pending_off,
    };
    use crate::realtime::MAX_MIDI_TRACKS;
    use crate::realtime::automation::{MAX_AUTO_TRACKS, RtAutoPoint, RtControlClip};
    use crate::realtime::commands::NoteEvent;
    use crate::realtime::context::ProcessContext;

    const SR: f32 = 48_000.0;
    const BLOCK: usize = 128;

    fn ctx(pos: u64) -> ProcessContext {
        ProcessContext {
            sample_rate: SR,
            frames: BLOCK,
            playback_sample_pos: pos,
            song_ticks: 0.0,
            transport_dt_ticks: 0.0,
            transport_active: true,
            sec_per_tick: 60.0 / (120.0 * 960.0),
        }
    }

    type Event = (usize, NoteEvent);

    /// Advances `blocks` blocks, collecting all (track, event) pairs.
    fn run(seq: &mut Sequencer, blocks: usize) -> Vec<Event> {
        run_from(seq, 0, blocks)
    }

    /// Same as [`run`], but the fake sample clock continues from `start`
    /// (pending offs are absolute sample positions — spanning several `run`
    /// calls needs a continuous clock).
    /// Collects both event kinds so a test can assert on either.
    struct VecSink<'a> {
        notes: &'a mut Vec<Event>,
        ctrls: &'a mut Vec<(usize, RtCtrl)>,
    }

    impl SequencerSink for VecSink<'_> {
        fn note(&mut self, track: usize, _channel: u8, event: NoteEvent) {
            self.notes.push((track, event));
        }

        fn ctrl(&mut self, track: usize, ctrl: RtCtrl) {
            self.ctrls.push((track, ctrl));
        }
    }

    fn run_both(
        seq: &mut Sequencer,
        start: u64,
        blocks: usize,
    ) -> (Vec<Event>, Vec<(usize, RtCtrl)>) {
        let mut notes = Vec::new();
        let mut ctrls = Vec::new();
        let mut pos = start;
        for _ in 0..blocks {
            seq.advance(
                &ctx(pos),
                &mut VecSink {
                    notes: &mut notes,
                    ctrls: &mut ctrls,
                },
            );
            pos += BLOCK as u64;
        }
        (notes, ctrls)
    }

    fn run_from(seq: &mut Sequencer, start: u64, blocks: usize) -> Vec<Event> {
        run_both(seq, start, blocks).0
    }

    /// Advances `blocks` blocks and collects only controller events.
    fn run_ctrls(seq: &mut Sequencer, blocks: usize) -> Vec<(usize, RtCtrl)> {
        run_both(seq, 0, blocks).1
    }

    /// F-058 D8: 24 clock pulses per quarter note on the absolute tick grid,
    /// contiguous across block boundaries (no duplicate, no gap).
    #[test]
    fn midi_clock_tiles_the_transport_at_24_ppqn() {
        struct Clocks(Vec<f64>);
        impl SequencerSink for Clocks {
            fn note(&mut self, _track: usize, _channel: u8, _event: NoteEvent) {}
            fn clock(&mut self, tick: f64) {
                self.0.push(tick);
            }
        }

        // 120 BPM: one second is two quarters, so 48 pulses. 375 blocks × 128
        // frames = 48 000 frames = exactly 1920 ticks; the pulse at 1920 is
        // the next second's first, so it is not counted here.
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        seq.play();
        let mut sink = Clocks(Vec::new());
        let mut pos = 0u64;
        for _ in 0..375 {
            seq.advance(&ctx(pos), &mut sink);
            pos += BLOCK as u64;
        }

        assert_eq!(sink.0.len(), 48, "2 quarters × 24 pulses");
        for (index, tick) in sink.0.iter().enumerate() {
            let expected = index as f64 * 40.0;
            assert!(
                (tick - expected).abs() < 1e-9,
                "pulse {index} must sit on the 40-tick grid: {tick} vs {expected}"
            );
        }
    }

    /// F-058: the sink sees the clip's MIDI channel, which the internal graph
    /// ignores but the wire needs.
    #[test]
    fn scheduled_notes_carry_their_midi_channel() {
        struct Channels(Vec<(usize, u8, u8)>);
        impl SequencerSink for Channels {
            fn note(&mut self, track: usize, channel: u8, event: NoteEvent) {
                if let NoteEvent::On { note, .. } = event {
                    self.0.push((track, channel, note));
                }
            }
        }

        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        place(
            &mut seq,
            0,
            0,
            384,
            384,
            &[RtNote {
                start_ticks: 0,
                length_ticks: 96,
                note: 60,
                channel: 3,
                velocity: 100,
            }],
        );
        seq.play();

        let mut sink = Channels(Vec::new());
        seq.advance(&ctx(0), &mut sink);
        assert_eq!(sink.0, vec![(0, 3, 60)], "channel 3 must survive the sink");
    }

    fn clip_note(start: u32, length: u32, note: u8) -> RtNote {
        RtNote {
            start_ticks: start,
            length_ticks: length,
            note,
            channel: 0,
            velocity: 100,
        }
    }

    /// One clip on one track: `start`/`span`/`loop` in ticks + notes.
    fn place(
        seq: &mut Sequencer,
        track: usize,
        start: u32,
        span: u32,
        loop_ticks: u32,
        notes: &[RtNote],
    ) {
        let mut clip = RtMidiClip {
            start_ticks: start,
            span_ticks: span,
            length_ticks: loop_ticks,
            // Test helper: a span longer than the content is the classic
            // tiled clip, so it loops (production sets `repeat` explicitly).
            loop_ticks: (span > loop_ticks).then_some(loop_ticks),
            ..RtMidiClip::default()
        };
        for note in notes {
            clip.push(*note);
        }
        let mut clips = empty_midi_clip_table();
        clips[0] = clip;
        let _ = seq.set_track_clips(track, Box::new(clips));
    }

    /// One clip on one track carrying only controller events (P0).
    fn place_ctrls(
        seq: &mut Sequencer,
        track: usize,
        start: u32,
        span: u32,
        loop_ticks: u32,
        ctrls: &[RtCtrl],
    ) {
        let mut clip = RtMidiClip {
            start_ticks: start,
            span_ticks: span,
            length_ticks: loop_ticks,
            loop_ticks: (span > loop_ticks).then_some(loop_ticks),
            ..RtMidiClip::default()
        };
        for ctrl in ctrls {
            clip.push_ctrl(*ctrl);
        }
        let mut clips = empty_midi_clip_table();
        clips[0] = clip;
        let _ = seq.set_track_clips(track, Box::new(clips));
    }

    /// A CC event at `tick`, channel 0.
    fn ctrl_at(tick: u32, controller: u8, value: i32) -> RtCtrl {
        RtCtrl::new(i64::from(tick), 0, RtCtrlKind::Cc(controller), value)
    }

    fn ons(events: &[Event]) -> Vec<(usize, u8)> {
        events
            .iter()
            .filter_map(|(t, e)| match e {
                NoteEvent::On { note, .. } => Some((*t, *note)),
                _ => None,
            })
            .collect()
    }

    /// D15 revision: a clip's controller collection is a control-side `Vec` —
    /// nothing is dropped at any realistic density (a dense imported pitch bend
    /// used to be truncated at 32 events).
    #[test]
    fn clip_ctrl_collection_is_not_capped() {
        let mut clip = RtMidiClip::default();
        for i in 0..256 {
            clip.push_ctrl(RtCtrl::new(i, 0, RtCtrlKind::Cc(1), i as i32));
        }
        assert_eq!(clip.ctrls.len(), 256);
        assert_eq!(clip.ctrls[255].tick_ticks, 255);
    }

    /// P0: a clip's controller event is delivered once, on its own track, in
    /// the block containing its tick.
    #[test]
    fn clip_ctrls_fire_at_their_positions() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        place_ctrls(&mut seq, 0, 0, 384, 384, &[ctrl_at(192, 11, 100)]);
        seq.play();

        let ctrls = run_ctrls(&mut seq, 400); // ~2048 ticks at 120 BPM
        assert_eq!(ctrls.len(), 1, "one event per occurrence: {ctrls:?}");
        assert_eq!(ctrls[0].0, 0, "delivered on the clip's track");
        assert_eq!(ctrls[0].1.kind, RtCtrlKind::Cc(11));
        assert_eq!(ctrls[0].1.value, 100);
        assert_eq!(ctrls[0].1.tick_ticks, 192, "relative to the clip start");
    }

    /// P0: controllers tile with the clip loop exactly like notes — one
    /// occurrence per period inside the span, nothing past the span end.
    #[test]
    fn clip_ctrls_tile_with_the_loop() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        // Two-bar span, one-bar loop: the same event fires once per period.
        place_ctrls(&mut seq, 0, 0, 768, 384, &[ctrl_at(0, 1, 42)]);
        seq.play();

        let ctrls = run_ctrls(&mut seq, 400);
        assert_eq!(ctrls.len(), 2, "one per loop period: {ctrls:?}");
    }

    /// R6 D29: the recording monitor mute drops sequenced note-ons on the muted
    /// tracks while the armed track keeps playing.
    #[test]
    fn record_mute_drops_note_ons_only_on_the_muted_track() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        place(&mut seq, 0, 0, 384, 384, &[clip_note(0, 100, 60)]);
        place(&mut seq, 1, 0, 384, 384, &[clip_note(0, 100, 61)]);
        seq.set_record_mute(1 << 1);
        seq.play();

        let events = run(&mut seq, 400);
        let notes = ons(&events);
        assert!(
            notes.iter().all(|(track, _)| *track == 0),
            "the muted track must not start notes: {notes:?}"
        );
        assert_eq!(notes.len(), 1, "the armed track still plays: {notes:?}");
        // The mute is a scheduling mask, not a transport change.
        assert!(seq.position_ticks() > 0.0);
    }

    /// B2: a muted clip schedules nothing at all, while its span still
    /// counts toward the arrangement end — muting must not shorten the song.
    /// Un-muting re-pushes the same clip and it plays again.
    #[test]
    fn muted_clip_schedules_nothing_but_keeps_its_span() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        let table = |muted: bool| {
            let mut clip = RtMidiClip {
                start_ticks: 0,
                span_ticks: TICKS_PER_BAR,
                length_ticks: TICKS_PER_BAR,
                muted,
                ..RtMidiClip::default()
            };
            clip.push(clip_note(0, TICKS_PER_STEP, 60));
            let mut clips = empty_midi_clip_table();
            clips[0] = clip;
            clips
        };
        seq.set_track_clips(0, Box::new(table(true)));
        seq.play();

        let events = run(&mut seq, 375);
        assert!(
            events.is_empty(),
            "a muted clip must schedule no notes, got {events:?}"
        );
        assert_eq!(
            seq.arrangement_end_ticks(),
            TICKS_PER_BAR,
            "mute keeps the clip's span: the arrangement end must not move"
        );

        // Un-mute: the identical clip is audible again.
        seq.seek(0.0);
        seq.set_track_clips(0, Box::new(table(false)));
        seq.play();
        assert_eq!(
            ons(&run(&mut seq, 375)),
            vec![(0, 60)],
            "clearing the flag restores the clip"
        );
    }

    /// P0: within one block, controllers are delivered before notes — a pitch
    /// bend must set the pitch a note starts at, not arrive a block late.
    #[test]
    fn clip_ctrls_precede_notes_in_the_same_block() {
        struct Order(Vec<&'static str>);
        impl SequencerSink for Order {
            fn note(&mut self, _track: usize, _channel: u8, _event: NoteEvent) {
                self.0.push("note");
            }

            fn ctrl(&mut self, _track: usize, _ctrl: RtCtrl) {
                self.0.push("ctrl");
            }
        }

        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        let mut clip = RtMidiClip {
            start_ticks: 0,
            span_ticks: 384,
            length_ticks: 384,
            ..RtMidiClip::default()
        };
        clip.push(clip_note(0, 96, 60));
        clip.push_ctrl(RtCtrl::new(0, 0, RtCtrlKind::PitchBend, 4096));
        let mut clips = empty_midi_clip_table();
        clips[0] = clip;
        let _ = seq.set_track_clips(0, Box::new(clips));
        seq.play();

        let mut order = Order(Vec::new());
        seq.advance(&ctx(0), &mut order);
        assert_eq!(order.0, vec!["ctrl", "note"], "bend must land first");
    }

    /// Transport stop drains pending offs as **pitch-matched** note offs:
    /// the drained note is the clip note's number (a pitch-matching plugin
    /// such as Dexed releases by `midi_note`), and the slot clears.
    /// A long note in a looping clip retriggers cleanly: the retrigger guard
    /// releases the still-sounding occurrence **before** the next On instead
    /// of overwriting its pending off (which would leave the voice hanging
    /// forever on pitch-matching plugins).
    #[test]
    fn long_note_in_looping_clip_retriggers_with_releases() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        // Two-bar span, one-bar loop, one 768-tick note.
        place(&mut seq, 0, 0, 768, 384, &[clip_note(0, 768, 60)]);
        seq.play();

        let events = run(&mut seq, 2100); // covers ticks 0..~1600 at 120 BPM
        let notes = events
            .iter()
            .filter_map(|(t, e)| match (t, e) {
                (0, NoteEvent::On { note, .. }) => Some(('o', *note)),
                (0, NoteEvent::Off { note }) => Some(('f', *note)),
                _ => None,
            })
            .collect::<Vec<_>>();
        // Occurrences at 0 and 384; occurrence 1's off must come BEFORE
        // occurrence 2's on (clean retrigger), and the last pending off
        // drains afterwards — no voice left hanging.
        assert_eq!(
            notes,
            vec![('o', 60), ('f', 60), ('o', 60), ('f', 60)],
            "retrigger must be guarded by a release: {notes:?}"
        );
    }

    /// F-060 D5: the pending-off table keeps the earliest-due offs. A full
    /// table used to be written at slot 0, silently replacing another note's
    /// off (that note then hung for good).
    #[test]
    fn a_full_pending_off_table_never_leaves_a_hanging_note() {
        let mut slots: [Option<(u64, u8, u8)>; MAX_PENDING_OFFS_PER_TRACK] =
            [None; MAX_PENDING_OFFS_PER_TRACK];
        // Fill every slot: times 100..=163, pitches 0..64.
        for i in 0..MAX_PENDING_OFFS_PER_TRACK {
            let note = i as u8;
            let cut = set_pending_off(&mut slots, f64::from(100 + i as u32), 0.0, 0, 1.0, note, 0);
            assert!(cut.is_none(), "slot {i} must be free");
        }
        assert!(slots.iter().all(|slot| slot.is_some()));

        // Due earlier than everything tracked: the latest off is displaced and
        // reported so the caller can release that note now.
        let displaced = set_pending_off(&mut slots, 50.0, 0.0, 0, 1.0, 99, 2);
        assert_eq!(
            displaced,
            Some((63, 0)),
            "the latest-due note (pitch 63 at t=163) must be the one cut"
        );
        let times: Vec<u64> = slots.iter().flatten().map(|(at, _, _)| *at).collect();
        assert_eq!(times.len(), MAX_PENDING_OFFS_PER_TRACK);
        assert!(times.contains(&50), "the earlier off must be tracked");
        assert!(!times.contains(&163), "the displaced off must be gone");
        assert!(
            slots
                .iter()
                .flatten()
                .any(|(_, note, ch)| *note == 99 && *ch == 2),
            "the new off must carry its channel"
        );

        // Due later than everything tracked: the new note is released at once,
        // and the table keeps its 64 earliest offs.
        let dropped = set_pending_off(&mut slots, 9_999.0, 0.0, 0, 1.0, 98, 1);
        assert_eq!(dropped, Some((98, 1)));
        let times: Vec<u64> = slots.iter().flatten().map(|(at, _, _)| *at).collect();
        assert!(
            !times.contains(&9_999),
            "a late off must not evict an early one"
        );

        // Same pitch reuses its slot (retrigger), never a second slot.
        let cut = set_pending_off(&mut slots, 42.0, 0.0, 0, 1.0, 99, 2);
        assert!(cut.is_none());
        let reused: Vec<u64> = slots
            .iter()
            .flatten()
            .filter(|(_, note, _)| *note == 99)
            .map(|(at, _, _)| *at)
            .collect();
        assert_eq!(reused, vec![42], "one slot per sounding pitch");
        assert_eq!(
            slots.iter().flatten().count(),
            MAX_PENDING_OFFS_PER_TRACK,
            "no slot was added or lost"
        );
    }

    /// F-060 T3: the scheduler walks every MIDI track up to the cap — the last
    /// one included. A hard-coded 16-track bound would drop track 32 silently
    /// (which is exactly how the bake scan had gone wrong).
    #[test]
    fn the_last_midi_track_is_scheduled() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        seq.set_track_count(MAX_MIDI_TRACKS);
        let last = MAX_MIDI_TRACKS - 1;
        place(
            &mut seq,
            last,
            0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 60)],
        );
        seq.play();
        let events = run(&mut seq, 2);
        assert_eq!(ons(&events), vec![(last, 60)]);
    }

    #[test]
    fn stop_drains_pending_offs_by_pitch() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        place(&mut seq, 0, 0, 384, 384, &[clip_note(0, 384, 60)]);
        seq.play();

        // Advance past the note-on; the off is still pending.
        let events = run(&mut seq, 2);
        assert_eq!(ons(&events), vec![(0, 60)]);

        // take_pending_offs yields the real note number and clears the slot.
        let drained = seq.take_pending_offs();
        let notes: Vec<u8> = drained[0]
            .iter()
            .flatten()
            .map(|(_, note, _)| *note)
            .collect();
        assert_eq!(notes, vec![60], "pending off must carry note 60");
        assert!(
            seq.take_pending_offs()[0].iter().all(|slot| slot.is_none()),
            "slots must be cleared"
        );

        // stop() also clears, and play() resets pending offs.
        seq.take_pending_offs();
        seq.play();
        seq.stop();
        assert!(seq.take_pending_offs()[0].iter().all(|slot| slot.is_none()));
    }

    #[test]
    fn clip_notes_fire_at_their_positions_with_lengths() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        place(
            &mut seq,
            0,
            0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[
                clip_note(0, TICKS_PER_STEP, 60),
                clip_note(TICKS_PER_STEP, 2 * TICKS_PER_STEP, 64),
            ],
        );
        seq.play();

        let events = run(&mut seq, 375);
        assert_eq!(
            ons(&events),
            vec![(0, 60), (0, 64)],
            "notes should fire in order of start"
        );
        // every note has an off (by its own length, not a gate).
        let offs = events
            .iter()
            .filter(|(_, e)| matches!(e, NoteEvent::Off { .. }))
            .count();
        assert_eq!(offs, 2);
    }

    #[test]
    fn clip_plays_at_absolute_position() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        // Clip placed on the second bar (1 bar = 96_000 samples @120 BPM).
        place(
            &mut seq,
            0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 72)],
        );
        seq.play();

        // First bar: silence.
        assert!(
            ons(&run(&mut seq, 375)).is_empty(),
            "nothing should fire before the clip's absolute start"
        );
        // Continue into the second bar (no re-play: the transport keeps
        // running): the note fires once at its absolute position.
        let events = run(&mut seq, 400);
        assert_eq!(ons(&events), vec![(0, 72)]);
        // Position is beyond one bar and still inside the arrangement.
        assert!(seq.position_ticks() >= f64::from(TICKS_PER_BAR));
        assert!(seq.is_playing());
    }

    #[test]
    fn clip_tiles_within_span_and_stops_at_span_end() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        // span = 2 × loop: the note fires twice (once per period), no third time.
        place(
            &mut seq,
            0,
            0,
            2 * TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 60)],
        );
        seq.play();

        // 2 bars = 768 ticks = 192_000 samples = 1_500 blocks; run 3 bars worth.
        let fired: Vec<u8> = run(&mut seq, 2_255)
            .iter()
            .filter_map(|(t, e)| {
                if *t == 0 {
                    match e {
                        NoteEvent::On { note, .. } => Some(*note),
                        _ => None,
                    }
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            fired,
            vec![60, 60],
            "content should tile once per loop within the span, then stop"
        );
        // Auto-stop at the arrangement end (D16: 2 bars rounded up).
        assert!(
            !seq.is_playing(),
            "transport should stop at the arrangement end"
        );
    }

    /// F-041 revision: a plain (non-looping) window goes silent past
    /// `length_ticks` instead of repeating the content (a T stretch adds
    /// silence; the tile tool opts into `repeat`).
    #[test]
    fn a_non_looping_window_does_not_repeat_the_content() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        let mut clip = RtMidiClip {
            start_ticks: 0,
            span_ticks: 2 * TICKS_PER_BAR,
            length_ticks: TICKS_PER_BAR,
            loop_ticks: None,
            ..RtMidiClip::default()
        };
        clip.push(clip_note(0, TICKS_PER_STEP, 60));
        let mut clips = empty_midi_clip_table();
        clips[0] = clip;
        let _ = seq.set_track_clips(0, Box::new(clips));
        seq.play();

        let events = run(&mut seq, 2_255);
        assert_eq!(
            ons(&events),
            vec![(0, 60)],
            "the silent second bar must not repeat the note: {:?}",
            ons(&events)
        );
    }

    #[test]
    fn arrangement_end_is_latest_clip_end_ceiled_to_bar() {
        let mut seq = Sequencer::new(SR);
        place(
            &mut seq,
            0,
            0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 60)],
        );
        assert_eq!(seq.arrangement_end_ticks(), TICKS_PER_BAR);
        // A later clip on another track extends the arrangement
        // (1.25 bar + quarter = 5 bars → ceiled to... 2 bars).
        place(
            &mut seq,
            1,
            TICKS_PER_BAR + TICKS_PER_QUARTER,
            TICKS_PER_QUARTER,
            TICKS_PER_QUARTER,
            &[],
        );
        assert_eq!(
            seq.arrangement_end_ticks(),
            2 * TICKS_PER_BAR,
            "end = latest clip end ceiled to a bar"
        );
        // Control clips count too.
        let mut clips = std::array::from_fn(|_| RtControlClip::default());
        clips[0] = RtControlClip {
            start_ticks: 5 * TICKS_PER_BAR,
            span_ticks: TICKS_PER_BAR,
            ..RtControlClip::default()
        };
        seq.set_control_clips(0, Box::new(clips));
        assert_eq!(seq.arrangement_end_ticks(), 6 * TICKS_PER_BAR);
        // Removing all content makes the arrangement unbounded again.
        let _ = seq.set_track_clips(0, Box::new(empty_midi_clip_table()));
        let _ = seq.set_track_clips(1, Box::new(empty_midi_clip_table()));
        seq.set_control_clips(
            0,
            Box::new(std::array::from_fn(|_| RtControlClip::default())),
        );
        assert_eq!(seq.arrangement_end_ticks(), 0);
    }

    #[test]
    fn meter_changes_the_bar_rounding_and_moves_nothing() {
        let mut seq = Sequencer::new(SR);
        // 4800 ticks = 1.25 bars of 4/4, ceiled to 2 bars.
        place(
            &mut seq,
            0,
            0,
            4800,
            4800,
            &[clip_note(0, TICKS_PER_STEP, 60)],
        );
        assert_eq!(seq.arrangement_end_ticks(), 2 * TICKS_PER_BAR);
        // 3/4 (2880): the same content now spans two shorter bars.
        seq.set_time_signature(3, 4);
        assert_eq!(seq.bar_ticks(), 2880);
        assert_eq!(seq.arrangement_end_ticks(), 5760);
        // 6/8 has the same bar length as 3/4 — nothing moves.
        seq.set_time_signature(6, 8);
        assert_eq!(seq.arrangement_end_ticks(), 5760);
        // 7/8 (3360) → 2 bars = 6720.
        seq.set_time_signature(7, 8);
        assert_eq!(seq.arrangement_end_ticks(), 6720);
        // A meter change never touches the transport position.
        seq.seek(1000.0);
        seq.set_time_signature(4, 4);
        assert!((seq.position_ticks() - 1000.0).abs() < 1e-9);
        assert_eq!(seq.arrangement_end_ticks(), 2 * TICKS_PER_BAR);
        // Garbage is clamped, never a zero-length bar.
        seq.set_time_signature(0, 0);
        assert!(seq.bar_ticks() >= 1);
    }

    #[test]
    fn auto_stop_keeps_pending_offs_draining() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        // One note right before the arrangement end: its off lands after the stop.
        place(
            &mut seq,
            0,
            0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(
                TICKS_PER_BAR - TICKS_PER_STEP,
                2 * TICKS_PER_STEP,
                60,
            )],
        );
        seq.play();
        // Run up to the auto-stop. The exact block is not asserted: the
        // position counter is f64 and accumulates a sub-block error, so the
        // stop can land one block either side of the arithmetic value.
        let mut blocks = 0usize;
        while seq.is_playing() && blocks < 1_500 {
            run(&mut seq, 1);
            blocks += 1;
        }
        assert!(!seq.is_playing(), "auto-stopped at the arrangement end");

        // The note's off (one bar + 1/16) lands after the stop point: it must
        // still drain in the following blocks.
        let events = run_from(&mut seq, blocks as u64 * BLOCK as u64, 100);
        assert!(
            events
                .iter()
                .any(|(_, e)| matches!(e, NoteEvent::Off { .. })),
            "the pending off should still fire after the auto-stop"
        );
        assert!(
            events
                .iter()
                .all(|(_, e)| matches!(e, NoteEvent::Off { .. })),
            "no new note ons after the auto-stop"
        );
    }

    #[test]
    fn empty_arrangement_free_runs() {
        let mut seq = Sequencer::new(SR);
        seq.play();
        run(&mut seq, 2_000);
        assert!(
            seq.is_playing(),
            "an empty arrangement has no end: no auto-stop"
        );
        assert_eq!(seq.arrangement_end_ticks(), 0);
    }

    #[test]
    fn two_tracks_fire_on_the_same_clock() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        place(
            &mut seq,
            0,
            0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 60)],
        );
        place(
            &mut seq,
            1,
            0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 72)],
        );
        seq.play();

        // 100 blocks = 12_800 samples: covers both note offs (24 and 48 ticks
        // → 6_000 and 12_000 samples).
        let events = run(&mut seq, 100);
        assert_eq!(
            ons(&events),
            vec![(0, 60), (1, 72)],
            "both tracks fire on the same clock, in track order"
        );
        let offs = events
            .iter()
            .filter(|(_, e)| matches!(e, NoteEvent::Off { .. }))
            .count();
        assert_eq!(offs, 2, "every note should have a length-based off");
    }

    /// D15 revision: no per-clip note cap — a 300-note clip (a dense imported
    /// piano track) plays every note instead of silently losing the tail.
    #[test]
    fn dense_clip_plays_every_note() {
        let mut clip = RtMidiClip {
            span_ticks: 600,
            length_ticks: 600,
            ..RtMidiClip::default()
        };
        for i in 0..300u32 {
            clip.push(clip_note(i * 2, 1, 60));
        }
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        let mut clips = empty_midi_clip_table();
        clips[0] = clip;
        let _ = seq.set_track_clips(0, Box::new(clips));
        seq.play();

        // 130 blocks ≈ 665 ticks at 120 BPM: past the clip's 600-tick span.
        let events = run(&mut seq, 130);
        let count = events
            .iter()
            .filter(|(_, e)| matches!(e, NoteEvent::On { .. }))
            .count();
        assert_eq!(count, 300, "every note of a dense clip must fire");
    }

    #[test]
    fn bpm_change_preserves_musical_position() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        seq.play();
        run(&mut seq, 100); // 12800 samples = 51.2 ticks @120BPM
        let before = seq.position_ticks();
        seq.set_bpm(240.0);
        assert!(
            (seq.position_ticks() - before).abs() < 1e-9,
            "tempo change must not jump the position"
        );
    }

    #[test]
    fn bpm_change_alters_event_rate() {
        let mut seq = Sequencer::new(SR);
        // 16 notes per bar (every 16th note), unbounded arrangement.
        let mut clip = RtMidiClip {
            span_ticks: 256 * TICKS_PER_BAR,
            length_ticks: TICKS_PER_BAR,
            loop_ticks: Some(TICKS_PER_BAR),
            ..RtMidiClip::default()
        };
        for i in 0..16u32 {
            clip.push(clip_note(i * TICKS_PER_STEP, TICKS_PER_STEP, 60));
        }
        let mut clips = empty_midi_clip_table();
        clips[0] = clip;
        let _ = seq.set_track_clips(0, Box::new(clips));

        let count_ons = |events: &[Event]| {
            events
                .iter()
                .filter(|(_, e)| matches!(e, NoteEvent::On { .. }))
                .count()
        };
        // 1500 blocks = 192_000 samples = 2 bars @120 BPM → 32 ons;
        // at 240 BPM the same samples span 4 bars → 64 ons.
        seq.set_bpm(120.0);
        seq.play();
        let slow = count_ons(&run(&mut seq, 1_500));
        seq.set_bpm(240.0);
        seq.seek(0.0); // play resumes; rewind explicitly for the second pass
        seq.play();
        let fast = count_ons(&run(&mut seq, 1_500));
        assert_eq!(slow, 32);
        assert_eq!(fast, 64, "240 BPM should fire exactly twice as many notes");
    }

    #[test]
    fn stop_quiets_every_track() {
        let mut seq = Sequencer::new(SR);
        for track in 0..4 {
            place(
                &mut seq,
                track,
                0,
                256 * TICKS_PER_BAR,
                TICKS_PER_BAR,
                &[clip_note(0, TICKS_PER_STEP, 60)],
            );
        }
        seq.play();
        let events = run(&mut seq, 1);
        assert_eq!(
            ons(&events).len(),
            4,
            "the first four tracks should fire at position 0 simultaneously"
        );

        seq.stop();
        let events = run(&mut seq, 375);
        assert!(events.is_empty(), "no more events after stopping");
        assert!(!seq.is_playing());
    }

    #[test]
    fn note_off_comes_before_next_note_on() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        // Two consecutive 16th notes: on@0, on@1/16; the first off
        // must be emitted in the block before the second on.
        place(
            &mut seq,
            0,
            0,
            256 * TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[
                clip_note(0, TICKS_PER_STEP, 60),
                clip_note(TICKS_PER_STEP, TICKS_PER_STEP, 64),
            ],
        );
        seq.play();

        let events = run(&mut seq, 60);
        let kinds: Vec<&str> = events
            .iter()
            .map(|(_, e)| match e {
                NoteEvent::On { .. } => "on",
                NoteEvent::Off { .. } => "off",
            })
            .collect();
        assert_eq!(kinds, vec!["on", "off", "on"]);
    }

    #[test]
    fn playing_and_step_feedback() {
        let mut seq = Sequencer::new(SR);
        assert!(!seq.is_playing());
        seq.play();
        assert!(seq.is_playing());
        // 5760 samples = 23.04 ticks < 24: still within step 0.
        run(&mut seq, 45);
        assert_eq!(seq.step_index(), 0);
        run(&mut seq, 5); // 6400 samples = 25.6 ticks: entering step 1
        assert_eq!(seq.step_index(), 1);
    }

    /// D15 revision (2026-10-28), raised again by F-041 M10: a control track
    /// holds `MAX_TRACK_CLIPS` clips (128 since F-041, 8 before D15).
    ///
    /// Pins both halves of the change: the limit itself, and the fact that the
    /// whole table round-trips through `set_control_clips` (it is a
    /// structure-queue payload, ~8 KiB since F-060) with the arrangement end
    /// derived from the **last** slot — the old 8-slot table would have dropped
    /// 120 of them silently.
    #[test]
    fn control_table_accepts_max_clips() {
        let mut seq = Sequencer::new(SR);
        assert_eq!(MAX_TRACK_CLIPS, 128, "model and engine must agree");
        let mut clips = std::array::from_fn(|_| RtControlClip::default());
        for (i, slot) in clips.iter_mut().enumerate() {
            *slot = RtControlClip {
                start_ticks: i as u32 * TICKS_PER_BAR,
                span_ticks: TICKS_PER_BAR,
                length_ticks: TICKS_PER_BAR,
                ..RtControlClip::default()
            };
        }
        seq.set_control_clips(0, Box::new(clips));
        let tables = seq.control_clips();
        let table = &tables[0];
        assert_eq!(table[0].start_ticks, 0);
        assert_eq!(
            table[MAX_TRACK_CLIPS - 1].start_ticks,
            (MAX_TRACK_CLIPS as u32 - 1) * TICKS_PER_BAR
        );
        assert_eq!(
            seq.arrangement_end_ticks(),
            MAX_TRACK_CLIPS as u32 * TICKS_PER_BAR,
            "the last clip must set the arrangement end"
        );
    }

    #[test]
    fn control_clips_are_independent_entities() {
        let mut seq = Sequencer::new(SR);
        let mut clips = std::array::from_fn(|_| RtControlClip::default());
        clips[5] = RtControlClip {
            start_ticks: 0,
            span_ticks: TICKS_PER_BAR,
            length_ticks: 96, // decoupled from any MIDI clip loop (D7)
            curve: {
                let mut curve = crate::realtime::automation::RtAutomation::default();
                curve.push(RtAutoPoint {
                    tick: 0,
                    value: 0.5,
                });
                curve
            },
            ..RtControlClip::default()
        };
        seq.set_control_clips(5, Box::new(clips));
        // out-of-range index ignored (a default table stands in for it)
        seq.set_control_clips(
            MAX_AUTO_TRACKS,
            Box::new(std::array::from_fn(|_| RtControlClip::default())),
        );
        let tables = seq.control_clips();
        assert_eq!(tables[5][5].length_ticks, 96);
        assert_eq!(tables[5][5].curve.points.len(), 1);
        assert!(
            tables
                .iter()
                .enumerate()
                .all(|(i, t)| i == 5 || !t[0].curve.is_active()),
            "other control tracks should keep default empty curves"
        );
        assert!(
            tables[5]
                .iter()
                .enumerate()
                .all(|(i, c)| i == 5 || !c.curve.is_active()),
            "other slots of track 5 should stay empty"
        );
        // Control clip writes do not disturb MIDI scheduling.
        place(
            &mut seq,
            0,
            0,
            256 * TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 60)],
        );
        seq.play();
        assert_eq!(ons(&run(&mut seq, 30)), vec![(0, 60)]);
    }

    #[test]
    fn track_count_gates_scheduling() {
        let mut seq = Sequencer::new(SR);
        place(
            &mut seq,
            5,
            0,
            256 * TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 60)],
        );
        seq.set_track_count(4);
        seq.play();
        assert!(
            ons(&run(&mut seq, 30)).is_empty(),
            "tracks beyond the active count should not schedule"
        );
        seq.set_track_count(8);
        seq.seek(0.0); // play resumes; rewind explicitly for the retry
        seq.play();
        assert_eq!(ons(&run(&mut seq, 30)), vec![(5, 60)]);
        // Clamped to the capacity limit.
        seq.set_track_count(MAX_MIDI_TRACKS + 10);
        assert_eq!(seq.track_count(), MAX_MIDI_TRACKS);
    }

    #[test]
    fn simultaneous_notes_on_one_track_both_release() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        // Two notes starting together on the same track (a chord): each must
        // get its own note off. A single per-track pending-off slot loses the
        // first one, hanging it forever on pitch-matching plugins.
        place(
            &mut seq,
            0,
            0,
            256 * TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[
                clip_note(0, TICKS_PER_STEP, 60),
                clip_note(0, TICKS_PER_STEP, 64),
            ],
        );
        seq.play();
        let events = run(&mut seq, 200);
        let ons = ons(&events);
        let offs: Vec<u8> = events
            .iter()
            .filter_map(|(_, e)| match e {
                NoteEvent::Off { note } => Some(*note),
                _ => None,
            })
            .collect();
        assert!(
            offs.contains(&60) && offs.contains(&64),
            "both simultaneous notes must receive an off; ons={ons:?} offs={offs:?}"
        );
    }

    #[test]
    fn play_resumes_and_pause_keeps_position() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        place(
            &mut seq,
            0,
            0,
            256 * TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 60)],
        );
        seq.play();
        run(&mut seq, 750); // half a bar
        let mid = seq.position_ticks();
        assert!(mid > 0.0, "the transport should have advanced");

        seq.pause();
        assert!(!seq.is_playing());
        assert_eq!(seq.position_ticks(), mid, "pause keeps the position");
        assert!(
            run(&mut seq, 100).is_empty(),
            "a paused transport schedules nothing"
        );

        // Play resumes from the paused position (U1), not from zero.
        seq.play();
        assert!(
            seq.position_ticks() >= mid,
            "resume must continue from the paused position"
        );

        // Stop rewinds to zero.
        seq.stop();
        assert_eq!(seq.position_ticks(), 0.0);
    }

    #[test]
    fn seek_repositions_the_scheduling_window() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        // A single note at the start of bar 2.
        place(
            &mut seq,
            0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 72)],
        );
        // Seek into bar 1 (before the clip) and play: the note fires.
        seq.seek(f64::from(TICKS_PER_QUARTER));
        seq.play();
        let events = run(&mut seq, 1_600); // ~1.3 bars
        assert_eq!(ons(&events), vec![(0, 72)]);

        // Seek past the arrangement end and play: the transport is already
        // beyond the end, so it auto-stops (D16) without scheduling.
        seq.seek(4.0 * f64::from(TICKS_PER_BAR));
        seq.play();
        assert!(ons(&run(&mut seq, 100)).is_empty());
        assert!(!seq.is_playing(), "a position past the end auto-stops");
    }

    #[test]
    fn seek_clears_pending_offs_from_the_old_position() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        place(
            &mut seq,
            0,
            0,
            256 * TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 60)],
        );
        seq.play();
        run(&mut seq, 2); // the on fired; the off is still pending
        seq.seek(4.0 * f64::from(TICKS_PER_BAR));
        // The transport keeps playing into fresh content: the clip's note
        // re-fires at its occurrence in the new window (on) and gets its own
        // off there. The OLD pre-seek pending off must be gone — exactly one
        // on and one off means nothing leaked from the old position.
        let events = run_from(&mut seq, 2 * BLOCK as u64, 100);
        let on_count = events
            .iter()
            .filter(|(_, e)| matches!(e, NoteEvent::On { .. }))
            .count();
        let off_count = events
            .iter()
            .filter(|(_, e)| matches!(e, NoteEvent::Off { .. }))
            .count();
        assert_eq!(
            (on_count, off_count),
            (1, 1),
            "only the new position's on/off pair; the pre-seek pending off must not survive: {events:?}"
        );
    }

    #[test]
    fn song_loop_wraps_and_keeps_playing() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        // One-bar clip (arrangement end = 1 bar) with a note at tick 0;
        // looping the whole bar must repeat the note every pass forever.
        place(
            &mut seq,
            0,
            0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 60)],
        );
        seq.set_loop_range(0, TICKS_PER_BAR);
        seq.play();
        // SR 48 kHz / 128-block: one bar = 750 blocks; 3 bars = 2_250.
        let fired = ons(&run(&mut seq, 2_250)); // three passes
        assert_eq!(fired.len(), 3, "one on per loop pass: {fired:?}");
        assert!(
            seq.is_playing(),
            "an active song loop suppresses the arrangement auto-stop"
        );
        assert!(
            seq.position_ticks() < f64::from(TICKS_PER_BAR) + 1.0,
            "the position stays inside the loop after wrapping"
        );
    }

    #[test]
    fn audition_stops_at_the_end_and_rewinds_to_start() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        place(
            &mut seq,
            0,
            0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 60)],
        );
        seq.set_audition_range(0, TICKS_PER_BAR);
        seq.play();
        // One bar = 750 blocks at 48 kHz / 128 frames; run past it.
        let fired = ons(&run(&mut seq, 1_000));
        assert_eq!(fired.len(), 1, "the audition plays once: {fired:?}");
        assert!(!seq.is_playing(), "the audition auto-stops at its end");
        assert!(
            seq.position_ticks() < 1.0,
            "the transport rewinds to the audition start, not to 0 or the end"
        );
    }

    #[test]
    fn audition_takes_priority_over_the_song_loop() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        place(
            &mut seq,
            0,
            0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 60)],
        );
        seq.set_loop_range(0, TICKS_PER_BAR);
        seq.set_audition_range(0, TICKS_PER_BAR);
        seq.play();
        let fired = ons(&run(&mut seq, 1_500));
        assert_eq!(
            fired.len(),
            1,
            "the audition must not wrap like the song loop: {fired:?}"
        );
        assert!(!seq.is_playing(), "the audition still auto-stops");
    }

    #[test]
    fn degenerate_audition_range_is_ignored() {
        let mut seq = Sequencer::new(SR);
        seq.set_audition_range(0, 0);
        assert!(!seq.audition_active(), "0/0 disables");
        seq.set_audition_range(100, 100);
        assert!(!seq.audition_active(), "end <= start disables");
        seq.set_audition_range(200, 100);
        assert!(!seq.audition_active(), "reversed range disables");
        seq.set_audition_range(100, 200);
        assert!(seq.audition_active());
        seq.set_audition_range(0, 0);
        assert!(!seq.audition_active(), "clearing disables again");
    }

    #[test]
    fn audition_keeps_its_end_after_a_seek_inside_the_range() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        place(
            &mut seq,
            0,
            0,
            4 * TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 60)],
        );
        seq.set_audition_range(0, 2 * TICKS_PER_BAR);
        seq.play();
        // Seek into the second bar: the next note fires once, and the
        // original audition end (not the clip end) still stops the transport.
        seq.seek(f64::from(TICKS_PER_BAR));
        let fired = ons(&run(&mut seq, 1_000));
        assert_eq!(fired.len(), 1, "one note at the seek target: {fired:?}");
        assert!(!seq.is_playing(), "the original audition end still applies");
    }

    #[test]
    fn long_note_keeps_full_duration_across_loop_wrap() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        // A note starting one 16th before the loop end whose off lands
        // beyond it: the off wraps to (start + length) - (end - start) of
        // the next pass instead of being lost.
        place(
            &mut seq,
            0,
            0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(
                TICKS_PER_BAR - TICKS_PER_STEP,
                2 * TICKS_PER_STEP,
                60,
            )],
        );
        seq.set_loop_range(0, TICKS_PER_BAR);
        seq.play();
        let events = run(&mut seq, 1_600); // two passes + tail (bar = 750 blocks)
        let kinds: Vec<&str> = events
            .iter()
            .map(|(_, e)| match e {
                NoteEvent::On { .. } => "on",
                NoteEvent::Off { .. } => "off",
            })
            .collect();
        // Each pass: an on near the loop end, its off `length` ticks later
        // (the sample clock is continuous across the wrap, so the long note
        // keeps its full duration instead of hanging or being clipped).
        assert_eq!(
            kinds,
            vec!["on", "off", "on", "off"],
            "each pass's long note must release at its natural length: {kinds:?}"
        );
    }

    #[test]
    fn degenerate_loop_range_is_disabled() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        place(
            &mut seq,
            0,
            0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[clip_note(0, TICKS_PER_STEP, 60)],
        );
        // end == 0 and end <= start both mean "no loop".
        seq.set_loop_range(0, 0);
        seq.play();
        run(&mut seq, 2_255); // past the 1-bar arrangement end
        assert!(!seq.is_playing(), "no loop: the auto-stop applies");

        seq.seek(0.0);
        seq.set_loop_range(TICKS_PER_BAR, TICKS_PER_BAR); // equal: disabled
        seq.play();
        run(&mut seq, 2_255);
        assert!(!seq.is_playing(), "an equal range is a disabled loop");
    }

    /// U3b D3: the curve override wins while set, and clearing it falls back
    /// to the user's base value — never to "the last curve value".
    #[test]
    fn tempo_override_overrides_base_until_cleared() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        assert!((seq.base_bpm() - 120.0).abs() < 1e-6);
        assert!((seq.effective_bpm() - 120.0).abs() < 1e-6);

        seq.set_bpm_override(240.0);
        assert!(
            (seq.effective_bpm() - 240.0).abs() < 1e-6,
            "the curve wins over the transport field"
        );
        assert!(
            (seq.base_bpm() - 120.0).abs() < 1e-6,
            "the base value is untouched"
        );

        seq.clear_bpm_override();
        assert!(
            (seq.effective_bpm() - 120.0).abs() < 1e-6,
            "outside every tempo clip the transport returns to base"
        );

        // Curve values are clamped to the transport's own range; non-finite
        // values are ignored (the previous override or base stays).
        seq.set_bpm_override(10_000.0);
        assert!((seq.effective_bpm() - MAX_BPM).abs() < 1e-6);
        seq.set_bpm_override(f32::NAN);
        assert!(
            (seq.effective_bpm() - MAX_BPM).abs() < 1e-6,
            "a non-finite curve value must not poison the clock"
        );
    }

    /// U11 D2: audio clips convert ticks↔seconds at the **base** tempo, so
    /// `base_sec_per_tick` must ignore the tempo curve override entirely.
    #[test]
    fn base_sec_per_tick_ignores_the_tempo_curve() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);
        let want = 60.0 / (120.0 * 960.0);
        assert!((seq.base_sec_per_tick() - want).abs() < 1e-12);

        seq.set_bpm_override(240.0);
        assert!((seq.effective_bpm() - 240.0).abs() < 1e-6);
        assert!(
            (seq.base_sec_per_tick() - want).abs() < 1e-12,
            "audio timing must follow the base tempo, not the curve"
        );

        seq.set_bpm(60.0);
        assert!((seq.base_sec_per_tick() - 60.0 / (60.0 * 960.0)).abs() < 1e-12);
    }

    /// U3b: the override only lives while the transport is running (automation
    /// is evaluated only while playing); a pause/stop drops it so the field
    /// reads the base tempo again. `seek` keeps it — the next block re-samples
    /// at the target position (D4).
    #[test]
    fn transport_edges_drop_the_tempo_override() {
        let mut seq = Sequencer::new(SR);
        seq.set_bpm(120.0);

        seq.play();
        seq.set_bpm_override(180.0);
        seq.pause();
        assert!((seq.effective_bpm() - 120.0).abs() < 1e-6, "pause: base");

        seq.play();
        seq.set_bpm_override(180.0);
        seq.stop();
        assert!((seq.effective_bpm() - 120.0).abs() < 1e-6, "stop: base");

        seq.play();
        seq.set_bpm_override(180.0);
        seq.seek(2.0 * f64::from(TICKS_PER_BAR));
        assert!(
            (seq.effective_bpm() - 180.0).abs() < 1e-6,
            "seek keeps the sampled override until the next block re-samples"
        );
    }
}
