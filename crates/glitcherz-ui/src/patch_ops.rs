//! `GlitcherZApp` methods for this panel.
//!
//! Split out of `lib.rs`; the struct fields and helper free
//! functions stay there and reach here through the glob import.

use super::*;

/// F-055 M3: the document ids produced by one cluster install, keyed by the
/// source (template / clipboard) id. Lets a caller splice the installed entry
/// and exit nodes into an existing cable.
pub(crate) struct ClusterInstall {
    pub(crate) mapping: std::collections::HashMap<u64, u64>,
    pub(crate) created: Vec<u64>,
}

impl GlitcherZApp {
    // ---- Node patch (P5d, spec §9 P5d) ----

    /// One frame of the node patch: view + interaction-intent collection; actions are applied to
    /// document + engine in one place.
    pub(crate) fn graph_patch(&mut self, ui: &mut egui::Ui) {
        let track_count = self.project().midi_tracks.len();
        let auto_count = self.project().control_tracks.len();
        let audio_count = self.project().audio_tracks.len();
        let actions = {
            // Borrow splitting: an immutable snapshot (document / plugin param tables) goes to
            // the patch while the mutable patch state is borrowed separately; actions are
            // applied in bulk after collection. Destructured rather than using
            // `self.project()`, because a method call borrows all of `self` and would
            // collide with the `&mut self.patch_state` below.
            let Self {
                session,
                patch_state,
                clap_voice_params: clap,
                voice_params: vst3,
                clap_effect_params: clap_fx,
                vst3_effect_params: vst3_fx,
                clap_voice_values: clap_values,
                vst3_voice_values: vst3_values,
                sf2_preset_names,
                ..
            } = self;
            // Immutable reborrow aliases: two closures (auto_options /
            // plugin_inline) capture the same tables simultaneously.
            let doc = &session.project().graph;
            // S3b: media paths are resolved against the project directory; the
            // readers below only get the graph, so root them here.
            let sf2_media_base = session.project().base_dir.clone();
            // Live track names for the patch's timeline / mixer port captions.
            // The patch only borrows the graph document, so the names ride a
            // reader; a rename in the arrangement is visible on the next frame.
            let midi_names: Vec<String> = session
                .project()
                .midi_tracks
                .iter()
                .map(|t| t.name.clone())
                .collect();
            let auto_names: Vec<String> = session
                .project()
                .control_tracks
                .iter()
                .map(|t| t.name.clone())
                .collect();
            let audio_names: Vec<String> = session
                .project()
                .audio_tracks
                .iter()
                .map(|t| t.name.clone())
                .collect();
            let track_name = move |kind: TrackKind, index: usize| -> String {
                match kind {
                    TrackKind::Midi => &midi_names,
                    TrackKind::Curve => &auto_names,
                    TrackKind::Audio => &audio_names,
                }
                .get(index)
                .cloned()
                .unwrap_or_default()
            };
            let clap = &*clap;
            let vst3 = &*vst3;
            let clap_fx = &*clap_fx;
            let vst3_fx = &*vst3_fx;
            let clap_values = &*clap_values;
            let vst3_values = &*vst3_values;
            let options = move |node_id: u64| -> Vec<(String, AutoParam)> {
                let (clap_params, vst3_params) =
                    plugin_params_of(doc, node_id, clap, clap_fx, vst3, vst3_fx);
                let mut v = node_auto_options(doc, node_id, clap_params, vst3_params);
                if matches!(doc.node_by_id(node_id), Some(NodeDoc::Instrument { .. })) {
                    // U4a: CC is a separate destination family for the
                    // instrument; list the presets alongside its parameters.
                    for (number, name) in CC_PRESETS {
                        v.push((format!("CC {number} {name}"), AutoParam::cc(number, 0)));
                    }
                    // P1: pitch bend is the other event-stream destination. Built-in /
                    // sample voices take the pitch offset directly; SF2 uses
                    // its explicit bend range; plugins keep ±2 st.
                    if let Some(NodeDoc::Instrument { voice, .. }) = doc.node_by_id(node_id) {
                        match voice {
                            VoiceSpec::Builtin | VoiceSpec::Sample { .. } => v.push((
                                "Pitch ±24 st".to_string(),
                                AutoParam::Node(NodeParam::PitchOffset),
                            )),
                            VoiceSpec::SoundFont { bend_range, .. } => v.push((
                                format!("Pitch Bend ±{bend_range:.0} st"),
                                AutoParam::pitch_bend(0, *bend_range),
                            )),
                            _ => v.push(("Pitch Bend".to_string(), AutoParam::pitch_bend(0, 2.0))),
                        }
                    }
                }
                v
            };
            // Plugin-node inline controls (G5 spec §7): the first two
            // enumerated parameters of the node's plugin voice. CLAP rows
            // carry the raw plugin range, VST3 rows the normalized 0..1
            // domain — the same split as the panel sliders, so inline edits
            // stay interchangeable with panel edits.
            let plugin_inline = move |node_id: u64| -> Vec<patch::InlinePluginControl> {
                let voice = match doc.node_by_id(node_id) {
                    Some(NodeDoc::Instrument { voice, .. } | NodeDoc::Effect { voice, .. }) => {
                        Some(voice)
                    }
                    _ => None,
                };
                let mut v = Vec::new();
                match voice {
                    Some(VoiceSpec::Clap { .. }) => {
                        if let Some(params) = clap.get(&node_id) {
                            for p in params.iter().take(2) {
                                v.push(patch::InlinePluginControl {
                                    param_id: p.id,
                                    label: inline_plugin_label(&p.name, p.id),
                                    value: clap_values
                                        .get(&node_id)
                                        .and_then(|m| m.get(&p.id))
                                        .copied()
                                        .unwrap_or(p.default_value),
                                    min: p.min_value,
                                    max: p.max_value,
                                });
                            }
                        }
                    }
                    Some(VoiceSpec::Vst3 { .. }) => {
                        if let Some(params) = vst3.get(&node_id) {
                            for p in params.iter().take(2) {
                                v.push(patch::InlinePluginControl {
                                    param_id: p.id,
                                    label: inline_plugin_label(&p.title, p.id),
                                    value: vst3_values
                                        .get(&node_id)
                                        .and_then(|m| m.get(&p.id))
                                        .copied()
                                        .unwrap_or(p.default_normalized),
                                    min: 0.0,
                                    max: 1.0,
                                });
                            }
                        }
                    }
                    _ => {}
                }
                v
            };
            // SoundFont preset table for the node's bank / patch combos
            // (U13): read from the resident library of the node's own path,
            // so the patch and the Inspector list exactly the same entries.
            // Empty = not resident (or no file yet) → the combos stay
            // disabled instead of showing a lie.
            //
            // S3b: the table is keyed by the **resolved** path (that is what
            // the loader caches), so a project-relative library is rooted here.
            let sf2_presets = move |node_id: u64| -> Vec<(u8, u8, String)> {
                let Some(NodeDoc::Instrument {
                    voice: VoiceSpec::SoundFont { path, .. },
                    ..
                }) = doc.node_by_id(node_id)
                else {
                    return Vec::new();
                };
                if path.is_empty() {
                    return Vec::new();
                }
                let stored = path.replace('\\', "/");
                let resolved = match (&sf2_media_base, std::path::Path::new(&stored).is_absolute())
                {
                    (Some(dir), false) => dir.join(&stored),
                    _ => std::path::PathBuf::from(&stored),
                };
                sf2_preset_names.get(&resolved).cloned().unwrap_or_default()
            };
            // R4: live input snapshot for the Audio In node's device chip and
            // per-channel meter. The cloned handles/strings outlive the
            // `&dyn Fn` readers stored in `PatchDeps`.
            let input_info = self.engine.input_info().cloned();
            let input_error = self.engine.input_error().map(str::to_string);
            let input_stats = self.engine.input_stats();
            let input_peak = move |channel: u8| {
                input_stats
                    .as_ref()
                    .map_or(0.0, |stats| stats.peak_of(usize::from(channel)))
            };
            // Read the app's cached device list: the patch captures it once per
            // menu open, so this closure must never enumerate devices itself.
            let input_source_cache = self.audio_sources.clone();
            let input_sources = move || {
                input_source_cache
                    .iter()
                    .map(|source| patch::InputSourceItem {
                        name: source.name().map(str::to_string),
                        loopback: source.is_loopback(),
                    })
                    .collect::<Vec<_>>()
            };
            patch::show(
                ui,
                patch_state,
                patch::PatchDeps {
                    doc,
                    track_count,
                    auto_count,
                    audio_count,
                    track_name: &track_name,
                    auto_options: &options,
                    plugin_inline: &plugin_inline,
                    sf2_presets: &sf2_presets,
                    input: patch::InputDeps {
                        open: input_info.is_some(),
                        device: input_info.as_ref().map(|info| info.device_name.as_str()),
                        loopback: input_info.as_ref().is_some_and(|info| info.loopback),
                        channels: input_info.as_ref().map_or(0, |info| info.channels),
                        error: input_error.as_deref(),
                        peak: Some(&input_peak),
                        sources: Some(&input_sources),
                        midi_ports: &self.midi_ports,
                    },
                },
            )
        };
        self.apply_patch_actions(actions);
    }

