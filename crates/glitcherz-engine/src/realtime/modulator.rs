//! Two-input modulator — ring/AM blend plus FM and PM modes (F-052/F-053,
//! specs `.agents/spec/modulator.md` and `.agents/spec/modulator-fm-pm.md`).
//!
//! Mode `Ring/AM` blends the two multiplicative schemes with one continuous
//! `depth`: `wet = main × (1 − depth·(1 − mod))`; `depth = 1` is the classic
//! ring modulator that validated the Z0 dual-port plumbing, lower values
//! blend towards classic AM with the carrier leaking through.
//!
//! Modes `FM` and `PM` treat the Mod port as a modulation source driving a
//! fractional delay line (an arbitrary signal has no phase, so a modulated
//! delay read is the physically correct realization — flanger's LFO, fed
//! with audio instead). `PM` maps the modulator directly to the delay
//! offset; `FM` integrates it through a long leaky integrator (250 ms):
//! audio-rate modulators pass almost untouched, while an accidental DC
//! offset bleeds away instead of parking the tap at full swing. The base
//! delay of the line is *not* reported through `latency_samples` — the
//! flanger/chorus precedent.
//!
//! Per sample, zero allocation, zero locks, panic-free.

use crate::realtime::buffer::AudioBuffer;
use crate::realtime::commands::ParamId;
use crate::realtime::context::ProcessContext;
use crate::realtime::effect::EffectParamBank;
use crate::realtime::effect::descriptor::{EffectDescriptor, ParamSpec, StereoClass, Unit};
use crate::realtime::mod_delay::ModDelayLine;
use crate::realtime::processor::Processor;

use std::f32::consts::TAU;

/// Dry/wet mix slot.
pub const SLOT_MIX: u8 = 0;
/// Modulation depth slot (Ring/AM: modulation depth; FM/PM: delay swing).
pub const SLOT_DEPTH: u8 = 1;
/// Modulator mode slot (index into `MODE_CHOICES`).
pub const SLOT_MODE: u8 = 2;

/// Labels for [`SLOT_MODE`]; the index is the DSP dispatch value.
pub const MODE_CHOICES: [&str; 3] = ["Ring/AM", "FM", "PM"];

/// Delay swing at `depth = 1` (ms): the tap sweeps `base ± 2 ms`.
const SWING_MS: f32 = 2.0;
/// Modulator frequency whose full-scale sine drives the FM offset to one
/// full swing (the normalization reference of the integrator).
const FM_REFERENCE_HZ: f32 = 220.0;
/// Leaky-integrator time constant (s): long enough to leave audio-rate
/// modulators untouched (250 ms >> 4.5 ms at 220 Hz), short enough to bleed
/// away an accidental DC offset instead of parking the tap at full swing.
const FM_LEAK_SECONDS: f32 = 0.25;

static MODULATOR_PARAMS: [ParamSpec; 3] = [
    ParamSpec::gain("mix", Unit::Percent, 0.0, 1.0, 1.0).inline_row(),
    ParamSpec::gain("depth", Unit::Percent, 0.0, 1.0, 1.0).inline_row(),
    ParamSpec::enumeration("mode", &MODE_CHOICES, 0).inline_row(),
];

/// Static parameter table.
pub static DESCRIPTOR: EffectDescriptor = EffectDescriptor {
    name: "Modulator",
    params: &MODULATOR_PARAMS,
    stereo: StereoClass::Mono,
};

/// Ring/AM + FM/PM modulator (Main + Mod in, 1 out).
pub struct ModulatorProcessor {
    params: EffectParamBank,
    /// Last mode applied in `process_with_aux`; a change resets the delay
    /// state (F53-D5: detected on the RT thread, never in `set_param`).
    mode: u8,
    /// Fractional delay lines for the FM/PM wet path (per channel).
    lines: [ModDelayLine; 2],
    /// Capacity used to rebuild `lines` on a mode switch.
    capacity: usize,
    /// Base read delay in samples (`SWING + 1`): the tap never reads the
    /// future.
    base: f32,
    /// Delay swing in samples at `depth = 1`.
    swing: f32,
    /// One-pole leak factor for the FM integrator (`acc · fm_norm` is the
    /// normalized drive).
    leak: f32,
    /// Integrator normalization: `acc · fm_norm` is the normalized drive.
    fm_norm: f32,
    /// Per-channel FM integrator accumulator (samples).
    acc: [f32; 2],
}

