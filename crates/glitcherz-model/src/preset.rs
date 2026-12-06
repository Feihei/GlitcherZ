//! Patch preset fragments (spec `preset.md`, F-055).
//!
//! A `.glzpatch` file is a host-owned fragment: selected document nodes, the
//! cables wholly inside the selection and a relative layout. A single
//! instrument / effect preset and a multi-node chain use the same format
//! (D1). Template ids are normalized to `1..=n`, `track` is always 0 and the
//! layout is rebased to `(0, 0)`, so the file is deterministic and diffable
//! (D8). The application layer allocates real ids when it instantiates one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::{CableDoc, CableKind, MAX_CABLES, MAX_NODES, NodeDoc, PortRef, VoiceSpec};

/// File format version. Independent of [`crate::PROJECT_VERSION`]: presets are
/// user assets and do not migrate with project files (D3).
pub const PATCH_PRESET_VERSION: u32 = 1;

/// File extension of a host-owned patch fragment (D3 / D4).
pub const PATCH_PRESET_EXT: &str = "glzpatch";

/// A host-owned patch fragment (D1).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PatchPreset {
    /// File format version ([`PATCH_PRESET_VERSION`]).
    #[serde(default)]
    pub version: u32,
    /// Template nodes; ids are `1..=n` and `track` is 0 (D8).
    #[serde(default)]
    pub nodes: Vec<NodeDoc>,
    /// Internal edges only; both endpoints are template ids (D7).
    #[serde(default)]
    pub cables: Vec<CableDoc>,
    /// Relative layout keyed by template id; the bounding-box minimum is `(0, 0)`.
    #[serde(default)]
    pub layout: BTreeMap<u64, [f32; 2]>,
    /// Boundary ports inferred at save time (D11); may be all `None`.
    #[serde(default)]
    pub ports: PresetPorts,
}

/// Optional boundary stubs of a fragment (D11). M1/M2 only display these;
/// M3 uses them to splice a fragment into an existing cable.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct PresetPorts {
    /// `(template id, input port)` of the fragment's audio entry.
    #[serde(default)]
    pub audio_in: Option<(u64, u8)>,
    /// Template id whose output 0 is the audio exit.
    #[serde(default)]
    pub audio_out: Option<u64>,
    /// Template id that accepts MIDI.
    #[serde(default)]
    pub midi_in: Option<u64>,
}

/// Preset category, derived from the content (D16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetKind {
    /// One instrument node.
    Instrument,
    /// One effect node.
    Effect,
    /// Anything else (a chain or a single MIDI / control node).
    Fragment,
}

impl PatchPreset {
    /// Category implied by the node table (D16: not stored in the file).
    pub fn kind(&self) -> PresetKind {
        match self.nodes.as_slice() {
            [NodeDoc::Instrument { .. }] => PresetKind::Instrument,
            [NodeDoc::Effect { .. }] => PresetKind::Effect,
            _ => PresetKind::Fragment,
        }
    }

