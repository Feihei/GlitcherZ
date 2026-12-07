//! Non-real-time user wavetable import (F-043).
//!
//! A single-cycle mono WAV is decoded to f32, converted to a harmonic
//! spectrum, and handed to [`WavetableBank::from_cycle`], which appends it as
//! a fifth frame. Nothing here runs on the audio callback: the processor
//! receives an immutable `Arc` and only indexes prebuilt tables.

use std::path::Path;
use std::sync::Arc;

use hound::{SampleFormat, WavReader};
use thiserror::Error;

use crate::realtime::WavetableBank;

/// Shortest accepted single cycle (64 samples, 2^6).
pub const MIN_CYCLE_SAMPLES: usize = 64;
/// Longest accepted single cycle (8192 samples, 2^13).
pub const MAX_CYCLE_SAMPLES: usize = 8192;

#[derive(Debug, Error)]
pub enum WavetableError {
    #[error("failed to read or decode wavetable file: {0}")]
    Decode(String),
    #[error("wavetable must be mono, got {0} channels")]
    NotMono(u16),
    #[error("unsupported wavetable format: {0}")]
    UnsupportedFormat(String),
    #[error("wavetable cycle must be a power of two in 64..8192, got {0}")]
    BadLength(usize),
    #[error("wavetable file has no samples")]
    Empty,
    #[error("external reference blocked by the project trust policy: {0}")]
    Blocked(String),
}

/// A decoded bank plus any non-fatal warning worth showing in the UI.
#[derive(Debug)]
pub struct LoadedWavetable {
    pub bank: Arc<WavetableBank>,
    pub warning: Option<String>,
}

