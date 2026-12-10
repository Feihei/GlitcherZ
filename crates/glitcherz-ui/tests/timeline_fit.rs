//! Clip window fit (F-061 D4): `F` on the timeline reports
//! [`TimelineAction::FitClips`] carrying the MIDI selection — the app turns it
//! into `clip.fit_window` commands (one undo step, follow re-armed). The key
//! is focus-gated like the rest of the timeline family: without a click on a
//! lane the press belongs to musical typing, not to the arrangement.
//!
//! The view never mutates the document: every case asserts on the
//! [`TimelineAction`] the app would apply.

use eframe::egui;
use glitcherz_model::{AudioTrack, ControlTrack, MidiClip, MidiTrack, TICKS_PER_BAR};
use glitcherz_ui::timeline::{self, TimelineAction, TimelineLane, TimelineParams, TimelineState};

const SCREEN: egui::Vec2 = egui::vec2(800.0, 600.0);
/// Probe x: past the 108 px header column and inside the first bar of the
/// lane (the clip starts at tick 0, one bar is 56 px wide).
const LANE_X: f32 = 150.0;

struct Fixture {
    ctx: egui::Context,
    state: TimelineState,
    router: glitcherz_ui::focus::FocusRouter,
    tracks: Vec<MidiTrack>,
    controls: Vec<ControlTrack>,
    audios: Vec<AudioTrack>,
    time: f64,
}

impl Fixture {
    fn new() -> Self {
        let mut tracks = vec![MidiTrack::default()];
        tracks[0].clips.push(MidiClip {
            start_ticks: 0,
            span_ticks: TICKS_PER_BAR,
            ..MidiClip::default()
        });
        Self {
            ctx: egui::Context::default(),
            state: TimelineState::default(),
            router: glitcherz_ui::focus::FocusRouter::new(),
            tracks,
            controls: Vec::new(),
            audios: Vec::new(),
            time: 0.0,
        }
    }

    /// One frame, returning the actions the timeline reported.
    fn frame(&mut self, events: Vec<egui::Event>) -> Vec<TimelineAction> {
        self.time += 0.1;
        let mut viewports = egui::ViewportIdMap::default();
        viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                inner_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
                ..Default::default()
            },
        );
        let raw = egui::RawInput {
            events,
            time: Some(self.time),
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
            viewports,
            ..Default::default()
        };
        let Self {
            ctx,
            state,
            router,
            tracks,
            controls,
            audios,
            ..
        } = self;
        let loop_range = glitcherz_model::SongLoop::default();
        let mut actions = Vec::new();
        let mut out = ctx.run_ui(raw, |root| {
            egui::CentralPanel::default().show(root, |ui| {
                actions = timeline::show(
                    ui,
                    state,
                    &*tracks,
                    controls.as_slice(),
                    audios.as_slice(),
                    TimelineParams {
                        selected_track: 0,
                        selected_auto: 0,
                        selected_audio: 0,
                        playhead_ticks: 0.0,
                        playing: false,
                        edit_target: None,
                        loop_range: &loop_range,
                        markers: &[],
                        meter_markers: &[],
                        meter: &glitcherz_model::MeterMap::default(),
                        sec_per_tick: 60.0 / (120.0 * 960.0),
                        waveform_of: &|_| None,
                        clip_groups: &[],
                        midi_data: &[],
                        curve_data: &[],
                    },
                    router,
                );
            });
        });
        out.textures_delta.clear();
        actions
    }

    /// Clicks down the probe line until a left click lands on the clip (the
    /// view reports it by selecting it) and returns that y.
    fn lane_y_on_the_clip(&mut self) -> f32 {
        let mut y = 60.0;
        while y < SCREEN.y - 40.0 {
            let _ = self.click(egui::pos2(LANE_X, y), egui::PointerButton::Primary);
            if !self.state.selected().is_empty() {
                return y;
            }
            y += 4.0;
        }
        panic!("no timeline lane answered a click on the probe line");
    }

    /// Click with an explicit button (hover, press, hold, release).
    fn click(&mut self, pos: egui::Pos2, button: egui::PointerButton) -> Vec<TimelineAction> {
        let _ = self.frame(vec![hover(pos)]);
        let _ = self.frame(vec![hover(pos), press(pos, button, true)]);
        let _ = self.frame(vec![hover(pos)]);
        self.frame(vec![hover(pos), press(pos, button, false)])
    }
}

fn hover(pos: egui::Pos2) -> egui::Event {
    egui::Event::PointerMoved(pos)
}

fn press(pos: egui::Pos2, button: egui::PointerButton, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button,
        pressed,
        modifiers: egui::Modifiers::default(),
    }
}

fn key(k: egui::Key) -> egui::Event {
    egui::Event::Key {
        key: k,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::default(),
    }
}

/// F after selecting a clip reports the fit action with exactly the
/// selection, so the app can run `clip.fit_window` per clip and re-arm the
/// follow (the remedy the D11 status hint points at).
#[test]
fn f_fits_the_selected_clip() {
    let mut f = Fixture::new();
    let y = f.lane_y_on_the_clip();
    let _ = f.frame(vec![hover(egui::pos2(LANE_X, y))]);
    let actions = f.frame(vec![hover(egui::pos2(LANE_X, y)), key(egui::Key::F)]);

    let expected = timeline::ClipSel {
        lane: TimelineLane::Midi,
        track: 0,
        clip: 0,
    };
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, TimelineAction::FitClips { clips } if clips == &vec![expected])),
        "F must report the fit for the selection, got {actions:?}"
    );
}

/// Without the lane's focus the F key belongs to musical typing: no fit
/// action, no stolen note.
#[test]
fn f_without_lane_focus_is_not_stolen() {
    let mut f = Fixture::new();
    // No click anywhere — no lane holds focus.
    let actions = f.frame(vec![key(egui::Key::F)]);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, TimelineAction::FitClips { .. })),
        "an unfocused F press must not fit anything, got {actions:?}"
    );
}