    /// Builds a normalized fragment from a live patch selection.
    ///
    /// `nodes` carries each selected node with its graph-space position;
    /// `all_cables` is the **whole** document cable table, which is what makes
    /// boundary-port inference possible. `base_dir` is the project directory
    /// used to absolutize media paths (D12).
    ///
    /// The selection is rejected wholesale when it is empty or contains a node
    /// outside the whitelist (D6) — filtering silently would make the saved
    /// file differ from what the user selected.
    pub fn from_selection(
        nodes: &[(NodeDoc, [f32; 2])],
        all_cables: &[CableDoc],
        base_dir: Option<&Path>,
    ) -> Result<Self, String> {
        if nodes.is_empty() {
            return Err("cannot save an empty selection".to_string());
        }
        let mut template: BTreeMap<u64, u64> = BTreeMap::new();
        for (index, (node, _)) in nodes.iter().enumerate() {
            if !node.is_preset_node() {
                return Err(format!(
                    "node {} ({}) cannot be saved in a preset",
                    node.node_id(),
                    node.kind_key()
                ));
            }
            let old = node.node_id();
            if template.insert(old, index as u64 + 1).is_some() {
                return Err(format!("duplicate node id {old} in the selection"));
            }
        }
        let selected: BTreeSet<u64> = template.keys().copied().collect();

        let mut inference = PortInference::default();
        for cable in all_cables {
            inference.visit(cable, &selected);
        }

        let mut out_nodes = Vec::with_capacity(nodes.len());
        for (index, (node, _)) in nodes.iter().enumerate() {
            let mut node = node.clone();
            node.set_node_id(index as u64 + 1);
            node.set_track(0);
            absolutize_media(&mut node, base_dir);
            out_nodes.push(node);
        }

        let cables = all_cables
            .iter()
            .filter_map(|cable| {
                let (PortRef::Node(from), PortRef::Node(to)) = (&cable.from, &cable.to) else {
                    return None;
                };
                let (Some(&new_from), Some(&new_to)) = (template.get(from), template.get(to))
                else {
                    return None;
                };
                let mut cable = cable.clone();
                cable.from = PortRef::Node(new_from);
                cable.to = PortRef::Node(new_to);
                Some(cable)
            })
            .collect();

        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        for (_, position) in nodes {
            min_x = min_x.min(position[0]);
            min_y = min_y.min(position[1]);
        }
        if !min_x.is_finite() {
            min_x = 0.0;
        }
        if !min_y.is_finite() {
            min_y = 0.0;
        }
        let mut layout = BTreeMap::new();
        for (index, (_, position)) in nodes.iter().enumerate() {
            layout.insert(index as u64 + 1, [position[0] - min_x, position[1] - min_y]);
        }

        let remap = |old: u64| template.get(&old).copied();
        let ports = PresetPorts {
            audio_in: inference
                .audio_in
                .value
                .and_then(|(old, port)| remap(old).map(|new| (new, port))),
            audio_out: inference.audio_out.value.and_then(remap),
            midi_in: inference.midi_in.value.and_then(remap),
        };

        let preset = Self {
            version: PATCH_PRESET_VERSION,
            nodes: out_nodes,
            cables,
            layout,
            ports,
        };
        preset.validate()?;
        Ok(preset)
    }

