//! `GlitcherZApp` methods for this panel.
//!
//! Split out of `lib.rs`; the struct fields and helper free
//! functions stay there and reach here through the glob import.

use super::*;
use crate::transport_icons::icon_button;

/// F-067: where a one-shot audition starts (spec `audition-from-playhead.md`).
///
/// The ruler-seeked transport position wins when it lies inside
/// `[start, end)`; anything outside — before the clip, past its end, or
/// exactly on the end — falls back to the clip start. Starting from far away
/// would make Space read as a silent press.
fn audition_begin(start: u32, end: u32, position: f32) -> u32 {
    let tick = position.round();
    if tick >= start as f32 && tick < end as f32 {
        tick as u32
    } else {
        start
    }
}

impl GlitcherZApp {
    pub(crate) fn send_sequencer(&mut self, cmd: SequencerCommand) {
        self.engine.send(EngineCommand::Sequencer(cmd));
    }

    /// Transport stop, with the recording edge: the take is closed **before**
    /// the transport rewinds (its end position would otherwise read 0).
    pub(crate) fn stop_transport(&mut self) {
        // Stop also leaves any Edit audition: the next Play is the whole song.
        self.clear_audition();
        if self.is_recording() {
            self.finish_recording();
        }
        self.send_sequencer(SequencerCommand::Stop);
    }

    /// Transport pause, with the same recording edge: a take cannot survive a
    /// pause (the gap would become one endless note), so it is closed here and
    /// the position is kept for the next Play.
    pub(crate) fn pause_transport(&mut self) {
        if self.is_recording() {
            self.finish_recording();
        }
        self.engine.pause();
    }

    /// Play / Pause from the transport button or Space (Aud series): while the
    /// Edit view shows a clip, a stopped transport auditions that clip's whole
    /// range once instead of playing the song.
    pub(crate) fn toggle_transport(&mut self) {
        if self.engine.is_playing() {
            // R6 D32: Play while recording punches out — the take closes, the
            // transport keeps rolling (the pause path stops it).
            if self.is_recording() {
                self.finish_recording();
            } else {
                self.pause_transport();
            }
            self.clear_audition();
        } else if self.view == MainView::Edit {
            self.start_audition();
        } else {
            self.send_sequencer(SequencerCommand::Play);
        }
    }

    /// Starts the one-shot audition of the Edit view's clip. A no-op (with a
    /// status message) when nothing editable is targeted.
    ///
    /// F-067 (spec `audition-from-playhead.md`): the transport position the
    /// ruler set wins when it lies inside the clip, so clicking bar 5 and
    /// pressing Space auditions from bar 5 instead of rewinding to the clip
    /// start. The range shrinks to `[begin, end)` for the same reason: the
    /// one-shot rewind then returns to where playback began.
    fn start_audition(&mut self) {
        let Some((start, end)) = self.audition_range() else {
            self.set_message("Audition: no editable clip selected".to_string());
            return;
        };
        if end <= start {
            self.set_message("Audition: the clip is empty".to_string());
            return;
        }
        let begin = audition_begin(start, end, self.engine.musical_ticks());
        self.engine.seek_ticks(f64::from(begin));
        self.engine.set_audition_range(begin, end);
        self.send_sequencer(SequencerCommand::Play);
        self.audition = Some((begin, end));
    }

    /// The Edit target's `[start, start + span)` in ticks. Audio clips have no
    /// editor, so they never reach this path.
    fn audition_range(&self) -> Option<(u32, u32)> {
        let focus = self.edit_clip.as_ref()?.focus();
        let (start, span) = match focus.lane {
            piano_roll::RollLane::Midi => {
                let clip = self
                    .project()
                    .midi_tracks
                    .get(focus.track)?
                    .clips
                    .get(focus.clip)?;
                (clip.start_ticks, clip.span_ticks)
            }
            piano_roll::RollLane::Control => {
                let clip = self
                    .project()
                    .control_tracks
                    .get(focus.track)?
                    .clips
                    .get(focus.clip)?;
                (clip.start_ticks, clip.span_ticks)
            }
        };
        Some((start, start.saturating_add(span)))
    }

    /// Clears the audition state and the engine range (idempotent).
    pub(crate) fn clear_audition(&mut self) {
        if self.audition.take().is_some() {
            self.engine.set_audition_range(0, 0);
        }
    }

