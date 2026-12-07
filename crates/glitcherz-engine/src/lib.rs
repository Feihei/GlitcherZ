#![forbid(unsafe_code)]

//! # glitcherz-engine
//!
//! The GlitcherZ audio engine: processing graph, scheduling, synthesizer and
//! effects.
//!
//! Module layout:
//! - [`realtime`]: the real-time audio path — [`realtime::AudioBuffer`],
//!   the [`realtime::Processor`] trait, [`realtime::BlockRunner`] (which
//!   splits host buffers into fixed blocks) and lock-free command queues.
//!   **All code executed on the audio callback lives here**, and follows the
//!   real-time iron rules in the module docs.
//! - [`engine`]: the non-real-time control side — [`AudioEngine`] handles cpal
//!   device management, the command queue producer and state feedback (peak
//!   level, playback position).
//! - [`sf2`]: non-real-time SoundFont loading (S2) — file IO, parsing and
//!   preset enumeration; the parsed [`Arc<rustysynth_ext::SoundFont>`] is
//!   handed to the audio-side processor without any further parsing.
//! - [`sample`]: non-real-time audio decoding (U5 / X series) — WAV via hound,
//!   other containers via symphonia, both into f32 stereo frames plus the
//!   session-level [`sample::SampleLibrary`] cache; the audio-side processor
//!   receives the already-decoded [`Arc<sample::SampleData>`].
//! - [`convert`]: the central point for f32 (audio path) / f64 (UI, time)
//!   conversions.
//! - [`host_gate`]: plugin-host infrastructure — the atomic handoff gate
//!   shared by the CLAP/VST3 hosts to serialize main-thread plugin calls
//!   (state load/save/param read) against the audio thread's `process`.
//!
//! Thread model overview (see AGENTS.md for details):
//!
//! ```text
//! UI/control thread                    Audio callback thread (cpal)
//! ───────────                        ──────────────────
//! AudioEngine::send ── rtrb ──► BlockRunner (consumes commands at block boundaries)
//! AudioEngine::peak_level ◄─ AtomicF32 ◄─ per-block peak
//! AudioEngine::position_seconds ◄─ AtomicU64 ◄─ playback position
//! ```

/// Live audio input capture (R4): the cpal input stream + two lock-free
/// rings (monitor / take). Control-side handle; callbacks are allocation-free.
pub mod audio_input;
pub mod convert;
pub mod engine;
pub mod host_gate;
/// Hardware MIDI input (R3): port enumeration, connections and the
/// driver-thread callbacks. Control-side only — never on the audio path.
pub mod midi_input;
/// Hardware MIDI output (F-058): a lock-free tap for the audio thread and a
/// worker thread that owns every `midir` connection.
pub mod midi_output;
pub mod realtime;
pub mod sample;
pub mod sf2;
/// Non-real-time user wavetable import (F-043): single-cycle WAV → band-limited
/// 5-frame bank; the audio side only ever sees the decoded `Arc`.
pub mod wavetable_import;

#[cfg(test)]
pub(crate) mod testing;

pub use audio_input::{AudioInput, AudioInputInfo, InputRing, InputStats, RecordSource};
pub use engine::{
    AudioEngine, AudioEngineInfo, CommandSender, EngineError, OutputConfig, available_outputs,
};
pub use midi_input::{MidiInputError, MidiInputHub, MidiInputStats, MidiTarget};
pub use midi_output::{
    MidiOutEvent, MidiOutKind, MidiOutTap, MidiOutputError, MidiOutputHub,
    encode as encode_midi_out,
};
pub use realtime::{WavetableBank, wavetable_preview_bank};
pub use sample::{AUDIO_FILE_EXTENSIONS, SampleData, SampleError, SampleLibrary, StereoFrame};
pub use sf2::{Sf2Error, Sf2Library, Sf2Preset};
pub use wavetable_import::{LoadedWavetable, WavetableError, load_wavetable};
