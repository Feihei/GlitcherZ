//! U6/U11 integration tests for [`AudioTrackProcessor`] (spec
//! `.agents/spec/audio-trim.md` D1/D2, `.agents/spec/audio-track.md` D7).
//!
//! U11 replaced the tick-domain proportional stretch with a seconds-domain
//! **trim window** at native rate: `RtAudioClip` carries `source_offset` /
//! `source_len` (seconds) and `sec_per_tick` maps transport ticks onto
//! seconds at the base tempo. Fixtures are self-generated wavs (hound
//! `WavWriter`), so everything runs in plain `cargo test`. The mandatory
//! voice test pairs (AGENTS.md) are `silence_when_transport_inactive` and
//! `extreme_tables_stay_finite`.

use std::path::PathBuf;
use std::sync::Arc;

use glitcherz_engine::realtime::audio_track::{
    AudioClipTable, AudioTrackProcessor, DECLICK_S, RtAudioClip, empty_clip_table,
};
use glitcherz_engine::realtime::buffer::AudioBuffer;
use glitcherz_engine::realtime::context::ProcessContext;
use glitcherz_engine::realtime::processor::Processor;
use glitcherz_engine::sample::SampleData;

const SR: f32 = 48_000.0;
const BLOCK: usize = 128;
/// Ticks per block at 120 BPM, 960 PPQ, 48 kHz: `120/60 × 960 / 48000 × 128`.
const DT_TICKS: f64 = 5.12;
/// Seconds per tick at the base tempo (120 BPM, 960 PPQ).
const SPT: f64 = 60.0 / (120.0 * 960.0);
/// Output frames the boundary ramp spans at [`SR`] (F-056: 2 ms = 96).
const RAMP_FRAMES: usize = (DECLICK_S * SR as f64) as usize;

fn ctx_at(song_ticks: f64) -> ProcessContext {
    ProcessContext {
        sample_rate: SR,
        frames: BLOCK,
        playback_sample_pos: 0,
        song_ticks,
        transport_dt_ticks: DT_TICKS,
        transport_active: true,
        sec_per_tick: SPT,
    }
}

fn ctx_inactive() -> ProcessContext {
    ProcessContext {
        transport_active: false,
        ..ctx_at(0.0)
    }
}

/// Writes a mono 16-bit **constant-amplitude** wav (gain / stacking
/// assertions compare block peaks directly).
fn flat_fixture(name: &str, frames: usize) -> PathBuf {
    let path = std::env::temp_dir().join(format!("glitcherz-audiotrack-{name}.wav"));
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&path, spec).expect("fixture create");
    for _ in 0..frames {
        writer.write_sample(i16::MAX).expect("fixture write");
    }
    writer.finalize().expect("fixture finalize");
    path
}

/// Writes a mono 16-bit ramp wav (`src[i] = i/n`): native-rate read
/// assertions are exact at integer wav positions.
fn ramp_fixture(name: &str, frames: usize) -> PathBuf {
    let path = std::env::temp_dir().join(format!("glitcherz-audiotrack-{name}.wav"));
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&path, spec).expect("fixture create");
    for i in 0..frames {
        let v = i as f32 / frames as f32;
        writer
            .write_sample((v * i16::MAX as f32) as i16)
            .expect("fixture write");
    }
    writer.finalize().expect("fixture finalize");
    path
}

fn load(path: &std::path::Path) -> Arc<SampleData> {
    Arc::new(SampleData::load(path).expect("fixture must decode"))
}

fn table(clips: &[RtAudioClip]) -> AudioClipTable {
    let mut t = empty_clip_table();
    for (slot, clip) in clips.iter().enumerate().take(t.len()) {
        t[slot] = Some(clip.clone());
    }
    t
}