impl ModulatorProcessor {
    /// Construction time only; the smoothing coefficient depends on the rate.
    pub fn new(sample_rate: f32) -> Self {
        let sample_rate = if sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        // Rounded to a whole sample so an integer delay reads exactly
        // (the interpolation fraction stays zero when the tap is parked).
        let swing = (SWING_MS * 0.001 * sample_rate).round();
        let base = swing + 1.0;
        let capacity = (2.0 * swing).ceil() as usize + 4;
        Self {
            params: EffectParamBank::new(&DESCRIPTOR, sample_rate),
            mode: 0,
            lines: std::array::from_fn(|_| ModDelayLine::with_capacity(capacity)),
            capacity,
            base,
            swing,
            leak: 1.0 - 1.0 / (FM_LEAK_SECONDS * sample_rate),
            fm_norm: TAU * FM_REFERENCE_HZ / sample_rate,
            acc: [0.0; 2],
        }
    }

    /// Current (settled) value of a slot, for tests and read-back.
    pub fn value(&self, slot: u8) -> f32 {
        self.params.value(slot)
    }

    /// Clears the FM/PM state so a mode switch starts from silence.
    fn reset_delay_state(&mut self) {
        self.lines = std::array::from_fn(|_| ModDelayLine::with_capacity(self.capacity));

        self.acc = [0.0; 2];
    }
}

impl Processor for ModulatorProcessor {
    fn process(&mut self, ctx: &ProcessContext, buffer: &mut AudioBuffer) {
        // A single-input graph never supplies aux: treat the modulator as
        // silent rather than as a copy of Main.
        self.process_with_aux(ctx, buffer, None);
    }

    fn process_with_aux(
        &mut self,
        _ctx: &ProcessContext,
        buffer: &mut AudioBuffer,
        aux: Option<&AudioBuffer>,
    ) {
        let frames = buffer.len();
        let channels = buffer.channels().min(2);
        if frames == 0 || channels == 0 {
            return;
        }
        // Discrete mode: snaps at the block boundary (F53-D5).
        let mode = self
            .params
            .advance(SLOT_MODE, frames)
            .round()
            .clamp(0.0, 2.0) as u8;
        if mode != self.mode {
            self.reset_delay_state();
            self.mode = mode;
        }
        let base = self.base;
        let swing = self.swing;
        let leak = self.leak;
        let fm_norm = self.fm_norm;
        match mode {
            0 => self.process_ring(buffer, aux, frames, channels),
            _ => self.process_delay(
                buffer, aux, frames, channels, mode, base, swing, leak, fm_norm,
            ),
        }
    }

    fn set_param(&mut self, id: ParamId, value: f32) -> bool {
        match id {
            ParamId::BuiltinParam(slot) => self.params.set(slot, value),
            _ => false,
        }
    }
}

/// Ring/AM blend (F-052): `wet = main × (1 − depth·(1 − mod))`, zero state.
impl ModulatorProcessor {
    fn process_ring(
        &mut self,
        buffer: &mut AudioBuffer,
        aux: Option<&AudioBuffer>,
        frames: usize,
        channels: usize,
    ) {
        for index in 0..frames {
            let mix = self.params.tick(SLOT_MIX).clamp(0.0, 1.0);
            if mix == 0.0 {
                // Strict sample-exact passthrough (E series invariant): do
                // not write the buffer at all, but keep the smoother moving.
                continue;
            }
            let depth = self.params.tick(SLOT_DEPTH).clamp(0.0, 1.0);
            for ch in 0..channels {
                let input = buffer
                    .channel(ch)
                    .and_then(|channel| channel.get(index).copied())
                    .unwrap_or(0.0);
                let modulator = aux
                    .and_then(|a| a.channel(ch).or_else(|| a.channel(0)))
                    .and_then(|channel| channel.get(index).copied())
                    .unwrap_or(0.0);
                let wet = input * (1.0 - depth * (1.0 - modulator));
                if let Some(sample) = buffer
                    .channel_mut(ch)
                    .and_then(|channel| channel.get_mut(index))
                {
                    *sample = input * (1.0 - mix) + wet * mix;
                }
            }
        }
    }

