//! RT-safety audit for the built-in effects (spec `.agents/spec/effects.md`
//! §11 test 8).
//!
//! What is audited: `set_param` and `process` on [`EqProcessor`],
//! [`CompressorProcessor`] and [`DelayProcessor`] must perform **zero heap
//! allocations** so they can run inside the audio callback (AGENTS.md
//! real-time iron rules). Construction-time work (`new`, the `Arc` for the
//! meter handle) is control-thread work by design and sits outside every
//! audit scope.
//!
//! How: a counting global allocator wraps every allocation of this test
//! binary; an [`AuditScope`] counts allocations between `begin()` and `end()`.
//! Tests are serialized through [`AUDIT_LOCK`] because the counter is global.
//!
//! SAFETY: `unsafe impl GlobalAlloc` is required for the counting allocator. It
//! is a thin pass-through to `std::alloc::System` with one atomic op and
//! performs no allocation itself, so it cannot recurse or deadlock. It is
//! linked only into this test binary; the engine crate itself stays
//! `#![forbid(unsafe_code)]`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use glitcherz_engine::realtime::buffer::AudioBuffer;
use glitcherz_engine::realtime::commands::{NoteEvent, ParamId};
use glitcherz_engine::realtime::context::ProcessContext;
use glitcherz_engine::realtime::processor::Processor;
use glitcherz_engine::realtime::{
    BitcrusherProcessor, ChorusProcessor, CompressorProcessor, DelayProcessor, EffectMeters,
    EqProcessor, FlangerProcessor, LimiterProcessor, ModalProcessor, ModulatorProcessor,
    OrganProcessor, PhaserProcessor, PluckProcessor, ReverbProcessor, SaturationProcessor,
    VocoderProcessor, WavetableProcessor,
};

// ---------------------------------------------------------------------------
// Counting allocator
// ---------------------------------------------------------------------------

static COUNT: AtomicU64 = AtomicU64::new(0);
static COUNTING: AtomicBool = AtomicBool::new(false);

struct CountingAllocator;