/// One clip: `start` in ticks, `offset`/`len` (the trim window) in seconds.
fn one_clip(data: Arc<SampleData>, start: f64, offset: f64, len: f64, gain: f32) -> AudioClipTable {
    table(&[RtAudioClip {
        start_ticks: start,
        source_offset: offset,
        source_len: len,
        data,
        gain,
        muted: false,
        fade_in_s: 0.0,
        fade_out_s: 0.0,
    }])
}

fn render(proc: &mut AudioTrackProcessor, ctx: &ProcessContext) -> Vec<f32> {
    let mut buffer = AudioBuffer::new(2, BLOCK);
    buffer.set_len(BLOCK);
    buffer.clear();
    proc.process(ctx, &mut buffer);
    buffer.channel(0).unwrap().to_vec()
}

fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0f32, |m, s| m.max(s.abs()))
}

/// Gain the head ramp applies at output frame `j` (F-056: linear over
/// [`DECLICK_S`], then unity). Lets read-position assertions keep their exact
/// expectations while the first 96 frames fade in.
fn head_ramp(j: usize) -> f32 {
    (j as f64 / (DECLICK_S * SR as f64)).min(1.0) as f32
}

/// Samples past the head ramp — the region where the clip plays at full
/// level, i.e. the part old assertions were written against.
fn settled(samples: &[f32]) -> &[f32] {
    &samples[RAMP_FRAMES.min(samples.len())..]
}

/// Largest jump between two consecutive samples (the click metric).
fn max_step(samples: &[f32]) -> f32 {
    samples
        .windows(2)
        .fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()))
}

// ---------------------------------------------------------------------------
// Mandatory voice tests (AGENTS.md)
// ---------------------------------------------------------------------------

#[test]
fn silence_when_transport_inactive() {
    let data = load(&flat_fixture("stop", 4096));
    let mut proc = AudioTrackProcessor::new(one_clip(data, 0.0, 0.0, 1.0, 1.0));
    // The clip covers the position — but the transport is stopped, so the
    // block must be silent (a frozen position would otherwise replay the
    // same frames forever).
    let out = render(&mut proc, &ctx_inactive());
    assert!(
        out.iter().all(|s| s.abs() < 1e-9),
        "stopped transport must be silent"
    );
}

/// B2: a muted clip keeps its table slot and trim window but renders
/// nothing; clearing the flag brings the exact same clip back.
#[test]
fn muted_clip_renders_silence() {
    let data = load(&flat_fixture("mute", 4096));
    let clip = |muted: bool| {
        table(&[RtAudioClip {
            start_ticks: 0.0,
            source_offset: 0.0,
            source_len: 0.05,
            data: Arc::clone(&data),
            gain: 1.0,
            muted,
            fade_in_s: 0.0,
            fade_out_s: 0.0,
        }])
    };
    let mut muted = AudioTrackProcessor::new(clip(true));
    let out = render(&mut muted, &ctx_at(0.0));
    assert!(peak(&out) < 1e-9, "a muted clip must be silent");

    let mut audible = AudioTrackProcessor::new(clip(false));
    let out = render(&mut audible, &ctx_at(0.0));
    assert!(peak(&out) > 0.1, "clearing the flag restores playback");
}

#[test]
fn extreme_tables_stay_finite() {
    let data = load(&flat_fixture("extreme", 4096));
    let mut proc = AudioTrackProcessor::new(table(&[
        RtAudioClip {
            start_ticks: 0.0,
            source_offset: 0.0,
            source_len: 1.0,
            data: Arc::clone(&data),
            gain: f32::NAN,
            muted: false,
            fade_in_s: 0.0,
            fade_out_s: 0.0,
        },
        RtAudioClip {
            start_ticks: f64::NAN,
            source_offset: f64::NAN,
            source_len: 1.0,
            data: Arc::clone(&data),
            gain: f32::INFINITY,
            muted: false,
            fade_in_s: 0.0,
            fade_out_s: 0.0,
        },
        RtAudioClip {
            start_ticks: 0.0,
            source_offset: 0.0,
            source_len: 0.0,
            data: Arc::clone(&data),
            gain: 1.0,
            muted: false,
            fade_in_s: 0.0,
            fade_out_s: 0.0,
        },
    ]));
    let out = render(&mut proc, &ctx_at(0.0));
    assert!(
        out.iter().all(|s| s.is_finite()),
        "NaN gain must not poison the render"
    );
}