    /// The one view-switch entry point (tab clicks, `Tab`, `Alt+1..4`).
    /// Leaving Edit while an audition runs stops it: the preview belongs to
    /// that view, and a clip playing after tab-away reads as a bug.
    pub(crate) fn set_view(&mut self, next: MainView) {
        if stops_audition_on_switch(self.view, next, self.audition.is_some()) {
            self.clear_audition();
            self.pause_transport();
        }
        self.view = next;
    }

    pub(crate) fn transport_panel(&mut self, ui: &mut egui::Ui) {
        let playing = self.engine.is_playing();
        // F-050 D12: menu shortcut labels render the platform's command
        // modifier (`⌘` on macOS, `Ctrl` elsewhere).
        let mod1 = crate::mod_keys::mod_key_label();
        let response = egui::Panel::top("glitcherz_transport").show(ui, |ui| {
            ui.horizontal(|ui| {
                // The row is short of width by design: every control is either
                // an icon or a value that labels itself. egui 0.37's default
                // 8 pt item spacing is tuned for stacks of labelled widgets,
                // not for a run of icons, so it is halved for the whole bar.
                ui.spacing_mut().item_spacing.x = 4.0;
                // U2: the file menu is the single entry point for project
                // work (the old inline Open / Save / Recent buttons live
                // here now).
                ui.menu_button("File", |ui| {
                    if ui
                        .add(egui::Button::new("New").shortcut_text(format!("{mod1}+N")))
                        .clicked()
                    {
                        ui.close();
                        self.request_file_action(FileAction::New);
                    }
                    if ui
                        .add(egui::Button::new("Open…").shortcut_text(format!("{mod1}+O")))
                        .clicked()
                    {
                        ui.close();
                        self.open_project_dialog();
                    }
                    ui.menu_button("Open Recent", |ui| {
                        if self.recent.is_empty() {
                            ui.weak("(empty)");
                        }
                        let recent = self.recent.clone();
                        for path in recent {
                            if ui.button(display_name(&path)).clicked() {
                                ui.close();
                                self.request_file_action(FileAction::Open(path));
                            }
                        }
                    });
                    ui.separator();
                    if ui
                        .add(egui::Button::new("Save").shortcut_text(format!("{mod1}+S")))
                        .clicked()
                    {
                        ui.close();
                        self.save_project();
                    }
                    if ui
                        .add(
                            egui::Button::new("Save As…")
                                .shortcut_text(format!("{mod1}+Shift+S")),
                        )
                        .clicked()
                    {
                        ui.close();
                        self.save_project_as();
                    }
                    ui.separator();
                    if ui.button("Import MIDI…").clicked() {
                        ui.close();
                        self.import_midi_dialog();
                    }
                    if ui.button("Export MIDI…").clicked() {
                        ui.close();
                        self.export_midi_dialog();
                    }
                    if ui.button("Export Audio…").clicked() {
                        ui.close();
                        // U7: one export at a time — a running job keeps its
                        // snapshot; the menu simply refuses while it runs.
                        if self.export_job.is_none() {
                            self.export_dialog_open = true;
                        } else {
                            self.set_message("An export is already running".to_string());
                        }
                    }
                    ui.separator();
                    // S3b: make the project folder self-contained, and fix up
                    // paths after a move.
                    if ui
                        .button("Collect Media Files…")
                        .on_hover_text(
                            "Copy every referenced sample / SoundFont / wav into <project>.media/",
                        )
                        .clicked()
                    {
                        ui.close();
                        self.collect_media_files();
                    }
                    if ui
                        .add_enabled(
                            !self.missing_media.is_empty(),
                            egui::Button::new("Relocate Missing Media…"),
                        )
                        .clicked()
                    {
                        ui.close();
                        self.relocate_missing_media();
                    }
                    // F-042: a project opened internal-only can be granted
                    // access without reopening it.
                    let external_refs = self.project().external_refs().len();
                    if ui
                        .add_enabled(
                            !self.trust_external && external_refs > 0,
                            egui::Button::new("Allow External Files…"),
                        )
                        .on_hover_text(
                            "Read media / SoundFonts / wavetables / plugins outside this project",
                        )
                        .clicked()
                    {
                        ui.close();
                        self.request_trust_reauth();
                    }
                });
                // F-058: hardware MIDI output lives in its own menu next to
                // File / Edit — it is a routing concern, not a document one.
                ui.menu_button("MIDI", |ui| {
                    if ui
                        .button("Output…")
                        .on_hover_text("Send each track's notes to a hardware MIDI port")
                        .clicked()
                    {
                        ui.close();
                        self.open_midi_output_dialog();
                    }
                    if ui
                        .button("All Notes Off")
                        .on_hover_text("Silence every connected device now")
                        .clicked()
                    {
                        ui.close();
                        self.midi_all_notes_off();
                    }
                });
                ui.menu_button("Edit", |ui| {
                    let undo_text = match self.session.undo_label() {
                        Some(label) => format!("Undo {label}"),
                        None => "Undo".to_string(),
                    };
                    let redo_text = match self.session.redo_label() {
                        Some(label) => format!("Redo {label}"),
                        None => "Redo".to_string(),
                    };
                    if ui
                        .add_enabled(
                            self.session.can_undo(),
                            egui::Button::new(undo_text).shortcut_text(format!("{mod1}+Z")),
                        )
                        .clicked()
                    {
                        ui.close();
                        self.undo();
                    }
                    if ui
                        .add_enabled(
                            self.session.can_redo(),
                            egui::Button::new(redo_text).shortcut_text(format!("{mod1}+Y")),
                        )
                        .clicked()
                    {
                        ui.close();
                        self.redo();
                    }
                    ui.separator();
                    if ui.button("Undo History…").clicked() {
                        ui.close();
                        self.undo_history_open = true;
                    }
                    ui.separator();
                    if ui.button("Preferences…").clicked() {
                        ui.close();
                        self.preferences_draft = self.output_config.clone();
                        self.preferences_error = None;
                        self.preferences_devices.clear();
                        self.preferences_open = true;
                    }
                });
                ui.separator();
                // Transport group (U1): play-pause, stop, rewind, skip-to-end.
                // The buttons are icons only — the row stays narrow, and every
                // caption lives in a tooltip that also names the shortcut where
                // one exists.
                let play_tip = if self.is_recording() {
                    "Punch out: end the take and keep playing (Space)"
                } else if playing {
                    "Pause (Space)"
                } else {
                    "Play (Space)"
                };
                let mut play_btn = egui::Button::new(if playing { "⏸" } else { "▶" });
                if playing {
                    play_btn = play_btn.fill(egui::Color32::DARK_GREEN);
                }
                if icon_button(ui, play_btn)
                    .on_hover_text(play_tip)
                    .clicked()
                {
                    self.toggle_transport();
                }
                let stop_tip = if self.is_recording() {
                    "End the take and rewind (a take stopped during the pre-roll has nothing to keep)"
                } else {
                    "Stop and rewind"
                };
                if icon_button(ui, egui::Button::new("⏹"))
                    .on_hover_text(stop_tip)
                    .clicked()
                {
                    self.stop_transport();
                }
                if icon_button(ui, egui::Button::new("⏮"))
                    .on_hover_text("Return to start (Home)")
                    .clicked()
                {
                    self.engine.seek_ticks(0.0);
                }
                if icon_button(ui, egui::Button::new("⏭"))
                    .on_hover_text("Skip to end (End)")
                    .clicked()
                {
                    self.engine
                        .seek_ticks(f64::from(self.arrangement_end_ticks()));
                }
                ui.separator();
                // Song loop + marker jumps: one icon each, one group.
                let loop_on = self.project().metadata.loop_range.is_active();
                let loop_btn = egui::Button::new("🔁").selected(loop_on);
                if icon_button(ui, loop_btn)
                    .on_hover_text(format!(
                        "Song loop — drag the range out on the ruler with {mod1}"
                    ))
                    .clicked()
                {
                    let enable = !loop_on;
                    self.timeline_toggle_loop(enable);
                }
                if icon_button(ui, egui::Button::new("‹"))
                    .on_hover_text("Previous marker (,)")
                    .clicked()
                {
                    self.seek_to_previous_marker();
                }
                if icon_button(ui, egui::Button::new("›"))
                    .on_hover_text("Next marker (.)")
                    .clicked()
                {
                    self.seek_to_next_marker();
                }
                ui.separator();
                // Metronome (spec `recording.md` R1): the click is generated
                // inside the engine after the graph, so it keeps sounding with
                // every track muted and never reaches the exported file.
                if transport_icons::metronome_button(ui, self.metronome_on)
                    .on_hover_text("Metronome click — audible while playing, never exported")
                    .clicked()
                {
                    self.metronome_on = !self.metronome_on;
                    self.metronome_pending = true;
                }
                if self.metronome_on {
                    let level = ui
                        .add(
                            egui::Slider::new(&mut self.metronome_gain, 0.0..=1.0)
                                .show_value(false)
                                .max_decimals(2),
                        )
                        .on_hover_text("Click level");
                    if level.changed() {
                        self.metronome_pending = true;
                    }
                }
                // Retry a toggle that hit a full command queue (the queue
                // drains every block, so one frame is usually enough).
                if self.metronome_pending
                    && self
                        .engine
                        .set_metronome(self.metronome_on, self.metronome_gain)
                {
                    self.metronome_pending = false;
                }
                ui.separator();
                // Record (spec `recording.md` R2): one take into the selected
                // track, starting on the next bar line after the pre-roll.
                // Icon-only like the transport buttons, so the take state reads
                // from the fill — amber for the count-in, dark red for capture
                // — and the caption moves into the tooltip.
                let rec_active = self.is_recording();
                let rec_pre_roll = rec_active && !self.recorder.is_capturing();
                // `⏺` (U+23FA) ships in egui's icon font; `●` (U+25CF) only
                // exists in the monospace face, so it renders as a tofu box in
                // the proportional (button) font. Colour the dot separately:
                // the icon font is monochrome and follows the text format.
                let dot_color = if rec_active {
                    egui::Color32::from_rgb(255, 120, 120)
                } else {
                    egui::Color32::from_rgb(220, 60, 60)
                };
                let mut rec_text = egui::text::LayoutJob::default();
                rec_text.append(
                    "⏺",
                    0.0,
                    egui::TextFormat {
                        font_id: egui::TextStyle::Button.resolve(ui.style()),
                        color: dot_color,
                        valign: egui::Align::Center,
                        ..Default::default()
                    },
                );
                let mut rec_btn = egui::Button::new(rec_text);
                if rec_pre_roll {
                    rec_btn = rec_btn.fill(egui::Color32::from_rgb(120, 90, 30));
                } else if rec_active {
                    rec_btn = rec_btn.fill(egui::Color32::from_rgb(150, 40, 40));
                }
                let rec_tip = if rec_pre_roll {
                    format!(
                        "Counting in — capture starts after {} bar(s) of pre-roll. \
                         Anything played now is not recorded.",
                        self.record_pre_roll_bars
                    )
                } else if rec_active {
                    let list = self
                        .recorder
                        .tracks()
                        .iter()
                        .map(|&track| format!("T{}", track + 1))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("Recording {list} — click to end the take (R)")
                } else {
                    "Record into every track wired to a Timeline In recording port (R)".to_string()
                };
                if icon_button(ui, rec_btn).on_hover_text(rec_tip).clicked() {
                    self.toggle_recording();
                }
                if !rec_active {
                    // Arm indicator: the app's own answer to "will Rec do
                    // anything?" — read *before* the press, not from a refusal
                    // card after it.
                    match self.armed_recording_chip() {
                        Some(armed) => {
                            ui.weak(armed)
                                .on_hover_text("Armed recording inputs (Timeline In)");
                        }
                        None => {
                            ui.colored_label(
                                egui::Color32::from_rgb(235, 125, 115),
                                egui::RichText::new("no input").small(),
                            )
                            .on_hover_text(
                                "No track has a source wired into its Timeline In recording \
                                 input — open the Patch tab and drag one in (MIDI out → T1, \
                                 Input node → A1).",
                            );
                        }
                    }
                    let pre = ui.add(
                        egui::DragValue::new(&mut self.record_pre_roll_bars)
                            .range(0..=2)
                            .speed(0.1)
                            .suffix(" bar"),
                    );
                    pre.on_hover_text("Pre-roll before recording starts (no capture)");
                }
                ui.checkbox(&mut self.record_mute_other, "Mute others")
                    .on_hover_text(
                        "While recording, silence the sequenced notes of every other MIDI track",
                    );
                // R4/R5: the device picker and the input meter live on the Audio In
                // node and its Inspector panel — the transport keeps only the
                // take settings (pre-roll, mute others, manual alignment). The
                // `smp` suffix carries the unit, so this field needs no label.
                ui.add(
                    egui::DragValue::new(&mut self.record_latency_samples)
                        .range(-48_000..=48_000)
                        .speed(1.0)
                        .suffix(" smp"),
                )
                .on_hover_text(
                    "Manual input latency offset in samples: positive moves audio takes \
                     earlier on the timeline. Session-only — it depends on this device and \
                     buffer size, so it is not saved with the project.",
                );
                ui.separator();
                // U2: the value is read into a local first — writing the
                // document every frame would keep `Session::is_dirty` (and
                // the title's `*`) permanently true.
                let before = self.begin_param_edit();
                let mut tempo = self.project().metadata.tempo_bpm;
                let bpm = ui
                    .add(
                        egui::DragValue::new(&mut tempo)
                            .range(*BPM_RANGE.start()..=*BPM_RANGE.end())
                            .speed(0.5)
                            .suffix(" BPM"),
                    )
                    .on_hover_text("Project tempo in BPM — drag, or double-click to type");
                if bpm.changed() {
                    self.project_mut().metadata.tempo_bpm = tempo;
                    // One drag = one undo step; keyboard nudges are separate steps.
                    if bpm.dragged() {
                        self.commit_param_edit("Tempo", before, "tempo");
                    } else {
                        self.commit_edit("Tempo", before);
                    }
                    self.send_sequencer(SequencerCommand::SetBpm(convert::to_f32(tempo)));
                }
                if bpm.drag_stopped() {
                    self.end_param_edit();
                }
                // U3b: a tempo curve overrides the transport, so show the
                // effective value it is actually running at (read-only — the
                // field above stays the user's base tempo).
                let live_bpm = self.engine.live_bpm();
                if self.engine.is_playing() && (live_bpm - convert::to_f32(tempo)).abs() > 0.05 {
                    ui.label(
                        egui::RichText::new(format!("→ {live_bpm:.1} auto"))
                            .small()
                            .color(egui::Color32::from_rgb(230, 190, 70)),
                    )
                    .on_hover_text("Tempo curve (Timeline In) is driving the clock");
                }
                // U3a: meter. Same read-local-then-write rule as tempo — the
                // editor must not touch the document every frame. No separator
                // and no label: `128 BPM  4/4` reads as one song setting, and
                // the formats already say what they are. Met series: beats-per
                // -bar is a drag value, the beat unit a four-way dropdown, and
                // an imported out-of-range meter is shown read-only.
                let meter = self.project().metadata.time_signature;
                let before = self.begin_param_edit();
                let edit = crate::meter_ui::meter_editor(ui, meter);
                let drag_stopped = edit.drag_stopped;
                if let Some(chosen) = edit.value {
                    self.set_meter(chosen, before);
                }
                if drag_stopped {
                    self.end_param_edit();
                }
                ui.separator();
                self.master_section(ui);
            });
        });
        // Chrome: hovering the transport releases any editor's focus.
        self.focus_router.register_neutral(response.response.rect);
    }