    /// Apply patch actions: sync document and engine (reusing existing graph-build/connect
    /// methods).
    pub(crate) fn apply_patch_actions(&mut self, actions: Vec<patch::PatchAction>) {
        for action in actions {
            match action {
                patch::PatchAction::CopySelection => self.copy_patch_selection(),
                patch::PatchAction::PasteNodes { at } => self.paste_patch_nodes(at),
                patch::PatchAction::DuplicateNodes { at } => self.duplicate_patch_nodes(at),
                patch::PatchAction::SavePatchPreset => self.save_patch_preset(),
                patch::PatchAction::LoadPatchPreset { at } => self.load_patch_preset(at),
                patch::PatchAction::ApplyPatchPreset { path, at } => {
                    self.apply_patch_preset_at(&path, at);
                }
                patch::PatchAction::ManagePatchPresets { at } => {
                    self.open_patch_preset_manager(at);
                }
                patch::PatchAction::AddNode { source, at } => {
                    self.add_patch_node(source, at);
                }
                patch::PatchAction::OpenPluginPicker { category, place } => {
                    self.open_plugin_picker(category, place);
                }
                patch::PatchAction::LoadSoundFont { node } => {
                    // U13: the node's own `Load File…` button. Same function
                    // as the Inspector button — one dialog, one undo step.
                    self.pick_sound_font(node);
                }
                patch::PatchAction::LoadSample { node } => {
                    // v3: the sample node's own `Load File…` / `Replace…`.
                    // Mirrors the SoundFont swap — the node keeps its id,
                    // cables and parameters.
                    self.pick_sample_file(node);
                }
                patch::PatchAction::LoadWavetable { node } => {
                    // F-043: one dialog and one undo step, shared with the
                    // Inspector's `Load table…`.
                    self.pick_wavetable_file(node);
                }
                patch::PatchAction::ClearWavetable { node } => {
                    self.clear_wavetable_file(node);
                }
                patch::PatchAction::LoadDrumSamples { node } => {
                    // W1: append wav files as kit slots with free MIDI keys.
                    self.pick_drum_samples(node);
                }
                patch::PatchAction::RescanPlugins => {
                    self.plugin_catalog.rescan();
                    self.set_message("Rescanning plug-ins…".to_string());
                }
                patch::PatchAction::InsertNode { cable, source, at } => {
                    self.insert_node_in_cable(cable, source, at);
                }
                patch::PatchAction::ConnectAudio {
                    from_doc,
                    to,
                    in_port,
                } => {
                    self.connect_audio(from_doc, to, in_port);
                }
                patch::PatchAction::ConnectMidi { track, to_doc } => {
                    self.connect_midi_source(track, to_doc);
                }
                patch::PatchAction::ConnectKeyboardMidi { from_doc, to_doc } => {
                    self.connect_keyboard_midi(from_doc, to_doc);
                }
                patch::PatchAction::ConnectEventMidi { from_doc, to_doc } => {
                    self.connect_event_cable(
                        from_doc,
                        to_doc,
                        CableKind::Midi,
                        AutoParam::default(),
                    );
                }
                patch::PatchAction::ConnectControl {
                    from_doc,
                    to_doc,
                    param,
                } => {
                    self.connect_event_cable(from_doc, to_doc, CableKind::Automation, param);
                }
                patch::PatchAction::ConnectAuto {
                    index,
                    to_doc,
                    param,
                } => {
                    self.set_auto_endpoint(index, AutoTarget::Node(to_doc), param);
                }
                patch::PatchAction::ConnectTempoIn { index } => {
                    self.set_auto_endpoint(index, AutoTarget::TimelineIn, AutoParam::Tempo);
                }
                patch::PatchAction::ConnectTrackIn { from, kind, track } => {
                    self.connect_track_input(from, kind, track);
                }
                patch::PatchAction::DeleteCable(i) => {
                    self.delete_cable(i);
                }
                patch::PatchAction::DeleteNode(doc_id) => {
                    // I1: a held keyboard key must be released before its
                    // node disappears, or the instrument rings forever.
                    let held: Vec<u8> = self
                        .patch_state
                        .keyboard_held
                        .iter()
                        .filter(|(n, _)| *n == doc_id)
                        .map(|(_, note)| *note)
                        .collect();
                    for note in held {
                        self.patch_state.keyboard_held.remove(&(doc_id, note));
                        self.send_keyboard_node_note(doc_id, note, false);
                    }
                    // The computer keyboard's keys are not released here (they
                    // sound through the app-level route, which the target
                    // refresh drops) — only the strip's highlight goes away.
                    self.patch_state
                        .keyboard_held_keys
                        .retain(|(n, _)| *n != doc_id);
                    self.delete_graph_node(doc_id);
                }
                patch::PatchAction::SelectTrack(track) => {
                    if track < self.project().midi_tracks.len() {
                        self.selected_track = track;
                    }
                }
                patch::PatchAction::OpenNode(doc_id) => {
                    // The double-click's first click already selected the node
                    // (and linked the owning track); the jump itself just
                    // switches the view (spec `plugin-gui.md` §6).
                    if self.project().graph.node_by_id(doc_id).is_some() {
                        self.view = MainView::Inspector;
                    }
                }
                patch::PatchAction::OpenTimeline => {
                    self.view = MainView::Timeline;
                }
                patch::PatchAction::AddMidiTrack => self.add_midi_track(),
                patch::PatchAction::AddControlTrack => self.add_control_track(),
                patch::PatchAction::AddAudioTrack => self.add_audio_track(),
                patch::PatchAction::AddMixerSlot(mixer_doc) => {
                    self.mixer_add_channel(mixer_doc);
                }
                // F-065: the patch's row-level × forwards to the very same
                // removal paths the arrangement header and the console strip
                // use — document remap, engine rebuild and undo come along.
                patch::PatchAction::RemoveTrack { kind, index } => match kind {
                    TrackKind::Midi => self.remove_midi_track(index),
                    TrackKind::Curve => self.remove_control_track_at(index),
                    TrackKind::Audio => self.remove_audio_track(index),
                },
                patch::PatchAction::RemoveMixerChannel { node, channel } => {
                    self.mixer_remove_channel(node, channel as usize);
                }
                patch::PatchAction::SetInlineParam { node, param, value } => {
                    self.apply_inline_param(node, param, value);
                }
                patch::PatchAction::PickInputSource(item) => {
                    let source = match item.name {
                        None => RecordSource::Default,
                        Some(name) if item.loopback => RecordSource::Loopback(name),
                        Some(name) => RecordSource::Capture(name),
                    };
                    self.pick_audio_source(source);
                }
                patch::PatchAction::RefreshInputSources => {
                    self.audio_sources = AudioEngine::record_sources();
                }
                // Inline rename on a timeline outlet / mixer inlet. Both go
                // through the same undoable document edits as the arrangement
                // header and the Inspector console.
                patch::PatchAction::RenameTrack { kind, track, name } => {
                    let lane = match kind {
                        TrackKind::Midi => timeline::TimelineLane::Midi,
                        TrackKind::Curve => timeline::TimelineLane::Control,
                        TrackKind::Audio => timeline::TimelineLane::Audio,
                    };
                    self.rename_track(lane, track, name);
                }
                patch::PatchAction::RenameChannel {
                    node,
                    channel,
                    name,
                } => {
                    self.rename_mixer_channel(node, channel, name);
                }
                patch::PatchAction::KeyboardOctave { node, delta } => {
                    self.set_keyboard_octave(node, delta);
                }
                patch::PatchAction::KeyboardTranspose { node, delta } => {
                    self.transpose_keyboard_node(node, delta);
                }
                patch::PatchAction::KeyboardNote { node, note, on } => {
                    self.send_keyboard_node_note(node, note, on);
                }
                patch::PatchAction::KeyboardMute { node, muted } => {
                    self.set_keyboard_mute(node, muted);
                }
            }
        }
    }

    /// I1: moves a virtual keyboard node one octave up or down.
    ///
    /// The register is a document field (`NodeDoc::Keyboard::octave`): the
    /// strip on the box brackets `G(octave)..G(octave+2)` and the computer
    /// keyboard starts on that window's C, so the two are always the same
    /// instrument — and the register survives a reload.
    pub(crate) fn set_keyboard_octave(&mut self, node: u64, delta: i8) {
        let current = match self
            .project()
            .graph
            .nodes
            .iter()
            .find(|n| n.node_id() == node)
        {
            Some(NodeDoc::Keyboard { octave, .. }) => *octave,
            _ => return,
        };
        let next = clamp_keyboard_octave(current, delta);
        if next == current {
            return;
        }
        let before = self.begin_edit();
        if let Some(NodeDoc::Keyboard { octave, .. }) = self
            .project_mut()
            .graph
            .nodes
            .iter_mut()
            .find(|n| n.node_id() == node)
        {
            *octave = next;
        }
        self.commit_edit("Keyboard octave", before);
    }

    /// I1: transposes a virtual keyboard node's outgoing notes.
    ///
    /// The transpose is a document field (`NodeDoc::Keyboard::transpose`), so
    /// it survives a reload; the engine has no counterpart to push — the
    /// offset is applied as each note leaves the node.
    pub(crate) fn transpose_keyboard_node(&mut self, node: u64, delta: i8) {
        let current = match self
            .project()
            .graph
            .nodes
            .iter()
            .find(|n| n.node_id() == node)
        {
            Some(NodeDoc::Keyboard { transpose, .. }) => *transpose,
            _ => return,
        };
        let next = (i16::from(current) + i16::from(delta)).clamp(-24, 24) as i8;
        if next == current {
            return;
        }
        let before = self.begin_edit();
        if let Some(NodeDoc::Keyboard { transpose, .. }) = self
            .project_mut()
            .graph
            .nodes
            .iter_mut()
            .find(|n| n.node_id() == node)
        {
            *transpose = next;
        }
        self.commit_edit("Transpose Keyboard", before);
    }

    /// I1: auditions one key on a virtual keyboard node.
    ///
    /// Resolves **this** node's routes through the same pure resolution the
    /// computer keyboard uses (F-064: mute / takeover / pin / follow) and
    /// applies the node's transpose. A preview: no document edit, no undo.
    pub(crate) fn send_keyboard_node_note(&mut self, node: u64, note: u8, on: bool) {
        let transpose = match self
            .project()
            .graph
            .nodes
            .iter()
            .find(|n| n.node_id() == node)
        {
            Some(NodeDoc::Keyboard { transpose, .. }) => *transpose,
            _ => return,
        };
        let Some(note) = shifted_note(note, transpose) else {
            return;
        };
        let event = if on {
            NoteEvent::On {
                note,
                velocity: 0.9,
            }
        } else {
            NoteEvent::Off { note }
        };
        let live = self
            .project()
            .graph
            .keyboard_live_routes(node, self.vk_audition_target);
        for track in live.tracks {
            self.engine.send(EngineCommand::Note { track, event });
        }
        for target in live.nodes {
            self.send_note_event_at(target, event);
        }
    }

    /// Open the filterable picker for a leaf of the `Add` menu / a cable
    /// midpoint (U9 E3, spec `plugin-browser.md` §6). `category` narrows the
    /// list to instruments or effects (built-in rows and plugins alike, v3
    /// D15/D16); `None` is the global `Search Nodes…` entry, whose pick
    /// decides the node category from the row's own classification (spec D5).
    pub(crate) fn open_plugin_picker(
        &mut self,
        category: Option<patch::NodeCategory>,
        place: patch::PickerPlace,
    ) {
        self.picker_place = Some(place);
        self.picker
            .open(plugin_picker::PickFilter::from_category(category));
    }

    /// Draw the plugin popup and create the picked node (U9 E3), or splice it
    /// into a cable (U9 E4 — same popup, different receiver).
    ///
    /// The popup is drawn above every panel (`Order::Foreground`); a row
    /// carries its **final** node source, so the creation path installs the
    /// plugin exactly once (spec D1) and a built-in row needs no mapping.
    pub(crate) fn plugin_picker_frame(&mut self, ctx: &egui::Context) {
        let scan_progress = self
            .plugin_catalog
            .is_scanning()
            .then(|| self.plugin_catalog.progress());
        let outcome = self.picker.show(
            ctx,
            self.plugin_catalog.entries(),
            &self.recent_plugins,
            scan_progress,
        );
        match outcome {
            Some(plugin_picker::PickOutcome::Picked(choice)) => {
                // Only plugins are remembered; built-ins are always in the list.
                plugin_picker::remember(&mut self.recent_plugins, &choice);
                let Some(place) = self.picker_place.take() else {
                    return;
                };
                let source = choice.source;
                match place {
                    patch::PickerPlace::Add { at } => {
                        self.add_patch_node(source, at);
                    }
                    patch::PickerPlace::Insert { cable, at } => {
                        self.insert_node_in_cable(cable, source, at);
                    }
                }
                // The status bar text changed; repaint immediately instead of
                // waiting for the 50 ms display tick.
                ctx.request_repaint();
            }
            Some(plugin_picker::PickOutcome::Cancelled) => {
                self.picker_place = None;
            }
            None => {}
        }
    }

    /// F-040: snapshot the selected patch nodes (with their graph-space
    /// positions) and the cables wholly inside the selection into the app
    /// clipboard. A detached value copy, not ids.
    pub(crate) fn copy_patch_selection(&mut self) {
        let ids = self.patch_state.selected_node_ids();
        if ids.is_empty() {
            self.set_message("Copy: nothing selected".to_string());
            return;
        }
        let mut nodes = Vec::new();
        for id in &ids {
            let Some(node) = self.project().graph.node_by_id(*id).cloned() else {
                continue;
            };
            let pos = self.patch_state.node_position(*id).unwrap_or_default();
            nodes.push((node, pos));
        }
        let cables = self.project().graph.cables.iter().cloned();
        let Some(copy) = clipboard::NodesCopy::collect(nodes, cables) else {
            self.set_message("Copy: nothing selected".to_string());
            return;
        };
        let count = copy.nodes.len();
        self.clipboard = Some(clipboard::Clipboard::Nodes(copy));
        // F-040: sentinel so the next Ctrl+V produces a paste event.
        self.egui_ctx
            .copy_text(clipboard::sentinel("node(s)", count));
        self.set_message(format!("Copied {count} node(s)"));
    }

    /// F-040: paste the clipboard's nodes at `at` (graph space).
    pub(crate) fn paste_patch_nodes(&mut self, at: egui::Pos2) {
        let copy = match self.clipboard.as_ref() {
            Some(clipboard::Clipboard::Nodes(copy)) => copy.clone(),
            Some(other) => {
                let label = other.label();
                self.set_message(format!("Paste: the clipboard holds {label} (not nodes)"));
                return;
            }
            None => {
                self.set_message("Paste: the clipboard is empty".to_string());
                return;
            }
        };
        let _ = self.insert_node_cluster(copy, at, "Paste Nodes");
    }

    /// F-040: `Shift+D` — duplicate the current selection at `at` without
    /// touching the clipboard (spec §4.3).
    pub(crate) fn duplicate_patch_nodes(&mut self, at: egui::Pos2) {
        let ids = self.patch_state.selected_node_ids();
        if ids.is_empty() {
            self.set_message("Duplicate: nothing selected".to_string());
            return;
        }
        let mut nodes = Vec::new();
        for id in &ids {
            let Some(node) = self.project().graph.node_by_id(*id).cloned() else {
                continue;
            };
            let pos = self.patch_state.node_position(*id).unwrap_or_default();
            nodes.push((node, pos));
        }
        let cables = self.project().graph.cables.iter().cloned();
        let Some(copy) = clipboard::NodesCopy::collect(nodes, cables) else {
            return;
        };
        let _ = self.insert_node_cluster(copy, at, "Duplicate Nodes");
    }