// ---------------------------------------------------------------------------
// Playback math (U11 D1/D2): native rate over a trim window
// ---------------------------------------------------------------------------

#[test]
fn flat_clip_plays_at_unit_gain() {
    let data = load(&flat_fixture("flat", 4096));
    let mut proc = AudioTrackProcessor::new(one_clip(data, 0.0, 0.0, 1.0, 1.0));
    let out = render(&mut proc, &ctx_at(0.0));
    assert!(
        settled(&out).iter().all(|s| (*s - 1.0).abs() < 2e-3),
        "constant wav must render at unit amplitude past the declick, got {:?}..",
        &out[RAMP_FRAMES..RAMP_FRAMES + 4]
    );
}

#[test]
fn native_rate_reads_one_wav_frame_per_output_frame() {
    // 1× playback at the engine's sample rate: output frame `j` reads wav
    // frame `j` (the ramp slope is 1/n). This is what "no stretch" means.
    let n = 4096;
    let ramp = load(&ramp_fixture("rate", n));
    let mut proc = AudioTrackProcessor::new(one_clip(ramp, 0.0, 0.0, 1.0, 1.0));
    let out = render(&mut proc, &ctx_at(0.0));
    for j in [0usize, 1, 64, 127] {
        // F-056: the head ramp scales the first frames; divide it out so the
        // assertion still measures the read position, not the fade shape.
        let expect = j as f32 / n as f32 * head_ramp(j);
        assert!(
            (out[j] - expect).abs() < 2e-3,
            "frame {j}: expected the native-rate read {expect}, got {}",
            out[j]
        );
    }
}

#[test]
fn trim_length_does_not_change_the_read_rate() {
    // U11: unlike the old proportional stretch, growing the window plays
    // *more* of the wav — it does not slow the read. Two clips sharing a
    // window start read identically until the shorter window runs out.
    let n = 4096;
    let ramp = load(&ramp_fixture("len", n));
    let mut short = AudioTrackProcessor::new(one_clip(Arc::clone(&ramp), 0.0, 0.0, 0.05, 1.0));
    let out_short = render(&mut short, &ctx_at(0.0));
    let mut long = AudioTrackProcessor::new(one_clip(ramp, 0.0, 0.0, 0.10, 1.0));
    let out_long = render(&mut long, &ctx_at(0.0));
    for (j, (a, b)) in out_short.iter().zip(out_long.iter()).enumerate() {
        assert!(
            (a - b).abs() < 1e-6,
            "frame {j}: length must not alter the read rate ({a} vs {b})"
        );
    }
}

#[test]
fn mid_clip_start_reads_the_absolute_offset() {
    // Loop wrap / seek need no cursor: a clip starting at tick 192 reads
    // straight from the absolute wav position (0.1 s → wav frame 4800),
    // unrelated to any clip length.
    let n = 19_200;
    let ramp = load(&ramp_fixture("mid", n));
    let mut proc = AudioTrackProcessor::new(one_clip(ramp, 0.0, 0.0, 0.5, 1.0));
    let out = render(&mut proc, &ctx_at(192.0));
    let expect = 4800.0 / n as f32;
    assert!(
        (out[0] - expect).abs() < 2e-3,
        "mid-clip start must read the absolute position, got {}",
        out[0]
    );
}