    /// Master group on the transport bar: output gain, stereo peak meter and
    /// the panic button. It lives **outside** the view tabs because it
    /// belongs to the song, not to the selected node — the Inspector only
    /// edits node parameters.
    pub(crate) fn master_section(&mut self, ui: &mut egui::Ui) {
        let [left, right] = self.engine.master_peak_lr();
        self.meter_l.update(left);
        self.meter_r.update(right);

        ui.label("Master");
        // Same rule as the tempo field: no document write unless the slider
        // actually moved, or the title claims unsaved changes forever.
        let before = self.begin_param_edit();
        let mut gain = self.project().master_gain;
        let slider_width = ui.spacing().slider_width;
        ui.spacing_mut().slider_width = 96.0;
        let response = ui.add(
            egui::Slider::new(&mut gain, MASTER_GAIN_RANGE)
                .custom_formatter(|value, _| gain_db_text(value as f32)),
        );
        ui.spacing_mut().slider_width = slider_width;
        if response.changed() {
            self.project_mut().master_gain = gain;
            self.commit_param_edit("Master Gain", before, "master-gain");
            self.engine.send(EngineCommand::SetParam {
                id: ParamId::MasterGain,
                value: gain,
            });
        }
        if response.drag_stopped() {
            self.end_param_edit();
        }

        // Panic first, meter last: the meter stretches over the remaining
        // row width (long run-out) to the right of the Panic button.
        if ui
            .button("Panic")
            .on_hover_text("Release every sounding note — the transport keeps running")
            .clicked()
        {
            self.engine.send(EngineCommand::Panic);
        }
        master_meter(ui, [self.meter_l.held, self.meter_r.held]);
    }