    /// Rejects a file the document layer must not load (D15).
    ///
    /// Validation is all-or-nothing: an unknown version, an empty / invalid
    /// node table, a disallowed node kind, a dangling or ill-typed cable, an
    /// out-of-range port or a node-to-node cycle all reject the whole file.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != PATCH_PRESET_VERSION {
            return Err(format!(
                "unsupported preset version {} (expected {PATCH_PRESET_VERSION})",
                self.version
            ));
        }
        if self.nodes.is_empty() {
            return Err("preset has no nodes".to_string());
        }
        if self.nodes.len() > MAX_NODES {
            return Err(format!(
                "preset node count {} exceeds the limit {MAX_NODES}",
                self.nodes.len()
            ));
        }
        if self.cables.len() > MAX_CABLES {
            return Err(format!(
                "preset cable count {} exceeds the limit {MAX_CABLES}",
                self.cables.len()
            ));
        }
        for (index, node) in self.nodes.iter().enumerate() {
            let expected = index as u64 + 1;
            if node.node_id() != expected {
                return Err(format!(
                    "node #{index} has template id {} (expected {expected})",
                    node.node_id()
                ));
            }
            if node.track() != 0 {
                return Err(format!(
                    "node {expected} has track {} (expected 0)",
                    node.track()
                ));
            }
            if !node.is_preset_node() {
                return Err(format!(
                    "node {expected} ({}) is not allowed in a preset",
                    node.kind_key()
                ));
            }
        }
        let by_id: BTreeMap<u64, &NodeDoc> = self
            .nodes
            .iter()
            .map(|node| (node.node_id(), node))
            .collect();
        let mut audio_ports: BTreeMap<u64, BTreeSet<u8>> = BTreeMap::new();
        for cable in &self.cables {
            let (PortRef::Node(from_id), PortRef::Node(to_id)) = (&cable.from, &cable.to) else {
                return Err("preset cables must connect fragment nodes".to_string());
            };
            let from = by_id
                .get(from_id)
                .ok_or_else(|| format!("cable source {from_id} does not exist"))?;
            let to = by_id
                .get(to_id)
                .ok_or_else(|| format!("cable target {to_id} does not exist"))?;
            match cable.kind {
                CableKind::Audio => {
                    if !from.has_audio_ports() {
                        return Err(format!("cable source {from_id} has no audio output"));
                    }
                    if !to.has_audio_ports() {
                        return Err(format!("cable target {to_id} has no audio input"));
                    }
                    if cable.in_port >= to.audio_inputs() {
                        return Err(format!(
                            "node {to_id} has no audio input port {} (has {})",
                            cable.in_port,
                            to.audio_inputs()
                        ));
                    }
                    if !audio_ports.entry(*to_id).or_default().insert(cable.in_port) {
                        return Err(format!(
                            "node {to_id} input port {} receives multiple cables",
                            cable.in_port
                        ));
                    }
                }
                CableKind::Midi => {
                    if !from.has_midi_out() {
                        return Err(format!("cable source {from_id} has no MIDI output"));
                    }
                    if !to.has_midi_in() {
                        return Err(format!("cable target {to_id} has no MIDI input"));
                    }
                }
                CableKind::Automation => {
                    if !from.has_control_out() {
                        return Err(format!("cable source {from_id} has no control output"));
                    }
                    if !to.accepts_control() {
                        return Err(format!("cable target {to_id} has no control input"));
                    }
                }
            }
        }
        if let Some((id, port)) = self.ports.audio_in {
            let node = by_id
                .get(&id)
                .ok_or_else(|| format!("audio entry node {id} does not exist"))?;
            if port >= node.audio_inputs() {
                return Err(format!(
                    "audio entry node {id} has no input port {port} (has {})",
                    node.audio_inputs()
                ));
            }
            // The entry is an *external* feed; an internal cable into the same
            // port would be silently displaced by the M3 splice.
            if self.cables.iter().any(|cable| {
                cable.kind == CableKind::Audio
                    && cable.to == PortRef::Node(id)
                    && cable.in_port == port
            }) {
                return Err(format!(
                    "audio entry node {id} input {port} is already wired inside the fragment"
                ));
            }
        }
        if let Some(id) = self.ports.audio_out {
            let node = by_id
                .get(&id)
                .ok_or_else(|| format!("audio exit node {id} does not exist"))?;
            if !node.has_audio_ports() {
                return Err(format!("audio exit node {id} has no audio output"));
            }
        }
        if let Some(id) = self.ports.midi_in {
            let node = by_id
                .get(&id)
                .ok_or_else(|| format!("MIDI entry node {id} does not exist"))?;
            if !node.has_midi_in() {
                return Err(format!("MIDI entry node {id} has no MIDI input"));
            }
        }
        if has_node_cycle(&self.nodes, &self.cables) {
            return Err("preset contains a node-to-node cycle".to_string());
        }
        Ok(())
    }

    /// Serializes to the RON text written into a `.glzpatch` file.
    pub fn to_ron(&self) -> Result<String, String> {
        ron::ser::to_string_pretty(self, ron::ser::PrettyConfig::new())
            .map_err(|err| format!("preset serialization failed: {err}"))
    }

    /// Parses + validates RON text.
    pub fn from_ron(text: &str) -> Result<Self, String> {
        let preset: Self =
            ron::from_str(text).map_err(|err| format!("preset parse failed: {err}"))?;
        preset.validate()?;
        Ok(preset)
    }

    /// Reads a `.glzpatch` file (disk I/O; never called on the audio thread).
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|err| format!("preset read failed ({}): {err}", path.display()))?;
        Self::from_ron(&text)
    }

    /// Writes a `.glzpatch` file (disk I/O; never called on the audio thread).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        self.validate()?;
        let text = self.to_ron()?;
        std::fs::write(path, text)
            .map_err(|err| format!("preset write failed ({}): {err}", path.display()))
    }
}