#[test]
fn source_offset_selects_the_window_start() {
    // `source_offset` picks where inside the wav the window begins: 0.02 s
    // is wav frame 960 (ramp slope 1/4096). Read past the head ramp so the
    // 2 ms declick does not colour the expectation.
    let n = 4096;
    let ramp = load(&ramp_fixture("offset", n));
    let mut proc = AudioTrackProcessor::new(one_clip(ramp, 0.0, 0.02, 0.05, 1.0));
    let out = render(&mut proc, &ctx_at(0.0));
    let j = RAMP_FRAMES + 4;
    let expect = (960.0 + j as f32) / n as f32;
    assert!(
        (out[j] - expect).abs() < 2e-3,
        "offset must shift the read window, got {} at frame {j} (want {expect})",
        out[j]
    );
}

#[test]
fn trim_head_keeps_the_content_aligned() {
    // Cut the head at 0.05 s: start moves to tick 96, offset to 0.05 s and
    // the length shrinks — the remaining material must play at the same
    // tick-aligned positions as the untrimmed clip.
    let n = 19_200;
    let ramp = load(&ramp_fixture("head", n));
    let mut whole = AudioTrackProcessor::new(one_clip(Arc::clone(&ramp), 0.0, 0.0, 0.10, 1.0));
    let mut cut = AudioTrackProcessor::new(one_clip(ramp, 96.0, 0.05, 0.05, 1.0));
    let whole_at_cut = render(&mut whole, &ctx_at(96.0));
    let cut_at_cut = render(&mut cut, &ctx_at(96.0));
    for j in [0usize, 1, 32, 64] {
        // F-056: the trimmed clip's window *starts* here, so its first 96
        // frames carry the declick ramp; the untrimmed one is already past
        // 0.05 s and plays flat. Compare with the ramp applied.
        let expect = whole_at_cut[j] * head_ramp(j);
        assert!(
            (cut_at_cut[j] - expect).abs() < 2e-3,
            "frame {j}: trim must not shift the material ({} vs {expect})",
            cut_at_cut[j]
        );
    }
}

#[test]
fn clip_boundaries_cut_exactly() {
    // Outside [start, start + len_seconds) nothing plays. The window is
    // 0.05 s = 96 ticks at 120 bpm; wav frame 0 corresponds to tick 0.
    let data = load(&flat_fixture("edge", 4096));
    let mut proc = AudioTrackProcessor::new(one_clip(data, 0.0, 0.0, 0.05, 1.0));
    let inside = render(&mut proc, &ctx_at(0.0));
    assert!(peak(&inside) > 0.9, "inside the window must sound");
    let at_end = render(&mut proc, &ctx_at(96.0));
    assert!(
        peak(&at_end) < 1e-9,
        "a block starting at the window end must be silent"
    );
    let before_start = render(&mut proc, &ctx_at(-5.12));
    assert!(
        peak(&before_start) < 1e-9,
        "before the start must be silent"
    );
}

// ---------------------------------------------------------------------------
// Boundary declick (F-056 D4)
// ---------------------------------------------------------------------------

#[test]
fn declick_suppresses_the_head_step() {
    // The window starts at full amplitude: without the ramp sample 0 would
    // jump 0 → 1.0, i.e. a click. The head ramp spreads that over 2 ms and
    // the shape is linear in seconds.
    let data = load(&flat_fixture("declick-head", 4096));
    let mut proc = AudioTrackProcessor::new(one_clip(data, 0.0, 0.0, 0.05, 1.0));
    let out = render(&mut proc, &ctx_at(0.0));
    assert!(
        out[0].abs() < 1.0e-6,
        "frame 0 must start at silence, got {}",
        out[0]
    );
    for (j, s) in out[..RAMP_FRAMES].iter().enumerate() {
        assert!(
            (*s - head_ramp(j)).abs() < 2.0e-3,
            "frame {j}: head ramp shape off (got {s}, want {})",
            head_ramp(j)
        );
    }
    assert!(
        max_step(&out) < 1.5 / RAMP_FRAMES as f32,
        "the step must not exceed one ramp increment, got {}",
        max_step(&out)
    );
}