    /// Installs a copied node cluster: fresh ids, engine install, internal
    /// cables reconnected, positions shifted so the top-left corner lands on
    /// `at`. One undo step. A node the engine refuses is skipped individually
    /// (with its cables) so the document and the engine stay in sync.
    ///
    /// Returns the source→new id mapping and the created document ids; `None`
    /// when nothing could be installed (the status message says why).
    pub(crate) fn insert_node_cluster(
        &mut self,
        copy: clipboard::NodesCopy,
        at: egui::Pos2,
        label: &str,
    ) -> Option<ClusterInstall> {
        let sample_rate = self.engine.info().sample_rate;
        let positions = copy.placed(at);
        let before = self.begin_edit();
        self.session.suspend_history();
        let mut mapping: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
        let mut created = Vec::new();
        let mut skipped = 0usize;
        for ((source, _), pos) in copy.nodes.iter().zip(positions) {
            if self.project().graph.nodes.len() >= MAX_NODES {
                skipped += 1;
                continue;
            }
            let new_id = self.project().graph.next_node_id();
            let mut node = source.clone();
            node.set_node_id(new_id);
            if node.is_keyboard() && self.project().graph.computer_keyboard().is_some() {
                skipped += 1;
                continue;
            }
            let expects_guard = matches!(
                node,
                NodeDoc::Instrument {
                    voice: VoiceSpec::Clap { .. } | VoiceSpec::Vst3 { .. },
                    ..
                } | NodeDoc::Effect {
                    voice: VoiceSpec::Clap { .. } | VoiceSpec::Vst3 { .. },
                    ..
                }
            );
            self.project_mut().graph.nodes.push(node.clone());
            self.install_node(&node, sample_rate);
            let engine_id = self.node_map.get(&new_id).copied();
            let installed = node.is_keyboard()
                || engine_id.is_some_and(|engine_id| {
                    !expects_guard
                        || self
                            .voice_guards
                            .iter()
                            .any(|entry| entry.node_id == engine_id)
                });
            if !installed {
                self.project_mut()
                    .graph
                    .nodes
                    .retain(|n| n.node_id() != new_id);
                if let Some(engine_id) = engine_id {
                    self.engine.remove_node(engine_id);
                    self.node_map.remove(&new_id);
                }
                skipped += 1;
                continue;
            }
            self.patch_state.place_node(new_id, pos);
            if matches!(node, NodeDoc::Input { .. }) {
                self.engine.set_input_monitor(true);
            }
            mapping.insert(source.node_id(), new_id);
            created.push(new_id);
        }
        let mut cable_count = 0usize;
        for cable in &copy.cables {
            let (PortRef::Node(from), PortRef::Node(to)) = (&cable.from, &cable.to) else {
                continue;
            };
            let (Some(&new_from), Some(&new_to)) = (mapping.get(from), mapping.get(to)) else {
                continue;
            };
            match cable.kind {
                CableKind::Audio => {
                    self.connect_audio(new_from, PortRef::Node(new_to), cable.in_port);
                    cable_count += 1;
                }
                CableKind::Midi => {
                    self.connect_event_cable(
                        new_from,
                        new_to,
                        CableKind::Midi,
                        cable.param.clone(),
                    );
                    cable_count += 1;
                }
                CableKind::Automation => {
                    self.connect_event_cable(
                        new_from,
                        new_to,
                        CableKind::Automation,
                        cable.param.clone(),
                    );
                    cable_count += 1;
                }
            }
        }
        self.session.resume_history();
        if created.is_empty() {
            let hint = if skipped > 0 {
                "node table full / plug-in refused"
            } else {
                "nothing selected"
            };
            self.set_message(format!("{label} failed: {hint}"));
            return None;
        }
        self.commit_edit(label, before);
        let node_count = created.len();
        self.patch_state.select_node_ids(&created);
        let suffix = if skipped > 0 {
            format!(" ({skipped} skipped)")
        } else {
            String::new()
        };
        self.set_message(format!(
            "{label}: {node_count} node(s), {cable_count} cable(s){suffix}"
        ));
        Some(ClusterInstall { mapping, created })
    }

    // ---- Patch presets (F-055 M1) ----

    /// F-055 M2: captures the selection and opens the naming modal. The modal
    /// writes into `presets/patch/<name>.glzpatch`; saving stays a file
    /// operation, not an undoable edit (D14).
    pub(crate) fn save_patch_preset(&mut self) {
        let Some(preset) = self.collect_patch_preset() else {
            return;
        };
        self.patch_preset_dialog = Some(PatchPresetSaveDialog {
            preset,
            name: "preset".to_string(),
            error: None,
            focus: true,
            confirm_overwrite: false,
        });
    }

