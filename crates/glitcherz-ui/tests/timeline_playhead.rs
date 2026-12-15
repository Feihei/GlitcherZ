//! Timeline playhead geometry: the ruler and every lane must draw the playhead
//! at the same x (one straight vertical line, not two markers a few pixels
//! apart), and adjacent lanes must butt together vertically (so the per-lane
//! segments join).
//!
//! The track names are deliberately of wildly different widths (`piano` vs
//! `sidestick01`): the header column has a fixed footprint and truncates the
//! caption, so a long name must not push its lane — and the playhead segment
//! drawn from `lane.left()` — sideways out of the column.

use eframe::egui;
use glitcherz_model::{AudioTrack, ControlTrack, MidiTrack, SongLoop, TICKS_PER_BAR};
use glitcherz_ui::timeline::{self, PLAYHEAD_COLOR, TimelineParams, TimelineState};

const SCREEN: egui::Vec2 = egui::vec2(1000.0, 600.0);
const PLAYHEAD: f32 = 2.0 * TICKS_PER_BAR as f32;

fn midi_track(name: &str) -> MidiTrack {
    MidiTrack {
        name: name.to_owned(),
        ..MidiTrack::default()
    }
}

#[test]
fn playhead_segments_share_one_x_and_join_vertically() {
    let ctx = egui::Context::default();
    let mut state = TimelineState::default();
    let mut router = glitcherz_ui::focus::FocusRouter::new();
    let midi = vec![
        midi_track("piano"),
        midi_track("sidestick01 with a long name"),
    ];
    let control = vec![ControlTrack {
        name: "Curve 1 with a rather long custom name".to_owned(),
        ..ControlTrack::default()
    }];
    let audio = vec![AudioTrack {
        name: "A".to_owned(),
        ..AudioTrack::default()
    }];
    let loop_range = SongLoop::default();
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
        time: Some(0.0),
        ..Default::default()
    };

    let mut out = ctx.run_ui(raw, |root| {
        router.begin_frame(root.ctx());
        egui::CentralPanel::default().show(root, |ui| {
            let _ = timeline::show(
                ui,
                &mut state,
                &midi,
                &control,
                &audio,
                TimelineParams {
                    selected_track: 0,
                    selected_auto: 0,
                    selected_audio: 0,
                    playhead_ticks: PLAYHEAD,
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
                &mut router,
            );
        });
    });
    out.textures_delta.clear();

    // One segment per lane, plus the ruler's own segment above them; both use
    // the same colour now, so they are told apart by y.
    let mut segments = Vec::new();
    for clipped in &out.shapes {
        if let egui::Shape::LineSegment { points, stroke } = &clipped.shape
            && stroke.color == PLAYHEAD_COLOR
        {
            let (a, b) = (points[0].y.min(points[1].y), points[0].y.max(points[1].y));
            segments.push((points[0].x, a, b));
        }
    }

    assert_eq!(
        segments.len(),
        5,
        "one playhead segment in the ruler plus one per lane (2 MIDI + 1 control + 1 audio)"
    );
    segments.sort_by(|a, b| a.1.total_cmp(&b.1));
    let x = segments[0].0;
    for (ix, top, _) in &segments {
        assert!(
            (*ix - x).abs() < 0.01,
            "playhead x drifted at y={top}: {ix} vs {x}"
        );
    }
    // The ruler segment is the topmost. It must reach the first lane (the ruler
    // deliberately paints across its 4 px gap to the rows), and the two MIDI
    // lanes are adjacent in the arrangement, so those three touch. The control
    // and audio lanes sit under their section labels, which own that space.
    for (pair, what) in [
        ((&segments[0], &segments[1]), "ruler to first lane"),
        ((&segments[1], &segments[2]), "MIDI lane to MIDI lane"),
    ] {
        assert!(
            (pair.0.2 - pair.1.1).abs() < 0.01,
            "playhead leaves a gap ({what}) between y={} and y={}",
            pair.0.2,
            pair.1.1
        );
    }
}