#[test]
fn declick_suppresses_the_tail_step() {
    // Window = 0.05 s = tick 96. The block starting one block earlier is the
    // last one that sounds; the next starts exactly at the window end. Joined
    // they must ramp down instead of dropping to zero in one sample.
    let data = load(&flat_fixture("declick-tail", 8192));
    let mut proc = AudioTrackProcessor::new(one_clip(data, 0.0, 0.0, 0.05, 1.0));
    let mut joined = render(&mut proc, &ctx_at(96.0 - DT_TICKS));
    let end_of_window = *joined.last().expect("block is non-empty");
    joined.extend(render(&mut proc, &ctx_at(96.0)));
    assert!(
        end_of_window.abs() < 2.0e-2,
        "the last audible sample must already be ramped down, got {end_of_window}"
    );
    assert!(
        max_step(&joined) < 1.5 / RAMP_FRAMES as f32,
        "no step across the window end, got {}",
        max_step(&joined)
    );
}

#[test]
fn declick_does_not_touch_a_mid_window_block() {
    // The ramp keys off the window edge, not the block: a block well inside
    // the clip stays at unity (no per-block fade-in).
    let data = load(&flat_fixture("declick-mid", 4096));
    let mut proc = AudioTrackProcessor::new(one_clip(data, 0.0, 0.0, 1.0, 1.0));
    let out = render(&mut proc, &ctx_at(20.0));
    assert!(
        out.iter().all(|s| (*s - 1.0).abs() < 2e-3),
        "a mid-window block must not be attenuated, got {:?}..",
        &out[..4]
    );
}

#[test]
fn reads_past_the_wav_tail_are_silent() {
    // A window longer than the material plays the wav then goes silent
    // (never wraps or holds the last frame).
    let n = 4096; // 4096 / 48000 ≈ 0.0853 s
    let data = load(&flat_fixture("tail", n));
    let mut proc = AudioTrackProcessor::new(one_clip(data, 0.0, 0.0, 0.5, 1.0));
    // Well past the tail (tick 480 ≈ 0.25 s » 0.0853 s), still inside the
    // declared window: must be silent.
    let out = render(&mut proc, &ctx_at(480.0));
    assert!(
        peak(&out) < 1e-9,
        "past the wav tail the clip must be silent, got peak {}",
        peak(&out)
    );
}

#[test]
fn overlapping_clips_sum() {
    let data = load(&flat_fixture("sum", 4096));
    let mut proc = AudioTrackProcessor::new(table(&[
        RtAudioClip {
            start_ticks: 0.0,
            source_offset: 0.0,
            source_len: 0.05,
            data: Arc::clone(&data),
            gain: 0.25,
            muted: false,
            fade_in_s: 0.0,
            fade_out_s: 0.0,
        },
        RtAudioClip {
            start_ticks: 0.0,
            source_offset: 0.0,
            source_len: 0.05,
            data: Arc::clone(&data),
            gain: 0.5,
            muted: false,
            fade_in_s: 0.0,
            fade_out_s: 0.0,
        },
    ]));
    let out = render(&mut proc, &ctx_at(0.0));
    assert!(
        settled(&out).iter().all(|s| (*s - 0.75).abs() < 2e-3),
        "overlapping clips must sum their gains past the declick, got {:?}..",
        &out[RAMP_FRAMES..RAMP_FRAMES + 4]
    );
}

#[test]
fn clip_gain_scales_the_output() {
    let data = load(&flat_fixture("gain", 4096));
    let mut proc = AudioTrackProcessor::new(one_clip(data, 0.0, 0.0, 0.05, 0.5));
    let out = render(&mut proc, &ctx_at(0.0));
    assert!(
        settled(&out).iter().all(|s| (*s - 0.5).abs() < 2e-3),
        "clip gain must scale past the declick, got {:?}..",
        &out[RAMP_FRAMES..RAMP_FRAMES + 4]
    );
}

// ---------------------------------------------------------------------------
// User fades (F-056 D1–D3)
// ---------------------------------------------------------------------------