/// Boundary-port accumulator: a second, different endpoint is ambiguity, not
/// a "last one wins" update (spec §4.2).
#[derive(Default)]
struct Unique<T> {
    value: Option<T>,
    ambiguous: bool,
}

impl<T: PartialEq> Unique<T> {
    fn merge(&mut self, value: T) {
        if self.ambiguous {
            return;
        }
        match &self.value {
            None => self.value = Some(value),
            Some(existing) if *existing == value => {}
            Some(_) => {
                self.value = None;
                self.ambiguous = true;
            }
        }
    }
}

/// Infers the fragment's boundary ports from cables crossing the selection
/// edge (spec §4.2).
#[derive(Default)]
struct PortInference {
    audio_in: Unique<(u64, u8)>,
    audio_out: Unique<u64>,
    midi_in: Unique<u64>,
}

impl PortInference {
    fn visit(&mut self, cable: &CableDoc, selected: &BTreeSet<u64>) {
        let from = match &cable.from {
            PortRef::Node(id) => Some(*id),
            _ => None,
        };
        let to = match &cable.to {
            PortRef::Node(id) => Some(*id),
            _ => None,
        };
        let from_in = from.is_some_and(|id| selected.contains(&id));
        let to_in = to.is_some_and(|id| selected.contains(&id));
        // Both inside = an internal edge; both outside = unrelated.
        if from_in == to_in {
            return;
        }
        match cable.kind {
            CableKind::Audio if to_in => {
                if let Some(id) = to {
                    self.audio_in.merge((id, cable.in_port));
                }
            }
            CableKind::Audio => {
                if let Some(id) = from {
                    self.audio_out.merge(id);
                }
            }
            CableKind::Midi if to_in => {
                if let Some(id) = to {
                    self.midi_in.merge(id);
                }
            }
            _ => {}
        }
    }
}

/// Absolutizes every media path a node carries (D12). Plugin binaries are
/// installed software, not media, so their paths are left untouched.
fn absolutize_media(node: &mut NodeDoc, base_dir: Option<&Path>) {
    let voice = match node {
        NodeDoc::Instrument { voice, .. } | NodeDoc::Effect { voice, .. } => voice,
        _ => return,
    };
    match voice {
        VoiceSpec::Sample { path, .. } | VoiceSpec::SoundFont { path, .. } => {
            *path = absolute_media_path(path, base_dir);
        }
        VoiceSpec::DrumKit { slots, .. } => {
            for slot in slots {
                slot.path = absolute_media_path(&slot.path, base_dir);
            }
        }
        VoiceSpec::Builtin
        | VoiceSpec::Modal { .. }
        | VoiceSpec::Pluck { .. }
        | VoiceSpec::Organ { .. }
        | VoiceSpec::Wavetable { .. }
        | VoiceSpec::Clap { .. }
        | VoiceSpec::Vst3 { .. } => {}
    }
}

/// Resolves a stored media path against the project directory and returns the
/// absolute form with `/` separators.
fn absolute_media_path(path: &str, base_dir: Option<&Path>) -> String {
    let stored = path.replace('\\', "/");
    if stored.is_empty() {
        return stored;
    }
    let candidate = Path::new(&stored);
    let absolute: PathBuf = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        match base_dir {
            Some(base) => base.join(candidate),
            None => match std::env::current_dir() {
                Ok(cwd) => cwd.join(candidate),
                Err(_) => candidate.to_path_buf(),
            },
        }
    };
    absolute.to_string_lossy().replace('\\', "/")
}