    /// Normalizes the selected nodes into a fragment, capturing live plugin
    /// state first. On failure the reason is already in the status bar.
    fn collect_patch_preset(&mut self) -> Option<glitcherz_model::PatchPreset> {
        let ids = self.patch_state.selected_node_ids();
        if ids.is_empty() {
            self.set_error("Save preset: nothing selected".to_string());
            return None;
        }
        let mut nodes = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(node) = self.project().graph.node_by_id(id).cloned() else {
                continue;
            };
            if !node.is_preset_node() {
                self.set_error(format!(
                    "Save preset: node {id} ({}) cannot be saved",
                    node.kind_key()
                ));
                return None;
            }
            let mut node = node;
            self.capture_preset_plugin_state(id, &mut node);
            let pos = self.patch_state.node_position(id).unwrap_or_default();
            nodes.push((node, [pos.x, pos.y]));
        }
        let cables = self.project().graph.cables.clone();
        let base_dir = self.project().base_dir.clone();
        match glitcherz_model::PatchPreset::from_selection(&nodes, &cables, base_dir.as_deref()) {
            Ok(preset) => Some(preset),
            Err(err) => {
                self.set_error(format!("Save preset failed: {err}"));
                None
            }
        }
    }

    /// F-055: loads a `.glzpatch` file through a file dialog.
    pub(crate) fn load_patch_preset(&mut self, at: egui::Pos2) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("GlitcherZ Patch Preset", &["glzpatch"])
            .pick_file()
        else {
            return;
        };
        self.apply_patch_preset_at(&path, at);
    }

    /// Applies a known preset file. A single-node instrument / effect preset
    /// applies **in place** when exactly one same-kind node is selected (D9);
    /// with one audio cable selected and both boundary ports present, the
    /// fragment is spliced into that cable (M3); everything else is
    /// instantiated at `at` (D10).
    pub(crate) fn apply_patch_preset_at(&mut self, path: &Path, at: egui::Pos2) {
        let preset = match glitcherz_model::PatchPreset::load(path) {
            Ok(preset) => preset,
            Err(err) => {
                self.set_error(format!("Load preset failed: {err}"));
                return;
            }
        };
        let selected = self.patch_state.selected_node_ids();
        if let [preset_node] = preset.nodes.as_slice()
            && selected.len() == 1
            && matches!(
                preset.kind(),
                glitcherz_model::PresetKind::Instrument | glitcherz_model::PresetKind::Effect
            )
            && let Some(target) = self.project().graph.node_by_id(selected[0]).cloned()
            && matches!(
                (&target, preset_node),
                (NodeDoc::Instrument { .. }, NodeDoc::Instrument { .. })
                    | (NodeDoc::Effect { .. }, NodeDoc::Effect { .. })
            )
        {
            match self.apply_single_node_preset(selected[0], preset_node) {
                Ok(()) => {
                    self.set_message(format!("Preset applied: {}", file_label(path)));
                    return;
                }
                Err(err) => {
                    self.set_error(format!("Apply preset failed: {err}"));
                    return;
                }
            }
        }
        // F-055 M3: one selected audio cable + a fragment with both boundary
        // ports → splice. Missing ports or a non-audio cable fall back to the
        // independent-cluster path below (spec §5.3).
        let cable_indices = self.patch_state.selected_cable_indices();
        if let [cable_index] = cable_indices.as_slice()
            && let (Some((entry, entry_port)), Some(exit)) =
                (preset.ports.audio_in, preset.ports.audio_out)
            && let Some(cable) = self.project().graph.cables.get(*cable_index).cloned()
            && splice_endpoints(&cable).is_ok()
        {
            self.insert_patch_preset_in_cable(
                &preset,
                *cable_index,
                &cable,
                entry,
                entry_port,
                exit,
                at,
            );
            return;
        }
        self.instantiate_patch_preset(&preset, at);
    }

    /// F-055 M2 / M4: names + writes a captured fragment into
    /// `presets/patch/`. A pre-existing file asks for overwrite confirmation.
    pub(crate) fn patch_preset_save_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.patch_preset_dialog.take() else {
            return;
        };
        let mut close = false;
        let mut save = false;
        let modal =
            egui::Modal::new(egui::Id::unique("glitcherz_patch_preset_save")).show(ctx, |ui| {
                ui.set_width(360.0);
                ui.heading("Save Patch Preset");
                ui.label("Name");
                let response =
                    ui.add(egui::TextEdit::singleline(&mut dialog.name).hint_text("preset"));
                if dialog.focus {
                    response.request_focus();
                    dialog.focus = false;
                }
                if response.changed() {
                    // Editing the name invalidates a pending overwrite.
                    dialog.confirm_overwrite = false;
                }
                ui.weak(format!(
                    "presets/patch/<name>.{}",
                    glitcherz_model::PATCH_PRESET_EXT
                ));
                if let Some(err) = &dialog.error {
                    ui.colored_label(ui.visuals().error_fg_color, err);
                }
                if dialog.confirm_overwrite {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        format!("'{}' already exists. Overwrite?", dialog.name.trim()),
                    );
                }
                ui.add_space(8.0);
                let valid = sanitize_preset_name(&dialog.name).is_some();
                ui.horizontal(|ui| {
                    let cancel_label = if dialog.confirm_overwrite {
                        "Back"
                    } else {
                        "Cancel"
                    };
                    if ui.button(cancel_label).clicked() {
                        if dialog.confirm_overwrite {
                            dialog.confirm_overwrite = false;
                        } else {
                            close = true;
                        }
                    }
                    let save_label = if dialog.confirm_overwrite {
                        "Overwrite"
                    } else {
                        "Save"
                    };
                    if ui
                        .add_enabled(valid, egui::Button::new(save_label))
                        .clicked()
                    {
                        save = true;
                    }
                });
                if valid && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    save = true;
                }
            });
        if modal.should_close() {
            close = true;
        }
        if close {
            return;
        }
        if save {
            let Some(name) = sanitize_preset_name(&dialog.name) else {
                dialog.error = Some("Enter a preset name".to_string());
                self.patch_preset_dialog = Some(dialog);
                return;
            };
            let path = patch_preset_library_root()
                .join(format!("{name}.{}", glitcherz_model::PATCH_PRESET_EXT));
            if path.exists() && !dialog.confirm_overwrite {
                dialog.confirm_overwrite = true;
                dialog.error = None;
                self.patch_preset_dialog = Some(dialog);
                return;
            }
            if let Some(parent) = path.parent()
                && let Err(err) = std::fs::create_dir_all(parent)
            {
                dialog.error = Some(format!("Could not create presets/patch: {err}"));
                self.patch_preset_dialog = Some(dialog);
                return;
            }
            match dialog.preset.save(&path) {
                Ok(()) => {
                    self.set_message(format!("Preset saved: {name}"));
                    log::info!("Patch preset saved: {}", path.display());
                    // The next menu open must see the new file.
                    self.patch_state.preset_library_dirty = true;
                }
                Err(err) => {
                    dialog.error = Some(err);
                    self.patch_preset_dialog = Some(dialog);
                }
            }
            return;
        }
        self.patch_preset_dialog = Some(dialog);
    }

    /// F-055 M4: opens the management modal with a fresh library scan.
    pub(crate) fn open_patch_preset_manager(&mut self, at: egui::Pos2) {
        self.patch_preset_manager = Some(PatchPresetManager {
            at,
            entries: patch::list_patch_presets_in(&patch_preset_library_root()),
            rename: None,
            confirm_delete: None,
            error: None,
        });
    }

    /// F-055 M4: rename / delete / apply rows of `presets/patch/`. Rename and
    /// delete are file operations (no undo, D14); apply uses the same L0 / M3 /
    /// L1 path as the menu.
    pub(crate) fn patch_preset_manager_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut manager) = self.patch_preset_manager.take() else {
            return;
        };
        let mut close = false;
        let mut apply_path: Option<PathBuf> = None;
        let mut rename_start: Option<PathBuf> = None;
        let mut delete_start: Option<PathBuf> = None;
        let mut rename_commit: Option<(PathBuf, String)> = None;
        let mut rename_cancel = false;
        let mut delete_commit: Option<PathBuf> = None;
        let mut delete_cancel = false;

        let modal =
            egui::Modal::new(egui::Id::unique("glitcherz_patch_preset_manager")).show(ctx, |ui| {
                ui.set_width(520.0);
                ui.heading("Manage Patch Presets");
                ui.weak(format!(
                    "presets/patch/ · {} file(s)",
                    manager.entries.len()
                ));
                if let Some(err) = &manager.error {
                    ui.colored_label(ui.visuals().error_fg_color, err);
                }
                ui.separator();
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .show(ui, |ui| {
                        if manager.entries.is_empty() {
                            ui.weak("No presets in presets/patch/");
                        }
                        for index in 0..manager.entries.len() {
                            let path = manager.entries[index].path.clone();
                            let name = manager.entries[index].name.clone();
                            let label = match manager.entries[index].nodes {
                                Some(1) => format!("{name} [1 node]"),
                                Some(nodes) => format!("{name} [{nodes} nodes]"),
                                None => format!("{name} [invalid]"),
                            };
                            let valid_file = manager.entries[index].nodes.is_some();
                            ui.horizontal(|ui| {
                                ui.label(label);
                                let apply = ui.add_enabled(valid_file, egui::Button::new("Apply"));
                                let apply = if valid_file {
                                    apply
                                } else {
                                    apply.on_disabled_hover_text("The file failed validation")
                                };
                                if apply.clicked() {
                                    apply_path = Some(path.clone());
                                }
                                if ui.button("Rename").clicked() {
                                    rename_start = Some(path.clone());
                                }
                                if ui.button("Delete").clicked() {
                                    delete_start = Some(path.clone());
                                }
                            });
                            if manager.rename.as_ref().is_some_and(|r| r.path == path)
                                && let Some(rename) = manager.rename.as_mut()
                            {
                                ui.horizontal(|ui| {
                                    let response = ui.add(
                                        egui::TextEdit::singleline(&mut rename.name)
                                            .desired_width(260.0),
                                    );
                                    if response.lost_focus()
                                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                    {
                                        rename_commit = Some((path.clone(), rename.name.clone()));
                                    }
                                    if ui.button("OK").clicked() {
                                        rename_commit = Some((path.clone(), rename.name.clone()));
                                    }
                                    if ui.button("Cancel").clicked() {
                                        rename_cancel = true;
                                    }
                                });
                                if let Some(err) = &rename.error {
                                    ui.colored_label(ui.visuals().error_fg_color, err);
                                }
                            }
                            if manager.confirm_delete.as_ref() == Some(&path) {
                                ui.horizontal(|ui| {
                                    ui.colored_label(
                                        ui.visuals().warn_fg_color,
                                        format!("Delete '{name}'?"),
                                    );
                                    if ui.button("Delete").clicked() {
                                        delete_commit = Some(path.clone());
                                    }
                                    if ui.button("Cancel").clicked() {
                                        delete_cancel = true;
                                    }
                                });
                            }
                            ui.separator();
                        }
                    });
                ui.add_space(6.0);
                if ui.button("Close").clicked() {
                    close = true;
                }
            });
        if modal.should_close() {
            close = true;
        }

        if let Some(path) = rename_start {
            let name = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            manager.rename = Some(PatchPresetRename {
                path,
                name,
                error: None,
            });
            manager.confirm_delete = None;
        }
        if let Some(path) = delete_start {
            manager.confirm_delete = Some(path);
            manager.rename = None;
        }
        if rename_cancel {
            manager.rename = None;
        }
        if delete_cancel {
            manager.confirm_delete = None;
        }
        if let Some((source, name)) = rename_commit {
            match rename_patch_preset(&source, &name) {
                Ok(destination) => {
                    manager.rename = None;
                    manager.entries = patch::list_patch_presets_in(&patch_preset_library_root());
                    self.patch_state.preset_library_dirty = true;
                    self.set_message(format!("Preset renamed: {}", file_label(&destination)));
                }
                Err(err) => {
                    if let Some(rename) = manager.rename.as_mut() {
                        rename.error = Some(err);
                    }
                }
            }
        }
        if let Some(path) = delete_commit {
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    manager.confirm_delete = None;
                    manager.entries = patch::list_patch_presets_in(&patch_preset_library_root());
                    self.patch_state.preset_library_dirty = true;
                    self.set_message(format!("Preset deleted: {}", file_label(&path)));
                }
                Err(err) => {
                    manager.error = Some(format!("Delete failed: {err}"));
                }
            }
        }

        if apply_path.is_some() {
            close = true;
        }
        if close {
            let at = manager.at;
            self.patch_preset_manager = None;
            if let Some(path) = apply_path {
                self.apply_patch_preset_at(&path, at);
            }
        } else {
            self.patch_preset_manager = Some(manager);
        }
    }

    /// Copies a plugin node's **live** state into the cloned document node
    /// that is about to be written to a preset file.
    fn capture_preset_plugin_state(&mut self, doc_id: u64, node: &mut NodeDoc) {
        let blob = match self.node_guard(doc_id) {
            Some(PluginGuard::Clap(guard)) => guard.save_state().ok(),
            Some(PluginGuard::Vst3(guard)) => guard.save_state().ok(),
            _ => None,
        };
        let Some(blob) = blob else {
            return;
        };
        match node {
            NodeDoc::Instrument {
                voice: VoiceSpec::Clap { state, .. } | VoiceSpec::Vst3 { state, .. },
                ..
            }
            | NodeDoc::Effect {
                voice: VoiceSpec::Clap { state, .. } | VoiceSpec::Vst3 { state, .. },
                ..
            } => *state = blob,
            _ => {}
        }
    }

    /// L0 (D9): replaces one node's sound in place while keeping its
    /// `node_id`, track, cables and automation endpoints.
    fn apply_single_node_preset(
        &mut self,
        doc_id: u64,
        preset_node: &NodeDoc,
    ) -> Result<(), String> {
        let target = self
            .project()
            .graph
            .node_by_id(doc_id)
            .cloned()
            .ok_or_else(|| "the target node no longer exists".to_string())?;
        let preset_voice = match preset_node {
            NodeDoc::Instrument { voice, .. } | NodeDoc::Effect { voice, .. } => voice,
            _ => return Err("the preset is not a single instrument or effect".to_string()),
        };
        let target_voice = match &target {
            NodeDoc::Instrument { voice, .. } | NodeDoc::Effect { voice, .. } => voice,
            _ => return Err("the target node is not an instrument or effect".to_string()),
        };
        let same_plugin = plugin_identity_matches(target_voice, preset_voice)?;
        if target.audio_inputs() != preset_node.audio_inputs() {
            return Err("the preset has a different audio input layout".to_string());
        }

        if same_plugin {
            let blob = voice_state(preset_voice).cloned().unwrap_or_default();
            // An empty state means "plugin defaults"; fall back to the target's
            // factory snapshot so the node really resets instead of keeping
            // whatever it was running.
            let blob = if blob.is_empty() {
                self.voice_default_state
                    .get(&doc_id)
                    .cloned()
                    .unwrap_or_default()
            } else {
                blob
            };
            let loaded = match self.node_guard(doc_id) {
                Some(PluginGuard::Clap(guard)) => guard.load_state(&blob).is_ok(),
                Some(PluginGuard::Vst3(guard)) => guard.load_state(&blob).is_ok(),
                _ => false,
            };
            if !loaded {
                return Err("the plug-in rejected the preset state".to_string());
            }
            let before = self.begin_edit();
            self.write_preset_fields(doc_id, preset_node)?;
            self.refresh_plugin_slider_cache(doc_id);
            self.commit_edit("Load Preset", before);
            return Ok(());
        }

        // Built-in / non-plugin voice: rebuild the processor in place.
        let engine_id = self
            .engine_id(doc_id)
            .ok_or_else(|| "the target node is not installed".to_string())?;
        let mut node = preset_node.clone();
        node.set_node_id(doc_id);
        node.set_track(target.track());
        let sample_rate = self.engine.info().sample_rate;
        let spawned = {
            let mut media = headless::AppMedia(&mut *self);
            headless::spawn_node(
                &node,
                sample_rate,
                &mut media,
                headless::SpawnPolicy::Live,
                None,
            )
        };
        let headless::Spawned {
            processor,
            guard,
            info,
        } = spawned;
        let before = self.begin_edit();
        self.write_preset_fields(doc_id, preset_node)?;
        if self.engine.replace_node(engine_id, processor).is_none() {
            self.session.restore(before);
            return Err("the engine refused the swap (queue full) — try again".to_string());
        }
        self.retire_guard(engine_id);
        // Refresh every node-keyed cache exactly like `install_node` does for
        // a freshly created node.
        self.effect_meters.remove(&doc_id);
        self.voice_default_state.remove(&doc_id);
        self.voice_params.remove(&doc_id);
        self.clap_voice_params.remove(&doc_id);
        self.clap_voice_values.remove(&doc_id);
        self.vst3_voice_values.remove(&doc_id);
        self.clap_effect_params.remove(&doc_id);
        self.clap_effect_values.remove(&doc_id);
        self.vst3_effect_params.remove(&doc_id);
        self.vst3_effect_values.remove(&doc_id);
        if let Some(meter) = info.meter {
            self.effect_meters.insert(doc_id, meter);
        }
        if let Some(state) = info.default_state {
            self.voice_default_state.insert(doc_id, state);
        }
        let is_effect = matches!(node, NodeDoc::Effect { .. });
        if let Some((params, values)) = info.clap {
            if is_effect {
                self.clap_effect_params.insert(doc_id, params);
                self.clap_effect_values.insert(doc_id, values);
            } else {
                self.clap_voice_params.insert(doc_id, params);
                self.clap_voice_values.insert(doc_id, values);
            }
        }
        if let Some((params, values)) = info.vst3 {
            if is_effect {
                self.vst3_effect_params.insert(doc_id, params);
                self.vst3_effect_values.insert(doc_id, values);
            } else {
                self.voice_params.insert(doc_id, params);
                self.vst3_voice_values.insert(doc_id, values);
            }
        }
        if let Some(guard) = guard {
            self.voice_guards.push(PluginGuardEntry {
                node_id: engine_id,
                track: target.track(),
                plugin_id: info.label,
                _guard: guard,
            });
        }
        self.register_track_chain(target.track());
        self.commit_edit("Load Preset", before);
        Ok(())
    }

    /// Writes a preset node's `voice` / `synth` (instrument) or `voice` /
    /// `params` (effect) into the target, keeping its id and track (D9).
    fn write_preset_fields(&mut self, doc_id: u64, preset_node: &NodeDoc) -> Result<(), String> {
        let Some(target) = self.project_mut().graph.node_by_id_mut(doc_id) else {
            return Err("the target node no longer exists".to_string());
        };
        match (target, preset_node) {
            (
                NodeDoc::Instrument { voice, synth, .. },
                NodeDoc::Instrument {
                    voice: preset_voice,
                    synth: preset_synth,
                    ..
                },
            ) => {
                *voice = preset_voice.clone();
                *synth = *preset_synth;
            }
            (
                NodeDoc::Effect { voice, params, .. },
                NodeDoc::Effect {
                    voice: preset_voice,
                    params: preset_params,
                    ..
                },
            ) => {
                *voice = preset_voice.clone();
                *params = preset_params.clone();
            }
            _ => return Err("the preset and the target node kinds differ".to_string()),
        }
        Ok(())
    }

    /// Re-seeds a node's slider cache from the live plugin after an in-place
    /// preset state load, splitting the effect caches from the voice ones.
    fn refresh_plugin_slider_cache(&mut self, doc_id: u64) {
        let is_effect = matches!(
            self.project().graph.node_by_id(doc_id),
            Some(NodeDoc::Effect { .. })
        );
        let values = match self.node_guard(doc_id) {
            Some(PluginGuard::Clap(guard)) => Some((false, guard.read_param_values())),
            Some(PluginGuard::Vst3(guard)) => Some((true, guard.read_param_values())),
            _ => None,
        };
        let Some((is_vst3, values)) = values else {
            return;
        };
        if is_vst3 {
            if is_effect {
                self.vst3_effect_values.insert(doc_id, values);
            } else {
                self.vst3_voice_values.insert(doc_id, values);
            }
        } else if is_effect {
            self.clap_effect_values.insert(doc_id, values);
        } else {
            self.clap_voice_values.insert(doc_id, values);
        }
    }

    /// Capacity precheck shared by L1 instantiation and M3 cable insertion
    /// (D10: over-limit fragments are rejected whole, never half installed).
    fn patch_preset_fits(&mut self, preset: &glitcherz_model::PatchPreset) -> bool {
        let node_count = self
            .project()
            .graph
            .nodes
            .len()
            .saturating_add(preset.nodes.len());
        let cable_count = self
            .project()
            .graph
            .cables
            .len()
            .saturating_add(preset.cables.len());
        if node_count > MAX_NODES {
            self.set_error(format!(
                "Apply preset failed: needs {node_count} nodes (limit {MAX_NODES})"
            ));
            return false;
        }
        if cable_count > glitcherz_model::MAX_CABLES {
            self.set_error(format!(
                "Apply preset failed: needs {cable_count} cables (limit {})",
                glitcherz_model::MAX_CABLES
            ));
            return false;
        }
        true
    }

    /// Builds the normalized cluster copy at `track` (positions rebased to the
    /// fragment's `(0, 0)` corner).
    fn patch_preset_copy(
        &self,
        preset: &glitcherz_model::PatchPreset,
        track: usize,
    ) -> clipboard::NodesCopy {
        let mut nodes = Vec::with_capacity(preset.nodes.len());
        let mut bbox_min = egui::Pos2::new(f32::INFINITY, f32::INFINITY);
        for template in &preset.nodes {
            let mut node = template.clone();
            node.set_track(track);
            let [x, y] = preset
                .layout
                .get(&node.node_id())
                .copied()
                .unwrap_or([0.0, 0.0]);
            bbox_min.x = bbox_min.x.min(x);
            bbox_min.y = bbox_min.y.min(y);
            nodes.push((node, egui::Pos2::new(x, y)));
        }
        if !bbox_min.x.is_finite() || !bbox_min.y.is_finite() {
            bbox_min = egui::Pos2::ZERO;
        }
        clipboard::NodesCopy {
            nodes,
            cables: preset.cables.clone(),
            bbox_min,
        }
    }

    /// L1 (D10): instantiates a fragment at `at`.
    fn instantiate_patch_preset(&mut self, preset: &glitcherz_model::PatchPreset, at: egui::Pos2) {
        if !self.patch_preset_fits(preset) {
            return;
        }
        let track = self
            .selected_track
            .min(self.project().midi_tracks.len().saturating_sub(1));
        let copy = self.patch_preset_copy(preset, track);
        let _ = self.insert_node_cluster(copy, at, "Load Preset");
    }

    /// M3 (spec §5.3): splices a fragment into an existing audio cable:
    /// `A → B` becomes `A → entry … exit → B`. The fragment's own internal
    /// cables come from `insert_node_cluster`; only the two boundary edges are
    /// added here. One undo step for install + splice.
    ///
    /// If the entry or exit template node was skipped (missing plug-in), the
    /// rest of the fragment is kept as an independent cluster — the same
    /// per-node skip rule as D10 — and the status bar says why.
    #[allow(clippy::too_many_arguments)]
    fn insert_patch_preset_in_cable(
        &mut self,
        preset: &glitcherz_model::PatchPreset,
        cable_index: usize,
        cable: &glitcherz_model::CableDoc,
        entry: u64,
        entry_port: u8,
        exit: u64,
        at: egui::Pos2,
    ) {
        let (from_doc, to, in_port) = match splice_endpoints(cable) {
            Ok(endpoints) => endpoints,
            Err(reason) => {
                self.set_error(format!("Insert preset failed: {reason}"));
                return;
            }
        };
        if !self.patch_preset_fits(preset) {
            return;
        }
        // A splice removes the old cable and adds two boundary cables, so the
        // net cable growth is `preset.cables + 1` (D10 capacity, D15).
        let splice_cables = self
            .project()
            .graph
            .cables
            .len()
            .saturating_add(preset.cables.len())
            .saturating_add(1);
        if splice_cables > glitcherz_model::MAX_CABLES {
            self.set_error(format!(
                "Insert preset failed: needs {splice_cables} cables (limit {})",
                glitcherz_model::MAX_CABLES
            ));
            return;
        }
        // The fragment joins the track that owns the cable (same rule as
        // `insert_node_in_cable`), not necessarily the selected track.
        let track = self
            .project()
            .graph
            .node_by_id(from_doc)
            .map_or(self.selected_track, |node| node.track());
        let copy = self.patch_preset_copy(preset, track);
        let before = self.begin_edit();
        self.session.suspend_history();
        let Some(install) = self.insert_node_cluster(copy, at, "Insert Preset") else {
            self.session.resume_history();
            return;
        };
        let (Some(&new_entry), Some(&new_exit)) =
            (install.mapping.get(&entry), install.mapping.get(&exit))
        else {
            // Boundary node skipped: keep the surviving fragment (independent),
            // but there is nothing to splice into.
            self.session.resume_history();
            self.commit_edit("Insert Preset", before);
            self.set_message(
                "Insert preset: entry/exit node was skipped; fragment added separately".to_string(),
            );
            return;
        };
        self.delete_cable(cable_index);
        self.connect_audio(from_doc, PortRef::Node(new_entry), entry_port);
        self.connect_audio(new_exit, to, in_port);
        self.session.resume_history();
        self.commit_edit("Insert Preset", before);
        self.set_message(format!(
            "Insert preset: {} node(s) spliced into the cable",
            install.created.len()
        ));
    }

    /// Add a new document node from the patch context menu: allocate the next document
    /// node_id, install the processor into the engine (born dangling — no cables; D6),
    /// place it on the patch at the click position, and refresh the owning track's
    /// addressing table. The new node's owning track is the currently selected track.
    pub(crate) fn add_patch_node(
        &mut self,
        source: patch::NodeSource,
        at: egui::Pos2,
    ) -> Option<u64> {
        self.create_patch_node(source, at)
    }

    /// Create + install a patch node (returns the new document node_id; `None` when the
    /// node table is full or the engine install failed — the document is rolled back so
    /// doc and engine stay in sync).
    ///
    /// The node is born with its **final** source (spec `plugin-browser.md` D1): a
    /// plugin source is instantiated by this single `install_node` call, so there is no
    /// "create a built-in, then swap the voice" double install (and therefore one
    /// install, one undo step).
    pub(crate) fn create_patch_node(
        &mut self,
        source: patch::NodeSource,
        at: egui::Pos2,
    ) -> Option<u64> {
        let track = self
            .selected_track
            .min(self.project().midi_tracks.len().saturating_sub(1));
        self.create_patch_node_on(source, at, track)
    }

    /// [`GlitcherZApp::create_patch_node`] with an explicit owning track.
    ///
    /// Needed by the cable-midpoint insert: the new processor belongs to the
    /// track that owns the cable it was spliced into, **not** to whichever
    /// track happens to be selected (they differ when the user inserts into
    /// another track's chain). The `track` field drives per-track addressing
    /// (`register_track_chain`) and the mixer panel grouping.
    pub(crate) fn create_patch_node_on(
        &mut self,
        source: patch::NodeSource,
        at: egui::Pos2,
        track: usize,
    ) -> Option<u64> {
        if self.project().graph.nodes.len() >= MAX_NODES {
            self.set_message("Add node failed: node table full (64)".to_string());
            return None;
        }
        // G6 (A design): an input source belongs to exactly one node. Refuse a
        // second node for the same source instead of writing a document
        // `validate` would reject.
        match &source {
            patch::NodeSource::Keyboard if self.project().graph.computer_keyboard().is_some() => {
                self.set_message(
                    "The computer keyboard already has an input node (one source per node)"
                        .to_string(),
                );
                return None;
            }
            patch::NodeSource::KeyboardDevice(port)
                if self.project().graph.nodes.iter().any(|n| {
                    matches!(
                        n,
                        NodeDoc::Keyboard {
                            source: MidiSource::Device(bound),
                            ..
                        } if bound == port
                    )
                }) =>
            {
                self.set_message(format!(
                    "MIDI input '{port}' already has an input node (one source per node)"
                ));
                return None;
            }
            _ => {}
        }
        let node_id = self.project().graph.next_node_id();
        let track = track.min(self.project().midi_tracks.len().saturating_sub(1));
        let node = match source {
            patch::NodeSource::BuiltinSynth => NodeDoc::Instrument {
                node_id,
                track,
                voice: VoiceSpec::Builtin,
                synth: SynthParams::default(),
            },
            patch::NodeSource::Builtin(kind) => NodeDoc::Effect {
                node_id,
                track,
                voice: VoiceSpec::Builtin,
                params: crate::effect::default_params(kind),
                delay: None,
            },
            patch::NodeSource::SoundFont { path } => NodeDoc::Instrument {
                node_id,
                track,
                voice: VoiceSpec::SoundFont {
                    path,
                    bank: 0,
                    program: 0,
                    gain: 1.0,
                    bend_range: 2.0,
                },
                synth: SynthParams::default(),
            },
            patch::NodeSource::Sample { path } => NodeDoc::Instrument {
                node_id,
                track,
                voice: VoiceSpec::Sample {
                    path,
                    root_note: SAMPLE_DEFAULT_ROOT,
                    play_mode: SamplePlayMode::Gate,
                    gain: 1.0,
                    region: glitcherz_model::SampleRegion::default(),
                },
                synth: SynthParams::default(),
            },
            patch::NodeSource::DrumKit => NodeDoc::Instrument {
                node_id,
                track,
                voice: VoiceSpec::DrumKit {
                    slots: Vec::new(),
                    gain: 1.0,
                },
                synth: SynthParams::default(),
            },
            patch::NodeSource::Modal => NodeDoc::Instrument {
                node_id,
                track,
                voice: VoiceSpec::Modal {
                    params: glitcherz_model::ModalParams::default(),
                },
                synth: SynthParams::default(),
            },
            patch::NodeSource::Pluck => NodeDoc::Instrument {
                node_id,
                track,
                voice: VoiceSpec::Pluck {
                    params: glitcherz_model::PluckParams::default(),
                },
                synth: SynthParams::default(),
            },
            patch::NodeSource::Organ => NodeDoc::Instrument {
                node_id,
                track,
                voice: VoiceSpec::Organ {
                    params: glitcherz_model::OrganParams::default(),
                },
                synth: SynthParams::default(),
            },
            patch::NodeSource::Wavetable => NodeDoc::Instrument {
                node_id,
                track,
                voice: VoiceSpec::Wavetable {
                    params: glitcherz_model::WavetableParams::default(),
                    custom: None,
                },
                synth: SynthParams::default(),
            },
            patch::NodeSource::ClapInstrument { path, plugin_id } => NodeDoc::Instrument {
                node_id,
                track,
                voice: VoiceSpec::Clap {
                    path,
                    plugin_id,
                    state: Vec::new(),
                },
                synth: SynthParams::default(),
            },
            patch::NodeSource::Vst3Instrument { path, class_id } => NodeDoc::Instrument {
                node_id,
                track,
                voice: VoiceSpec::Vst3 {
                    path,
                    class_id,
                    state: Vec::new(),
                },
                synth: SynthParams::default(),
            },
            patch::NodeSource::ClapEffect { path, plugin_id } => NodeDoc::Effect {
                node_id,
                track,
                voice: VoiceSpec::Clap {
                    path,
                    plugin_id,
                    state: Vec::new(),
                },
                params: EffectParams::default(),
                delay: None,
            },
            patch::NodeSource::Vst3Effect { path, class_id } => NodeDoc::Effect {
                node_id,
                track,
                voice: VoiceSpec::Vst3 {
                    path,
                    class_id,
                    state: Vec::new(),
                },
                params: EffectParams::default(),
                delay: None,
            },
            patch::NodeSource::Mixer => NodeDoc::Mixer {
                node_id,
                track,
                inputs: MIN_MIXER_CHANNELS as u8,
                channels: vec![Default::default(); MIN_MIXER_CHANNELS],
                out_pan: 0.0,
                out_muted: false,
            },
            // G6: document-only input node — no engine processor, so the
            // usual "installed into the engine?" check does not apply. It
            // owns the computer keyboard (the only wired source in v1).
            patch::NodeSource::Keyboard => NodeDoc::Keyboard {
                node_id,
                track,
                source: MidiSource::Computer,
                transpose: 0,
                octave: DEFAULT_KEYBOARD_OCTAVE,
                follow: None,
                muted: false,
            },
            patch::NodeSource::KeyboardDevice(port) => NodeDoc::Keyboard {
                node_id,
                track,
                source: MidiSource::Device(port),
                transpose: 0,
                octave: DEFAULT_KEYBOARD_OCTAVE,
                // F-064 D2: a freshly added input node follows the patch
                // selection, exactly like the computer keyboard. "Plug the
                // controller in, add its node, play" has to make a sound; a
                // node that is born manual-and-unwired is indistinguishable
                // from a broken device. Choosing `Manual cables` is an act.
                follow: Some(true),
                muted: false,
            },
            // R4: a live input node (no owning track: recording ownership is
            // the `Timeline In` cable).
            patch::NodeSource::AudioInput => NodeDoc::Input {
                node_id,
                channel: 0,
                gain: 1.0,
            },
            patch::NodeSource::Feedback => NodeDoc::Feedback {
                node_id,
                track,
                gain: 0.5,
            },
            // M5: MIDI FX / control-source nodes (spec `midi-nodes.md` §5).
            patch::NodeSource::Arpeggiator => NodeDoc::Arpeggiator {
                node_id,
                track,
                params: ArpeggiatorParams::default(),
            },
            patch::NodeSource::Portamento => NodeDoc::Portamento {
                node_id,
                track,
                params: PortamentoParams::default(),
            },
            patch::NodeSource::MidiEnvelope => NodeDoc::MidiEnvelope {
                node_id,
                track,
                params: MidiEnvelopeParams::default(),
            },
            // C3: the control map (spec `curve-map.md` D5).
            patch::NodeSource::CurveMap => NodeDoc::CurveMap {
                node_id,
                track,
                params: CurveMapParams::default(),
            },
            // Spec `lfo.md`: free-running control source.
            patch::NodeSource::Lfo => NodeDoc::Lfo {
                node_id,
                track,
                params: LfoParams::default(),
            },
        };
        if node.is_keyboard() {
            let before = self.begin_edit();
            self.project_mut().graph.nodes.push(node);
            // No auto-cable: an input node starts silent on purpose (the
            // default project's node is the one that is routed).
            self.commit_edit("Add Input Node", before);
            self.patch_state.place_node(node_id, at);
            return Some(node_id);
        }
        // A plugin source must leave the engine with a real instance: the
        // installer silently falls back to the built-in processor, which would
        // leave a document claiming a plugin voice the engine does not run.
        // Such a node must not exist at all (spec §7 step 2). SoundFonts are
        // exempt: a missing file already falls back to the built-in voice by
        // design (spec `sf2-loader.md` D8), and no guard is involved.
        let expects_guard = matches!(
            node,
            NodeDoc::Instrument {
                voice: VoiceSpec::Clap { .. } | VoiceSpec::Vst3 { .. },
                ..
            } | NodeDoc::Effect {
                voice: VoiceSpec::Clap { .. } | VoiceSpec::Vst3 { .. },
                ..
            }
        );
        let sample_rate = self.engine.info().sample_rate;
        // F-042: picking a plugin in the browser is an explicit trust decision
        // for that binary, even inside an internal-only project.
        if let NodeDoc::Instrument { voice, .. } | NodeDoc::Effect { voice, .. } = &node
            && let VoiceSpec::Clap { path, .. } | VoiceSpec::Vst3 { path, .. } = voice
        {
            self.allow_explicit_external(path);
        }
        let before = self.begin_edit();
        self.project_mut().graph.nodes.push(node.clone());
        self.install_node(&node, sample_rate);
        let engine_id = self.node_map.get(&node_id).copied();
        let installed = engine_id.is_some_and(|engine_id| {
            !expects_guard
                || self
                    .voice_guards
                    .iter()
                    .any(|entry| entry.node_id == engine_id)
        });
        if !installed {
            // Engine slot/queue full, or the plugin failed to instantiate:
            // roll the document back so doc and engine stay one.
            self.session.restore(before);
            self.set_message(if expects_guard {
                "Add node failed: the plug-in could not be loaded".to_string()
            } else {
                "Add node failed (engine slots or queue full)".to_string()
            });
            return None;
        }
        self.commit_edit("Add Node", before);
        // R4: the input stream only feeds the monitor ring while the graph has
        // an Input node (the processor holds the other end).
        if matches!(node, NodeDoc::Input { .. }) {
            self.engine.set_input_monitor(true);
        }
        self.patch_state.place_node(node_id, at);
        self.register_track_chain(track);
        Some(node_id)
    }

    /// Insert a new node into an existing audio cable: `A → B` becomes `A → new → B`
    /// (cable-midpoint menu). The new node is placed where the user clicked.
    ///
    /// One undo step for the whole splice (spec `plugin-browser.md` E4): the
    /// three sub-operations (create, cut the old cable, two new cables) each
    /// record their own step, so history is suspended for their duration and a
    /// single outer snapshot is committed at the end.
    pub(crate) fn insert_node_in_cable(
        &mut self,
        cable_index: usize,
        source: patch::NodeSource,
        at: egui::Pos2,
    ) {
        let Some(cable) = self.project().graph.cables.get(cable_index).cloned() else {
            return;
        };
        // Spec `midi-nodes.md` §8: a MIDI cable takes a MIDI effect, so the
        // splice runs on the event path instead of the audio one.
        if cable.kind == CableKind::Midi {
            self.insert_midi_fx_in_cable(cable_index, &cable, source, at);
            return;
        }
        let (from_doc, to, in_port) = match splice_endpoints(&cable) {
            Ok(endpoints) => endpoints,
            Err(reason) => {
                self.set_message(format!("Insert failed: {reason}"));
                return;
            }
        };
        if !source.fits_audio_insert() {
            // Unreachable from the menu (its leaves are effects / mixer only),
            // but the picker could hand back anything if a filter is ever
            // widened — an instrument here would be born without a MIDI feed.
            self.set_message("Insert failed: only effects / mixers can be inserted".to_string());
            return;
        }
        // The processor joins the track that owns the cable, not the selected
        // one (see `create_patch_node_on`).
        let track = self
            .project()
            .graph
            .node_by_id(from_doc)
            .map_or(self.selected_track, |node| node.track());
        let before = self.begin_edit();
        self.session.suspend_history();
        let Some(new_id) = self.create_patch_node_on(source, at, track) else {
            self.session.resume_history();
            return;
        };
        self.delete_cable(cable_index);
        self.connect_audio(from_doc, PortRef::Node(new_id), 0);
        // Preserve the original channel binding when the downstream target is
        // a mixer (D17) — the new node takes over the exact same slot.
        self.connect_audio(new_id, to, in_port);
        self.session.resume_history();
        self.commit_edit("Insert Node", before);
    }

    /// Splice a MIDI effect into a MIDI cable: `source → new → target`
    /// (spec `midi-nodes.md` §8). The upstream source may be the timeline, a
    /// virtual keyboard or another MIDI effect.
    pub(crate) fn insert_midi_fx_in_cable(
        &mut self,
        cable_index: usize,
        cable: &glitcherz_model::CableDoc,
        source: patch::NodeSource,
        at: egui::Pos2,
    ) {
        if !source.fits_midi_insert() {
            self.set_message("Insert failed: only MIDI FX nodes can be inserted".to_string());
            return;
        }
        let PortRef::Node(to_doc) = cable.to else {
            self.set_message("Insert failed: MIDI cable target is not a node".to_string());
            return;
        };
        let track = self
            .project()
            .graph
            .node_by_id(to_doc)
            .map_or(self.selected_track, |node| node.track());
        let before = self.begin_edit();
        self.session.suspend_history();
        let Some(new_id) = self.create_patch_node_on(source, at, track) else {
            self.session.resume_history();
            return;
        };
        self.delete_cable(cable_index);
        match &cable.from {
            PortRef::MidiTrack(track) => self.connect_midi_source(*track, new_id),
            PortRef::Node(from_doc) => {
                if self
                    .project()
                    .graph
                    .node_by_id(*from_doc)
                    .is_some_and(NodeDoc::is_keyboard)
                {
                    self.connect_keyboard_midi(*from_doc, new_id);
                } else {
                    self.connect_event_cable(
                        *from_doc,
                        new_id,
                        CableKind::Midi,
                        AutoParam::default(),
                    );
                }
            }
            _ => {}
        }
        self.connect_event_cable(new_id, to_doc, CableKind::Midi, AutoParam::default());
        self.session.resume_history();
        self.commit_edit("Insert MIDI FX", before);
    }

    /// Connect an audio cable (document deduplication + engine edge; both stay in sync).
    /// `in_port` binds the cable to the target's input port (the mixer channel
    /// for mixers, D17; 0 for single-input nodes / master).
    pub(crate) fn connect_audio(&mut self, from_doc: u64, to: PortRef, in_port: u8) {
        let before = self.begin_edit();
        // Strict single-input slots (D14): a new cable into an occupied
        // `(to, in_port)` slot disconnects the old cable (engine `add_cable`
        // mirrors this). Same source → same slot is an idempotent no-op.
        self.project_mut().graph.cables.retain(|c| {
            !(c.kind == CableKind::Audio
                && c.to == to
                && c.in_port == in_port
                && c.from != PortRef::Node(from_doc))
        });
        let dup = self.project().graph.cables.iter().any(|c| {
            c.kind == CableKind::Audio
                && c.from == PortRef::Node(from_doc)
                && c.to == to
                && c.in_port == in_port
        });
        if !dup {
            self.project_mut()
                .graph
                .cables
                .push(glitcherz_model::CableDoc::audio_to_channel(
                    from_doc,
                    to.clone(),
                    in_port,
                ));
        }
        let Some(&from_engine) = self.node_map.get(&from_doc) else {
            self.set_message("Connect failed: source node not in engine graph".to_string());
            return;
        };
        let to_engine = match &to {
            PortRef::Node(id) => self.node_map.get(id).copied(),
            PortRef::Master => Some(self.engine.master_node_id()),
            _ => None,
        };
        let Some(to_engine) = to_engine else {
            self.set_message("Connect failed: target node not in engine graph".to_string());
            return;
        };
        if !self.engine.connect_nodes(from_engine, to_engine, in_port) {
            self.set_message("Connect failed: cycle / fan-in limit / queue full".to_string());
        }
        self.commit_edit("Connect Audio", before);
    }

    /// Removes every MIDI in-edge of `to_doc` from the document and the engine
    /// (one target = one source, spec `midi-nodes.md` §7). The caller owns the
    /// undo step; this helper never commits.
    pub(crate) fn clear_midi_sources(&mut self, to_doc: u64) {
        let to_engine = self.node_map.get(&to_doc).copied();
        let stale: Vec<glitcherz_model::CableDoc> = self
            .project()
            .graph
            .cables
            .iter()
            .filter(|cable| cable.kind == CableKind::Midi && cable.to == PortRef::Node(to_doc))
            .cloned()
            .collect();
        for cable in stale {
            match (&cable.from, to_engine) {
                (PortRef::MidiTrack(track), Some(to)) => {
                    self.engine.disconnect_midi_node(*track, to);
                }
                (PortRef::Node(from_doc), Some(to)) => {
                    if let Some(from) = self.node_map.get(from_doc).copied() {
                        self.engine.disconnect_event(from, to, EventKind::Midi);
                    }
                }
                _ => {}
            }
        }
        self.project_mut()
            .graph
            .cables
            .retain(|cable| !(cable.kind == CableKind::Midi && cable.to == PortRef::Node(to_doc)));
    }

    /// Removes node-to-node control in-edges of `to_doc` (timeline automation
    /// cables are untouched — they keep their looser existing rules).
    pub(crate) fn clear_control_sources(&mut self, to_doc: u64) {
        let to_engine = self.node_map.get(&to_doc).copied();
        let stale: Vec<glitcherz_model::CableDoc> = self
            .project()
            .graph
            .cables
            .iter()
            .filter(|cable| {
                cable.kind == CableKind::Automation
                    && matches!(cable.from, PortRef::Node(_))
                    && cable.to == PortRef::Node(to_doc)
            })
            .cloned()
            .collect();
        for cable in stale {
            if let (PortRef::Node(from_doc), Some(to)) = (&cable.from, to_engine)
                && let Some(from) = self.node_map.get(from_doc).copied()
            {
                self.engine.disconnect_event(from, to, EventKind::Control);
            }
        }
        self.project_mut().graph.cables.retain(|cable| {
            !(cable.kind == CableKind::Automation
                && matches!(cable.from, PortRef::Node(_))
                && cable.to == PortRef::Node(to_doc))
        });
    }

    /// Timeline MIDI track → node (F-064 D12).
    ///
    /// The feed is **additive** for external sources: a keyboard cable (or
    /// another track's feed) into the same instrument stays. The one hard rule
    /// is `validate`'s "one event source per node", so the model refuses a feed
    /// onto a node already driven by a MIDI effect instead of silently deleting
    /// that effect's cable. The engine edge is rolled back together with the
    /// document when the engine refuses (fan-out limit / queue full) — the
    /// document must never claim a feed the audio thread does not have.
    pub(crate) fn connect_midi_source(&mut self, track: usize, to_doc: u64) {
        let duplicate = self.project().graph.cables.iter().any(|cable| {
            cable.kind == CableKind::Midi
                && cable.from == PortRef::MidiTrack(track)
                && cable.to == PortRef::Node(to_doc)
        });
        if duplicate {
            self.set_message("Already connected".to_string());
            return;
        }
        let before = self.begin_edit();
        self.session.suspend_history();
        let added = self
            .project_mut()
            .graph
            .connect_timeline_midi(track, to_doc);
        if let Err(err) = added {
            self.session.resume_history();
            self.set_message(format!("Connect failed: {err}"));
            return;
        }
        let connected = self
            .node_map
            .get(&to_doc)
            .copied()
            .is_some_and(|to| self.engine.connect_midi_node(track, to));
        if !connected {
            self.session.restore(before);
            self.session.resume_history();
            self.set_message("MIDI connect failed: fan-out limit / queue full".to_string());
            return;
        }
        self.session.resume_history();
        self.commit_edit("Connect MIDI", before);
    }

    /// Node-to-node event / control cable (spec `midi-nodes.md` D6/D10):
    /// document cable + engine edge, deduplicated like every other connection.
    /// The MIDI variant ignores `param` (a MIDI cable carries events, not a
    /// destination).
    pub(crate) fn connect_event_cable(
        &mut self,
        from_doc: u64,
        to_doc: u64,
        kind: CableKind,
        param: AutoParam,
    ) {
        let duplicate = self.project().graph.cables.iter().any(|cable| {
            cable.kind == kind
                && cable.from == PortRef::Node(from_doc)
                && cable.to == PortRef::Node(to_doc)
                && (kind == CableKind::Midi || cable.param == param)
        });
        if duplicate {
            self.set_message("Already connected".to_string());
            return;
        }
        let before = self.begin_edit();
        // Normal cable rule: a new connection replaces whatever occupied the
        // destination. MIDI keeps one event source per node (§7) and control
        // keeps one node source per destination.
        match kind {
            CableKind::Midi => self.clear_midi_sources(to_doc),
            CableKind::Automation => self.clear_control_sources(to_doc),
            CableKind::Audio => {}
        }
        let cable = glitcherz_model::CableDoc {
            kind,
            from: PortRef::Node(from_doc),
            to: PortRef::Node(to_doc),
            param: if kind == CableKind::Midi {
                AutoParam::default()
            } else {
                param.clone()
            },
            in_port: 0,
            map: None,
        };
        // Control cables derive their axis from the target (`map: None`), so
        // the curve keeps its shape and follows the target's range; a Curve Map
        // source overrides that derivation in `cable_map`. A MIDI cable
        // delivers events, so there is nothing to map.
        let map = if kind == CableKind::Midi {
            glitcherz_model::MapSpec::UNIT
        } else {
            cable_map(&cable, &self.project().graph)
        };
        self.project_mut().graph.cables.push(cable);
        self.commit_edit(
            if kind == CableKind::Midi {
                "Connect MIDI FX"
            } else {
                "Connect Control"
            },
            before.clone(),
        );
        let event_kind = if kind == CableKind::Midi {
            EventKind::Midi
        } else {
            EventKind::Control
        };
        // Resolved before the engine call: `self.project()` is an immutable
        // borrow that cannot overlap the mutable `self.engine`.
        let dest = event_dest_of(&param, &self.project().graph, &PortRef::Node(to_doc));
        if let (Some(from_engine), Some(to_engine)) = (
            self.node_map.get(&from_doc).copied(),
            self.node_map.get(&to_doc).copied(),
        ) && !self.engine.connect_event(
            from_engine,
            to_engine,
            event_kind,
            dest,
            engine_map(map),
        ) {
            // The engine refused (cycle / second MIDI source / caps): roll the
            // document back so it never claims a cable the audio thread does
            // not have.
            self.session.restore(before);
            self.set_message(
                "Connect failed: cycle / one MIDI source per node / queue full".to_string(),
            );
        }
    }

    /// Connect a keyboard-input MIDI cable (G6, F-064 D12):
    /// **document-only** — the input node has no engine node, so there is no
    /// edge to dispatch; the live routes are resolved per frame from the
    /// document (`GraphDoc::computer_keyboard` + `keyboard_routes_from`).
    ///
    /// A MIDI source is one out jack with any number of cables (multi-out /
    /// single-in — the same rule the timeline's track outlets follow), so a
    /// new cable **adds** a destination instead of replacing the previous one:
    /// that is what makes synth layering possible.
    ///
    /// It also **adds without clearing**: a timeline track feed into the same
    /// instrument stays, and so does a hand-wired MIDI-effect chain — the old
    /// `clear_midi_sources` call here deleted both, which is exactly the bug
    /// this fixes. `GraphDoc::connect_keyboard_midi` owns that rule and the
    /// "one event source per node" refusal; this only enforces the dispatch
    /// fan-out cap ([`MAX_MIDI_FANOUT`]) and records one undo step.
    pub(crate) fn connect_keyboard_midi(&mut self, from_doc: u64, to_doc: u64) {
        let existing: Vec<u64> = self
            .project()
            .graph
            .cables
            .iter()
            .filter(|c| c.kind == CableKind::Midi && c.from == PortRef::Node(from_doc))
            .filter_map(|c| match c.to {
                PortRef::Node(id) => Some(id),
                _ => None,
            })
            .collect();
        if existing.contains(&to_doc) {
            self.set_message("Already connected".to_string());
            return;
        }
        if existing.len() >= MAX_MIDI_FANOUT {
            self.set_message(format!(
                "Connect failed: a keyboard feeds at most {MAX_MIDI_FANOUT} instruments"
            ));
            return;
        }
        let before = self.begin_edit();
        let added = self
            .project_mut()
            .graph
            .connect_keyboard_midi(from_doc, to_doc);
        match added {
            Ok(_) => self.commit_edit("Connect Keyboard", before),
            // Nothing was added: the model refuses a target fed by a MIDI
            // effect (one event source per node) and a non-keyboard source.
            Err(err) => self.set_message(format!("Connect failed: {err}")),
        }
    }

    /// Connects one source into a timeline track's **recording input** (R6 D21-D24).
    ///
    /// A recording input is a **pure sink** on the fixed `Timeline In`
    /// terminal: the cable is a document fact (it arms the track, D22) and adds
    /// no engine edge. The model's `validate` is the single authority for type
    /// matching, track ranges and the single-source rule, so the edit is pushed
    /// first and rolled back with its own message when the graph refuses it —
    /// the same pattern as an engine-refused event cable.
    pub(crate) fn connect_track_input(&mut self, from: PortRef, kind: TrackKind, track: usize) {
        if matches!(
            from,
            PortRef::TrackIn { .. } | PortRef::TimelineIn | PortRef::Master
        ) {
            self.set_message(
                "Connect failed: the source port carries no recording signal".to_string(),
            );
            return;
        }
        let cable_kind = match kind {
            TrackKind::Midi => CableKind::Midi,
            TrackKind::Curve => CableKind::Automation,
            TrackKind::Audio => CableKind::Audio,
        };
        // A recording input is single-source: reconnect replaces the previous
        // cable, except when the very same source is already there.
        let duplicate = self
            .project()
            .graph
            .cables
            .iter()
            .any(|cable| cable.to == (PortRef::TrackIn { kind, track }) && cable.from == from);
        if duplicate {
            self.set_message("Already connected".to_string());
            return;
        }
        let in_port = glitcherz_model::timeline_in_port(
            kind,
            track,
            self.project().midi_tracks.len(),
            self.project().control_tracks.len(),
            self.project().audio_tracks.len(),
        )
        .unwrap_or(0);
        let before = self.begin_edit();
        self.project_mut()
            .graph
            .cables
            .retain(|cable| cable.to != (PortRef::TrackIn { kind, track }));
        self.project_mut()
            .graph
            .cables
            .push(glitcherz_model::CableDoc {
                kind: cable_kind,
                from,
                to: PortRef::TrackIn { kind, track },
                param: AutoParam::default(),
                in_port,
                map: None,
            });
        if let Err(err) = self.project().validate() {
            self.session.restore(before);
            self.set_message(format!("Connect failed: {err}"));
            return;
        }
        self.commit_edit("Connect Recording Input", before);
        let label = match kind {
            TrackKind::Midi => "MIDI",
            TrackKind::Curve => "curve",
            TrackKind::Audio => "audio",
        };
        self.set_message(format!(
            "Recording input: track {} {label} armed by wiring",
            track + 1
        ));
    }

    /// Ctrl+L (F-064 D4): pin / unpin the **selected instrument nodes** to the
    /// computer-keyboard input node.
    ///
    /// A cable is a pin: while one exists the node ignores the patch selection,
    /// which is how deliberate layering stays possible. Unlinked selection →
    /// pin it; fully linked selection → unpin exactly those. Cables to other
    /// instruments are left untouched, and the `MAX_MIDI_FANOUT` ceiling still
    /// applies when pinning.
    pub(crate) fn toggle_audition_route(&mut self) {
        let selected = self.patch_state.selected_doc_nodes();
        let instruments: Vec<u64> = self
            .project()
            .graph
            .nodes
            .iter()
            .filter(|n| matches!(n, NodeDoc::Instrument { .. }) && selected.contains(&n.node_id()))
            .map(NodeDoc::node_id)
            .collect();
        if instruments.is_empty() {
            self.set_message("Select an instrument node in the patch to pin it".to_string());
            return;
        }
        let Some(vk) = self.project().graph.computer_keyboard() else {
            self.set_message(
                "No keyboard input node: add one from the patch context menu".to_string(),
            );
            return;
        };
        let linked: Vec<u64> = self
            .project()
            .graph
            .cables
            .iter()
            .filter(|c| c.kind == CableKind::Midi && c.from == PortRef::Node(vk))
            .filter_map(|c| match c.to {
                PortRef::Node(id) => Some(id),
                _ => None,
            })
            .collect();
        let missing: Vec<u64> = instruments
            .iter()
            .copied()
            .filter(|id| !linked.contains(id))
            .collect();
        if missing.is_empty() {
            let before = self.begin_edit();
            self.project_mut().graph.cables.retain(|c| {
                !(c.kind == CableKind::Midi
                    && c.from == PortRef::Node(vk)
                    && matches!(c.to, PortRef::Node(id) if instruments.contains(&id)))
            });
            self.commit_edit("Unlink Audition", before);
            self.set_message("Keyboard unpinned from the selected synth".to_string());
            return;
        }
        if linked.len() + missing.len() > MAX_MIDI_FANOUT {
            self.set_message(format!(
                "Link failed: a keyboard feeds at most {MAX_MIDI_FANOUT} instruments"
            ));
            return;
        }
        let before = self.begin_edit();
        for to in &missing {
            self.project_mut()
                .graph
                .cables
                .push(glitcherz_model::CableDoc::keyboard_midi(vk, *to));
        }
        self.commit_edit("Link Audition", before);
        self.set_message(format!(
            "Keyboard pinned to {} synth{}",
            missing.len(),
            if missing.len() == 1 { "" } else { "s" }
        ));
    }

    /// Delete a cable (document index i; document and engine stay in sync).
    pub(crate) fn delete_cable(&mut self, i: usize) {
        let Some(cable) = self.project().graph.cables.get(i).cloned() else {
            return;
        };
        match cable.kind {
            CableKind::Audio => {
                if let (PortRef::Node(from), Some(to_engine)) = (
                    &cable.from,
                    match &cable.to {
                        PortRef::Node(id) => self.node_map.get(id).copied(),
                        PortRef::Master => Some(self.engine.master_node_id()),
                        _ => None,
                    },
                ) && let Some(from_engine) = self.node_map.get(from).copied()
                {
                    self.engine.disconnect_nodes(from_engine, to_engine);
                }
            }
            CableKind::Midi => match (&cable.from, &cable.to) {
                (PortRef::MidiTrack(track), PortRef::Node(to_doc)) => {
                    if let Some(to_engine) = self.node_map.get(to_doc).copied() {
                        self.engine.disconnect_midi_node(*track, to_engine);
                    }
                }
                // Node-to-node MIDI cable (MIDI effect / keyboard source).
                // The keyboard is document-only, so its cable has no engine
                // edge to drop.
                (PortRef::Node(from_doc), PortRef::Node(to_doc)) => {
                    if let (Some(from_engine), Some(to_engine)) = (
                        self.node_map.get(from_doc).copied(),
                        self.node_map.get(to_doc).copied(),
                    ) {
                        self.engine
                            .disconnect_event(from_engine, to_engine, EventKind::Midi);
                    }
                }
                _ => {}
            },
            CableKind::Automation => match (&cable.from, &cable.to) {
                (PortRef::AutoTrack(index), _) => {
                    self.engine.clear_auto_route(*index);
                }
                (PortRef::Node(from_doc), PortRef::Node(to_doc)) => {
                    if let (Some(from_engine), Some(to_engine)) = (
                        self.node_map.get(from_doc).copied(),
                        self.node_map.get(to_doc).copied(),
                    ) {
                        self.engine
                            .disconnect_event(from_engine, to_engine, EventKind::Control);
                    }
                }
                _ => {}
            },
        }
        let before = self.begin_edit();
        self.project_mut().graph.cables.remove(i);
        self.commit_edit("Delete Cable", before);
    }

    /// Delete a document node (any instrument / effect / mixer; the master output is
    /// not a document node and is never deletable) — engine `remove_node` bypasses
    /// single-input nodes (in-edge sources × out-edge targets become direct
    /// connections) and **drops the cables of multi-input nodes** (D19: only
    /// nodes with ≤1 audio in-edge get bypass rewiring; deleting a mixer just
    /// disconnects its feeders). The document mirrors the same semantics. MIDI /
    /// automation cables touching the node are simply removed (a deleted
    /// instrument loses its MIDI feed; a deleted parameter target loses its
    /// automation cable). The owning track's addressing table is refreshed afterwards.
    pub(crate) fn delete_graph_node(&mut self, doc_id: u64) {
        let Some(node) = self.project().graph.node_by_id(doc_id) else {
            return;
        };
        let track = node.track();
        // G6: the vk node is document-only (no engine counterpart).
        let is_keyboard = node.is_keyboard();
        let is_input = matches!(node, NodeDoc::Input { .. });
        let audio_in_count = self
            .project()
            .graph
            .cables
            .iter()
            .filter(|c| c.kind == CableKind::Audio && c.to == PortRef::Node(doc_id))
            .count();
        // Z0 Z-D9: a dual-input node with a wired Mod port never bypasses —
        // the modulator has no meaningful direct replacement. Z1 merge
        // revision: when its only in-edge sits on Main (the pre-dual shape of
        // every plain compressor), bypassing is safe again.
        let is_dual = node.audio_inputs() == 2;
        let mod_wired =
            self.project().graph.cables.iter().any(|c| {
                c.kind == CableKind::Audio && c.to == PortRef::Node(doc_id) && c.in_port != 0
            });
        // Document bypass pairs: in-cable sources × out-cable targets (audio
        // only; skipped for multi-input nodes — D19 mixer/master deletion).
        let ins: Vec<PortRef> = if audio_in_count <= 1 && (!is_dual || !mod_wired) {
            self.project()
                .graph
                .cables
                .iter()
                .filter(|c| c.kind == CableKind::Audio && c.to == PortRef::Node(doc_id))
                .map(|c| c.from.clone())
                .collect()
        } else {
            Vec::new()
        };
        let outs: Vec<PortRef> = self
            .project()
            .graph
            .cables
            .iter()
            .filter(|c| c.from == PortRef::Node(doc_id))
            .map(|c| c.to.clone())
            .collect();
        // The port the deleted node occupied on its downstream target (the
        // mixer channel to preserve in bypass pairs, D17).
        let out_port = self
            .project()
            .graph
            .cables
            .iter()
            .find(|c| c.kind == CableKind::Audio && c.from == PortRef::Node(doc_id))
            .map(|c| c.in_port)
            .unwrap_or(0);
        // G6: the vk node has no engine counterpart — only the document
        // loses it (its MIDI cables go with it, no bypass rewiring).
        let engine_id = if is_keyboard {
            None
        } else {
            let Some(&engine_id) = self.node_map.get(&doc_id) else {
                return;
            };
            if !self.engine.remove_node(engine_id) {
                self.set_message("Node removal failed (queue full)".to_string());
                return;
            }
            Some(engine_id)
        };
        let before = self.begin_edit();
        self.project_mut()
            .graph
            .nodes
            .retain(|n| n.node_id() != doc_id);
        self.project_mut()
            .graph
            .cables
            .retain(|c| c.from != PortRef::Node(doc_id) && c.to != PortRef::Node(doc_id));
        for from in &ins {
            if !matches!(from, PortRef::Node(_)) {
                continue; // Audio sources can only be nodes.
            }
            for to in &outs {
                // Preserve the mixer channel binding when the bypass target is
                // a mixer (D17); non-mixer targets must carry in_port 0.
                let port = match to {
                    PortRef::Node(to_id)
                        if self
                            .project()
                            .graph
                            .node_by_id(*to_id)
                            .is_some_and(|n| n.is_mixer()) =>
                    {
                        out_port
                    }
                    _ => 0,
                };
                self.project_mut()
                    .graph
                    .cables
                    .push(glitcherz_model::CableDoc::audio_to_channel(
                        from.clone(),
                        to.clone(),
                        port,
                    ));
            }
        }
        self.node_map.remove(&doc_id);
        self.effect_meters.remove(&doc_id);
        if let Some(engine_id) = engine_id {
            self.retire_guard(engine_id);
        }
        // Param caches are node-keyed (G4): dropping them for a deleted
        // node is always safe.
        self.clap_effect_params.remove(&doc_id);
        self.clap_effect_values.remove(&doc_id);
        self.vst3_effect_params.remove(&doc_id);
        self.vst3_effect_values.remove(&doc_id);
        self.voice_params.remove(&doc_id);
        self.clap_voice_params.remove(&doc_id);
        self.clap_voice_values.remove(&doc_id);
        self.vst3_voice_values.remove(&doc_id);
        self.voice_default_state.remove(&doc_id);
        self.voice_preset_selected.remove(&doc_id);
        self.commit_edit("Delete Node", before);
        // R4: stop feeding the monitor ring when the last Input node leaves.
        if is_input {
            self.engine.set_input_monitor(
                self.project()
                    .graph
                    .nodes
                    .iter()
                    .any(|node| matches!(node, NodeDoc::Input { .. })),
            );
        }
        // The deleted node may have filled a role (voice / delay / channel) in the track
        // addressing table — refresh it from the remaining document nodes.
        self.register_track_chain(track);
    }
}