/// Applies fades to a one-clip table, so the fixtures stay one-liners.
fn with_fades(mut table: AudioClipTable, fade_in_s: f64, fade_out_s: f64) -> AudioClipTable {
    {
        let clip = table[0].as_mut().expect("fixture has a clip");
        clip.fade_in_s = fade_in_s;
        clip.fade_out_s = fade_out_s;
    }
    table
}

#[test]
fn fade_in_is_linear_in_seconds() {
    // 10 ms fade = 480 frames at 48 kHz: the first block sits entirely on
    // the ramp, so every frame is `j / 480`.
    let data = load(&flat_fixture("fade-in", 4096));
    let table = with_fades(one_clip(data, 0.0, 0.0, 0.05, 1.0), 0.01, 0.0);
    let mut proc = AudioTrackProcessor::new(table);
    let out = render(&mut proc, &ctx_at(0.0));
    for j in [0usize, 24, 48, 96, 127] {
        let expect = (j as f64 / (0.01 * f64::from(SR))).min(1.0) as f32;
        assert!(
            (out[j] - expect).abs() < 3e-3,
            "frame {j}: fade-in must be linear, got {} want {expect}",
            out[j]
        );
    }
    // Past the fade the clip plays at unity again.
    let after = render(&mut proc, &ctx_at(4.0 * DT_TICKS));
    assert!(
        after.iter().all(|s| (*s - 1.0).abs() < 2e-3),
        "after the fade the clip must reach full level, got {:?}..",
        &after[..4]
    );
}

#[test]
fn fade_out_is_linear_to_the_window_end() {
    // Window ends at 0.05 s = tick 96. Start exactly one fade length
    // earlier (10 ms), so the block rides the whole ramp down.
    let data = load(&flat_fixture("fade-out", 8192));
    let table = with_fades(one_clip(data, 0.0, 0.0, 0.05, 1.0), 0.0, 0.01);
    let mut proc = AudioTrackProcessor::new(table);
    let start_tick = 96.0 - 0.01 / SPT;
    let out = render(&mut proc, &ctx_at(start_tick));
    for j in [0usize, 32, 64, 127] {
        let elapsed = (start_tick + j as f64 / BLOCK as f64 * DT_TICKS) * SPT;
        let expect = ((0.05 - elapsed) / 0.01).clamp(0.0, 1.0) as f32;
        assert!(
            (out[j] - expect).abs() < 3e-3,
            "frame {j}: fade-out must be linear, got {} want {expect}",
            out[j]
        );
    }
}

#[test]
fn fades_longer_than_the_window_meet_in_a_triangle() {
    // 1 s fades on a 50 ms window: the two ramps overlap, so the clip never
    // reaches unity — no clamp, no division by zero, still finite.
    let data = load(&flat_fixture("fade-long", 4096));
    let table = with_fades(one_clip(data, 0.0, 0.0, 0.05, 1.0), 1.0, 1.0);
    let mut proc = AudioTrackProcessor::new(table);
    let out = render(&mut proc, &ctx_at(0.0));
    assert!(
        out.iter().all(|s| s.is_finite() && s.abs() < 1.0),
        "overlapping fades must stay finite and below unity"
    );
    let elapsed = 127.0 / f64::from(SR);
    let expect = (elapsed * (0.05 - elapsed)) as f32;
    assert!(
        (out[127] - expect).abs() < 1e-4,
        "both ramps must multiply: got {} want {expect}",
        out[127]
    );
}

#[test]
fn non_finite_fades_fall_back_to_the_declick() {
    // `RtAudioClip` is public: a caller can hand the engine a NaN or an
    // infinity. Both must behave like "no user fade", not poison the block.
    let data = load(&flat_fixture("fade-poison", 4096));
    let bad = with_fades(
        one_clip(Arc::clone(&data), 0.0, 0.0, 0.05, 1.0),
        f64::NAN,
        f64::INFINITY,
    );
    let sane = with_fades(one_clip(data, 0.0, 0.0, 0.05, 1.0), 0.0, 0.0);
    let mut a = AudioTrackProcessor::new(bad);
    let mut b = AudioTrackProcessor::new(sane);
    assert_eq!(render(&mut a, &ctx_at(0.0)), render(&mut b, &ctx_at(0.0)));
}

