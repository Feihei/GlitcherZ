//! Hardware MIDI output UI (F-058, spec `.agents/spec/midi-output.md` D11).
//!
//! The document owns the binding (`MidiTrack::midi_out`), exactly like the
//! hardware *input* binding on a keyboard node — this module only mirrors it
//! into the engine hub whenever it changes, and draws the one dialog that edits
//! it. That split keeps a device-specific string in the project file without
//! teaching the engine about tracks.

use glitcherz_engine::MidiOutputHub;

use crate::GlitcherZApp;

/// Control-side state for the `MIDI ▸ Output…` dialog.
///
/// `bindings` / `clock` are the **applied** values, not the document's: the
/// comparison against them is what keeps a per-frame sync from reopening ports
/// sixty times a second.
#[derive(Debug, Default)]
pub(crate) struct MidiOutState {
    /// Output port names from the last enumeration.
    pub(crate) ports: Vec<String>,
    /// `(port, tracks)` last handed to the hub.
    pub(crate) bindings: Vec<(String, Vec<usize>)>,
    /// Clock flag last handed to the hub.
    pub(crate) clock: bool,
    /// Ports the last binding pass could not open (unplugged / renamed).
    pub(crate) missing: Vec<String>,
    /// Whether the dialog is on screen.
    pub(crate) open: bool,
    /// One-shot flag: the engine has no MIDI output at all (offline build, or
    /// the worker thread failed to start). Reported once, not every frame.
    pub(crate) unavailable: bool,
}

impl MidiOutState {
    /// Enumerates the backend's output ports, replacing the cache.
    ///
    /// A driver query — a menu / dialog action, not a per-frame call.
    pub(crate) fn refresh_ports(&mut self) -> Result<(), String> {
        match MidiOutputHub::list_ports() {
            Ok(ports) => {
                self.ports = ports;
                Ok(())
            }
            Err(err) => Err(err.to_string()),
        }
    }
}

impl GlitcherZApp {
    /// Mirrors the document's bindings into the engine hub.
    ///
    /// Called once per frame like the input side: the work happens only when
    /// the derived routing actually changed (a track rebound, the clock flag
    /// flipped, a project opened).
    pub(crate) fn sync_midi_out(&mut self) {
        let (bindings, clock) = {
            let doc = self.project();
            (bindings_of(doc), doc.metadata.midi_clock_out)
        };
        if bindings == self.midi_out.bindings && clock == self.midi_out.clock {
            return;
        }
        self.midi_out.bindings = bindings.clone();
        self.midi_out.clock = clock;

        let outcome = match self.engine.midi_output() {
            Some(hub) => {
                hub.set_clock(clock);
                Some(hub.set_bindings(&bindings))
            }
            None => None,
        };
        let Some(outcome) = outcome else {
            if !bindings.is_empty() && !self.midi_out.unavailable {
                self.midi_out.unavailable = true;
                self.set_message("MIDI output is unavailable on this engine".to_string());
            }
            return;
        };
        self.midi_out.unavailable = false;
        match outcome {
            Ok(missing) => {
                // Report a change of state only: an unplugged device is not
                // worth a status line every time the document is touched.
                if missing != self.midi_out.missing {
                    if !missing.is_empty() {
                        self.set_message(format!("MIDI output not found: {}", missing.join(", ")));
                    }
                    self.midi_out.missing = missing;
                }
            }
            Err(err) => {
                self.set_message(format!("MIDI output: {err}"));
                self.midi_out.missing.clear();
            }
        }
    }

    /// `MIDI ▸ Output…`: opens the dialog and re-enumerates the ports.
    pub(crate) fn open_midi_output_dialog(&mut self) {
        self.midi_out.open = true;
        self.refresh_midi_out_ports();
    }

    /// Re-enumerates output ports (the dialog's `Refresh` button).
    pub(crate) fn refresh_midi_out_ports(&mut self) {
        match self.midi_out.refresh_ports() {
            Ok(()) => {
                let count = self.midi_out.ports.len();
                self.set_message(match count {
                    0 => "No MIDI output devices found".to_string(),
                    1 => "1 MIDI output device".to_string(),
                    n => format!("{n} MIDI output devices"),
                });
            }
            Err(err) => self.set_message(format!("MIDI output: {err}")),
        }
    }

    /// `MIDI ▸ All Notes Off`: silences every open port right now.
    ///
    /// The panic button for a device that latched a note (a hot-unplug, a
    /// stopped transport the device missed).
    pub(crate) fn midi_all_notes_off(&mut self) {
        if let Some(hub) = self.engine.midi_output() {
            hub.all_notes_off();
            self.set_message("MIDI output: all notes off".to_string());
        } else {
            self.set_message("MIDI output is unavailable on this engine".to_string());
        }
    }

    /// Points one MIDI track at a hardware port (`None` = internal only).
    ///
    /// One undo step ("MIDI Out"), like a track rename: the binding is document
    /// state and must survive a save / reopen.
    fn set_track_midi_out(&mut self, track: usize, port: Option<String>) {
        let port = port.filter(|port| !port.is_empty());
        let current = self
            .project()
            .midi_tracks
            .get(track)
            .and_then(|track| track.midi_out.clone());
        if current == port {
            return;
        }
        let before = self.begin_edit();
        let mut changed = false;
        if let Some(target) = self.project_mut().midi_tracks.get_mut(track) {
            target.midi_out = port;
            changed = true;
        }
        if changed {
            self.commit_edit("MIDI Out", before);
        }
    }

    /// Turns 24 ppqn clock output on / off (one undo step).
    fn set_midi_clock_out(&mut self, on: bool) {
        if self.project().metadata.midi_clock_out == on {
            return;
        }
        let before = self.begin_edit();
        self.project_mut().metadata.midi_clock_out = on;
        self.commit_edit("MIDI Clock", before);
    }