    /// Arrangement end in ticks (U1: the skip-to-end target) — the latest
    /// clip end across all tracks, rounded up to the next bar line of the
    /// meter (mirrors the engine's D16 rule); `0` when the arrangement is
    /// empty.
    pub(crate) fn arrangement_end_ticks(&self) -> u32 {
        // F-048: one source of truth for the arrangement end. The export's
        // version already counts audio clips (base-tempo tick footprint) and
        // rounds up to the meter's next bar — `End` / `⏭` and the engine
        // floor must agree with what a full-song render covers, otherwise the
        // transport stops at the last MIDI bar and the audio tail never plays.
        crate::export_audio::export_end_ticks(self.project())
    }

    /// F-048: hands the engine the same arrangement end the UI shows.
    ///
    /// The sequencer's auto-stop only knows MIDI/control clips, so without
    /// this the transport stopped at the last MIDI bar and the audio tail
    /// never played (the export already passed the same value as its floor).
    /// Call after any audio-clip change; `0` (empty arrangement) means
    /// "unbounded", exactly like the engine's default.
    pub(crate) fn push_arrangement_floor(&mut self) {
        let end = self.arrangement_end_ticks();
        self.engine.set_arrangement_floor(end);
    }

    /// Moves the playhead by whole bars at the current meter (Ctrl+←/→).
    /// Never goes before the arrangement start; moving past the end is
    /// allowed, like dragging the playhead there.
    pub(crate) fn seek_by_bars(&mut self, bars: i64) {
        let map = self.project().meter_map();
        let mut pos = self.engine.musical_ticks().max(0.0) as u32;
        if bars >= 0 {
            for _ in 0..bars {
                pos = map.next_bar(pos);
            }
        } else {
            for _ in 0..-bars {
                pos = map.prev_bar(pos);
            }
        }
        self.engine.seek_ticks(f64::from(pos));
    }