    /// FM/PM: the Mod port drives a fractional delay line read (F53-D2).
    #[allow(clippy::too_many_arguments)]
    fn process_delay(
        &mut self,
        buffer: &mut AudioBuffer,
        aux: Option<&AudioBuffer>,
        frames: usize,
        channels: usize,
        mode: u8,
        base: f32,
        swing: f32,
        leak: f32,
        fm_norm: f32,
    ) {
        let is_fm = mode == 1;
        for index in 0..frames {
            let mix = self.params.tick(SLOT_MIX).clamp(0.0, 1.0);
            let depth = self.params.tick(SLOT_DEPTH).clamp(0.0, 1.0);
            for ch in 0..channels {
                let input = buffer
                    .channel(ch)
                    .and_then(|channel| channel.get(index).copied())
                    .unwrap_or(0.0);
                let modulator = aux
                    .and_then(|a| a.channel(ch).or_else(|| a.channel(0)))
                    .and_then(|channel| channel.get(index).copied())
                    .unwrap_or(0.0);
                let drive = if is_fm {
                    // Leaky integrator (F53-D2): audio-rate modulators pass
                    // almost untouched (250 ms >> 4.5 ms at 220 Hz), an
                    // accidental DC offset bleeds away instead of parking
                    // the tap at full swing. The clamp keeps the tap inside
                    // the line during the bleed.
                    self.acc[ch] = self.acc[ch] * leak + modulator;
                    self.acc[ch] * fm_norm
                } else {
                    modulator
                };
                let offset = depth * swing * drive.clamp(-1.0, 1.0);
                let wet = if mix > 0.0 {
                    let Some(line) = self.lines.get_mut(ch) else {
                        continue;
                    };
                    // Keep the line fed even while dry so a later mix-in
                    // starts from a continuous history.
                    line.push(input);
                    line.read(base + offset)
                } else {
                    if let Some(line) = self.lines.get_mut(ch) {
                        line.push(input);
                    }
                    0.0
                };
                if mix > 0.0 {
                    if let Some(sample) = buffer
                        .channel_mut(ch)
                        .and_then(|channel| channel.get_mut(index))
                    {
                        *sample = input * (1.0 - mix) + wet * mix;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MODE_CHOICES, ModulatorProcessor, SLOT_DEPTH, SLOT_MIX, SLOT_MODE};
    use crate::realtime::buffer::AudioBuffer;
    use crate::realtime::commands::ParamId;
    use crate::realtime::context::ProcessContext;
    use crate::realtime::processor::Processor;

    fn ctx(frames: usize) -> ProcessContext {
        ProcessContext {
            sample_rate: 48_000.0,
            frames,
            playback_sample_pos: 0,
            song_ticks: 0.0,
            transport_dt_ticks: 0.0,
            transport_active: true,
            sec_per_tick: 60.0 / (120.0 * 960.0),
        }
    }

    fn stereo(left: f32, right: f32, frames: usize) -> AudioBuffer {
        let mut buf = AudioBuffer::new(2, frames);
        buf.set_len(frames);
        buf.channel_mut(0).unwrap().fill(left);
        buf.channel_mut(1).unwrap().fill(right);
        buf
    }

    fn set_mode(proc: &mut ModulatorProcessor, index: u8) {
        assert!(proc.set_param(ParamId::BuiltinParam(SLOT_MODE), f32::from(index)));
    }

    #[test]
    fn mode_defaults_to_the_ring_am_blend() {
        let proc = ModulatorProcessor::new(48_000.0);
        assert_eq!(proc.value(SLOT_MODE), 0.0);
        assert_eq!(MODE_CHOICES, ["Ring/AM", "FM", "PM"]);
    }

    #[test]
    fn full_depth_is_ring_mod() {
        let mut proc = ModulatorProcessor::new(48_000.0);
        let mut main = stereo(0.5, -0.5, 8);
        let aux = stereo(-0.25, 0.5, 8);
        proc.process_with_aux(&ctx(8), &mut main, Some(&aux));
        // 0.5 * -0.25 = -0.125 (L); -0.5 * 0.5 = -0.25 (R).
        assert!(
            main.channel(0)
                .unwrap()
                .iter()
                .all(|s| (*s + 0.125).abs() < 1e-6)
        );
        assert!(
            main.channel(1)
                .unwrap()
                .iter()
                .all(|s| (*s + 0.25).abs() < 1e-6)
        );
    }

    #[test]
    fn zero_depth_wet_path_is_identity() {
        let mut proc = ModulatorProcessor::new(48_000.0);
        assert!(proc.set_param(ParamId::BuiltinParam(SLOT_DEPTH), 0.0));
        let before = stereo(0.3, -0.7, 8);
        let mut main = stereo(0.3, -0.7, 8);
        let aux = stereo(0.8, -0.4, 8);
        proc.process_with_aux(&ctx(8), &mut main, Some(&aux));
        assert_eq!(main.channel(0).unwrap(), before.channel(0).unwrap());
        assert_eq!(main.channel(1).unwrap(), before.channel(1).unwrap());
    }

    #[test]
    fn mid_depth_blends_towards_am() {
        let mut proc = ModulatorProcessor::new(48_000.0);
        assert!(proc.set_param(ParamId::BuiltinParam(SLOT_DEPTH), 0.5));
        let mut main = stereo(0.4, 0.4, 8);
        let aux = stereo(1.0, -1.0, 8);
        // wet = main * (1 - depth * (1 - mod)): +1 → main, -1 → full
        // suppression (1 - 0.5 * 2 = 0); mod = 0 would leak main * 0.5.
        proc.process_with_aux(&ctx(8), &mut main, Some(&aux));
        assert!(
            main.channel(0)
                .unwrap()
                .iter()
                .all(|s| (*s - 0.4).abs() < 1e-6)
        );
        assert!(main.channel(1).unwrap().iter().all(|s| s.abs() < 1e-6));
    }

    #[test]
    fn missing_mod_port_with_full_depth_is_silent() {
        let mut proc = ModulatorProcessor::new(48_000.0);
        let mut main = stereo(0.75, 0.75, 8);
        proc.process_with_aux(&ctx(8), &mut main, None);
        assert!(main.channel(0).unwrap().iter().all(|s| s.abs() < 1e-6));
    }

    #[test]
    fn missing_mod_port_below_depth_attenuates() {
        let mut proc = ModulatorProcessor::new(48_000.0);
        assert!(proc.set_param(ParamId::BuiltinParam(SLOT_DEPTH), 0.5));
        let mut main = stereo(0.6, -0.6, 8);
        proc.process_with_aux(&ctx(8), &mut main, None);
        // wet = main * (1 - 0.5 * (1 - 0)) = main * 0.5.
        assert!(
            main.channel(0)
                .unwrap()
                .iter()
                .all(|s| (*s - 0.3).abs() < 1e-6)
        );
        assert!(
            main.channel(1)
                .unwrap()
                .iter()
                .all(|s| (*s + 0.3).abs() < 1e-6)
        );
    }

    #[test]
    fn dry_mix_is_sample_exact_passthrough() {
        let mut proc = ModulatorProcessor::new(48_000.0);
        assert!(proc.set_param(ParamId::BuiltinParam(SLOT_MIX), 0.0));
        let before = stereo(0.3, -0.7, 8);
        let mut main = stereo(0.3, -0.7, 8);
        let aux = stereo(1.0, 1.0, 8);
        proc.process_with_aux(&ctx(8), &mut main, Some(&aux));
        assert_eq!(main.channel(0).unwrap(), before.channel(0).unwrap());
        assert_eq!(main.channel(1).unwrap(), before.channel(1).unwrap());
    }

    #[test]
    fn silent_input_stays_silent() {
        let mut proc = ModulatorProcessor::new(48_000.0);
        let mut main = stereo(0.0, 0.0, 8);
        let aux = stereo(1.0, -1.0, 8);
        proc.process_with_aux(&ctx(8), &mut main, Some(&aux));
        assert!(main.channel(0).unwrap().iter().all(|s| *s == 0.0));
        assert!(main.channel(1).unwrap().iter().all(|s| *s == 0.0));
    }

    #[test]
    fn full_scale_input_has_no_non_finite_output() {
        for mode in 0..3u8 {
            let mut proc = ModulatorProcessor::new(48_000.0);
            set_mode(&mut proc, mode);
            let mut main = stereo(1.0, -1.0, 8);
            let aux = stereo(-1.0, 1.0, 8);
            proc.process_with_aux(&ctx(8), &mut main, Some(&aux));
            assert!(
                main.channel(0)
                    .unwrap()
                    .iter()
                    .chain(main.channel(1).unwrap().iter())
                    .all(|s| s.is_finite()),
                "mode {mode}"
            );
        }
    }

    /// Runs a unit impulse (channel 0, sample 0) through `blocks` blocks of
    /// otherwise silent Main with a constant modulator on channel 0; returns
    /// the global output of channel 0.
    fn impulse_tap_position(mode: u8, depth: f32, modulator: f32, blocks: usize) -> Vec<f32> {
        let mut proc = ModulatorProcessor::new(48_000.0);
        set_mode(&mut proc, mode);
        assert!(proc.set_param(ParamId::BuiltinParam(SLOT_DEPTH), depth));
        let frames = 64;
        let mut out = Vec::with_capacity(blocks * frames);
        for block in 0..blocks {
            let mut main = AudioBuffer::new(2, frames);
            main.set_len(frames);
            main.channel_mut(0).unwrap().fill(0.0);
            main.channel_mut(1).unwrap().fill(0.0);
            if block == 0 {
                main.channel_mut(0).unwrap()[0] = 1.0;
            }
            let aux = stereo(modulator, 0.0, frames);
            let ctx = ProcessContext {
                playback_sample_pos: (block * frames) as u64,
                ..ctx(frames)
            };
            proc.process_with_aux(&ctx, &mut main, Some(&aux));
            out.extend(main.channel(0).unwrap().iter().copied());
        }
        out
    }

    /// Asserts the output carries a single impulse at `position`.
    fn assert_tap_at(out: &[f32], position: usize) {
        assert!((out[position] - 1.0).abs() < 1e-4, "tap at {position}");
        assert!(
            out.iter()
                .enumerate()
                .all(|(i, s)| i == position || s.abs() < 1e-6),
            "no other energy"
        );
    }

    /// F53: a constant full-scale modulator puts the PM tap at
    /// `base + depth·swing` (193 samples at 48 kHz): `wet[g] = main[g − 192]`,
    /// so the impulse reappears at global sample 192.
    #[test]
    fn pm_maps_a_constant_modulator_to_a_fixed_delay() {
        let out = impulse_tap_position(2, 1.0, 1.0, 4);
        assert_tap_at(&out, 192);
    }

    /// F53: with a silent modulator the FM integrator stays at zero and the
    /// tap parks at `base` (97 samples): `wet[g] = main[g − 96]`.
    #[test]
    fn fm_holds_base_with_a_silent_modulator() {
        let out = impulse_tap_position(1, 1.0, 0.0, 3);
        assert_tap_at(&out, 96);
    }

    /// F53: a 220 Hz full-scale sine modulator drives the FM tap around the
    /// base delay — the output must differ from the depth = 0 (fixed base)
    /// reference and stay finite.
    #[test]
    fn fm_sweeps_with_an_oscillating_modulator() {
        let frames = 512;
        let mut swept = ModulatorProcessor::new(48_000.0);
        set_mode(&mut swept, 1);
        assert!(swept.set_param(ParamId::BuiltinParam(SLOT_DEPTH), 1.0));
        let mut reference = ModulatorProcessor::new(48_000.0);
        set_mode(&mut reference, 1);
        assert!(reference.set_param(ParamId::BuiltinParam(SLOT_DEPTH), 0.0));

        let mut swept_main = AudioBuffer::new(2, frames);
        swept_main.set_len(frames);
        let mut reference_main = AudioBuffer::new(2, frames);
        reference_main.set_len(frames);
        // The carrier must carry information (a DC input would hide the tap
        // movement): a 440 Hz sine.
        for buffer in [&mut swept_main, &mut reference_main] {
            for (i, slot) in buffer.channel_mut(0).unwrap().iter_mut().enumerate() {
                let t = i as f32 / 48_000.0;
                *slot = 0.8 * (std::f32::consts::TAU * 440.0 * t).sin();
            }
            buffer.channel_mut(1).unwrap().fill(0.0);
        }
        let mut aux = AudioBuffer::new(2, frames);
        aux.set_len(frames);
        for (i, slot) in aux.channel_mut(0).unwrap().iter_mut().enumerate() {
            let t = i as f32 / 48_000.0;
            *slot = (std::f32::consts::TAU * 220.0 * t).sin();
        }
        aux.channel_mut(1).unwrap().fill(0.0);

        swept.process_with_aux(&ctx(frames), &mut swept_main, Some(&aux));
        reference.process_with_aux(&ctx(frames), &mut reference_main, Some(&aux));

        assert!(
            swept_main
                .channel(0)
                .unwrap()
                .iter()
                .chain(swept_main.channel(1).unwrap().iter())
                .all(|s| s.is_finite())
        );
        let differs = swept_main
            .channel(0)
            .unwrap()
            .iter()
            .zip(reference_main.channel(0).unwrap().iter())
            .filter(|(a, b)| (**a - **b).abs() > 1e-3)
            .count();
        assert!(differs > frames / 4, "modulation must move the tap");
    }

    /// F53: switching back to Ring/AM restores the exact F-052 mathematics
    /// (the delay-line state must not leak into the multiplicative path).
    #[test]
    fn switching_back_to_ring_am_is_exact() {
        let mut proc = ModulatorProcessor::new(48_000.0);
        set_mode(&mut proc, 1);
        assert!(proc.set_param(ParamId::BuiltinParam(SLOT_DEPTH), 1.0));
        let aux = stereo(1.0, 1.0, 64);
        let mut main = stereo(0.6, 0.6, 64);
        proc.process_with_aux(&ctx(64), &mut main, Some(&aux));

        set_mode(&mut proc, 0);
        let mut main = stereo(0.5, -0.5, 8);
        let aux = stereo(-0.25, 0.5, 8);
        proc.process_with_aux(&ctx(8), &mut main, Some(&aux));
        assert!(
            main.channel(0)
                .unwrap()
                .iter()
                .all(|s| (*s + 0.125).abs() < 1e-6)
        );
    }

    /// F53: entering PM after Ring/AM works from a reset line — with a
    /// silent modulator the tap sits at `base` (97 samples at 48 kHz):
    /// `wet[g] = main[g − 96]`.
    #[test]
    fn switching_into_pm_starts_from_a_reset_line() {
        let mut proc = ModulatorProcessor::new(48_000.0);
        let aux = stereo(0.5, 0.5, 64);
        let mut main = stereo(0.5, 0.5, 64);
        proc.process_with_aux(&ctx(64), &mut main, Some(&aux));

        set_mode(&mut proc, 2);
        assert!(proc.set_param(ParamId::BuiltinParam(SLOT_DEPTH), 0.0));
        let frames = 64;
        let silent = stereo(0.0, 0.0, frames);
        let mut out = Vec::with_capacity(3 * frames);
        for block in 0..3usize {
            let mut main = AudioBuffer::new(2, frames);
            main.set_len(frames);
            main.channel_mut(0).unwrap().fill(0.0);
            main.channel_mut(1).unwrap().fill(0.0);
            if block == 0 {
                main.channel_mut(0).unwrap()[0] = 1.0;
            }
            let ctx = ProcessContext {
                playback_sample_pos: (block * frames) as u64,
                ..ctx(frames)
            };
            proc.process_with_aux(&ctx, &mut main, Some(&silent));
            out.extend(main.channel(0).unwrap().iter().copied());
        }
        assert_tap_at(&out, 96);
    }

    /// F53: the mix = 0 passthrough invariant holds in FM/PM too — the
    /// buffer is never written, but the delay line keeps its history fed.
    #[test]
    fn dry_mix_stays_exact_in_delay_modes() {
        for mode in 1..3u8 {
            let mut proc = ModulatorProcessor::new(48_000.0);
            set_mode(&mut proc, mode);
            assert!(proc.set_param(ParamId::BuiltinParam(SLOT_MIX), 0.0));
            let before = stereo(0.3, -0.7, 16);
            let mut main = stereo(0.3, -0.7, 16);
            let aux = stereo(1.0, -1.0, 16);
            proc.process_with_aux(&ctx(16), &mut main, Some(&aux));
            assert_eq!(
                main.channel(0).unwrap(),
                before.channel(0).unwrap(),
                "mode {mode}"
            );
            assert_eq!(
                main.channel(1).unwrap(),
                before.channel(1).unwrap(),
                "mode {mode}"
            );
        }
    }
}