    /// The `MIDI ▸ Output…` window.
    pub(crate) fn midi_output_dialog(&mut self, ctx: &egui::Context) {
        if !self.midi_out.open {
            return;
        }
        let mut open = self.midi_out.open;
        // Deferred so the closure can end before any document edit runs: the
        // binding write borrows the whole app mutably.
        let mut choice: Option<(usize, Option<String>)> = None;
        let mut toggle_clock: Option<bool> = None;
        egui::Window::new("MIDI Output")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .show(ctx, |ui| {
                ui.label(
                    "Bind a track to a hardware port: the notes, controllers and pitch bends \
                     written on that track are sent out on the wire, on their own MIDI channel.",
                );
                ui.add_space(4.0);
                if self.midi_out.ports.is_empty() {
                    ui.weak("No MIDI output devices found.");
                    ui.add_space(2.0);
                    ui.weak("Connect a device and press Refresh.");
                }
                ui.add_space(6.0);

                let count = self.project().midi_tracks.len();
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .show(ui, |ui| {
                        for index in 0..count {
                            let name = self
                                .project()
                                .midi_tracks
                                .get(index)
                                .map(|track| {
                                    if track.name.is_empty() {
                                        format!("Track {}", index + 1)
                                    } else {
                                        track.name.clone()
                                    }
                                })
                                .unwrap_or_else(|| format!("Track {}", index + 1));
                            let current = self
                                .project()
                                .midi_tracks
                                .get(index)
                                .and_then(|track| track.midi_out.clone());
                            ui.horizontal(|ui| {
                                ui.add_sized([150.0, 20.0], egui::Label::new(name).truncate());
                                let selected =
                                    current.clone().unwrap_or_else(|| "None".to_string());
                                egui::ComboBox::from_id_salt(("midi_out_track", index))
                                    .selected_text(selected)
                                    .width(240.0)
                                    .show_ui(ui, |ui| {
                                        if ui.selectable_label(current.is_none(), "None").clicked()
                                        {
                                            choice = Some((index, None));
                                        }
                                        for port in &self.midi_out.ports {
                                            let picked = current.as_deref() == Some(port.as_str());
                                            if ui.selectable_label(picked, port).clicked() {
                                                choice = Some((index, Some(port.clone())));
                                            }
                                        }
                                    });
                            });
                        }
                    });

                ui.separator();
                let mut clock = self.project().metadata.midi_clock_out;
                if ui
                    .checkbox(&mut clock, "Send clock (24 ppqn) + start / stop")
                    .on_hover_text(
                        "One clock stream per port that has a track. Slaved gear may start \
                         arpeggiating as soon as clock arrives.",
                    )
                    .changed()
                {
                    toggle_clock = Some(clock);
                }

                if !self.midi_out.missing.is_empty() {
                    ui.add_space(4.0);
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        format!("Not found: {}", self.midi_out.missing.join(", ")),
                    );
                }

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .button("All Notes Off")
                        .on_hover_text("Silence every connected device now")
                        .clicked()
                    {
                        if let Some(hub) = self.engine.midi_output() {
                            hub.all_notes_off();
                        }
                    }
                    if ui
                        .button("Refresh")
                        .on_hover_text("Re-scan the MIDI output devices")
                        .clicked()
                    {
                        let _ = self.midi_out.refresh_ports();
                    }
                    ui.weak("Ports are saved with the project.");
                });
            });
        self.midi_out.open = open;
        if let Some(on) = toggle_clock {
            self.set_midi_clock_out(on);
        }
        if let Some((track, port)) = choice {
            self.set_track_midi_out(track, port);
        }
    }
}

/// Derives the hub's routing from the document: one entry per port, in track
/// order, tracks sharing a port grouped together.
///
/// `Some("")` is treated as unbound — an empty string can only come from a
/// hand-edited file, and opening a port named "" would fail every frame.
pub(crate) fn bindings_of(project: &glitcherz_model::Project) -> Vec<(String, Vec<usize>)> {
    let mut map: Vec<(String, Vec<usize>)> = Vec::new();
    for (index, track) in project.midi_tracks.iter().enumerate() {
        let Some(port) = track.midi_out.as_deref().filter(|port| !port.is_empty()) else {
            continue;
        };
        match map.iter_mut().find(|(name, _)| name == port) {
            Some((_, tracks)) => tracks.push(index),
            None => map.push((port.to_string(), vec![index])),
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::bindings_of;
    use glitcherz_model::{MidiTrack, Project};

    fn project_with(ports: &[Option<&str>]) -> Project {
        Project {
            midi_tracks: ports
                .iter()
                .map(|port| MidiTrack {
                    midi_out: port.map(str::to_string),
                    ..MidiTrack::default()
                })
                .collect(),
            ..Project::default()
        }
    }

    #[test]
    fn only_bound_tracks_are_routed() {
        let project = project_with(&[None, Some("A"), None]);
        assert_eq!(bindings_of(&project), vec![("A".to_string(), vec![1])]);
    }

    #[test]
    fn tracks_sharing_a_port_share_one_entry() {
        // Two tracks on one device: one connection, both tracks routed into it
        // (clock is also sent once — the hub keys everything on the port).
        let project = project_with(&[Some("A"), Some("B"), Some("A")]);
        assert_eq!(
            bindings_of(&project),
            vec![("A".to_string(), vec![0, 2]), ("B".to_string(), vec![1]),]
        );
    }

    #[test]
    fn an_empty_port_name_is_unbound() {
        let project = project_with(&[Some(""), None]);
        assert!(bindings_of(&project).is_empty());
    }
}