/// Whether the node-to-node edges contain a cycle (D15). Feedback taps are the
/// only legal loop breaker and they are not part of the whitelist, so every
/// cycle here is rejected.
fn has_node_cycle(nodes: &[NodeDoc], cables: &[CableDoc]) -> bool {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mark {
        New,
        Active,
        Done,
    }

    fn visit(id: u64, adjacent: &BTreeMap<u64, Vec<u64>>, marks: &mut BTreeMap<u64, Mark>) -> bool {
        match marks.get(&id) {
            Some(Mark::Active) => return true,
            Some(Mark::Done) => return false,
            _ => {}
        }
        marks.insert(id, Mark::Active);
        if let Some(next) = adjacent.get(&id) {
            for &target in next {
                if visit(target, adjacent, marks) {
                    return true;
                }
            }
        }
        marks.insert(id, Mark::Done);
        false
    }

    let mut adjacent: BTreeMap<u64, Vec<u64>> = nodes
        .iter()
        .map(|node| (node.node_id(), Vec::new()))
        .collect();
    for cable in cables {
        if let (PortRef::Node(from), PortRef::Node(to)) = (&cable.from, &cable.to)
            && let Some(targets) = adjacent.get_mut(from)
        {
            targets.push(*to);
        }
    }
    let mut marks: BTreeMap<u64, Mark> = nodes
        .iter()
        .map(|node| (node.node_id(), Mark::New))
        .collect();
    nodes
        .iter()
        .any(|node| visit(node.node_id(), &adjacent, &mut marks))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::*;
    use crate::{EffectParams, SynthParams};

    fn instrument(id: u64, track: usize) -> NodeDoc {
        NodeDoc::Instrument {
            node_id: id,
            track,
            voice: VoiceSpec::Builtin,
            synth: SynthParams::default(),
        }
    }

    fn effect(id: u64, track: usize) -> NodeDoc {
        NodeDoc::Effect {
            node_id: id,
            track,
            voice: VoiceSpec::Builtin,
            params: EffectParams::default(),
            delay: None,
        }
    }

    fn preset_of(nodes: &[(NodeDoc, [f32; 2])], cables: &[CableDoc]) -> PatchPreset {
        PatchPreset::from_selection(nodes, cables, None).expect("from_selection failed")
    }

    #[test]
    fn ron_roundtrip_keeps_the_fragment_intact() {
        let nodes = vec![
            (instrument(7, 3), [100.0, 200.0]),
            (effect(9, 3), [140.0, 160.0]),
        ];
        let cables = vec![CableDoc::audio(7, 9)];
        let preset = preset_of(&nodes, &cables);
        let text = preset.to_ron().expect("to_ron failed");
        let back = PatchPreset::from_ron(&text).expect("from_ron failed");
        assert_eq!(preset, back);
        assert_eq!(back.kind(), PresetKind::Fragment);
    }

    #[test]
    fn normalization_rewrites_ids_tracks_and_layout() {
        let nodes = vec![
            (instrument(7, 3), [100.0, 200.0]),
            (effect(9, 4), [140.0, 160.0]),
        ];
        let cables = vec![
            CableDoc::audio(7, 9),
            CableDoc::audio(9, PortRef::Master),
            CableDoc::midi(0, 7),
        ];
        let preset = preset_of(&nodes, &cables);
        assert_eq!(
            preset
                .nodes
                .iter()
                .map(NodeDoc::node_id)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(preset.nodes.iter().all(|node| node.track() == 0));
        assert_eq!(preset.layout.get(&1), Some(&[0.0, 40.0]));
        assert_eq!(preset.layout.get(&2), Some(&[40.0, 0.0]));
        assert_eq!(preset.cables.len(), 1, "boundary cables are dropped");
        assert_eq!(preset.cables[0].from, PortRef::Node(1));
        assert_eq!(preset.cables[0].to, PortRef::Node(2));
        assert_eq!(preset.ports.audio_in, None);
        assert_eq!(preset.ports.audio_out, Some(2));
        assert_eq!(preset.ports.midi_in, Some(1));
    }

    #[test]
    fn conflicting_boundary_endpoints_leave_the_port_empty() {
        let nodes = vec![(instrument(7, 0), [0.0, 0.0]), (effect(9, 0), [40.0, 0.0])];
        let cables = vec![
            CableDoc::audio(5, 7),
            CableDoc::audio(6, 9),
            CableDoc::audio(7, 9),
        ];
        let preset = preset_of(&nodes, &cables);
        assert_eq!(preset.ports.audio_in, None);
        assert_eq!(preset.ports.audio_out, None);
        assert_eq!(preset.ports.midi_in, None);
    }

    #[test]
    fn an_effect_chain_reports_both_audio_boundary_ports() {
        let nodes = vec![(effect(7, 0), [0.0, 0.0]), (effect(9, 0), [40.0, 0.0])];
        let cables = vec![
            CableDoc::audio(5, 7),
            CableDoc::audio(7, 9),
            CableDoc::audio(9, PortRef::Master),
        ];
        let preset = preset_of(&nodes, &cables);
        assert_eq!(preset.ports.audio_in, Some((1, 0)));
        assert_eq!(preset.ports.audio_out, Some(2));
        assert_eq!(preset.kind(), PresetKind::Fragment);
    }

    #[test]
    fn media_paths_are_absolutized_against_the_project_directory() {
        let node = NodeDoc::Instrument {
            node_id: 7,
            track: 2,
            voice: VoiceSpec::Sample {
                path: "media\\a.wav".to_string(),
                root_note: 60,
                play_mode: crate::SamplePlayMode::Gate,
                gain: 1.0,
                region: crate::SampleRegion::default(),
            },
            synth: SynthParams::default(),
        };
        let preset =
            PatchPreset::from_selection(&[(node, [0.0, 0.0])], &[], Some(Path::new("songs")))
                .expect("from_selection failed");
        let NodeDoc::Instrument {
            voice: VoiceSpec::Sample { path, .. },
            ..
        } = &preset.nodes[0]
        else {
            panic!("expected a sample node");
        };
        assert_eq!(path, "songs/media/a.wav");
        assert_eq!(preset.kind(), PresetKind::Instrument);
    }

    #[test]
    fn invalid_files_are_rejected_whole() {
        let nodes = vec![(instrument(7, 0), [0.0, 0.0])];
        let valid = preset_of(&nodes, &[]);

        let mut unknown_version = valid.clone();
        unknown_version.version = PATCH_PRESET_VERSION + 1;
        assert!(unknown_version.validate().is_err());

        let mut empty = valid.clone();
        empty.nodes.clear();
        assert!(empty.validate().is_err());

        let mut not_whitelisted = valid.clone();
        not_whitelisted.nodes = vec![NodeDoc::AudioTrack {
            node_id: 1,
            track: 0,
        }];
        assert!(not_whitelisted.validate().is_err());

        let mut dangling = valid.clone();
        dangling.cables = vec![CableDoc::audio(1, 3)];
        assert!(dangling.validate().is_err());

        let mut cycle_nodes = vec![(instrument(7, 0), [0.0, 0.0]), (effect(9, 0), [40.0, 0.0])];
        cycle_nodes.reverse();
        let mut cycle = preset_of(&cycle_nodes, &[CableDoc::audio(7, 9)]);
        cycle.cables.push(CableDoc::audio(2, 1));
        assert!(cycle.validate().is_err());
    }

    #[test]
    fn midi_sources_are_legal_fragment_members() {
        let node = NodeDoc::Lfo {
            node_id: 7,
            track: 0,
            params: crate::LfoParams::default(),
        };
        let preset = preset_of(&[(node, [0.0, 0.0])], &[]);
        assert_eq!(preset.kind(), PresetKind::Fragment);
        assert!(preset.nodes[0].is_preset_node());
        assert!(preset.ports.midi_in.is_none());
    }
}