/// Human-readable file name for status messages (full path as fallback).
fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Whether two plugin voices are the same instrument / effect instance (D9).
///
/// `Ok(false)` = neither is a plugin (an in-place processor rebuild is legal);
/// `Ok(true)` = same plugin identity (a live `load_state` is enough); `Err` =
/// one side is a plugin the other is not, or the identities differ.
fn plugin_identity_matches(target: &VoiceSpec, preset: &VoiceSpec) -> Result<bool, String> {
    match (target, preset) {
        (
            VoiceSpec::Clap {
                path: target_path,
                plugin_id: target_id,
                ..
            },
            VoiceSpec::Clap {
                path: preset_path,
                plugin_id: preset_id,
                ..
            },
        ) => {
            if target_path == preset_path && target_id == preset_id {
                Ok(true)
            } else {
                Err("the preset belongs to a different CLAP plug-in".to_string())
            }
        }
        (
            VoiceSpec::Vst3 {
                path: target_path,
                class_id: target_id,
                ..
            },
            VoiceSpec::Vst3 {
                path: preset_path,
                class_id: preset_id,
                ..
            },
        ) => {
            if target_path == preset_path && target_id == preset_id {
                Ok(true)
            } else {
                Err("the preset belongs to a different VST3 plug-in".to_string())
            }
        }
        (VoiceSpec::Clap { .. } | VoiceSpec::Vst3 { .. }, _)
        | (_, VoiceSpec::Clap { .. } | VoiceSpec::Vst3 { .. }) => {
            Err("the preset and the target use different plug-in identities".to_string())
        }
        _ => Ok(false),
    }
}