// SAFETY: stateless pass-through around `System`.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            COUNT.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: forwarded to the system allocator with a valid layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` was returned by `System.alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            COUNT.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: forwarded to the system allocator with a valid layout.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            COUNT.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: forwarded to the system allocator with a valid layout.
        unsafe { System.alloc_zeroed(layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Counts heap allocations until `end()` (or drop).
struct AuditScope;

impl AuditScope {
    fn begin() -> Self {
        COUNT.store(0, Ordering::Relaxed);
        COUNTING.store(true, Ordering::Relaxed);
        AuditScope
    }

    /// Stops counting and returns how many allocations were observed.
    fn end(&self) -> u64 {
        COUNTING.store(false, Ordering::Relaxed);
        COUNT.load(Ordering::Relaxed)
    }
}

impl Drop for AuditScope {
    fn drop(&mut self) {
        COUNTING.store(false, Ordering::Relaxed);
    }
}

fn assert_zero_alloc(scope: &AuditScope, what: &str) {
    let n = scope.end();
    assert!(n == 0, "{what} performed {n} heap allocations (expected 0)");
}

// ---------------------------------------------------------------------------
// Fixtures (built outside every audit scope)
// ---------------------------------------------------------------------------

const SR: f32 = 48_000.0;
const BLOCK: usize = 128;
const SLOTS: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];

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

/// A pre-filled stereo buffer (allocated before the scope opens).
fn fixture() -> AudioBuffer {
    let mut buffer = AudioBuffer::new(2, BLOCK);
    buffer.set_len(BLOCK);
    for ch in 0..2 {
        if let Some(channel) = buffer.channel_mut(ch) {
            for (index, sample) in channel.iter_mut().enumerate() {
                *sample = ((index as f32) * 0.05).sin() * 0.8;
            }
        }
    }
    buffer
}

/// Drives one processor through `blocks` blocks of parameter churn and audio.
fn exercise(processor: &mut dyn Processor, buffer: &mut AudioBuffer, blocks: usize) {
    for block in 0..blocks {
        for (index, slot) in SLOTS.iter().enumerate() {
            // Sweep every slot so no branch stays cold.
            let value = ((block + index) as f32 * 0.37).sin();
            processor.set_param(ParamId::BuiltinParam(*slot), value);
            processor.set_param(ParamId::BuiltinParam(*slot), f32::NAN);
        }
        processor.process(&ctx(), buffer);
    }
}

/// Every built-in effect, in one test.
///
/// Deliberately **one** test function: the allocation counter is global and
/// the test harness runs test functions on parallel threads, whose bookkeeping
/// allocations would land inside another test's counting window (flaky, and
/// not the audited code's fault). A single test means a single worker thread
/// while `COUNTING` is on.
#[test]
fn built_in_effects_are_allocation_free() {
    // Eq: parameter churn while rendering.
    let mut eq = EqProcessor::new(SR);
    let mut eq_buffer = fixture();
    exercise(&mut eq, &mut eq_buffer, 2);
    let scope = AuditScope::begin();
    exercise(&mut eq, &mut eq_buffer, 64);
    assert_zero_alloc(&scope, "EqProcessor process/set_param");

    // Compressor: same, with a meter handle attached (the RT path writes it).
    let meters = Arc::new(EffectMeters::new());
    let mut comp = CompressorProcessor::with_meters(SR, Some(meters));
    let mut comp_buffer = fixture();
    exercise(&mut comp, &mut comp_buffer, 2);
    let scope = AuditScope::begin();
    exercise(&mut comp, &mut comp_buffer, 64);
    assert_zero_alloc(&scope, "CompressorProcessor process/set_param");

    // Delay: the E1 baseline, kept in the same audit so a regression in the
    // shared parameter bank shows up here too.
    let mut delay = DelayProcessor::new(SR);
    let mut delay_buffer = fixture();
    exercise(&mut delay, &mut delay_buffer, 2);
    let scope = AuditScope::begin();
    exercise(&mut delay, &mut delay_buffer, 64);
    assert_zero_alloc(&scope, "DelayProcessor process/set_param");

    // Reverb: the FDN runs feedback, filters and the Hadamard matrix per
    // sample; it must stay allocation-free.
    let mut reverb = ReverbProcessor::new(SR);
    let mut reverb_buffer = fixture();
    exercise(&mut reverb, &mut reverb_buffer, 2);
    let scope = AuditScope::begin();
    exercise(&mut reverb, &mut reverb_buffer, 64);
    assert_zero_alloc(&scope, "ReverbProcessor process/set_param");

    // Chorus / Flanger: fractional reads and (for the flanger) feedback every
    // sample; both must stay allocation-free.
    let mut chorus = ChorusProcessor::new(SR);
    let mut chorus_buffer = fixture();
    exercise(&mut chorus, &mut chorus_buffer, 2);
    let scope = AuditScope::begin();
    exercise(&mut chorus, &mut chorus_buffer, 64);
    assert_zero_alloc(&scope, "ChorusProcessor process/set_param");

    let mut flanger = FlangerProcessor::new(SR);
    let mut flanger_buffer = fixture();
    exercise(&mut flanger, &mut flanger_buffer, 2);
    let scope = AuditScope::begin();
    exercise(&mut flanger, &mut flanger_buffer, 64);
    assert_zero_alloc(&scope, "FlangerProcessor process/set_param");

    // Bitcrusher (E5): per-block quantizer state and a per-sample hold; the
    // powf for the bit depth must stay at block rate.
    let mut crusher = BitcrusherProcessor::new(SR);
    let mut crusher_buffer = fixture();
    exercise(&mut crusher, &mut crusher_buffer, 2);
    let scope = AuditScope::begin();
    exercise(&mut crusher, &mut crusher_buffer, 64);
    assert_zero_alloc(&scope, "BitcrusherProcessor process/set_param");

    // Phaser (E5): block-boundary coefficient planning (tan at block rate)
    // plus a per-sample TPT cascade.
    let mut phaser = PhaserProcessor::new(SR);
    let mut phaser_buffer = fixture();
    exercise(&mut phaser, &mut phaser_buffer, 2);
    let scope = AuditScope::begin();
    exercise(&mut phaser, &mut phaser_buffer, 64);
    assert_zero_alloc(&scope, "PhaserProcessor process/set_param");

    // Saturation (E5): the polyphase halfband arms run per sample at 2×;
    // coefficients and mode dispatch stay at block rate.
    let mut saturation = SaturationProcessor::new(SR);
    let mut saturation_buffer = fixture();
    exercise(&mut saturation, &mut saturation_buffer, 2);
    let scope = AuditScope::begin();
    exercise(&mut saturation, &mut saturation_buffer, 64);
    assert_zero_alloc(&scope, "SaturationProcessor process/set_param");

    // Limiter (E5): the monotone window deque and the delay ring are fixed
    // capacity; the gain envelope is plain arithmetic.
    let mut limiter = LimiterProcessor::new(SR);
    let mut limiter_buffer = fixture();
    exercise(&mut limiter, &mut limiter_buffer, 2);
    let scope = AuditScope::begin();
    exercise(&mut limiter, &mut limiter_buffer, 64);
    assert_zero_alloc(&scope, "LimiterProcessor process/set_param");

    // Z0: the two-buffer path must stay allocation-free too. The graph owns
    // the aux scratch; the processor only reads it.
    let mut ring = ModulatorProcessor::new(SR);
    let mut main = fixture();
    let aux = fixture();
    for _ in 0..2 {
        ring.set_param(ParamId::BuiltinParam(0), 0.7);
        ring.process_with_aux(&ctx(), &mut main, Some(&aux));
    }
    let scope = AuditScope::begin();
    for block in 0..64 {
        ring.set_param(ParamId::BuiltinParam(0), (block as f32 * 0.37).sin());
        ring.process_with_aux(&ctx(), &mut main, Some(&aux));
    }
    assert_zero_alloc(&scope, "ModulatorProcessor process_with_aux");

    // Z1: the sidechain compressor reads a second buffer instead of the
    // programme; the keyed branch must not allocate either.
    let mut keyed = CompressorProcessor::new(SR);
    let mut main = fixture();
    let key = fixture();
    for _ in 0..2 {
        keyed.set_param(ParamId::BuiltinParam(0), -18.0);
        keyed.process_with_aux(&ctx(), &mut main, Some(&key));
    }
    let scope = AuditScope::begin();
    for block in 0..64 {
        keyed.set_param(ParamId::BuiltinParam(1), 2.0 + (block as f32 * 0.11).sin());
        keyed.set_param(
            ParamId::BuiltinParam(8),
            if block % 2 == 0 { 1.0 } else { 0.0 },
        );
        keyed.process_with_aux(&ctx(), &mut main, Some(&key));
    }
    assert_zero_alloc(&scope, "CompressorProcessor sidechain process_with_aux");

    // B1: the modal engine is a generator, so the strike path is audited too —
    // `note_event` must not allocate, and the 16-voice pool plus the mono
    // scratch are built in `new` (control thread).
    let mut modal = ModalProcessor::new(SR);
    let mut modal_buffer = fixture();
    for block in 0..2 {
        modal.note_event(NoteEvent::On {
            note: 60 + block as u8,
            velocity: 0.9,
        });
        modal.process(&ctx(), &mut modal_buffer);
    }
    let scope = AuditScope::begin();
    for block in 0..64 {
        // Every branch: preset swaps and decay/pitch edits set `tables_dirty`
        // and force a retune inside `process`.
        modal.set_param(ParamId::ModalPreset, (block % 4) as f32);
        modal.set_param(ParamId::ModalDecay, 0.25 + (block as f32) * 0.05);
        modal.set_param(ParamId::ModalBeating, (block as f32 * 0.21).sin());
        modal.set_param(ParamId::ModalHardness, 0.5);
        modal.set_param(ParamId::ModalBrightness, 0.7);
        modal.set_param(ParamId::ModalGain, 1.0);
        modal.set_param(ParamId::PitchOffset, (block as f32 * 0.37).sin() * 12.0);
        modal.note_event(NoteEvent::On {
            note: 48 + (block % 24) as u8,
            velocity: 1.0,
        });
        modal.process(&ctx(), &mut modal_buffer);
        // A pitch-matched release must keep the tail (struck semantics).
        modal.note_event(NoteEvent::Off {
            note: 48 + (block % 24) as u8,
        });
    }
    modal.note_event(NoteEvent::Off { note: 0 });
    assert_zero_alloc(&scope, "ModalProcessor process/note_event/set_param");

    // S1: the pluck engine is a generator as well. `new` builds the 16 delay
    // rings and the mono scratch (about 1 MiB, control thread); everything the
    // audio thread touches afterwards — including the excitation fill and the
    // pool's voice stealing — must be preallocated.
    let mut pluck = PluckProcessor::new(SR);
    let mut pluck_buffer = fixture();
    for block in 0..2 {
        pluck.note_event(NoteEvent::On {
            note: 55 + block as u8,
            velocity: 0.9,
        });
        pluck.process(&ctx(), &mut pluck_buffer);
    }
    let scope = AuditScope::begin();
    for block in 0..64 {
        pluck.set_param(ParamId::PluckDecay, 0.5 + (block as f32) * 0.2);
        pluck.set_param(ParamId::PluckDamping, (block as f32 * 0.13).sin().abs());
        pluck.set_param(ParamId::PluckBrightness, 1.0 - (block % 5) as f32 * 0.2);
        pluck.set_param(ParamId::PluckRelease, 0.02 + (block as f32) * 0.01);
        pluck.set_param(ParamId::PluckGain, 0.8);
        pluck.set_param(ParamId::PitchOffset, (block as f32 * 0.29).sin() * 12.0);
        pluck.note_event(NoteEvent::On {
            note: 36 + (block % 36) as u8,
            velocity: 1.0,
        });
        pluck.process(&ctx(), &mut pluck_buffer);
        pluck.note_event(NoteEvent::Off {
            note: 36 + (block % 36) as u8,
        });
    }
    // The blanket sentinel takes the bulk-damp branch.
    pluck.note_event(NoteEvent::Off { note: 0 });
    assert_zero_alloc(&scope, "PluckProcessor process/note_event/set_param");

    // S2: the organ is a generator too, and its inner loop is the widest of the
    // three (nine `sinf` calls per sample with a full registration). The audit
    // sweeps every drawbar so the mask rebuild runs inside the scope.
    let mut organ = OrganProcessor::new(SR);
    let mut organ_buffer = fixture();
    for block in 0..2 {
        organ.note_event(NoteEvent::On {
            note: 60 + block as u8,
            velocity: 0.9,
        });
        organ.process(&ctx(), &mut organ_buffer);
    }
    let scope = AuditScope::begin();
    for block in 0..64 {
        for index in 0..9u8 {
            organ.set_param(
                ParamId::OrganBar(index),
                ((block as f32) * 0.37 + f32::from(index)).sin() * 4.0 + 4.0,
            );
        }
        organ.set_param(ParamId::OrganPercussion, 0.8);
        organ.set_param(ParamId::OrganPercussionDecay, 0.2 + (block as f32) * 0.02);
        organ.set_param(
            ParamId::OrganPercussionHarmonic,
            if block % 2 == 0 { 1.0 } else { 0.0 },
        );
        organ.set_param(ParamId::OrganAttack, 0.001 + (block as f32) * 0.001);
        organ.set_param(ParamId::OrganRelease, 0.02 + (block as f32) * 0.01);
        organ.set_param(ParamId::OrganGain, 1.0);
        organ.set_param(ParamId::PitchOffset, (block as f32 * 0.29).sin() * 12.0);
        organ.note_event(NoteEvent::On {
            note: 36 + (block % 36) as u8,
            velocity: 1.0,
        });
        organ.process(&ctx(), &mut organ_buffer);
        organ.note_event(NoteEvent::Off {
            note: 36 + (block % 36) as u8,
        });
    }
    organ.note_event(NoteEvent::Off { note: 0 });
    assert_zero_alloc(&scope, "OrganProcessor process/note_event/set_param");

    // S3: the wavetable reads a process-wide bank through a `&'static` slice.
    // The audit sweeps `position` and the pitch so both the frame blend and the
    // band-limited level selection run inside the scope.
    let mut wavetable = WavetableProcessor::new(SR);
    let mut wavetable_buffer = fixture();
    for block in 0..2 {
        wavetable.note_event(NoteEvent::On {
            note: 60 + block as u8,
            velocity: 0.9,
        });
        wavetable.process(&ctx(), &mut wavetable_buffer);
    }
    let scope = AuditScope::begin();
    for block in 0..64 {
        wavetable.set_param(ParamId::WavetablePosition, (block as f32 * 0.11).fract());
        wavetable.set_param(ParamId::WavetableAttack, 0.001 + (block as f32) * 0.001);
        wavetable.set_param(ParamId::WavetableRelease, 0.02 + (block as f32) * 0.01);
        wavetable.set_param(ParamId::WavetableGain, 1.0);
        wavetable.set_param(ParamId::PitchOffset, (block as f32 * 0.29).sin() * 12.0);
        wavetable.note_event(NoteEvent::On {
            note: 36 + (block % 60) as u8,
            velocity: 1.0,
        });
        wavetable.process(&ctx(), &mut wavetable_buffer);
        wavetable.note_event(NoteEvent::Off {
            note: 36 + (block % 60) as u8,
        });
    }
    wavetable.note_event(NoteEvent::Off { note: 0 });
    assert_zero_alloc(&scope, "WavetableProcessor process/note_event/set_param");

    // Z2: 16 bands x 2 banks per channel, all of them fixed-size arrays. The
    // audit alternates the parameter set so the per-block coefficient rebuild
    // (including the `powf` band spacing) runs inside the scope.
    let mut vocoder = VocoderProcessor::new(SR);
    let mut carrier = fixture();
    let modulator = fixture();
    for _ in 0..2 {
        vocoder.set_param(ParamId::BuiltinParam(2), 4.0);
        vocoder.process_with_aux(&ctx(), &mut carrier, Some(&modulator));
    }
    let scope = AuditScope::begin();
    for block in 0..64 {
        vocoder.set_param(ParamId::BuiltinParam(0), 1.0 + (block as f32) * 0.5);
        vocoder.set_param(ParamId::BuiltinParam(1), 20.0 + block as f32);
        vocoder.set_param(ParamId::BuiltinParam(2), 0.7 + (block as f32) * 0.2);
        vocoder.set_param(ParamId::BuiltinParam(3), 60.0 + (block as f32) * 10.0);
        vocoder.set_param(ParamId::BuiltinParam(4), 4_000.0 + (block as f32) * 50.0);
        vocoder.set_param(ParamId::BuiltinParam(5), 0.5);
        vocoder.set_param(ParamId::BuiltinParam(6), 0.9);
        vocoder.set_param(ParamId::BuiltinParam(7), (block as f32 * 0.37).sin() * 6.0);
        vocoder.process_with_aux(&ctx(), &mut carrier, Some(&modulator));
    }
    assert_zero_alloc(&scope, "VocoderProcessor process_with_aux/set_param");

    // The meter handle itself is written from the audio thread.
    let meters = EffectMeters::new();
    let scope = AuditScope::begin();
    for block in 0..256 {
        meters.store(-(block as f32) * 0.01, 0.5, 0.25);
        let _ = meters.read();
    }
    assert_zero_alloc(&scope, "EffectMeters store/read");
}