/// Loads a single-cycle WAV as a 5-frame bank (F-043 D2/D4).
///
/// Supports 16/24-bit int and 32-bit float mono WAV. A cycle longer than
/// 8192 samples is truncated; a non-power-of-two length is truncated to the
/// largest power of two it contains, and both cases report a warning.
pub fn load_wavetable(path: &Path) -> Result<LoadedWavetable, WavetableError> {
    let mut reader = WavReader::open(path).map_err(|e| WavetableError::Decode(e.to_string()))?;
    let spec = reader.spec();
    if spec.channels != 1 {
        return Err(WavetableError::NotMono(spec.channels));
    }
    match (spec.sample_format, spec.bits_per_sample) {
        (SampleFormat::Int, 16 | 24) | (SampleFormat::Float, 32) => {}
        other => {
            return Err(WavetableError::UnsupportedFormat(format!(
                "{:?} / {}-bit",
                other.0, other.1
            )));
        }
    }

    // hound's `samples::<i32>` sign-extends every integer depth, so one
    // divisor covers both 16- and 24-bit input (same rule as `sample.rs`).
    let mut samples: Vec<f32> = match spec.sample_format {
        SampleFormat::Int => {
            let max = (1i64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|s| {
                    s.map(|v| v as f32 / max)
                        .map_err(|e| WavetableError::Decode(e.to_string()))
                })
                .collect::<Result<_, _>>()?
        }
        SampleFormat::Float => reader
            .samples::<f32>()
            .map(|s| s.map_err(|e| WavetableError::Decode(e.to_string())))
            .collect::<Result<_, _>>()?,
    };
    if samples.is_empty() {
        return Err(WavetableError::Empty);
    }

    let mut warning = None;
    if samples.len() > MAX_CYCLE_SAMPLES {
        samples.truncate(MAX_CYCLE_SAMPLES);
        warning = Some(format!(
            "cycle truncated to the first {MAX_CYCLE_SAMPLES} samples"
        ));
    }
    let mut len = samples.len();
    if !len.is_power_of_two() {
        let keep = len.next_power_of_two() / 2;
        if keep < MIN_CYCLE_SAMPLES {
            return Err(WavetableError::BadLength(len));
        }
        samples.truncate(keep);
        warning = Some(format!(
            "length {len} is not a power of two — kept the first {keep} samples"
        ));
        len = keep;
    }
    if len < MIN_CYCLE_SAMPLES {
        return Err(WavetableError::BadLength(len));
    }

    Ok(LoadedWavetable {
        bank: Arc::new(WavetableBank::from_cycle(&samples)),
        warning,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hound::WavSpec;
    use std::f32::consts::TAU;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn wav_path(tag: &str) -> std::path::PathBuf {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("glitcherz-wt-{tag}-{}-{n}.wav", std::process::id()))
    }

    fn write_int(path: &Path, bits: u16, channels: u16, samples: &[f32]) {
        let spec = WavSpec {
            channels,
            sample_rate: 48_000,
            bits_per_sample: bits,
            sample_format: SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).expect("create wav");
        // Write one LSB below full scale: hound rejects +2^(bits-1) as TooWide.
        let max = ((1i64 << (bits - 1)) - 1) as f32;
        for &value in samples {
            let scaled = (value * max).round();
            match bits {
                16 => writer.write_sample(scaled as i16).expect("write sample"),
                24 => writer.write_sample(scaled as i32).expect("write sample"),
                other => panic!("unsupported test bit depth: {other}"),
            }
        }
        writer.finalize().expect("finalize wav");
    }

    fn write_f32(path: &Path, samples: &[f32]) {
        let spec = WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: SampleFormat::Float,
        };
        let mut writer = hound::WavWriter::create(path, spec).expect("create wav");
        for &value in samples {
            writer.write_sample(value).expect("write sample");
        }
        writer.finalize().expect("finalize wav");
    }

    fn sine_cycle(n: usize) -> Vec<f32> {
        (0..n).map(|i| (TAU * i as f32 / n as f32).sin()).collect()
    }

    /// A 16-bit sine cycle becomes a table that still looks like a sine,
    /// with the same normalisation and mipmap layout as the built-in frames.
    #[test]
    fn imports_a_sixteen_bit_sine_cycle() {
        let path = wav_path("i16");
        let samples = sine_cycle(256);
        write_int(&path, 16, 1, &samples);
        let loaded = load_wavetable(&path).expect("import sine");
        let _ = std::fs::remove_file(&path);

        assert!(loaded.warning.is_none());
        assert_eq!(loaded.bank.frames(), crate::realtime::WAVETABLE_FRAMES + 1);
        let table = loaded.bank.table(crate::realtime::WAVETABLE_FRAMES, 0);
        assert_eq!(table.len(), 4096);
        let peak = table.iter().fold(0.0f32, |p, v| p.max(v.abs()));
        assert!(
            (peak - 1.0).abs() < 0.01,
            "peak should be normalised: {peak}"
        );
        for i in 0..table.len() / 4 {
            let expected = (TAU * i as f32 / table.len() as f32).sin();
            assert!(
                (table[i] - expected).abs() < 0.02,
                "custom frame should keep the imported phase at {i}: {} vs {expected}",
                table[i]
            );
        }
    }

    #[test]
    fn imports_24_bit_and_float_cycles() {
        let samples = sine_cycle(128);
        let a = wav_path("i24");
        write_int(&a, 24, 1, &samples);
        let b = wav_path("f32");
        write_f32(&b, &samples);
        let int = load_wavetable(&a).expect("24-bit import");
        let float = load_wavetable(&b).expect("float import");
        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
        assert_eq!(int.bank.frames(), 5);
        assert_eq!(float.bank.frames(), 5);
    }

    #[test]
    fn rejects_stereo_and_short_cycles() {
        let stereo = wav_path("stereo");
        write_int(&stereo, 16, 2, &sine_cycle(128));
        assert!(matches!(
            load_wavetable(&stereo),
            Err(WavetableError::NotMono(2))
        ));
        let _ = std::fs::remove_file(&stereo);

        let short = wav_path("short");
        write_int(&short, 16, 1, &sine_cycle(32));
        assert!(matches!(
            load_wavetable(&short),
            Err(WavetableError::BadLength(32))
        ));
        let _ = std::fs::remove_file(&short);
    }

    #[test]
    fn truncates_an_odd_length_with_a_warning() {
        let path = wav_path("odd");
        let samples = sine_cycle(200);
        write_int(&path, 16, 1, &samples);
        let loaded = load_wavetable(&path).expect("odd-length import");
        let _ = std::fs::remove_file(&path);
        assert!(
            loaded
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("power of two")),
            "the user must be told about the truncation: {:?}",
            loaded.warning
        );
        assert_eq!(loaded.bank.frames(), 5);
    }
}