/// Captured plugin state of a voice, when it is a plugin voice.
fn voice_state(voice: &VoiceSpec) -> Option<&Vec<u8>> {
    match voice {
        VoiceSpec::Clap { state, .. } | VoiceSpec::Vst3 { state, .. } => Some(state),
        _ => None,
    }
}

/// I1: the register a keyboard node moves to, clamped to the strip's range.
///
/// `0` is the lowest window (`G0..G2`), `MAX_KEYBOARD_OCTAVE` the highest
/// (the strip then tops out exactly at MIDI 127).
pub(crate) fn clamp_keyboard_octave(current: i8, delta: i8) -> i8 {
    (i16::from(current) + i16::from(delta)).clamp(0, i16::from(MAX_KEYBOARD_OCTAVE)) as i8
}

/// F-055 M4: computes and performs a preset rename in the library. Refuses an
/// invalid / empty name, a no-op rename and an existing destination.
fn rename_patch_preset(source: &Path, name: &str) -> Result<PathBuf, String> {
    let Some(name) = sanitize_preset_name(name) else {
        return Err("Enter a preset name".to_string());
    };
    let parent = source.parent().unwrap_or_else(|| Path::new(""));
    let destination = parent.join(format!("{name}.{}", glitcherz_model::PATCH_PRESET_EXT));
    if destination == source {
        return Ok(destination);
    }
    if destination.exists() {
        return Err(format!("A preset named '{name}' already exists"));
    }
    std::fs::rename(source, &destination).map_err(|err| format!("Rename failed: {err}"))?;
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F-055 M4: a rename refuses existing destinations and invalid names,
    /// and moves the file on success.
    #[test]
    fn preset_rename_refuses_conflicts_and_invalid_names() {
        let root =
            std::env::temp_dir().join(format!("glitcherz_preset_rename_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create temp dir");
        let source = root.join("Alpha.glzpatch");
        let other = root.join("Beta.glzpatch");
        std::fs::write(&source, "x").expect("write source");
        std::fs::write(&other, "x").expect("write destination");

        assert!(rename_patch_preset(&source, "Beta").is_err());
        assert!(rename_patch_preset(&source, "   ").is_err());

        let renamed = rename_patch_preset(&source, "Gamma").expect("rename succeeds");
        assert_eq!(renamed, root.join("Gamma.glzpatch"));
        assert!(renamed.exists());
        assert!(!source.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// I1: the register stays inside the strip's range — the lowest window is
    /// `G0..G2`, the highest tops out exactly at MIDI 127.
    #[test]
    fn the_keyboard_register_stays_in_range() {
        assert_eq!(clamp_keyboard_octave(4, 1), 5);
        assert_eq!(clamp_keyboard_octave(4, -1), 3);
        assert_eq!(clamp_keyboard_octave(0, -1), 0);
        assert_eq!(
            clamp_keyboard_octave(MAX_KEYBOARD_OCTAVE, 1),
            MAX_KEYBOARD_OCTAVE
        );
    }
}
