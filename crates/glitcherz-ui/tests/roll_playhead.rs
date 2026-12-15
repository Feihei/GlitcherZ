//! Editor (piano roll) playhead: the ruler, the note area and the velocity
//! lane draw it in the timeline's white (one shared constant, so the two panels
//! cannot drift apart in colour), all three at the same x.

use eframe::egui;
use glitcherz_model::{
    MidiClip, MidiData, MidiTrack, Note, Sequence, TICKS_PER_BAR, TICKS_PER_QUARTER,
};
use glitcherz_ui::piano_roll::{RollState, RollSubject};
use glitcherz_ui::timeline::PLAYHEAD_COLOR;

const SCREEN: egui::Vec2 = egui::vec2(1400.0, 760.0);
/// A quarter note in: inside the one-bar clip, so the note area draws it too.
const PLAYHEAD: f32 = TICKS_PER_QUARTER as f32;

#[test]
fn the_ruler_notes_and_velocity_lane_share_the_white_playhead() {
    let ctx = egui::Context::default();
    let tracks = vec![MidiTrack {
        clips: vec![MidiClip {
            start_ticks: 0,
            span_ticks: TICKS_PER_BAR,
            data: 0,
            ..MidiClip::default()
        }],
        ..MidiTrack::default()
    }];
    let midi_data = vec![MidiData {
        name: String::new(),
        sequence: Sequence {
            notes: vec![Note {
                start: 0,
                length: i64::from(TICKS_PER_QUARTER),
                note: 60,
                ..Note::default()
            }],
            ctrls: Vec::new(),
        },
        length_ticks: TICKS_PER_BAR,
    }];
    let mut state = RollState::new();
    let subject = RollSubject::single(0, 0);
    let mut router = glitcherz_ui::focus::FocusRouter::new();
    let meter = glitcherz_model::MeterMap::default();

    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
            time: Some(0.0),
            ..Default::default()
        },
        |root| {
            router.begin_frame(root.ctx());
            egui::CentralPanel::default().show(root, |ui| {
                let _ = glitcherz_ui::piano_roll::show(
                    ui,
                    &tracks,
                    &midi_data,
                    &[],
                    &subject,
                    &mut state,
                    PLAYHEAD,
                    // Playing is the bright end of the playhead: white, thicker.
                    true,
                    &meter,
                    &mut router,
                );
            });
        },
    );
    out.textures_delta.clear();

    let mut xs = Vec::new();
    for clipped in &out.shapes {
        if let egui::Shape::LineSegment { points, stroke } = &clipped.shape
            && stroke.color == PLAYHEAD_COLOR
        {
            xs.push(points[0].x);
        }
    }

    assert_eq!(
        xs.len(),
        3,
        "one playhead per strip (ruler, notes, velocity lane): {xs:?}"
    );
    let x = xs[0];
    for other in &xs {
        assert!(
            (*other - x).abs() < 0.01,
            "the roll's playhead x drifted between strips: {other} vs {x}"
        );
    }
}