    /// Seeks to the nearest marker strictly before the playhead (U1);
    /// without one, back to the arrangement start.
    pub(crate) fn seek_to_previous_marker(&mut self) {
        let pos = f64::from(self.engine.musical_ticks());
        let target = self
            .project()
            .metadata
            .markers
            .iter()
            .rev()
            .find(|m| f64::from(m.tick) < pos - 1e-6)
            .map_or(0.0, |m| f64::from(m.tick));
        self.engine.seek_ticks(target);
    }

    /// Seeks to the nearest marker strictly after the playhead (U1);
    /// without one, to the arrangement end.
    pub(crate) fn seek_to_next_marker(&mut self) {
        let pos = f64::from(self.engine.musical_ticks());
        let target = self
            .project()
            .metadata
            .markers
            .iter()
            .find(|m| f64::from(m.tick) > pos + 1e-6)
            .map_or_else(
                || f64::from(self.arrangement_end_ticks()),
                |m| f64::from(m.tick),
            );
        self.engine.seek_ticks(target);
    }

    /// Arrangement timeline panel (timeline spec T3): rows = tracks, clip
    /// blocks with move/resize/insert/delete, double-click opens the editor.
    /// Main view tab bar (stacks under the transport panel). The order and the
    /// captions come from [`MainView::ORDER`], so the bar, the `Tab` cycle and
    /// `Alt+1..4` can never disagree.
    pub(crate) fn view_tabs(&mut self, ui: &mut egui::Ui) {
        let response = egui::Panel::top("glitcherz_views").show(ui, |ui| {
            ui.horizontal(|ui| {
                for view in MainView::ORDER {
                    if ui
                        .selectable_label(self.view == view, view.label())
                        .clicked()
                    {
                        self.set_view(view);
                    }
                }
            });
        });
        // Chrome: switching tabs releases the previous view's focus.
        self.focus_router.register_neutral(response.response.rect);
    }
}

#[cfg(test)]
mod tests {
    use super::audition_begin;

    #[test]
    fn an_audition_starts_where_the_ruler_left_the_playhead() {
        // Clip 960..2880, playhead clicked on bar 3 (1920).
        assert_eq!(audition_begin(960, 2880, 1920.0), 1920);
        // Fractional ticks round to the nearest whole tick.
        assert_eq!(audition_begin(960, 2880, 1920.6), 1921);
    }

    #[test]
    fn a_playhead_outside_the_clip_falls_back_to_its_start() {
        assert_eq!(audition_begin(960, 2880, 0.0), 960, "before the clip");
        assert_eq!(audition_begin(960, 2880, 2880.0), 960, "exactly on the end");
        assert_eq!(audition_begin(960, 2880, 5000.0), 960, "past the clip");
        assert_eq!(
            audition_begin(960, 2880, 959.4),
            960,
            "just before the start"
        );
    }
}