// ---------------------------------------------------------------------------
// Clip table swap (D4)
// ---------------------------------------------------------------------------

#[test]
fn swap_clips_moves_the_old_table_out() {
    let data = load(&flat_fixture("swap", 4096));
    let first = one_clip(Arc::clone(&data), 0.0, 0.0, 0.05, 1.0);
    let second = one_clip(Arc::clone(&data), 100.0, 0.0, 0.10, 1.0);
    let mut proc = AudioTrackProcessor::new(first);
    let displaced = proc.swap_clips(second);
    // The displaced table is the old one, moved out — same Arc identity.
    let old = displaced[0].as_ref().expect("slot 0 populated");
    assert!(Arc::ptr_eq(&old.data, &data));
    // And the new table is live.
    let new = proc.clips()[0].as_ref().expect("new slot 0 populated");
    assert!((new.start_ticks - 100.0).abs() < f64::EPSILON);
}

/// The **trait** path (`&mut dyn Processor`) must consume tables too —
/// `RtGraph::set_audio_clips` goes through it. This locks the override in
/// the `impl Processor` block (it was once misplaced in the inherent impl,
/// silently leaving the trait default's `None` active).
#[test]
fn swap_clips_via_the_processor_trait_consumes_tables() {
    use glitcherz_engine::realtime::processor::Processor;

    let data = load(&flat_fixture("trait", 4096));
    let first = one_clip(Arc::clone(&data), 0.0, 0.0, 0.05, 1.0);
    let second = one_clip(Arc::clone(&data), 50.0, 0.0, 0.02, 1.0);
    let mut proc: Box<dyn Processor> = Box::new(AudioTrackProcessor::new(first));
    let displaced = proc
        .swap_audio_clips(second)
        .expect("the trait override must consume the table");
    let old = displaced[0].as_ref().expect("old slot 0 populated");
    assert!(Arc::ptr_eq(&old.data, &data));
}

#[test]
fn empty_table_is_silent() {
    let mut proc = AudioTrackProcessor::new(empty_clip_table());
    let out = render(&mut proc, &ctx_at(0.0));
    assert!(peak(&out) < 1e-9);
}

// ---------------------------------------------------------------------------
// Peaks (D6)
// ---------------------------------------------------------------------------

#[test]
fn peaks_cover_the_frames_and_fold_channels() {
    // 600 frames → ceil(600/256) = 3 columns; a full-scale middle bucket
    // must show ±~1 in its pair.
    let n = 600;
    let path = std::env::temp_dir().join("glitcherz-audiotrack-peaks.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&path, spec).expect("fixture create");
    for i in 0..n {
        // Half wave: 0..300 ramp up to full scale, 300..600 back down.
        let v = if i < 300 {
            i as f32 / 300.0
        } else {
            (600 - i) as f32 / 300.0
        };
        writer
            .write_sample((v * i16::MAX as f32) as i16)
            .expect("fixture write");
    }
    writer.finalize().expect("fixture finalize");
    let data = SampleData::load(&path).expect("decode");
    let peaks = data.peaks();
    assert_eq!(peaks.len(), 3, "600 frames / 256 per column");
    // Column 0 spans frames 0..256 → peak ≈ 255/300 ≈ 0.85.
    assert!((peaks[0].1 - 255.0 / 300.0).abs() < 2e-3);
    assert!(peaks[0].0.abs() < 1e-3, "ramp starts at zero");
    // Column 1 spans the full-scale middle.
    assert!((peaks[1].1 - 1.0).abs() < 2e-3);
}
