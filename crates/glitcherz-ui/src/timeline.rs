//! Arrangement timeline view (timeline spec T3, `.agents/spec/timeline.md`).
//!
//! Rows = tracks (MIDI + control); each row shows its clip blocks on an
//! absolute-tick ruler (bars). Interactions:
//!
//! - drag a clip body → move (snapped to bars);
//! - drag its right edge → extend/trim the clip time; a single-period clip
//!   grows its content with the container, a tiled clip keeps its repeat
//!   count and scales the period;
//! - drag its left edge (I6) → trim the head: the start moves right and the
//!   content after the cut stays in place (a single-period MIDI/control clip
//!   is really cut); a tiled clip only shortens its container;
//! - Alt+T → tile the selection: drag to set the content period
//!   (`loop_ticks`), bar-aligned; one drop = one undo step;
//! - double-click an empty lane spot → insert a one-bar clip;
//! - double-click a clip → jump to the Edit tab (piano roll / curve lane);
//!   Alt+double-click renames it in place, `F2` renames the selected clip;
//! - Ctrl+middle-click a clip toggles its temporary mute, `H` mutes the
//!   selection and `Alt+H` reveals (unmutes) everything; a muted clip is
//!   drawn faded and stays fully editable;
//! - right-click a clip → delete;
//! - header: click to select the track, × deletes it (F-063; mute lives on
//!   the mixer node);
//! - ruler (U1): click/drag → seek; Ctrl+drag → set the song loop range;
//!   drag a loop edge → reshape it; right-click → add a marker (on a
//!   marker's flag → remove it).
//!
//! Pure view + intent: position/span edits are applied directly to the passed
//! track slices (pure document data), while everything that needs the engine
//! (re-push clips) or cross-panel state (selection, editor target) is reported
//! back as [`TimelineAction`]s.

use crate::clip_panel::DataKind;
use crate::snap::{Snap, SnapGrid};
use eframe::egui;
use egui::{
    Align2, Color32, EventFilter, FontId, Id, Key, Modifiers, Pos2, Rect, Sense, Stroke,
    StrokeKind, Vec2, pos2,
};
use glitcherz_model::{
    AudioClip, AudioTrack, ClipGroup, ControlClip, ControlTrack, CurveData, MAX_ARRANGEMENT_TICKS,
    MAX_CLIPS_PER_TRACK, Marker, MeterMap, MeterMarker, MidiClip, MidiData, MidiTrack, SongLoop,
};

/// Absolute arrangement ceiling in ticks (U3a). The bound is a **tick** count,
/// not a bar count: 1024 bars at 4/4, 1170 at 7/8, 1365 at 3/4 — placing content
/// is limited by time, not by how the time is grouped.
const ARRANGEMENT_LIMIT_TICKS: u32 = MAX_ARRANGEMENT_TICKS as u32;

/// Fixed width of the row-header column.
pub const HEADER_WIDTH: f32 = 108.0;
/// Width of the reorder grab handle at the left of every row header.
const REORDER_GRIP_WIDTH: f32 = 12.0;
/// Height of one track row at `row_zoom` = 1.
///
/// 40 px is the comfortable default: a track header has to hold its name at
/// 11 pt, and a clip's label plus its waveform / curve preview need the
/// vertical room. Ctrl+Alt+wheel scales it (0.5×–3×).
pub const ROW_HEIGHT: f32 = 40.0;
/// Row-height zoom bounds (multiplier over [`ROW_HEIGHT`]).
const ROW_ZOOM_MIN: f32 = 0.5;
const ROW_ZOOM_MAX: f32 = 3.0;
/// Horizontal zoom bounds (pixels per bar; the wheel and the `-` / `=`
/// keys share them).
pub const PX_PER_BAR_MIN: f32 = 14.0;
pub const PX_PER_BAR_MAX: f32 = 280.0;
/// One keyboard zoom step (F-047): the factor the retired toolbar `-` / `+`
/// pair used, now on `-` / `=`. The wheel stays continuous.
const ZOOM_STEP: f32 = 1.3;
/// Height of the bar-number ruler.
const RULER_HEIGHT: f32 = 20.0;
/// Half-width of the grab zone at a loop brace's edges (U1).
const LOOP_EDGE_GRAB: f32 = 5.0;
/// Half-width of the hit zone around a marker's flag line (U1).
const MARKER_GRAB: f32 = 6.0;
/// Half-width of the grab zone at a clip's right edge (resize handle).
const EDGE_GRAB: f32 = 6.0;
/// Height of the fade-handle band along an audio clip's top edge (F-056).
/// Inside it the corner handles a fade, below it the edge trims.
const FADE_BAND: f32 = 8.0;

/// Accent color for selected clips (matches the roll's selection family).
const SELECTED: Color32 = Color32::from_rgb(240, 190, 80);

/// Meter-change line / capsule tint on the ruler (Met M4).
const METER_CHANGE_LINE: Color32 = Color32::from_rgb(200, 175, 90);

/// The playhead, one colour for the ruler and every lane — and for the piano
/// roll's ruler, note area and velocity lane.
///
/// The timeline's halves used to be different (gold above, red below), so the
/// line looked like two markers whenever they were a pixel apart. White reads
/// on the dark background, on the blue selection fill, on the green notes and
/// on the gold loop brace alike; [`draw_playhead`] adds the dark halo that keeps
/// it readable over a bright clip.
pub const PLAYHEAD_COLOR: Color32 = Color32::WHITE;

/// The playhead when the transport is stopped: the same white, dimmed, so the
/// editor still shows where playback will start without shouting.
pub const PLAYHEAD_IDLE: Color32 = Color32::from_gray(150);

/// Draws one playhead segment top-to-bottom, with a translucent dark halo
/// underneath so the bright core survives a clip, a note or the loop brace.
///
/// Callers pass the same screen x for their own strip, so the segments join into
/// one line.
pub(crate) fn draw_playhead(
    painter: &egui::Painter,
    x: f32,
    top: f32,
    bottom: f32,
    width: f32,
    color: Color32,
) {
    let line = [pos2(x, top), pos2(x, bottom)];
    painter.line_segment(
        line,
        Stroke::new(width + 1.5, Color32::from_black_alpha(96)),
    );
    painter.line_segment(line, Stroke::new(width, color));
}

/// One selected clip, addressed across the arrangement (M4b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipSel {
    pub lane: TimelineLane,
    pub track: usize,
    pub clip: usize,
}

/// Which track table a clip belongs to (U6: three kinds now — the old
/// `is_control: bool` collapsed under the third value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineLane {
    Midi,
    Control,
    Audio,
}

impl TimelineLane {
    /// Kept for the sites that still reason in two tables.
    pub fn is_control(self) -> bool {
        matches!(self, TimelineLane::Control)
    }

    /// Row-key index matching [`RowKind::key`] (0 MIDI / 1 control / 2 audio).
    fn row_code(self) -> u8 {
        match self {
            TimelineLane::Midi => 0,
            TimelineLane::Control => 1,
            TimelineLane::Audio => 2,
        }
    }
}

/// One move of the G modal (M4b.3): the clip at `from` lands on `to_track`
/// (same kind only) at `start_ticks`. One action = one undo step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipMove {
    pub from: ClipSel,
    pub to_track: usize,
    pub start_ticks: u32,
}

/// One copy of the Shift+D modal (M4b.4): the content of the clip at
/// `from` is cloned onto `to_track` (same kind only) at `start_ticks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipDup {
    pub from: ClipSel,
    pub to_track: usize,
    pub start_ticks: u32,
}

/// One span edit of the T modal (M4b.3): the clip at `sel` gets a new
/// `start_ticks`/`span_ticks` (bar-aligned, ≥ 1 bar, same track).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipSpanEdit {
    pub sel: ClipSel,
    pub start_ticks: u32,
    pub span_ticks: u32,
}

/// One tile edit of the tile modal (Shift+T): `tile N` is a one-shot
/// duplicate operation. `count` includes the source clip; each copy repeats
/// the same window and shares its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipTileEdit {
    pub sel: ClipSel,
    pub count: u32,
    /// One copy's width (transient: used by the ghost preview only).
    pub span_ticks: u32,
}

/// Which axis a Grab / Duplicate is constrained to (Blender convention,
/// unified with the roll: X = time only, Y = rows only). Pressing the
/// same key again releases the lock; the other axis takes over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Axis {
    Time,
    Row,
}

/// Modal transform kind (Blender-style, M4b.3): armed by G/T, the ghost
/// follows the pointer, LMB finalizes, RMB/Esc cancels with zero cost
/// (the document is not touched until the finalize).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModalKind {
    /// G: free move — bar delta in time + row delta (same kind only).
    /// X / Y lock an axis mid-modal (unified with the roll).
    Grab { locked: Option<Axis> },
    /// Alt+D: duplicate the selection with SHARED content — the clones enter a
    /// grab-style modal; the originals stay untouched until the drop.
    Duplicate { locked: Option<Axis> },
    /// T: trim the end edge of every selected clip; S mid-modal flips
    /// to the start edge (unified with the roll's t+s). The start edge
    /// adjusts the left trim both ways — deeper, or restored (F-041 M10.7).
    Stretch { start_edge: bool },
    /// Alt+T: set the content period of every selected clip, bar-aligned.
    /// The container length is unchanged, so this changes the repeat count.
    Tile,
}

/// Live modal state. `origin` snapshots the selection at arm time; since
/// nothing mutates the document during the modal, those indices stay valid.
#[derive(Debug, Clone)]
struct Modal {
    kind: ModalKind,
    origin: Vec<ClipSel>,
    /// Pointer position when the modal was armed.
    grab: Pos2,
}

/// Which row kind a drag belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    Midi(usize),
    Control(usize),
    Audio(usize),
}

impl RowKind {
    fn key(self) -> (u8, usize) {
        match self {
            RowKind::Midi(t) => (0, t),
            RowKind::Control(t) => (1, t),
            RowKind::Audio(t) => (2, t),
        }
    }

    fn lane(self) -> TimelineLane {
        match self {
            RowKind::Midi(_) => TimelineLane::Midi,
            RowKind::Control(_) => TimelineLane::Control,
            RowKind::Audio(_) => TimelineLane::Audio,
        }
    }

    fn track(self) -> usize {
        match self {
            RowKind::Midi(t) | RowKind::Control(t) | RowKind::Audio(t) => t,
        }
    }
}

/// Which boundary of a clip follows the pointer during a resize drag (I6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResizeEdge {
    /// Left boundary: trim the head. The content is re-based from the drag
    /// origin so the material after the cut stays where it is.
    Start,
    /// Right boundary: extend / trim the tail (the pre-I6 behavior).
    End,
}

/// Which end of an audio clip a fade handle drags (F-056).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FadeEdge {
    In,
    Out,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Drag {
    Move {
        row: RowKind,
        clip: usize,
        grab_ticks: f32,
    },
    Resize {
        row: RowKind,
        clip: usize,
        edge: ResizeEdge,
        /// Snapshot at drag start so per-frame stretching scales from the
        /// original placement (not from the previous frame's result).
        origin_start: u32,
        origin_span: u32,
    },
    /// F-056: dragging a fade handle. The handle *position* is the fade
    /// length, so the pointer maps straight onto seconds; `span_secs` is the
    /// window captured at drag start (it cannot change during the gesture).
    Fade {
        row: RowKind,
        clip: usize,
        edge: FadeEdge,
        start_ticks: u32,
        span_secs: f64,
    },
}

/// Drag-origin snapshot of a head trim (I6).
///
/// `retain_from` rewrites the content, so a frame that started from the
/// *live* clip would remove a little more material on every frame. The
/// snapshot is taken by the first trim frame and dropped when the drag
/// ends; each frame rebuilds the target from it.
#[derive(Debug, Clone)]
pub(crate) struct HeadTrim {
    pub(crate) sel: ClipSel,
    pub(crate) origin: HeadTrimOrigin,
}

#[derive(Debug, Clone)]
pub(crate) enum HeadTrimOrigin {
    Midi(Box<MidiClip>),
    Control(Box<ControlClip>),
    /// Full audio snapshot: the trim rebuilds the window from it every frame
    /// (start follows the applied shift, not the raw pointer — M10.10).
    Audio(Box<AudioClip>),
}

/// Rubber band in progress (screen coordinates; may span several rows).
#[derive(Debug, Clone, Copy)]
struct Marquee {
    origin: Pos2,
    current: Pos2,
    /// Shift/Ctrl held when the band started: union with the pre-existing
    /// selection instead of replacing it.
    additive: bool,
}

/// A song-loop drag on the ruler (U1): what the drag is doing plus the
/// anchor/context it needs. The final range is committed once, on
/// `drag_stopped` — one drag = one undo step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LoopDrag {
    /// Ctrl+drag dragging out a brand-new range; the anchor is the press
    /// tick.
    New { anchor: f64 },
    /// Dragging the loop's start edge (the end edge stays put).
    StartEdge,
    /// Dragging the loop's end edge (the start edge stays put).
    EndEdge,
}

/// Cross-frame interaction state.
#[derive(Debug)]
pub struct TimelineState {
    /// Horizontal zoom: pixels per bar.
    pub px_per_bar: f32,
    /// Row-height zoom (multiplier over [`ROW_HEIGHT`]).
    pub row_zoom: f32,
    drag: Option<Drag>,
    /// Selected clips across tracks (M4b).
    pub selection: Vec<ClipSel>,
    /// Anchor of same-track Shift range selection (F-041 M9).
    pub selection_anchor: Option<ClipSel>,
    /// Rubber band in progress.
    marquee: Option<Marquee>,
    /// Set by the row that sees `drag_stopped` while a band is live; the
    /// band is cleared only after show() has folded that frame's hits
    /// (later rows must still report on the final frame).
    marquee_ending: bool,
    /// Whether any lane row owned keyboard focus last frame (toolbar hint).
    had_focus: bool,
    /// The focused lane row's widget id — the app asks egui whether it
    /// still holds focus to gate the virtual piano against the command
    /// keys (G/T/K/D collide with the FL layout).
    focus_id: Option<Id>,
    /// The FIRST lane row's widget id as of the last frame. The whole panel
    /// is registered as a keyboard surface under it: the rows are only 40 px
    /// strips at the top of a tall panel, so a pointer parked on the toolbar,
    /// the ruler or the empty track area below them used to be "outside every
    /// surface" — no focus, every focus-gated shortcut dead (G/T/Delete just
    /// played the virtual piano). The roll never had this bug because it
    /// registers its whole panel; this is the same rule, anchored on a real
    /// row widget so egui's focus dead-man switch keeps the id alive.
    lane_anchor: Option<Id>,
    /// This frame's first lane id, promoted to `lane_anchor` once the rows
    /// have run (the anchor is one frame behind by construction — the same
    /// frame of lag the focus router already works with).
    frame_lane: Option<Id>,
    /// Knife armed via K (M4b.2): the next LMB click cuts the clip under
    /// the pointer at the bar-snapped position. Stays armed for multiple
    /// cuts; Esc / RMB disarms.
    knife_armed: bool,
    /// Transient status message (why an action was refused) with an
    /// expiry time. The old one-frame version was unreadable in practice —
    /// the message flashed by faster than the eye could catch it.
    status: Option<(String, std::time::Instant)>,
    /// Live modal transform (G/T), if any.
    modal: Option<Modal>,
    /// Set when a lane row sees the modal-confirming LMB click; show()
    /// finalizes after all rows have run and clears the flag.
    modal_confirm: bool,
    /// Set when a lane row sees a modal-cancelling RMB; show() clears the
    /// modal after all rows have run.
    modal_cancel: bool,
    /// Last frame's row area in screen coordinates (header column through
    /// the last lane) — the wheel/pan navigation reads it to decide when
    /// the pointer is over the rows, so zoom can be applied *before* the
    /// ScrollArea lays out (zoom + offset compensation in one frame).
    rows_rect: Option<Rect>,
    /// Last frame's scroll viewport (screen coordinates) — the anchor math
    /// for pointer-anchored horizontal zoom, and the centre the `-` / `=`
    /// keys zoom around. `None` before the first frame with rows.
    rows_viewport: Option<Rect>,

    /// Track-reorder drag (header grab handle): the lane and track index the
    /// grab started on.
    reorder: Option<RowKind>,
    /// Song-loop drag on the ruler (U1): `None` means an in-progress ruler
    /// drag is a plain seek scrub instead.
    loop_drag: Option<LoopDrag>,
    /// Meter-capsule drag on the ruler (Met M5a): index into the document's
    /// `meter_markers`. Takes precedence over the loop / seek drag.
    meter_drag: Option<usize>,
    /// Meter marker whose inline signature editor is open (Met M5a).
    pub(crate) meter_edit: Option<usize>,
    /// Inline track-rename editor (right-click a track name, type, Enter
    /// commits): which lane and track, plus the draft text.
    rename: Option<(TimelineLane, usize, String)>,
    /// The right-click that opens the editor lands one frame before the text
    /// field exists, so the first frame that draws it asks for focus.
    rename_focus: bool,
    /// Inline clip-rename editor (W3a: F2 on a selected clip, or Alt+double
    /// click a clip block): which clip plus the draft text.
    clip_rename: Option<(ClipSel, String)>,
    /// Same one-frame focus hand-off as `rename_focus`.
    clip_rename_focus: bool,
    /// W3b: `Alt` + click picked a single clip out of its group. The next
    /// plain click / marquee clears it, and group expansion is skipped while
    /// it is set (otherwise the expanded selection would snap back every
    /// frame).
    break_group: bool,
    /// Drag-origin snapshot of an in-flight head trim (I6). `None` between
    /// gestures; the first trim frame fills it and `drag_stopped` drops it.
    pub(crate) head_trim: Option<HeadTrim>,
    /// F-041 revision: the armed Duplicate modal shares the source content
    /// instead of giving each copy its own copy (Alt+D). Plain Shift+D
    /// duplicates with fresh, detached data.
    duplicate_shared: bool,
    /// F-045: the timeline's snap grid. Session-level view state on purpose —
    /// it is a working preference, not project data, so it never enters
    /// `Project` or `PROJECT_VERSION` (same rule as the roll's grid).
    pub snap_grid: SnapGrid,
    /// F-046 D6: where the clip context menu was opened, if it is open.
    /// The items act on the **live selection**, not on this position, so a
    /// multi-clip menu keeps working while the pointer wanders.
    clip_menu: Option<Pos2>,
    /// One-shot: scroll the rows so the selection is visible. Set by the
    /// data panel's reference jump (F-046 D11) — the rows are the only place
    /// that knows their own geometry.
    pub(crate) scroll_to_selection: bool,
}

impl Default for TimelineState {
    fn default() -> Self {
        Self {
            px_per_bar: 56.0,
            row_zoom: 1.0,
            drag: None,
            selection: Vec::new(),
            selection_anchor: None,
            marquee: None,
            marquee_ending: false,
            had_focus: false,
            focus_id: None,
            lane_anchor: None,
            frame_lane: None,
            knife_armed: false,
            status: None,
            modal: None,
            modal_confirm: false,
            modal_cancel: false,
            rows_rect: None,
            rows_viewport: None,
            reorder: None,
            loop_drag: None,
            meter_drag: None,
            meter_edit: None,
            rename: None,
            rename_focus: false,
            clip_rename: None,
            clip_rename_focus: false,
            break_group: false,
            head_trim: None,
            duplicate_shared: false,
            snap_grid: SnapGrid::default(),
            clip_menu: None,
            scroll_to_selection: false,
        }
    }
}

impl TimelineState {
    /// Whether a lane row owns keyboard focus *right now*, per egui (no
    /// frame lag, no staleness once the timeline stops being laid out).
    ///
    /// Both parts matter. egui keeps focus ON ITS ID even after the row
    /// that claimed it moved to another id (positional auto ids — see
    /// `lane_row`), so a focus-id-only check would report "focused" while
    /// every row's `has_focus` is false: the focus is parked on a phantom,
    /// all focus-gated keys are dead, and the toolbar chip — which reads
    /// the rows, not this — disagrees with what this says. Requiring a row
    /// to have reported focus keeps the three views consistent.
    pub fn owns_keyboard_focus(&self, ctx: &egui::Context) -> bool {
        self.had_focus
            && self
                .focus_id
                .is_some_and(|id| ctx.memory(|m| m.has_focus(id)))
    }
    /// Whether a modal transform (G / T / Shift+D) is live right now.
    /// The integration tests drive real egui frames and can only reach
    /// state through public accessors — same observability as the roll.
    pub fn modal_active(&self) -> bool {
        self.modal.is_some()
    }

    /// Whether the live modal is the Alt+T tile modal (integration
    /// observability — the kind itself stays private).
    pub fn tiling_active(&self) -> bool {
        matches!(self.modal.as_ref().map(|m| m.kind), Some(ModalKind::Tile))
    }

    /// The current selection (integration observability — used by the
    /// focus tests to assert auto-selection after a double-click insert).
    pub fn selected(&self) -> &[ClipSel] {
        &self.selection
    }

    /// Shows a transient status message in the toolbar for a few seconds
    /// (or until another status replaces it).
    fn set_status(&mut self, msg: impl Into<String>) {
        self.status = Some((
            msg.into(),
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        ));
    }

    /// F-047: one horizontal zoom step anchored on the screen x `anchor` —
    /// the pointer for the wheel, the viewport centre for `-` / `=`. Keeps
    /// the tick under `anchor` in place by returning the scroll offset the
    /// ScrollArea should adopt, or `None` when the scale is already clamped
    /// at that end (no offset to chase).
    ///
    /// Both callers run *before* the ScrollArea lays out (see the view
    /// navigation block), so the zoom and its offset compensation land in
    /// the same frame instead of jumping for one.
    fn zoom_time_axis(
        &mut self,
        ctx: &egui::Context,
        scroll_id: Id,
        base_bar_ticks: u32,
        anchor: f32,
        factor: f32,
    ) -> Option<Vec2> {
        let old = self.px_per_bar;
        let new = (old * factor).clamp(PX_PER_BAR_MIN, PX_PER_BAR_MAX);
        if new == old {
            return None;
        }
        let offset = egui::containers::scroll_area::State::load(ctx, scroll_id)
            .map_or(Vec2::ZERO, |s| s.clamped_offset());
        let dx = anchor - self.rows_viewport.map_or(Pos2::ZERO, |r| r.min).x;
        let old_ppt = old / base_bar_ticks as f32;
        let tick = ((offset.x + dx) / old_ppt).max(0.0);
        let new_ppt = new / base_bar_ticks as f32;
        self.px_per_bar = new;
        Some(Vec2::new((tick * new_ppt - dx).max(0.0), offset.y))
    }
}

/// One action for the caller (engine pushes / cross-panel state changes).
///
/// Clip edits carry their data (`lane` picks the track table): the
/// timeline is a view and must not mutate the document — the caller turns
/// these into undoable edits (M1.4).
#[derive(Debug, Clone, PartialEq)]
pub enum TimelineAction {
    /// A MIDI track's clips changed; re-push to the engine.
    MidiEdited(usize),
    /// A control track's clips changed; re-push to the engine.
    ControlEdited(usize),
    /// An audio track's clips changed; re-push the RT clip table (U6).
    AudioEdited(usize),
    /// Create a clip on a track at the snapped start tick.
    AddClip {
        lane: TimelineLane,
        track: usize,
        start_ticks: u32,
    },
    /// Double-click on empty audio-track space (U6 D2): the caller opens a
    /// wav file dialog and creates the clip at the (bar-snapped) click
    /// position with the span derived from the file's duration.
    AddAudioClip {
        track: usize,
        start_ticks: u32,
    },
    /// Move and/or resize a clip (one frame of a drag; the caller merges the
    /// gesture into a single undo step).
    MoveResizeClip {
        lane: TimelineLane,
        track: usize,
        clip: usize,
        start_ticks: u32,
        span_ticks: u32,
        /// Explicit content period from the resize gesture, computed from the
        /// drag-start snapshot. `None` = keep the current loop (a move).
        loop_ticks: Option<u32>,
    },
    /// One frame of a head trim (I6): the left edge follows the pointer and
    /// the content is re-based from the drag-origin snapshot. The start and
    /// span follow the *applied* shift (a restore clamped at the data start
    /// moves nothing — F-041 M10.10). The caller merges the gesture into a
    /// single undo step.
    TrimClipHead {
        lane: TimelineLane,
        track: usize,
        clip: usize,
        /// Ticks the head moved since the drag started: positive = trim
        /// deeper, negative = restore (F-041 M10.7).
        delta_ticks: i64,
    },
    /// End a head-trim gesture: drop the origin snapshot so the next trim
    /// starts from the then-current clip.
    EndClipTrim,
    /// One frame of a fade-handle drag (F-056): both lengths in seconds,
    /// already window-relative and clamped by the view. The caller merges the
    /// gesture into a single undo step.
    SetClipFade {
        lane: TimelineLane,
        track: usize,
        clip: usize,
        fade_in_s: f64,
        fade_out_s: f64,
    },
    /// End a fade gesture (closes the merged undo step).
    EndClipFadeEdit,
    /// Delete the clip at `clip`.
    RemoveClip {
        lane: TimelineLane,
        track: usize,
        clip: usize,
    },
    /// Delete every clip in the list (one undo step; per track the indices
    /// are applied descending by the caller).
    RemoveClipsBatch {
        clips: Vec<ClipSel>,
    },
    /// Split the clip at `clip` at `at_ticks` (bar-snapped by the view):
    /// the left half keeps the start, the right half clones the content
    /// (loop-based clips both play the same loop). One undo step.
    SplitClip {
        lane: TimelineLane,
        track: usize,
        clip: usize,
        at_ticks: u32,
    },

    /// F-061 D4 via the keyboard (F): fit every selected **MIDI** clip's
    /// window back to its content and re-arm the follow — one undo step for
    /// the batch. Curve / audio clips are skipped by the caller.
    FitClips {
        clips: Vec<ClipSel>,
    },

    /// Move every clip in the list (G modal finalize; may cross tracks of
    /// the same kind). One undo step.
    MoveClipsBatch {
        moves: Vec<ClipMove>,
    },
    /// Stretch every clip in the list (T modal finalize). One undo step.
    StretchClipsBatch {
        spans: Vec<ClipSpanEdit>,
    },
    /// Tile every clip in the list (tile modal finalize): each container
    /// grows to `span_ticks` while the content period stays `loop_ticks`
    /// (the clip's armed length). One undo step.
    TileClipsBatch {
        tiles: Vec<ClipTileEdit>,
    },
    /// Clone every clip in the list onto its target (Shift+D finalize;
    /// originals untouched). One undo step.
    DuplicateClipsBatch {
        dups: Vec<ClipDup>,
    },
    /// Clone every clip in the list onto its target **with a fresh copy of its
    /// shared content** (F-041 revision: plain Shift+D; the copies are detached
    /// from the originals). One undo step.
    DuplicateClipsWithNewData {
        dups: Vec<ClipDup>,
    },
    /// Copy the selected clips to the app clipboard (F-040). Not a document
    /// edit: no undo step.
    CopySelection,
    /// Paste the clipboard's clips at the playhead (F-040), keeping relative
    /// offsets. One undo step.
    PasteClips,
    SelectTrack(usize),
    SelectControlTrack(usize),
    /// Transport seek (U1): a ruler click/drag moves the playhead. Not a
    /// document edit — the caller forwards it to the engine directly.
    Seek {
        ticks: f64,
    },
    /// Set the song loop range (U1; bar-snapped by the view). One undo step;
    /// also enables the loop.
    SetLoop {
        start_ticks: u32,
        end_ticks: u32,
    },
    /// Toggle the song loop on/off (U1); the range itself is kept.
    ToggleLoop(bool),
    /// Add a marker at `tick` (U1; bar-snapped by the view, name
    /// auto-assigned "M<n>"). One undo step.
    AddMarker {
        tick: u32,
    },
    /// Remove the marker at `index` (U1). One undo step.
    RemoveMarker {
        index: usize,
    },
    /// Add a meter change at `tick` (Met M5a; bar-snapped by the view). The
    /// signature starts as the containing segment's meter, so the marker is a
    /// no-op until edited; a marker already at `tick` is selected instead.
    AddMeterMarker {
        tick: u32,
    },
    /// Drag a meter capsule (Met M5a). Every frame of the gesture shares one
    /// undo step (`end_param_edit` closes it).
    MoveMeterMarker {
        index: usize,
        tick: u32,
    },
    /// Edit a meter marker's signature (Met M5a; the inline editor reports
    /// every frame of a numerator drag, merged into one undo step).
    SetMeterMarker {
        index: usize,
        signature: glitcherz_model::TimeSignature,
    },
    /// End the meter-edit gesture (Met M5a).
    EndMeterMarkerEdit,
    /// Remove the meter change at `index` (Met M5a). One undo step.
    RemoveMeterMarker {
        index: usize,
    },
    /// Reorder one track family (MIDI / curve / audio): the track at `from`
    /// is re-inserted so it ends up just before original index `to` (an
    /// insertion index, 0..=len; `to == from` / `to == from + 1` are identity
    /// drops the caller skips). One undo step — the document track table, the
    /// per-track node `track` fields and the lane's cable indices all move
    /// together.
    ReorderTrack {
        lane: TimelineLane,
        from: usize,
        to: usize,
    },
    /// Rename a track from the inline header editor (one undo step; works for
    /// MIDI, control and audio rows). An empty name is legal: the header
    /// falls back to the generated "Track N" / "Curve N" / "Audio N" label.
    RenameTrack {
        lane: TimelineLane,
        track: usize,
        name: String,
    },
    /// Rename one clip from the inline block editor (W3a): F2 on a selected
    /// clip, or Alt+double-click a block. Empty clears back to the content
    /// summary. One undo step.
    RenameClip {
        lane: TimelineLane,
        track: usize,
        clip: usize,
        name: String,
    },
    /// W3b: put every selected clip into one new named group (auto-named
    /// `Group N`, palette colour). Works across tracks and lane kinds.
    GroupClips {
        clips: Vec<ClipSel>,
    },
    /// W3b: dissolve every group touched by the selection — **all** members
    /// lose the tag, even the ones outside the selection.
    UngroupClips {
        clips: Vec<ClipSel>,
    },
    /// B2: set the temporary mute flag of every listed clip (one undo step;
    /// clips already in that state are skipped, so the action is idempotent).
    /// `muted: false` clears it — the same action serves H (mute selection),
    /// Alt+H (unmute the whole arrangement) and the Ctrl+middle-click toggle.
    SetClipMuted {
        clips: Vec<ClipSel>,
        muted: bool,
    },
    /// F-046 D7: point every listed clip at the first one's shared data
    /// (`Link Data` in the clip context menu; the Inspector's old button).
    LinkClipData {
        clips: Vec<ClipSel>,
    },
    /// F-046 D7: give every listed clip its own copy of its shared data
    /// (`Unlink Data`).
    UnlinkClipData {
        clips: Vec<ClipSel>,
    },
    /// F-046 R9: open the `Clip` strip on the selection. The panel follows
    /// the active clip, so there is nothing to address.
    ShowClipPanel,
    OpenMidiEditor {
        track: usize,
        clip: usize,
    },
    /// Double-click on a control clip: open it in the Edit tab's curve editor
    /// (U12, spec `control-tracks.md` §8 D14).
    OpenControlEditor {
        track: usize,
        clip: usize,
    },
    AddMidiTrack,
    /// Add a control (curve) track. One undo step.
    AddControlTrack,
    /// Add an audio track (U6): document track + generator node + mixer
    /// channel wiring, one undo step.
    AddAudioTrack,
    /// A track header's × button (F-063): remove that specific track — any
    /// index, not just the last of its lane. One undo step; higher tracks
    /// renumber.
    RemoveTrack {
        lane: TimelineLane,
        track: usize,
    },
    /// An audio row was clicked / double-clicked: select that track (the
    /// `- Audio` button and the wave-row highlight follow it).
    SelectAudioTrack(usize),
}

/// The MIDI clip currently open in the Edit tab, outlined on the timeline so
/// a double-click gives immediate visual feedback. Control clips edit their
/// curve in the Edit tab too (U12) but the outline is MIDI-only, so
/// `edit_target` is `None` for a control target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditHighlight {
    pub track: usize,
    pub clip: usize,
}

/// Per-frame view inputs (immutable).
pub struct TimelineParams<'a> {
    pub selected_track: usize,
    pub selected_auto: usize,
    /// Selected audio track (U6): highlights the row and receives
    /// `- Audio`.
    pub selected_audio: usize,
    pub playhead_ticks: f32,
    pub playing: bool,
    /// Clip to outline as "being edited" (from the floating editor window).
    pub edit_target: Option<EditHighlight>,
    /// Song loop range for the ruler brace (U1).
    pub loop_range: &'a SongLoop,
    /// Timeline markers for the ruler (U1).
    pub markers: &'a [Marker],
    /// Meter changes for the ruler capsules (Met M5a): hit-testing, dragging
    /// and the inline signature editor read this table.
    pub meter_markers: &'a [MeterMarker],
    /// Piecewise meter table (Met M4): every bar-based measure — grid,
    /// snapping, knife edges, resize minimums, ruler numbering — reads this
    /// instead of the 4/4 [`TICKS_PER_BAR`] constant or a single bar length.
    /// Pixels stay linear: `px_per_tick` is anchored on the first segment, so
    /// only the grid / numbers / snapping switch at a marker (D5).
    pub meter: &'a MeterMap,
    /// Seconds per tick at the project's **base** tempo (U11 D3): audio clips
    /// derive their tick footprint from their seconds window with this, and
    /// the modal geometry uses it for the same reason.
    pub sec_per_tick: f64,
    /// Waveform lookup for audio clip bodies (U6 D6): path → decoded sample
    /// (the app's session cache). `None` renders a flat placeholder body.
    pub waveform_of: &'a dyn Fn(&str) -> Option<std::sync::Arc<glitcherz_engine::SampleData>>,
    /// Clip-group table (W3b): member clips draw a colour stripe and a
    /// click on one member selects the whole group.
    pub clip_groups: &'a [ClipGroup],
    /// Shared MIDI content pool (F-041): clip lengths and note summaries.
    pub midi_data: &'a [glitcherz_model::MidiData],
    /// Shared control-curve content pool (F-041).
    pub curve_data: &'a [glitcherz_model::CurveData],
}

/// Placement semantics shared by MIDI, control and audio clips.
pub(crate) trait Placement {
    fn start(&self) -> u32;
    /// Tick extent of the clip. `sec_per_tick` is the project's **base-tempo**
    /// seconds-per-tick (U11 D3): audio derives its span from the seconds
    /// trim window, MIDI/control ignore the argument.
    fn span(&self, sec_per_tick: f64) -> u32;
    fn set_start(&mut self, v: u32);
    /// Sets the tick extent. For audio this rewrites the seconds window
    /// (native-rate playback: it changes how much material is exposed, never
    /// its speed).
    fn set_span(&mut self, v: u32, sec_per_tick: f64);

    /// The right half of a split: keeps the content from the cut onward.
    fn split_right(&mut self, left_span: u32, right_span: u32, sec_per_tick: f64);
    /// Non-destructive head trim: moves the window start by `offset` and
    /// adjusts the span. Positive = trim deeper, negative = restore (the
    /// model layer bounds the restore at the data start). The content is
    /// never rewritten (F-041 M10.7). Returns the *applied* shift — what
    /// actually moved after the data-start clamp — so the caller can move
    /// the clip start by the same amount (a clamped restore must not drift
    /// the window leftward, F-041 M10.10).
    fn retain_from(&mut self, offset: i64, sec_per_tick: f64) -> i64;
    /// Optional user-facing clip name (W3a). Empty = unnamed.
    fn name(&self) -> &str;
    fn set_name(&mut self, name: String);
    /// Optional clip-group id (W3b). Ungrouped clips return `None`.
    fn group(&self) -> Option<u32>;
    fn set_group(&mut self, group: Option<u32>);
    /// Temporary mute (B2): the clip keeps everything, playback skips it.
    fn muted(&self) -> bool;
    fn set_muted(&mut self, muted: bool);
    /// Fade lengths `(in, out)` in seconds (F-056). Audio is the only lane
    /// with a window to fade; the others keep the zero default and never draw
    /// handles. Read-only: a drag reports through [`TimelineAction::SetClipFade`].
    fn fades(&self) -> (f64, f64) {
        (0.0, 0.0)
    }
}

impl Placement for MidiClip {
    fn start(&self) -> u32 {
        self.start_ticks
    }
    fn span(&self, _sec_per_tick: f64) -> u32 {
        self.span_ticks
    }
    fn set_start(&mut self, v: u32) {
        self.start_ticks = v;
    }
    fn set_span(&mut self, v: u32, _sec_per_tick: f64) {
        self.span_ticks = v;
    }
    fn split_right(&mut self, left_span: u32, right_span: u32, _sec_per_tick: f64) {
        self.source_offset = self.source_offset.saturating_add(i64::from(left_span));
        self.span_ticks = right_span.max(1);
    }
    fn retain_from(&mut self, offset: i64, _sec_per_tick: f64) -> i64 {
        // Span tracks the *applied* shift: a restore clamped at the data
        // start grows the window back only by what actually moved.
        let new_offset = (self.source_offset + offset).max(0);
        let applied = new_offset - self.source_offset;
        self.source_offset = new_offset;
        self.span_ticks = (i64::from(self.span_ticks) - applied).max(1) as u32;
        self.window_follow = false;
        applied
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn set_name(&mut self, name: String) {
        self.name = name;
    }
    fn group(&self) -> Option<u32> {
        self.group
    }
    fn set_group(&mut self, group: Option<u32>) {
        self.group = group;
    }
    fn muted(&self) -> bool {
        self.muted
    }
    fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }
}

impl Placement for ControlClip {
    fn start(&self) -> u32 {
        self.start_ticks
    }
    fn span(&self, _sec_per_tick: f64) -> u32 {
        self.span_ticks
    }
    fn set_start(&mut self, v: u32) {
        self.start_ticks = v;
    }
    fn set_span(&mut self, v: u32, _sec_per_tick: f64) {
        self.span_ticks = v;
    }
    fn split_right(&mut self, left_span: u32, right_span: u32, _sec_per_tick: f64) {
        self.source_offset = self.source_offset.saturating_add(i64::from(left_span));
        self.span_ticks = right_span.max(1);
    }
    fn retain_from(&mut self, offset: i64, _sec_per_tick: f64) -> i64 {
        // Span tracks the *applied* shift: a restore clamped at the data
        // start grows the window back only by what actually moved.
        let new_offset = (self.source_offset + offset).max(0);
        let applied = new_offset - self.source_offset;
        self.source_offset = new_offset;
        self.span_ticks = (i64::from(self.span_ticks) - applied).max(1) as u32;
        self.window_follow = false;
        applied
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn set_name(&mut self, name: String) {
        self.name = name;
    }
    fn group(&self) -> Option<u32> {
        self.group
    }
    fn set_group(&mut self, group: Option<u32>) {
        self.group = group;
    }
    fn muted(&self) -> bool {
        self.muted
    }
    fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }
}

impl Placement for AudioClip {
    fn start(&self) -> u32 {
        self.start_ticks
    }
    // U11 D3: the tick extent is *derived* from the seconds trim window at
    // the base tempo — the document never stores it.
    fn span(&self, sec_per_tick: f64) -> u32 {
        let ticks = (self.source_len / sec_per_tick).round();
        ticks.max(1.0) as u32
    }
    fn set_start(&mut self, v: u32) {
        self.start_ticks = v;
    }
    // U11: writing the tick extent rewrites the seconds window (native-rate
    // playback → this exposes more/less material, it does not stretch it).
    fn set_span(&mut self, v: u32, sec_per_tick: f64) {
        self.source_len = f64::from(v).max(1.0) * sec_per_tick;
    }

    // The right half plays the wav's second half (U11): advance the window
    // start by the cut and keep only the remaining seconds.
    fn split_right(&mut self, left_span: u32, right_span: u32, sec_per_tick: f64) {
        self.source_offset += f64::from(left_span) * sec_per_tick;
        self.source_len = f64::from(right_span.max(1)) * sec_per_tick;
    }
    // Head trim: advance/shrink the window (seconds), bounded at the material
    // head — once `source_offset` sits at 0, a leftward drag moves nothing
    // (F-041 M10.7/M10.10). The clip start follows the *applied* shift, which
    // the caller derives from the returned value.
    fn retain_from(&mut self, offset: i64, sec_per_tick: f64) -> i64 {
        let offset_secs = offset as f64 * sec_per_tick;
        let new_offset = (self.source_offset + offset_secs).max(0.0);
        let applied_secs = new_offset - self.source_offset;
        self.source_offset = new_offset;
        self.source_len = (self.source_len - applied_secs).max(sec_per_tick);
        (applied_secs / sec_per_tick).round() as i64
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn set_name(&mut self, name: String) {
        self.name = name;
    }
    fn group(&self) -> Option<u32> {
        self.group
    }
    fn set_group(&mut self, group: Option<u32>) {
        self.group = group;
    }
    fn muted(&self) -> bool {
        self.muted
    }
    fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }
    // F-056: the fade pair lives on the clip and is relative to its window.
    fn fades(&self) -> (f64, f64) {
        (self.fade_in_s, self.fade_out_s)
    }
}

/// Splits `clips[index]` at `at` in place (M4b.2): the left half keeps the
/// start with a shortened span, the right half is inserted at `index + 1`
/// with the content from the cut onward shifted to its origin (notes
/// crossing the cut continue in both halves). Both halves share the same
/// content entry (F-041), so any later content edit is visible in both.
/// Returns false untouched when the index is out of bounds, the track is
/// full, or `at` is not strictly inside the clip.
pub(crate) fn split_clip_in<T: Placement + Clone>(
    clips: &mut Vec<T>,
    at: u32,
    index: usize,
    sec_per_tick: f64,
) -> bool {
    let Some(c) = clips.get(index) else {
        return false;
    };
    let (start, end) = (c.start(), c.start() + c.span(sec_per_tick));
    if at <= start || at >= end || clips.len() >= MAX_CLIPS_PER_TRACK {
        return false;
    }
    let left_span = at - start;
    let right_span = end - at;
    let mut right = clips[index].clone();
    right.set_start(at);
    right.split_right(left_span, right_span, sec_per_tick);
    clips[index].set_span(left_span, sec_per_tick);
    clips.insert(index + 1, right);
    true
}

/// W3a: which clip `F2` renames on a row — the first selection entry that
/// belongs to this lane/track, provided the clip index still exists.
fn clip_rename_target<T: Placement>(
    selection: &[ClipSel],
    lane: TimelineLane,
    track: usize,
    clips: &[T],
) -> Option<(ClipSel, String)> {
    let sel = selection
        .iter()
        .find(|s| s.lane == lane && s.track == track)?;
    Some((*sel, clips.get(sel.clip)?.name().to_owned()))
}

/// Looks up a selected clip's (start, span) across both track kinds.
fn clip_geometry(
    midi_tracks: &[MidiTrack],
    control_tracks: &[ControlTrack],
    audio_tracks: &[AudioTrack],
    sec_per_tick: f64,
    sel: ClipSel,
) -> Option<(u32, u32)> {
    match sel.lane {
        TimelineLane::Control => {
            let c = control_tracks.get(sel.track)?.clips.get(sel.clip)?;
            Some((c.start(), c.span(sec_per_tick)))
        }
        TimelineLane::Midi => {
            let c = midi_tracks.get(sel.track)?.clips.get(sel.clip)?;
            Some((c.start(), c.span(sec_per_tick)))
        }
        TimelineLane::Audio => {
            let c = audio_tracks.get(sel.track)?.clips.get(sel.clip)?;
            Some((c.start(), c.span(sec_per_tick)))
        }
    }
}

/// Clamps a row delta so EVERY kind's selection group stays inside its own
/// rows (rigid move: one delta for everyone; each kind clamps against its
/// own row count and the delta must satisfy all of them at once).
fn clamp_row_delta(
    row_delta: i32,
    sel: &[ClipSel],
    rows_midi: usize,
    rows_control: usize,
    rows_audio: usize,
) -> i32 {
    if sel.is_empty() {
        return 0;
    }
    let mut lo = i32::MIN;
    let mut hi = i32::MAX;
    for (lane, rows) in [
        (TimelineLane::Midi, rows_midi),
        (TimelineLane::Control, rows_control),
        (TimelineLane::Audio, rows_audio),
    ] {
        let tracks: Vec<i32> = sel
            .iter()
            .filter(|s| s.lane == lane)
            .map(|s| s.track as i32)
            .collect();
        if tracks.is_empty() || rows == 0 {
            continue;
        }
        let min_t = *tracks.iter().min().unwrap();
        let max_t = *tracks.iter().max().unwrap();
        lo = lo.max(-min_t);
        hi = hi.min((rows as i32 - 1) - max_t);
    }
    if lo > hi {
        return 0;
    }
    row_delta.clamp(lo.min(0), hi.max(0))
}

/// Whether `target` (start, span) completely covers any clip in `existing`
/// (start, span) — the refused case (M4b decision: partial overlap is
/// allowed for pickups, total coverage buries an existing clip).
fn fully_covers(target: (u32, u32), existing: &[(u32, u32)]) -> bool {
    let t_end = target.0 + target.1;
    existing
        .iter()
        .any(|(s, sp)| *s >= target.0 && *s + *sp <= t_end)
}

/// All clips of a track as (start, span) pairs, skipping every index in
/// `skip` (the moving set's own originals do not block their targets).
fn track_spans<T: Placement>(clips: &[T], skip: &[usize], sec_per_tick: f64) -> Vec<(u32, u32)> {
    clips
        .iter()
        .enumerate()
        .filter(|(i, _)| !skip.contains(i))
        .map(|(_, c)| (c.start(), c.span(sec_per_tick)))
        .collect()
}

/// The G / Shift+D modal's per-clip targets (moves and clones share the
/// grab math). `None` when the pointer is unavailable (no ghost this
/// frame) or the modal is a Stretch.
#[allow(clippy::too_many_arguments)]
fn grab_targets(
    modal: &Modal,
    ptr: Option<Pos2>,
    px_per_step: f32,
    step_ticks: u32,
    row_h: f32,
    rows_midi: usize,
    rows_control: usize,
    rows_audio: usize,
    midi_tracks: &[MidiTrack],
    control_tracks: &[ControlTrack],
    audio_tracks: &[AudioTrack],
    sec_per_tick: f64,
) -> Option<Vec<ClipMove>> {
    let (ModalKind::Grab { locked } | ModalKind::Duplicate { locked }) = modal.kind else {
        return None;
    };
    let ptr = ptr?;
    // F-045 D12: the modal steps by the timeline's grid (Bar / Beat / Step).
    // It deliberately does NOT follow Ctrl — a modal drag that silently
    // changed its step mid-gesture would be unreadable (snap.md S7).
    let mut step_delta = ((ptr.x - modal.grab.x) / px_per_step.max(0.001)).round() as i64;
    let mut row_delta = ((ptr.y - modal.grab.y) / row_h).round() as i32;
    // A mixed selection moves as one rigid group: each kind clamps the
    // delta against its own row count and all limits must hold at once.
    row_delta = clamp_row_delta(
        row_delta,
        &modal.origin,
        rows_midi,
        rows_control,
        rows_audio,
    );
    // An axis lock zeroes the OTHER axis' delta (Blender convention: the
    // named axis is the one that still moves).
    match locked {
        Some(Axis::Time) => row_delta = 0,
        Some(Axis::Row) => step_delta = 0,
        None => {}
    }
    Some(
        modal
            .origin
            .iter()
            .filter_map(|sel| {
                let (start, _) = clip_geometry(
                    midi_tracks,
                    control_tracks,
                    audio_tracks,
                    sec_per_tick,
                    *sel,
                )?;
                let to_track = (sel.track as i32 + row_delta).max(0) as usize;
                let new_start = (start as i64 + step_delta * i64::from(step_ticks)).max(0) as u32;
                Some(ClipMove {
                    from: *sel,
                    to_track,
                    start_ticks: new_start,
                })
            })
            .collect(),
    )
}

/// The T modal's per-clip span edits (grid-stepped, at least `floor_ticks`,
/// within the arrangement). `None` when the pointer is unavailable or not a
/// Stretch.
#[allow(clippy::too_many_arguments)]
fn stretch_targets(
    modal: &Modal,
    ptr: Option<Pos2>,
    px_per_step: f32,
    step_ticks: u32,
    floor_ticks: u32,
    midi_tracks: &[MidiTrack],
    control_tracks: &[ControlTrack],
    audio_tracks: &[AudioTrack],
    sec_per_tick: f64,
) -> Option<Vec<ClipSpanEdit>> {
    let ModalKind::Stretch { start_edge } = modal.kind else {
        return None;
    };
    let ptr = ptr?;
    let step_delta = ((ptr.x - modal.grab.x) / px_per_step.max(0.001)).round() as i64;
    let step = i64::from(step_ticks.max(1));
    let floor = i64::from(floor_ticks.max(1)).max(step);
    let tick_delta = step_delta * step;
    let max_end = i64::from(ARRANGEMENT_LIMIT_TICKS);
    Some(
        modal
            .origin
            .iter()
            .filter_map(|sel| {
                let (start, span) = clip_geometry(
                    midi_tracks,
                    control_tracks,
                    audio_tracks,
                    sec_per_tick,
                    *sel,
                )?;
                let (new_start, new_span) = if start_edge {
                    // F-041 M10.7: the start edge adjusts the left trim —
                    // deeper to the right, restore to the left. The model
                    // layer caps the restore at the window's data start.
                    let d = tick_delta.clamp(-(start as i64), span as i64 - floor);
                    ((start as i64 + d) as u32, (span as i64 - d) as u32)
                } else {
                    // F-041 M10.6: the end edge stops at the last content bar.
                    let d = tick_delta.clamp(floor - span as i64, max_end - (start + span) as i64);
                    (start, (span as i64 + d) as u32)
                };
                Some(ClipSpanEdit {
                    sel: *sel,
                    start_ticks: new_start,
                    span_ticks: new_span,
                })
            })
            .collect(),
    )
}

/// The tile modal's per-clip edits (Shift+T). Dragging right adds copies, one
/// per current clip width; dragging left removes them down to one. Until the
/// pointer moves the armed clip stays a single copy. `None` when the pointer
/// is unavailable or the modal is not a Tile.
#[allow(clippy::too_many_arguments)]
fn tile_targets(
    modal: &Modal,
    ptr: Option<Pos2>,
    px_per_step: f32,
    step_ticks: u32,
    midi_tracks: &[MidiTrack],
    control_tracks: &[ControlTrack],
    sec_per_tick: f64,
) -> Option<Vec<ClipTileEdit>> {
    if !matches!(modal.kind, ModalKind::Tile) {
        return None;
    }
    let ptr = ptr?;
    // F-045 D12: the period follows the timeline grid, same as G / T.
    let step = f64::from(step_ticks.max(1));
    let delta_steps = if modal.grab.x.is_finite() {
        f64::from(ptr.x - modal.grab.x) / f64::from(px_per_step.max(0.001))
    } else {
        0.0
    };
    Some(
        modal
            .origin
            .iter()
            .filter_map(|sel| {
                let (start, span) =
                    clip_geometry(midi_tracks, control_tracks, &[], sec_per_tick, *sel)?;
                let span = span.max(1);
                let count_step = if delta_steps == 0.0 {
                    0.0
                } else {
                    (delta_steps.abs() * step / f64::from(span)).floor()
                };
                let count = if delta_steps > 0.0 {
                    1.0 + count_step
                } else {
                    (1.0 - count_step).max(1.0)
                };
                let room = (ARRANGEMENT_LIMIT_TICKS.saturating_sub(start) / span).max(1);
                let count = (count as u32).clamp(1, room);
                Some(ClipTileEdit {
                    sel: *sel,
                    count,
                    span_ticks: span,
                })
            })
            .collect(),
    )
}

/// One modal target awaiting overlap validation: the clip at `sel` wants
/// the (start, span) rectangle on row `to_track` of track kind `lane`.
type ModalTarget = (ClipSel, (u32, u32), usize, TimelineLane);

/// Post-finalize validation for a move/stretch batch (M4b decision ②):
/// clips whose target completely covers an existing (non-moving) clip are
/// refused and stay at their origin; the rest go through.
fn filter_covered(
    targets: Vec<ModalTarget>,
    midi_tracks: &[MidiTrack],
    control_tracks: &[ControlTrack],
    audio_tracks: &[AudioTrack],
    sec_per_tick: f64,
) -> (Vec<ModalTarget>, usize) {
    let moving: Vec<ClipSel> = targets.iter().map(|(sel, _, _, _)| *sel).collect();
    let mut kept = Vec::new();
    let mut refused = 0;
    for (sel, target, to_track, lane) in targets {
        let skip: Vec<usize> = moving
            .iter()
            .filter(|m| m.lane == lane && m.track == to_track)
            .map(|m| m.clip)
            .collect();
        let existing = match lane {
            TimelineLane::Control => {
                track_spans(&control_tracks[to_track].clips, &skip, sec_per_tick)
            }
            TimelineLane::Midi => track_spans(&midi_tracks[to_track].clips, &skip, sec_per_tick),
            TimelineLane::Audio => track_spans(&audio_tracks[to_track].clips, &skip, sec_per_tick),
        };
        if fully_covers(target, &existing) {
            refused += 1;
        } else {
            kept.push((sel, target, to_track, lane));
        }
    }
    (kept, refused)
}

struct RowColors {
    lane_bg: Color32,
    grid: Color32,
    clip_fill: Color32,
    clip_stroke: Color32,
    clip_text: Color32,
    /// Outline for the clip currently open in the editor window.
    edit_highlight: Color32,
}

impl RowColors {
    fn midi(selected: bool) -> Self {
        Self {
            lane_bg: Color32::from_gray(if selected { 34 } else { 28 }),
            grid: Color32::from_gray(46),
            clip_fill: if selected {
                Color32::from_rgb(72, 126, 210)
            } else {
                Color32::from_rgb(58, 102, 176)
            },
            clip_stroke: Color32::from_rgb(140, 180, 240),
            clip_text: Color32::from_rgb(225, 235, 250),
            edit_highlight: Color32::from_rgb(120, 225, 255),
        }
    }

    fn control(selected: bool) -> Self {
        Self {
            lane_bg: Color32::from_gray(if selected { 34 } else { 28 }),
            grid: Color32::from_gray(46),
            clip_fill: if selected {
                Color32::from_rgb(196, 132, 52)
            } else {
                Color32::from_rgb(160, 108, 44)
            },
            clip_stroke: Color32::from_rgb(235, 195, 130),
            clip_text: Color32::from_rgb(250, 240, 220),
            edit_highlight: Color32::from_rgb(255, 215, 110),
        }
    }

    /// U6: audio rows share the sample-player family's warm amber-gray
    /// (distinct from the control track's orange-brown at a glance).
    fn audio(selected: bool) -> Self {
        Self {
            lane_bg: Color32::from_gray(if selected { 34 } else { 28 }),
            grid: Color32::from_gray(46),
            clip_fill: if selected {
                Color32::from_rgb(150, 120, 66)
            } else {
                Color32::from_rgb(112, 92, 54)
            },
            clip_stroke: Color32::from_rgb(215, 190, 130),
            clip_text: Color32::from_rgb(245, 240, 225),
            edit_highlight: Color32::from_rgb(235, 205, 130),
        }
    }
}

/// Header cell contents. All three row kinds are renameable (right-click the
/// name), so each carries the document's raw name next to the display label.
enum HeaderKind {
    Midi {
        index: usize,
        /// Display label ("Track N" when the document name is empty).
        name: String,
        /// The document's raw name — the inline rename editor starts from
        /// this, so pressing Enter on an untouched editor keeps "empty =
        /// default label" instead of freezing the generated name.
        raw_name: String,
        selected: bool,
    },
    Control {
        index: usize,
        /// Display label ("Curve N" when the document name is empty).
        name: String,
        raw_name: String,
        selected: bool,
    },
    Audio {
        index: usize,
        /// Display label ("Audio N" when the document name is empty).
        name: String,
        raw_name: String,
        selected: bool,
    },
}

/// Draws the whole arrangement (toolbar, ruler, rows) and returns the actions
/// accumulated this frame.
pub fn show(
    ui: &mut egui::Ui,
    state: &mut TimelineState,
    midi_tracks: &[MidiTrack],
    control_tracks: &[ControlTrack],
    audio_tracks: &[AudioTrack],
    p: TimelineParams<'_>,
    router: &mut crate::focus::FocusRouter,
) -> Vec<TimelineAction> {
    let mut actions = Vec::new();
    // The timeline's keyboard surface is the whole panel it owns — toolbar,
    // ruler, rows and the empty track area below them — not just the 40 px
    // lane strips. Registered FIRST so the per-lane rects below win on
    // overlap: a lane under the pointer keeps its own focus, everything else
    // in the panel falls back to the anchor row. Without this, a pointer
    // parked below the last track (or on the toolbar before any lane had been
    // hovered) was "outside every surface": no focus, so G / T / K / Delete /
    // Esc were all dead and the keys went to the virtual piano instead.
    // The anchor is last frame's first lane id (a live widget — egui's focus
    // dead-man switch drops ids no widget claims), so this costs one frame
    // of lag, the same lag the router itself works with.
    if let Some(id) = state.lane_anchor.or(state.focus_id) {
        let area = ui.max_rect().expand(ui.style().interaction.interact_radius);
        router.register_keyboard(id, area);
    }
    // F-046 D6: an open clip menu owns Esc. It has to be consumed here, before
    // the rows run: a lane's Esc means "cancel the modal / clear the
    // selection", and letting both fire closes the menu *and* wipes the
    // selection the menu was going to act on.
    if state.clip_menu.is_some()
        && ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
    {
        state.clip_menu = None;
    }
    // 2026-11-04: the tile shortcut (Shift+T, Alt+T as a fallback) is a
    // view-level command, not a focus-gated lane key — losing lane focus
    // while a modifier is pressed would otherwise swallow it; run it before
    // the rows. Any MIDI/curve clip can tile: periods go down to a quarter
    // bar, so even a single-bar clip halves into two repeats.
    if state.modal.is_none() && !state.knife_armed && take_tile_shortcut(ui.ctx()) {
        state.knife_armed = false;
        // Tile latches its grab on the first real pointer (the shortcut may
        // arrive while Alt has dropped the cursor on Windows).
        arm_modal(state, Arm::Tile, ui.ctx().pointer_hover_pos());
    }
    // 2026-11-12: Blender's linked duplicate — Alt+D copies the clip and
    // SHARES its content. A view-level scan like the tile shortcut: holding
    // Alt makes Windows drop the egui cursor / lane focus, so a focus-gated
    // lane key would silently do nothing. The modal latches its grab on the
    // first real pointer.
    if state.modal.is_none() && !state.knife_armed && take_linked_duplicate_shortcut(ui.ctx()) {
        state.knife_armed = false;
        state.duplicate_shared = true;
        arm_modal(state, Arm::Duplicate, ui.ctx().pointer_hover_pos());
    }
    // mod1+A / mod1+Shift+A (W3c): select every clip in the arrangement, or
    // drop the selection. A view-level command like the tile shortcut — the
    // lane rows only ever see their own track, and "all" is by definition
    // cross-lane. The inline rename editor (a live text edit) keeps the combo
    // for itself.
    if state.modal.is_none() && !ui.ctx().text_edit_focused() {
        let (deselect, select_all) = ui.ctx().input_mut(|i| {
            // Shift first: `consume_key` matches modifiers logically, so the
            // plain pattern would eat the shifted one as well.
            let clear = crate::mod_keys::consume_mod1_shift(i, Key::A);
            let all = crate::mod_keys::consume_mod1(i, Key::A);
            (clear, all)
        });
        if deselect {
            state.selection.clear();
            state.marquee = None;
            state.knife_armed = false;
            state.set_status("Selection cleared");
        } else if select_all {
            state.selection = all_clips(midi_tracks, control_tracks, audio_tracks);
            state.marquee = None;
            state.knife_armed = false;
            state.break_group = false;
            let count = state.selection.len();
            if count == 0 {
                state.set_status("Select all: the arrangement is empty");
            } else {
                state.set_status(format!("{count} clips selected"));
            }
        }
    }
    // B2: H mutes the selected clips, Alt+H reveals (unmutes) everything in
    // the arrangement — Blender's hide / reveal-all, mapped onto clip mute.
    // View-level like Ctrl+A: the selection is cross-lane by definition.
    // Gated on the lane owning the keyboard because plain `H` is also a
    // virtual-piano key (FL layout), exactly like G / T / K.
    if state.modal.is_none()
        && !ui.ctx().text_edit_focused()
        && state.owns_keyboard_focus(ui.ctx())
        && let Some(mute_all) = take_mute_shortcut(ui.ctx())
    {
        state.knife_armed = false;
        if mute_all {
            let targets: Vec<ClipSel> = all_clips(midi_tracks, control_tracks, audio_tracks)
                .into_iter()
                .filter(|sel| clip_is_muted(sel, midi_tracks, control_tracks, audio_tracks))
                .collect();
            if targets.is_empty() {
                state.set_status("Alt+H: no muted clips");
            } else {
                let count = targets.len();
                actions.push(TimelineAction::SetClipMuted {
                    clips: targets,
                    muted: false,
                });
                state.set_status(format!("{count} clips unmuted"));
            }
        } else if state.selection.is_empty() {
            state.set_status("H mutes the selection \u{2014} nothing selected");
        } else {
            let targets: Vec<ClipSel> = state
                .selection
                .iter()
                .copied()
                .filter(|sel| !clip_is_muted(sel, midi_tracks, control_tracks, audio_tracks))
                .collect();
            if targets.is_empty() {
                state.set_status("H: the selection is already muted (Alt+H reveals all)");
            } else {
                let count = targets.len();
                actions.push(TimelineAction::SetClipMuted {
                    clips: targets,
                    muted: true,
                });
                state.set_status(format!("{count} clips muted"));
            }
        }
    }
    // While a modal transform (G/T/Shift+D) or the armed knife owns the
    // pointer, the keyboard stays with the lane that armed it — the pointer
    // may travel across neutral chrome (or past the content edge) without
    // the focus-follow handing the keys to someone else. Same guarantee a
    // real drag gets from the router's any-down freeze; set every frame so
    // it clears itself when the modal ends.
    router.set_focus_hold(state.modal.is_some() || state.knife_armed);
    // Met M4 D5: pixels stay globally linear, anchored on the first segment's
    // bar width — only grid lines, ruler numbers and snapping follow the
    // segments, so `x ↔ tick` remains one straight line across the timeline.
    let base_bar_ticks = p.meter.ticks_per_bar_at(0).max(1);
    let px_per_tick = state.px_per_bar / base_bar_ticks as f32;
    let row_h = ROW_HEIGHT * state.row_zoom;
    // The lanes span the full arrangement bound, not just past the last clip:
    // the bar grid keeps drawing behind the content, so a G-modal ghost (or
    // any insert / drop target) always has visible bar lines to land on, and
    // the scroll range matches the tick bound every interaction clamps to.
    // The grid/ruler drawing is viewport-culled, so the span costs nothing per
    // frame.
    let content_ticks = p.meter.next_bar(ARRANGEMENT_LIMIT_TICKS);
    let content_px = content_ticks as f32 * px_per_tick;

    // ---- View navigation (read before the ScrollArea lays out, using last
    // frame's row geometry, so zoom and its offset compensation land in the
    // same frame). mod1+wheel zooms the time axis anchored on the pointer,
    // mod1+Alt+wheel zooms the row height, a pinch zooms the time axis too
    // (no modifier required, spec F-050 D7), middle-drag pans both axes.
    // Plain / Shift wheel stay with the ScrollArea (vertical / horizontal
    // scrolling).
    //
    // eframe 0.37 made `ScrollArea::State`'s offset private: it can be *read*
    // (`clamped_offset`) but only changed by handing the value to the
    // ScrollArea, so both gestures below produce an offset that is passed to
    // the builder instead of being written into the stored state.
    let scroll_id = ui.make_persistent_id("glitcherz_timeline_scroll");
    let mut scroll_target: Option<Vec2> = None;
    {
        let (zoom2, mods) = ui.ctx().input(|i| (i.zoom_delta_2d(), i.modifiers));
        let ctrl = crate::mod_keys::mod1(mods);
        let ptr = ui.ctx().pointer_hover_pos();
        let in_rows = state
            .rows_rect
            .is_some_and(|r| ptr.is_some_and(|p| r.contains(p)));
        if in_rows {
            let Some(ptr) = ptr else {
                unreachable!("in_rows implies ptr")
            };
            // Time axis: uniform zoom (pure mod1 or a pinch) or horizontal-only.
            // Anchor the tick under the pointer.
            if zoom2.x != 1.0
                && let Some(target) =
                    state.zoom_time_axis(ui.ctx(), scroll_id, base_bar_ticks, ptr.x, zoom2.x)
            {
                scroll_target = Some(target);
            }
            // Row height: only a vertical-only factor (mod1+Alt) resizes
            // the rows — a uniform zoom belongs to the time axis above.
            if zoom2.y != 1.0 && (zoom2.x - zoom2.y).abs() > 1e-4 {
                state.row_zoom = (state.row_zoom * zoom2.y).clamp(ROW_ZOOM_MIN, ROW_ZOOM_MAX);
            }
            // Only ask for another frame when a pinch / wheel actually zoomed;
            // a plain hover must not pin the repaint loop at 60 fps.
            if zoom2.x != 1.0 || zoom2.y != 1.0 {
                ui.ctx().request_repaint();
            }
        }
        // F-047: the discrete step the toolbar's old -/+ pair used to give,
        // now on the keyboard. `=` / `-` are unshifted on every layout we
        // ship for, so they need no modifier; `+` (Shift+=) and the numpad
        // spellings come along. Anchored on the viewport centre: there is no
        // pointer that means "here" when the keys drive the view, and a lane
        // hover would make the same key zoom different spots. View-level
        // like Ctrl+A — gated on the timeline owning the keys, never on a
        // hovered lane.
        if state.modal.is_none()
            && !ui.ctx().text_edit_focused()
            && state.owns_keyboard_focus(ui.ctx())
            && let Some(viewport) = state.rows_viewport
        {
            let step = ui.ctx().input_mut(|i| {
                let zoom_out = i.consume_key(Modifiers::NONE, Key::Minus);
                let zoom_in = i.consume_key(Modifiers::NONE, Key::Equals)
                    || i.consume_key(Modifiers::SHIFT, Key::Equals)
                    || i.consume_key(Modifiers::SHIFT, Key::Plus);
                if zoom_out {
                    Some(1.0 / ZOOM_STEP)
                } else if zoom_in {
                    Some(ZOOM_STEP)
                } else {
                    None
                }
            });
            if let Some(factor) = step
                && let Some(target) = state.zoom_time_axis(
                    ui.ctx(),
                    scroll_id,
                    base_bar_ticks,
                    viewport.center().x,
                    factor,
                )
            {
                scroll_target = Some(target);
                ui.ctx().request_repaint();
            }
        }
        // Middle-drag pans the viewport (the ScrollArea's drag-to-scroll is
        // touch-only by default). Ctrl+middle is the clip-mute toggle (B2),
        // so the pan stays out of its way — otherwise the click that should
        // toggle would also nudge the view.
        if in_rows
            && !ctrl
            && ui
                .ctx()
                .input(|i| i.pointer.button_down(egui::PointerButton::Middle))
        {
            let d = ui.ctx().input(|i| i.pointer.delta());
            if d != Vec2::ZERO
                && let Some(s) = egui::containers::scroll_area::State::load(ui.ctx(), scroll_id)
            {
                let offset = s.clamped_offset();
                scroll_target = Some(Vec2::new(
                    (offset.x - d.x).max(0.0),
                    (offset.y - d.y).max(0.0),
                ));
            }
        }
    }

    // The scroll area carries an explicit id: all rows below live off its
    // content ui's positional auto ids, so if anything above it comes or
    // goes every row silently re-id's — and since egui keeps focus ON THE
    // ID, the focused lane turns into a phantom (no row reports focus
    // again, every focus-gated key dies, and the "no keyboard focus" chip
    // stays lit no matter how often you click).
    let mut view = egui::ScrollArea::both()
        .auto_shrink(false)
        .id_salt("glitcherz_timeline_scroll");
    if let Some(target) = scroll_target {
        // Only on the frames a gesture produced one: passing it every frame
        // would pin the view and the wheel would stop scrolling.
        view = view.scroll_offset(target);
    }
    view.show(ui, |ui| {
        // Toolbar: snap grid + track add/remove + hints. No zoom widget
        // (F-047): the axis has two dimensions, so one -/+ pair can only
        // ever lie about one of them, and `Ctrl` / `Ctrl+Alt` + wheel
        // already covers both continuously.
        ui.horizontal(|ui| {
            // F-045: the timeline's snap grid. Session-level view state, the
            // same rule the roll's grid follows — a working preference, not
            // project data. No Off / Tick entry: Ctrl is the tick override.
            egui::ComboBox::from_id_salt("timeline_snap_grid")
                .selected_text(state.snap_grid.label())
                .width(62.0)
                .show_ui(ui, |ui| {
                    for grid in SnapGrid::CHOICES {
                        ui.selectable_value(&mut state.snap_grid, grid, grid.label())
                            .on_hover_text(grid.hint());
                    }
                })
                .response
                .on_hover_text(format!(
                    "Snap grid · hold {} to land on the nearest tick instead",
                    crate::mod_keys::mod_key_label()
                ));
            ui.separator();
            // Three track kinds, each with an add button — the same rows (and
            // order) the patch timeline node exposes: MIDI, then Curve, then
            // Audio. Deletion lives on the track headers (F-063: the per-track
            // × replaces the old remove-last / remove-selected toolbar pair).
            if ui.button("+ MIDI").on_hover_text("Add a MIDI track").clicked() {
                actions.push(TimelineAction::AddMidiTrack);
            }
            if ui
                .button("+ Curve")
                .on_hover_text("Add a control (curve) track")
                .clicked()
            {
                actions.push(TimelineAction::AddControlTrack);
            }
            if ui.button("+ Audio").on_hover_text("Add an audio track").clicked() {
                actions.push(TimelineAction::AddAudioTrack);
            }
            ui.separator();
            // I3: the one-shot tools, next to the track add/remove pair. The
            // timeline has no persistent mode (I-D5 — creating a clip here is
            // a double-click), so this row is all *actions*: they arm, never
            // latch, and an armed one is outlined. Arming from a button passes
            // a deferred grab point (see `arm_modal`), so the clips do not
            // jump when the pointer reaches the lanes.
            let armed = |state: &TimelineState| match state.modal.as_ref().map(|m| m.kind) {
                Some(ModalKind::Grab { .. }) => Some(Arm::Grab),
                Some(ModalKind::Duplicate { .. }) => Some(Arm::Duplicate),
                Some(ModalKind::Stretch { .. }) => Some(Arm::Stretch),
                Some(ModalKind::Tile) => Some(Arm::Tile),
                _ => None,
            };
            for (label, shortcut, arm, hint) in [
                (
                    "Grab",
                    "g",
                    Arm::Grab,
                    "the clips follow the pointer · LMB drops · RMB / Esc cancels",
                ),
                (
                    "Trim",
                    "t",
                    Arm::Stretch,
                    "trim the selection's end edge · s flips to the start edge · LMB drops",
                ),
                (
                    "Tile",
                    "Shift+T",
                    Arm::Tile,
                    "repeat the clip by dragging right · LMB drops · Esc cancels",
                ),
                (
                    "Duplicate",
                    "Shift+D",
                    Arm::Duplicate,
                    "copy the selection, then move the copies · Shift+D: detached data · Alt+D: shares content · LMB drops · Esc cancels",
                ),
            ] {
                let is_armed = armed(state) == Some(arm);
                if crate::toolbar::action_button(ui, label, shortcut, is_armed, hint).clicked() {
                    if is_armed {
                        // A second click on an armed tool cancels it.
                        state.modal = None;
                    } else {
                        state.knife_armed = false;
                        // The toolbar has no modifier: plain duplicate =
                        // detached data (the Alt+D sharing variant is
                        // keyboard-only, like Blender's linked duplicate).
                        state.duplicate_shared = false;
                        arm_modal(state, arm, None);
                    }
                }
            }
            // The knife is not a modal: it arms a stroke, so it owns no grab
            // point and no ghost — only the `armed` flag.
            if crate::toolbar::action_button(
                ui,
                "Knife",
                "k",
                state.knife_armed,
                "one click cuts the clip under the pointer at the bar line · Esc cancels",
            )
            .clicked()
            {
                state.knife_armed = !state.knife_armed;
                state.modal = None;
            }
            // Met M5a: inline signature editor for a meter marker
            // (double-click its capsule on the ruler). A numerator drag
            // reports every frame; the app merges them into one undo step
            // until `EndMeterMarkerEdit`.
            if let Some(index) = state.meter_edit
                && let Some(marker) = p.meter_markers.get(index)
            {
                ui.separator();
                ui.label(egui::RichText::new("Meter change").weak());
                let edit = crate::meter_ui::meter_editor(ui, marker.signature);
                if let Some(value) = edit.value {
                    actions.push(TimelineAction::SetMeterMarker {
                        index,
                        signature: value,
                    });
                }
                if edit.drag_stopped {
                    actions.push(TimelineAction::EndMeterMarkerEdit);
                }
                if ui
                    .small_button("Close")
                    .on_hover_text("Close the meter editor")
                    .clicked()
                {
                    state.meter_edit = None;
                }
            }
            ui.separator();
            // Every variable hint must live INSIDE this child ui. Drawn in
            // the toolbar's parent instead, appearing and disappearing
            // would shift the rows' positional auto ids (see lane_row) and
            // make every row jump down and back whenever a hint or status
            // message comes and goes.
            if !state.had_focus {
                // Keyboard shortcuts are focus-gated; make the invisible
                // gate visible so a dead key is diagnosable at a glance.
                ui.weak(
                    egui::RichText::new("no keyboard focus — hover the timeline")
                        .color(Color32::YELLOW),
                );
            }
            if state.knife_armed {
                ui.weak(
                    egui::RichText::new("Knife: one click cuts (bar-snapped) · Esc / right-click cancels")
                        .color(Color32::from_rgb(240, 190, 80)),
                );
            }
            match &state.modal {
                Some(Modal {
                    kind: ModalKind::Grab { locked },
                    ..
                }) => {
                    ui.weak(
                        egui::RichText::new(format!(
                            "Move: LMB drop · RMB / Esc cancel{}",
                            axis_hint(*locked)
                        ))
                        .color(Color32::from_rgb(140, 200, 250)),
                    );
                }
                Some(Modal {
                    kind: ModalKind::Duplicate { locked },
                    ..
                }) => {
                    ui.weak(
                        egui::RichText::new(format!(
                            "Duplicate: LMB drop the copies · RMB / Esc cancel{}",
                            axis_hint(*locked)
                        ))
                        .color(Color32::from_rgb(140, 200, 250)),
                    );
                }
                Some(Modal {
                    kind: ModalKind::Stretch { start_edge },
                    ..
                }) => {
                    ui.weak(
                        egui::RichText::new(if *start_edge {
                            "Trim start: LMB drop · RMB / Esc cancel"
                        } else {
                            "Trim end: LMB drop · RMB / Esc cancel · S: pull start instead"
                        })
                        .color(Color32::from_rgb(140, 200, 250)),
                    );
                }
                Some(Modal {
                    kind: ModalKind::Tile,
                    ..
                }) => {
                    ui.weak(
                        egui::RichText::new(
                            "Tile: drag right to repeat the whole clip · LMB drop · RMB / Esc cancel",
                        )
                        .color(Color32::from_rgb(140, 200, 250)),
                    );
                }
                None => {}
            }
            // Selection feedback: a persistent count so "did my click
            // select anything?" is answerable at a glance (the selected
            // clips also get an accent stroke in the lanes).
            if !state.selection.is_empty() {
                ui.weak(
                    egui::RichText::new(format!("{} selected", state.selection.len()))
                        .color(Color32::from_rgb(120, 220, 160)),
                );
            }
            // Status messages stick for a few seconds — the old one-frame
            // drain flashed by faster than anyone could read it.
            if state
                .status
                .as_ref()
                .is_some_and(|(_, until)| std::time::Instant::now() >= *until)
            {
                state.status = None;
            }
            if let Some((msg, _)) = &state.status {
                ui.weak(egui::RichText::new(msg).color(Color32::YELLOW));
            }
            // The static hint goes last and truncates: an overflowing child
            // expands the ui's available rect, and the rows below would be
            // laid out wider than the panel itself.
            let mod1 = crate::mod_keys::mod_key_label();
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!(
                        "Drag move · either edge: trim (head included) · T: extend time · Shift+T / Alt+T: tile · Shift+D: copy (own data) · Alt+D: copy (shared data) · dbl-click edit · F2 / Alt+dbl-click: rename · {mod1}+G group · {mod1}+Shift+G ungroup · Alt+click: single · right-click: menu · {mod1}+MMB mute clip (trackpad: H) · H mute / Alt+H unmute all · marquee select · Del / ⌫ · K knife · dots: reorder track · ruler: seek / {mod1}+loop / RMB marker · {mod1}+wheel or -/= zoom · {mod1}+Alt+wheel height · MMB / two-finger scroll pan"
                    ))
                    .weak(),
                )
                .truncate(),
            );
        });

        // Ruler: bar numbers, markers, the song loop brace and the playhead
        // over the content width (viewport-culled — the ruler spans the
        // whole arrangement, only the bars in view get lines and numbers).
        // U1 interactions: bare click/drag = seek scrub; Ctrl+drag = drag
        // out a song loop range; dragging a loop edge reshapes it; RMB adds
        // a marker (RMB on a marker's flag removes it).
        ui.horizontal(|ui| {
            ui.allocate_exact_size(Vec2::new(HEADER_WIDTH, RULER_HEIGHT), Sense::hover());
            let (rect, response) = ui.allocate_exact_size(
                Vec2::new(content_px, RULER_HEIGHT),
                Sense::click_and_drag(),
            );
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, 0.0, Color32::from_gray(24));
            let clip = ui.clip_rect();
            // Met M4: bar lines / numbers follow the meter segments (the
            // pixel mapping stays linear, D5). Numbers thin out to every 4th
            // bar when the **segment's** bars get narrow.
            let first_tick = ((clip.left() - rect.left()) / px_per_tick).max(0.0);
            let last_tick = ((clip.right() - rect.left()) / px_per_tick).max(0.0);
            for_each_bar_line(
                p.meter,
                f64::from(first_tick),
                f64::from(last_tick),
                |bar, tick, seg_bar_ticks| {
                    let x = rect.left() + tick as f32 * px_per_tick;
                    let step = if (px_per_tick * seg_bar_ticks as f32) < 28.0 {
                        4
                    } else {
                        1
                    };
                    painter.line_segment(
                        [pos2(x, rect.top() + 4.0), pos2(x, rect.bottom())],
                        Stroke::new(1.0, Color32::from_gray(55)),
                    );
                    if bar % step == 0 {
                        painter.text(
                            pos2(x + 3.0, rect.top() + 2.0),
                            Align2::LEFT_TOP,
                            format!("{}", bar + 1),
                            FontId::proportional(10.0),
                            Color32::from_gray(150),
                        );
                    }
                },
            );
            // Meter changes: a bold line + the signature in a small capsule
            // (read-only until M5a adds the edit interactions). The base
            // segment (tick 0) has no capsule — its meter is the transport's.
            for seg in p.meter.segments() {
                if seg.tick == 0 {
                    continue;
                }
                let x = rect.left() + seg.tick as f32 * px_per_tick;
                if x < clip.left() - 2.0 || x > clip.right() {
                    continue;
                }
                painter.line_segment(
                    [pos2(x, rect.top()), pos2(x, rect.bottom())],
                    Stroke::new(1.5, METER_CHANGE_LINE),
                );
                let text = seg.signature.to_string();
                let galley = painter.layout_no_wrap(
                    text,
                    FontId::proportional(9.0),
                    Color32::from_rgb(235, 225, 180),
                );
                let pad = egui::vec2(3.0, 1.0);
                let cap = Rect::from_min_size(
                    pos2(x + 2.0, rect.center().y - galley.size().y / 2.0 - pad.y),
                    galley.size() + pad * 2.0,
                );
                painter.rect_filled(cap, 3.0, Color32::from_rgb(70, 62, 30));
                painter.rect_stroke(
                    cap,
                    3.0,
                    Stroke::new(1.0, METER_CHANGE_LINE),
                    StrokeKind::Inside,
                );
                painter.galley(cap.min + pad, galley, Color32::WHITE);
            }

            // ---- U1 geometry helpers ----
            let max_tick = f64::from(content_ticks);
            let tick_at = |x: f32| {
                (((x - rect.left()) / px_per_tick).max(0.0) as f64).min(max_tick)
            };
            // The ruler's Ctrl path is "drag a song loop" (S6), so its own
            // snapping is always on — a Ctrl drag still lands on bar lines.
            let snap_bar = |tick: f64| p.meter.snap_bar(tick) as f64;
            let loop_has_range = p.loop_range.end_ticks > p.loop_range.start_ticks;
            let brace_y = (rect.bottom() - 5.0, rect.bottom() - 1.0);
            let start_x = rect.left() + p.loop_range.start_ticks as f32 * px_per_tick;
            let end_x = rect.left() + p.loop_range.end_ticks as f32 * px_per_tick;

            // ---- Markers: flag line + short name under the bar numbers. ----
            for marker in p.markers {
                let x = rect.left() + marker.tick as f32 * px_per_tick;
                if x < clip.left() - 8.0 || x > clip.right() {
                    continue;
                }
                painter.line_segment(
                    [pos2(x, rect.top() + 2.0), pos2(x, brace_y.0)],
                    Stroke::new(1.0, Color32::from_rgb(150, 175, 210)),
                );
                painter.text(
                    pos2(x + 2.0, rect.top() + 9.0),
                    Align2::LEFT_TOP,
                    &marker.name,
                    FontId::proportional(9.0),
                    Color32::from_rgb(170, 190, 220),
                );
            }

            // ---- Song loop brace: the bottom strip of the ruler. Enabled =
            // solid amber; kept-but-disabled = faint outline. ----
            if loop_has_range {
                let brace =
                    Rect::from_min_max(pos2(start_x, brace_y.0), pos2(end_x, brace_y.1));
                if p.loop_range.enabled {
                    painter.rect_filled(brace, 2.0, Color32::from_rgb(240, 200, 70));
                } else {
                    painter.rect_stroke(
                        brace,
                        2.0,
                        Stroke::new(1.0, Color32::from_rgb(150, 125, 50)),
                        StrokeKind::Inside,
                    );
                }
            }

            // ---- Interaction: drag intent locks in at drag start. ----
            let ctrl = ui.input(crate::mod_keys::mod1_held);
            let meter_hit = |x: f32| -> Option<usize> {
                p.meter_markers.iter().enumerate().find_map(|(index, marker)| {
                    ((rect.left() + marker.tick as f32 * px_per_tick - x).abs() <= MARKER_GRAB)
                        .then_some(index)
                })
            };
            if response.drag_started_by(egui::PointerButton::Primary)
                && let Some(pos) = response.interact_pointer_pos() {
                    if let Some(index) = meter_hit(pos.x) {
                        // Met M5a: dragging a meter capsule wins over the
                        // loop / seek gestures.
                        state.meter_drag = Some(index);
                        state.loop_drag = None;
                        state.meter_edit = None;
                    } else {
                        state.meter_drag = None;
                        let hit_start =
                            loop_has_range && (pos.x - start_x).abs() <= LOOP_EDGE_GRAB;
                        let hit_end = loop_has_range && (pos.x - end_x).abs() <= LOOP_EDGE_GRAB;
                        if hit_start {
                            state.loop_drag = Some(LoopDrag::StartEdge);
                        } else if hit_end {
                            state.loop_drag = Some(LoopDrag::EndEdge);
                        } else if ctrl {
                            state.loop_drag =
                                Some(LoopDrag::New { anchor: snap_bar(tick_at(pos.x)) });
                        } else {
                            state.loop_drag = None;
                            actions.push(TimelineAction::Seek {
                                ticks: tick_at(pos.x),
                            });
                        }
                    }
                }
            if response.dragged_by(egui::PointerButton::Primary)
                && state.loop_drag.is_none()
                && let Some(pos) = response.interact_pointer_pos()
            {
                if let Some(index) = state.meter_drag {
                    let raw = tick_at(pos.x);
                    let tick = if ctrl {
                        raw.round().max(0.0) as u32
                    } else {
                        p.meter.snap_bar(raw)
                    };
                    let tick = clamp_meter_tick(p.meter_markers, index, tick);
                    if tick > 0 {
                        actions.push(TimelineAction::MoveMeterMarker { index, tick });
                    }
                } else {
                    // Plain scrub: every frame of the drag seeks.
                    actions.push(TimelineAction::Seek {
                        ticks: tick_at(pos.x),
                    });
                }
            }
            if response.drag_stopped_by(egui::PointerButton::Primary) {
                if state.meter_drag.take().is_some() {
                    actions.push(TimelineAction::EndMeterMarkerEdit);
                }
                if let (Some(drag), Some(pos)) =
                    (state.loop_drag, response.interact_pointer_pos())
                {
                    let cur = snap_bar(tick_at(pos.x));
                    let lr = p.loop_range;
                    let committed: Option<(u32, u32)> = match drag {
                        LoopDrag::New { anchor } => {
                            let (a, b) = if anchor <= cur { (anchor, cur) } else { (cur, anchor) };
                            let min_bar = f64::from(p.meter.ticks_per_bar_at(a as u32));
                            (b - a >= min_bar).then_some((a as u32, b as u32))
                        }
                        LoopDrag::StartEdge => {
                            let end = f64::from(lr.end_ticks);
                            (cur < end).then_some((cur as u32, lr.end_ticks))
                        }
                        LoopDrag::EndEdge => {
                            let start = f64::from(lr.start_ticks);
                            (cur > start).then_some((lr.start_ticks, cur as u32))
                        }
                    };
                    match committed {
                        Some((s, e)) => actions.push(TimelineAction::SetLoop {
                            start_ticks: s,
                            end_ticks: e,
                        }),
                        None => state.set_status("loop: needs at least one bar"),
                    }
                }
                state.loop_drag = None;
            }
            // A bare click (press + release without a 6 pt move) never fires
            // `drag_started_by` in egui, so without this branch a click on
            // the ruler placed nothing at all. The same priority chain as
            // the drag start applies (meter capsule, loop edges, Ctrl), so a
            // click cannot steal a gesture from those paths; a drag's
            // release is not a click, so the two paths never double-seek.
            if response.clicked_by(egui::PointerButton::Primary)
                && let Some(pos) = response.interact_pointer_pos()
            {
                let on_loop_edge = loop_has_range
                    && ((pos.x - start_x).abs() <= LOOP_EDGE_GRAB
                        || (pos.x - end_x).abs() <= LOOP_EDGE_GRAB);
                if meter_hit(pos.x).is_none() && !on_loop_edge && !ctrl {
                    actions.push(TimelineAction::Seek {
                        ticks: tick_at(pos.x),
                    });
                }
            }
            // Double-click a meter capsule: open its signature editor (Met
            // M5a). Anywhere else closes it.
            if response.double_clicked()
                && let Some(pos) = response.interact_pointer_pos()
            {
                state.meter_edit = meter_hit(pos.x);
            }
            // RMB: on a meter capsule remove the change; otherwise add a
            // named marker (U1), or a meter change with Shift held (Met M5a).
            if response.secondary_clicked()
                && let Some(pos) = response.interact_pointer_pos()
            {
                let shift = ui.input(|i| i.modifiers.shift);
                if let Some(index) = meter_hit(pos.x) {
                    actions.push(TimelineAction::RemoveMeterMarker { index });
                    if state.meter_edit == Some(index) {
                        state.meter_edit = None;
                    }
                } else {
                    let hit = p.markers.iter().enumerate().find(|(_, m)| {
                        (rect.left() + m.tick as f32 * px_per_tick - pos.x).abs() <= MARKER_GRAB
                    });
                    match hit {
                        Some((index, _)) => actions.push(TimelineAction::RemoveMarker { index }),
                        None if shift => actions.push(TimelineAction::AddMeterMarker {
                            tick: snap_bar(tick_at(pos.x)) as u32,
                        }),
                        None => actions.push(TimelineAction::AddMarker {
                            tick: snap_bar(tick_at(pos.x)) as u32,
                        }),
                    }
                }
            }

            // ---- Ghost preview of the loop drag in progress. ----
            if let Some(drag) = state.loop_drag
                && let Some(pos) = response.interact_pointer_pos()
            {
                let cur = snap_bar(tick_at(pos.x));
                let (a, b) = match drag {
                    LoopDrag::New { anchor } => {
                        if anchor <= cur { (anchor, cur) } else { (cur, anchor) }
                    }
                    LoopDrag::StartEdge => (cur, f64::from(p.loop_range.end_ticks)),
                    LoopDrag::EndEdge => (f64::from(p.loop_range.start_ticks), cur),
                };
                let ax = rect.left() + a as f32 * px_per_tick;
                let bx = rect.left() + b as f32 * px_per_tick;
                painter.rect_filled(
                    Rect::from_min_max(pos2(ax, brace_y.0), pos2(bx, brace_y.1)),
                    2.0,
                    Color32::from_rgba_premultiplied(240, 200, 70, 90),
                );
            }

            // ---- Playhead through the ruler. ----
            let ph_x = rect.left() + p.playhead_ticks * px_per_tick;
            // Reach down across the ruler→rows gap (one item spacing, the value
            // in force before the rows set their own spacing to zero), so the
            // line meets the first lane's segment instead of breaking for 4 px.
            // `ui.painter()` — not the ruler-clipped one — carries that extra
            // length.
            draw_playhead(
                ui.painter(),
                ph_x,
                rect.top(),
                rect.bottom() + ui.spacing().item_spacing.y,
                1.5,
                PLAYHEAD_COLOR,
            );

            let _ = response.on_hover_text(format!(
                "Click/drag: seek · {}+drag: set song loop · drag loop edges: reshape · right-click: add marker (on a marker: remove)",
                crate::mod_keys::mod_key_label()
            ));
        });

        // Marquee selection: every row reports the clips its lane segment
        // of the band covers; show() combines them into the selection once
        // all rows have run (M4b: the band may span several rows).
        let mut marquee_hits = Vec::new();
        // Row geometry registry for the modal ghosts (they can land on any
        // row of the same kind, so they are drawn after all rows have run).
        let mut geom: Vec<(RowKind, Rect)> = Vec::new();
        state.had_focus = false;
        state.frame_lane = None;
        let rows_top = ui.cursor().min.y;
        // Rows must butt against each other vertically: their clip lanes are
        // stacked with no gap, so the per-lane playhead segments join into
        // one continuous line through every track.
        ui.spacing_mut().item_spacing.y = 0.0;

        // MIDI rows.
        for (i, track) in midi_tracks.iter().enumerate() {
            let name = if track.name.is_empty() {
                format!("Track {}", i + 1)
            } else {
                track.name.clone()
            };
            let header = HeaderKind::Midi {
                index: i,
                name,
                raw_name: track.name.clone(),
                selected: p.selected_track == i,
            };
            let highlight = p
                .edit_target
                .and_then(|e| (e.track == i).then_some(e.clip));
            lane_row(
                ui,
                state,
                router,
                &mut actions,
                &mut marquee_hits,
                &mut geom,
                header,
                RowKind::Midi(i),
                &track.clips,
                px_per_tick,
                p.meter,
                p.sec_per_tick,
                row_h,
                content_px,
                p.playhead_ticks,
                RowColors::midi(p.selected_track == i),
                highlight,
                &|clip: &MidiClip| {
                    // F-046 D2: the data name travels with the content, so a
                    // clip that has no name of its own shows it — otherwise the
                    // only place a name ever appeared would be the pool table.
                    let data = p.midi_data.get(clip.data as usize);
                    let notes = data.map_or(0, |data| data.notes().len());
                    match data.map(|data| data.name.as_str()) {
                        Some(name) if !name.is_empty() => format!("{name} · {notes} notes"),
                        _ => format!("{notes} notes"),
                    }
                },
                &|_| None,
                &|clip: &MidiClip, painter, rect| {
                    if let Some(data) = p.midi_data.get(clip.data as usize) {
                        draw_midi_preview(painter, rect, clip.span_ticks, clip.source_offset, clip.loop_ticks, data);
                    }
                },
                &|clip: &MidiClip| {
                    p.midi_data
                        .get(clip.data as usize)
                        .map_or(1, |data| data.length_ticks)
                },
                &|clip: &MidiClip| clip.loop_ticks,
                &|clip: &MidiClip| midi_content_edges(clip, p.midi_data.get(clip.data as usize)),

                &|clip: &MidiClip| {
                    midi_tracks
                        .iter()
                        .flat_map(|track| track.clips.iter())
                        .filter(|other| other.data == clip.data)
                        .count()
                },
                p.clip_groups,
            );
        }

        // Control rows.
        if !control_tracks.is_empty() {
            ui.add_space(4.0);
            ui.weak("Control tracks (delivery endpoint = node-graph cable)");
            for (i, track) in control_tracks.iter().enumerate() {
                let header = HeaderKind::Control {
                    index: i,
                    name: if track.name.is_empty() {
                        format!("Curve {}", i + 1)
                    } else {
                        track.name.clone()
                    },
                    raw_name: track.name.clone(),
                    selected: p.selected_auto == i,
                };
                // U12: no inline editor band anymore — the curve is edited in
                // the Edit tab, and a read-only preview is drawn on each clip
                // block (same row as every other track kind).
                let highlight = None;
                lane_row(
                    ui,
                    state,
                    router,
                    &mut actions,
                    &mut marquee_hits,
                    &mut geom,
                    header,
                    RowKind::Control(i),
                    &track.clips,
                    px_per_tick,
                    p.meter,
                    p.sec_per_tick,
                    row_h,
                    content_px,
                    p.playhead_ticks,
                    RowColors::control(p.selected_auto == i),
                    highlight,
                    &|clip: &ControlClip| {
                        let data = p.curve_data.get(clip.data as usize);
                        let len = data.map_or(0, |data| data.points.len());
                        let body = if len == 0 {
                            "empty".to_string()
                        } else {
                            format!("{len} anchors")
                        };
                        match data.map(|data| data.name.as_str()) {
                            Some(name) if !name.is_empty() => format!("{name} · {body}"),
                            _ => body,
                        }
                    },
                    &|_| None,
                    &|clip: &ControlClip, painter, rect| {
                        if let Some(data) = p.curve_data.get(clip.data as usize) {
                            draw_control_preview(painter, rect, clip.span_ticks, clip.source_offset, clip.loop_ticks, data);
                        }
                    },
                    &|clip: &ControlClip| {
                        p.curve_data
                            .get(clip.data as usize)
                            .map_or(1, |data| data.length_ticks)
                    },
                    &|clip: &ControlClip| clip.loop_ticks,
                    &|clip: &ControlClip| {
                        curve_content_edges(clip, p.curve_data.get(clip.data as usize))
                    },

                    &|clip: &ControlClip| {
                        control_tracks
                            .iter()
                            .flat_map(|track| track.clips.iter())
                            .filter(|other| other.data == clip.data)
                            .count()
                    },
                    p.clip_groups,
                );
            }
        }

        // Audio rows (U6): waveform bodies, the same drag/resize/split/
        // marquee/delete gestures (Placement), and double-click on empty
        // space asking for a wav (AddAudioClip → app-side file dialog).
        if !audio_tracks.is_empty() {
            ui.add_space(4.0);
            ui.weak("Audio tracks (double-click empty space to insert a wav)");
            for (i, track) in audio_tracks.iter().enumerate() {
                let header = HeaderKind::Audio {
                    index: i,
                    name: if track.name.is_empty() {
                        format!("Audio {}", i + 1)
                    } else {
                        track.name.clone()
                    },
                    raw_name: track.name.clone(),
                    selected: p.selected_audio == i,
                };
                let highlight = None;
                let colors = RowColors::audio(p.selected_audio == i);
                // F-056: the fade ramp reads as clip ink, not as chrome.
                let fade_color = colors.clip_text.gamma_multiply(0.75);
                lane_row(
                    ui,
                    state,
                    router,
                    &mut actions,
                    &mut marquee_hits,
                    &mut geom,
                    header,
                    RowKind::Audio(i),
                    &track.clips,
                    px_per_tick,
                    p.meter,
                    p.sec_per_tick,
                    row_h,
                    content_px,
                    p.playhead_ticks,
                    colors,
                    highlight,
                    &|clip: &AudioClip| {
                        std::path::Path::new(&clip.path)
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "clip".to_string())
                    },
                    // Adapt the path-keyed lookup (TimelineParams) to the
                    // clip-keyed parameter lane_row takes. F-048: the trim
                    // window rides along so the columns show the played slice.
                    &|clip: &AudioClip| {
                        (p.waveform_of)(&clip.path)
                            .map(|data| (data, clip.source_offset, clip.source_len))
                    },
                    // F-048: audio now wears the same crop teeth as the other
                    // lane kinds — a trimmed wav reads as cropped, not as a
                    // shorter file.
                    &|clip: &AudioClip, painter: &egui::Painter, rect: Rect| {
                        // F-056: the fade ramp sits over the waveform; the
                        // handles appear on hover so idle clips stay clean.
                        let px_per_sec = f64::from(px_per_tick) / p.sec_per_tick.max(1e-9);
                        let hovered = painter
                            .ctx()
                            .pointer_hover_pos()
                            .is_some_and(|pos| rect.contains(pos));
                        for (fade_s, fade_in) in
                            [(clip.fade_in_s, true), (clip.fade_out_s, false)]
                        {
                            if fade_s <= 0.0 && !hovered {
                                continue;
                            }
                            draw_fade(
                                painter,
                                rect,
                                (fade_s * px_per_sec).max(0.0) as f32,
                                fade_in,
                                fade_color,
                                hovered,
                            );
                        }
                        let Some(data) = (p.waveform_of)(&clip.path) else {
                            draw_crop_teeth(painter, rect, clip.source_offset > 0.0, false);
                            return;
                        };
                        let rate = f64::from(data.sample_rate().max(1));
                        let file = data.frames().len() as f64 / rate;
                        draw_crop_teeth(
                            painter,
                            rect,
                            clip.source_offset > 1e-9,
                            clip.source_offset + clip.source_len < file - 1e-9,
                        );
                    },
                    &|clip: &AudioClip| clip.span(p.sec_per_tick),
                    &|_: &AudioClip| None,
                    &|_: &AudioClip| Vec::new(),

                    &|_: &AudioClip| 1,
                    p.clip_groups,
                );
            }
        }

        // Record this frame's row area for the next frame's navigation
        // input (see the wheel/pan block before the ScrollArea): the union
        // of the header column and every lane, plus the scroll viewport
        // origin for the zoom-anchor math.
        let rows_frame = geom.first().map(|(_, first)| {
            let left = first.left() - HEADER_WIDTH;
            let right = geom
                .iter()
                .map(|(_, r)| r.right())
                .fold(first.right(), f32::max);
            Rect::from_min_max(pos2(left, rows_top), pos2(right, ui.cursor().min.y))
        });
        state.rows_rect = rows_frame;
        // The rows have all run: remember this frame's first lane id as the
        // keyboard anchor for the panel-wide surface registered at the top of
        // the next frame (see the `register_keyboard` call there). `or` keeps
        // the previous anchor if a frame somehow laid out no rows.
        state.lane_anchor = state.frame_lane.or(state.lane_anchor);
        if rows_frame.is_some() {
            state.rows_viewport = Some(ui.clip_rect());
        }

        // ---- Track reorder (header grab handle). The target is the
        // insertion row the pointer hovers among the dragged lane's rows; the
        // drop (primary release anywhere — the drag follows the pointer across
        // rows) lands as one action. The insert indicator is drawn over the
        // rows so the target is visible while dragging. ----
        if let Some(from) = state.reorder
            && let Some(frame) = rows_frame
        {
            let lane = from.lane();
            let lane_rows: Vec<Rect> = geom
                .iter()
                .filter_map(|(r, rect)| (r.lane() == lane).then_some(*rect))
                .collect();
            let ptr = ui.ctx().pointer_hover_pos();
            let mut drop: Option<usize> = None;
            if let Some(ptr) = ptr
                && let Some((to, y)) = reorder_target(ptr.y, &lane_rows)
            {
                drop = Some(to);
                ui.painter().line_segment(
                    [pos2(frame.left(), y), pos2(frame.right(), y)],
                    Stroke::new(2.0, SELECTED),
                );
            }
            if ui.ctx().input(|i| i.pointer.primary_released()) {
                state.reorder = None;
                if let Some(to) = drop
                    && to != from.track()
                    && to != from.track() + 1
                {
                    actions.push(TimelineAction::ReorderTrack {
                        lane,
                        from: from.track(),
                        to,
                    });
                }
            }
        }

        // Fold the rows' marquee reports into the selection: replace with
        // the band's hits, or union with what was selected when it started.
        // An ending band folds this final frame first, then clears below.
        if let Some(m) = &state.marquee {
            let mut selection = if m.additive {
                state.selection.clone()
            } else {
                Vec::new()
            };
            for (row, hits) in &marquee_hits {
                let lane = row.lane();
    let track = row.track();
                for clip in hits {
                    let sel = ClipSel {
                        lane,
                        track,
                        clip: *clip,
                    };
                    if !selection.contains(&sel) {
                        selection.push(sel);
                    }
                }
            }
            state.selection = selection;
        }
        if state.marquee_ending {
            state.marquee = None;
            state.marquee_ending = false;
        }

        // Modal transforms stay on whole bars (snap spec S7) and take their step
        // from the segment holding the earliest selected clip, so G / T on a
        // 6/8 section moves whole 6/8 bars.
        // F-045 D12: the modal transforms step by the timeline's snap grid,
        // taken from the meter segment holding the earliest selected clip, so
        // G / T / Shift+T agree with what an edge drag would do. Ctrl is
        // deliberately ignored here (snap.md S7 — a modal that changed step
        // mid-gesture would be unreadable).
        let modal_anchor = state.modal.as_ref().and_then(|m| {
            m.origin
                .iter()
                .filter_map(|sel| {
                    clip_geometry(
                        midi_tracks,
                        control_tracks,
                        audio_tracks,
                        p.sec_per_tick,
                        *sel,
                    )
                    .map(|(start, _)| start)
                })
                .min()
        });
        let modal_snap = Snap::musical(state.snap_grid);
        let anchor = modal_anchor.unwrap_or(0);
        let step_ticks = modal_snap
            .width_at(p.meter, anchor)
            .clamp(1, i64::from(u32::MAX)) as u32;
        // The structural floor is one beat even when the grid is finer
        // (F-045 D10) — Step may position, but it may not shrink a clip below
        // a beat.
        let floor_ticks = p.meter.ticks_per_beat_at(anchor).max(1);
        let px_per_step = (px_per_tick * step_ticks as f32).max(0.001);

        // Modal transform (M4b.3): finalize on the confirming click, cancel
        // on RMB, otherwise draw the ghosts (they may land on any row of
        // the same kind, so they go through the geometry registry).
        // Refusal reasons are collected into a message and flushed after
        // the block — `state.modal` is still borrowed inside it.
        let mut refused_msg: Option<String> = None;
        if state.modal.is_some() {
            // Tile may have been armed without a pointer (holding Alt drops
            // the cursor on Windows); latch the grab on the first valid one
            // so the period starts moving from where the user actually is.
            if let (Some(m), Some(hover)) =
                (state.modal.as_mut(), ui.ctx().pointer_hover_pos())
                && !m.grab.x.is_finite()
            {
                m.grab = hover;
            }
            // The modal owns the whole input while it runs: the confirming
            // / cancelling click lands ANYWHERE (Blender semantics — the
            // pointer has usually travelled past the lane, e.g. past the
            // content edge, by the time the user clicks). This is the
            // global click, not a lane response.
            let (lmb, rmb) = ui.ctx().input(|i| {
                (
                    i.pointer.button_clicked(egui::PointerButton::Primary),
                    i.pointer.button_clicked(egui::PointerButton::Secondary),
                )
            });
            if lmb {
                state.modal_confirm = true;
            }
            if rmb {
                state.modal_cancel = true;
            }
            let ptr = ui.ctx().pointer_hover_pos();
            if state.modal_cancel || state.modal_confirm {
                if state.modal_confirm
                    && let Some(m) = &state.modal {
                        match m.kind {
                            ModalKind::Grab { .. } | ModalKind::Duplicate { .. } => {
                                if let Some(moves) = grab_targets(
                                    m,
                                    ptr,
                                    px_per_step,
                                    step_ticks,
                                    row_h,
                                    midi_tracks.len(),
                                    control_tracks.len(),
                                    audio_tracks.len(),
                                    midi_tracks,
                                    control_tracks,
                                    audio_tracks,
                                    p.sec_per_tick,
                                ) {
                                    let targets: Vec<_> = moves
                                        .into_iter()
                                        .filter_map(|mv| {
                                            let (_, span) = clip_geometry(
                                                midi_tracks,
                                                control_tracks,
                                                audio_tracks,
                                                p.sec_per_tick,
                                                mv.from,
                                            )?;
                                            Some((
                                                mv.from,
                                                (mv.start_ticks, span),
                                                mv.to_track,
                                                mv.from.lane,
                                            ))
                                        })
                                        .collect();
                                    let (kept, refused) = filter_covered(
                                        targets,
                                        midi_tracks,
                                        control_tracks,
                                        audio_tracks,
                                        p.sec_per_tick,
                                    );
                                    if refused > 0 {
                                        refused_msg = Some(format!(
                                            "{refused} clip(s) held: target fully covers an existing clip"
                                        ));
                                    }
                                    match m.kind {
                                        ModalKind::Duplicate { .. } => {
                                            if !kept.is_empty() {
                                                let dups: Vec<ClipDup> = kept
                                                    .into_iter()
                                                    .map(|(from, (start_ticks, _), to_track, _)| {
                                                        ClipDup {
                                                            from,
                                                            to_track,
                                                            start_ticks,
                                                        }
                                                    })
                                                    .collect();
                                                if state.duplicate_shared {
                                                    actions.push(
                                                        TimelineAction::DuplicateClipsBatch {
                                                            dups,
                                                        },
                                                    );
                                                } else {
                                                    actions.push(
                                                        TimelineAction::DuplicateClipsWithNewData {
                                                            dups,
                                                        },
                                                    );
                                                }
                                            }
                                        }
                                        _ => {
                                            if !kept.is_empty() {
                                                actions.push(TimelineAction::MoveClipsBatch {
                                                    moves: kept
                                                        .into_iter()
                                                        .map(|(from, (start_ticks, _), to_track, _)| {
                                                            ClipMove { from, to_track, start_ticks }
                                                        })
                                                        .collect(),
                                                });
                                            }
                                        }
                                    }
                                }
                            }
                            ModalKind::Stretch { .. } => {
                                if let Some(spans) = stretch_targets(
                                    m,
                                    ptr,
                                    px_per_step,
                                    step_ticks,
                                    floor_ticks,
                                    midi_tracks,
                                    control_tracks,
                                    audio_tracks,
                                    p.sec_per_tick,
                                ) {
                                    let targets: Vec<_> = spans
                                        .iter()
                                        .map(|e| {
                                            (
                                                e.sel,
                                                (e.start_ticks, e.span_ticks),
                                                e.sel.track,
                                                e.sel.lane,
                                            )
                                        })
                                        .collect();
                                    let (kept, refused) = filter_covered(
                                        targets,
                                        midi_tracks,
                                        control_tracks,
                                        audio_tracks,
                                        p.sec_per_tick,
                                    );
                                    if refused > 0 {
                                        refused_msg = Some(format!(
                                            "{refused} clip(s) held: target fully covers an existing clip"
                                        ));
                                    }
                                    if !kept.is_empty() {
                                        actions.push(TimelineAction::StretchClipsBatch {
                                            spans: kept
                                                .into_iter()
                                                .map(|(sel, (start_ticks, span_ticks), _, _)| {
                                                    ClipSpanEdit { sel, start_ticks, span_ticks }
                                                })
                                                .collect(),
                                        });
                                    }
                                }
                            }
                            ModalKind::Tile => {
                                if let Some(tiles) = tile_targets(
                                    m,
                                    ptr,
                                    px_per_step,
                                    step_ticks,
                                    midi_tracks,
                                    control_tracks,
                                    p.sec_per_tick,
                                ) && !tiles.is_empty()
                                {
                                    actions.push(TimelineAction::TileClipsBatch { tiles });
                                }
                            }
                        }
                    }
                state.modal = None;
                state.modal_confirm = false;
                state.modal_cancel = false;
            } else if let Some(m) = &state.modal {
                // Ghost preview: solid blocks at each target (alpha 170),
                // over dimmed originals (the rows already drew them dim).
                let targets = match m.kind {
                    ModalKind::Grab { .. } | ModalKind::Duplicate { .. } => grab_targets(
                        m,
                        ptr,
                        px_per_step,
                        step_ticks,
                        row_h,
                        midi_tracks.len(),
                        control_tracks.len(),
                        audio_tracks.len(),
                        midi_tracks,
                        control_tracks,
                        audio_tracks,
                        p.sec_per_tick,
                    )
                    .map(|ms| {
                        ms.into_iter()
                            .filter_map(|mv| {
                                let (_, span) = clip_geometry(
                                    midi_tracks,
                                    control_tracks,
                                    audio_tracks,
                                    p.sec_per_tick,
                                    mv.from,
                                )?;
                                Some((mv.from.lane, mv.to_track, mv.start_ticks, span, None))
                            })
                            .collect::<Vec<_>>()
                    }),
                    ModalKind::Stretch { .. } => stretch_targets(
                        m,
                        ptr,
                        px_per_step,
                        step_ticks,
                        floor_ticks,
                        midi_tracks,
                        control_tracks,
                        audio_tracks,
                        p.sec_per_tick,
                    )
                    .map(|es| {
                        es.into_iter()
                            .map(|e| {
                                (e.sel.lane, e.sel.track, e.start_ticks, e.span_ticks, None)
                            })
                            .collect::<Vec<_>>()
                    }),
                    ModalKind::Tile => tile_targets(
                        m,
                        ptr,
                        px_per_step,
                        step_ticks,
                        midi_tracks,
                        control_tracks,
                        p.sec_per_tick,
                    )
                    .map(|tiles| {
                        tiles
                            .into_iter()
                            .filter_map(|t| {
                                let (start, _) = clip_geometry(
                                    midi_tracks,
                                    control_tracks,
                                    audio_tracks,
                                    p.sec_per_tick,
                                    t.sel,
                                )?;
                                Some((
                                    t.sel.lane,
                                    t.sel.track,
                                    start,
                                    t.span_ticks.saturating_mul(t.count),
                                    Some(t.span_ticks),
                                ))
                            })
                            .collect::<Vec<_>>()
                    }),
                };
                if let Some(targets) = targets {
                    for (lane_kind, track, start, span, period) in targets {
                        let Some((_, lane_rect)) = geom
                            .iter()
                            .find(|(row, _)| row.key() == (lane_kind.row_code(), track))
                        else {
                            continue;
                        };
                        let x0 = lane_rect.left() + start as f32 * px_per_tick;
                        let x1 = lane_rect.left() + (start + span) as f32 * px_per_tick;
                        let rect = Rect::from_min_max(
                            pos2(x0 + 1.0, lane_rect.top() + 2.0),
                            pos2(x1 - 1.0, lane_rect.bottom() - 2.0),
                        );
                        let ghost = match lane_kind {
                            TimelineLane::Midi => {
                                Color32::from_rgba_unmultiplied(140, 180, 240, 170)
                            }
                            TimelineLane::Control => {
                                Color32::from_rgba_unmultiplied(235, 195, 130, 170)
                            }
                            TimelineLane::Audio => {
                                Color32::from_rgba_unmultiplied(215, 190, 130, 170)
                            }
                        };
                        let painter = ui.painter_at(*lane_rect);
                        painter.rect_filled(rect, 3.0, ghost);
                        if let Some(period) = period {
                            if period < span {
                                let seam_color = ghost.gamma_multiply(0.8);
                                draw_tile_seams(&painter, rect, period, px_per_tick, seam_color);
                            }
                            // Always show the target repeat count: opening the modal must
                            // give immediate feedback even before the pointer
                            // moves. Sub-bar periods make a "N bar" label
                            // misleading, so only ×M shows.
                            let repeats = span.div_ceil(period.max(1));
                            painter.text(
                                rect.center(),
                                Align2::CENTER_CENTER,
                                format!("×{repeats}"),
                                FontId::proportional(11.0),
                                Color32::WHITE,
                            );
                        }
                    }
                }
            }
        }
        if let Some(msg) = refused_msg {
            state.set_status(msg);
        }
    });
    // W3b: expand the selection to every member of the groups it touches — a
    // click on one grouped clip therefore moves / copies / deletes the whole
    // group. `Alt`-picked selections opt out until the next plain pick, and
    // the expansion is idempotent, so running it every frame is harmless.
    if !state.break_group && !state.selection.is_empty() {
        let expanded =
            expand_group_selection(midi_tracks, control_tracks, audio_tracks, &state.selection);
        if expanded != state.selection {
            state.selection = expanded;
        }
    }
    // F-046 D6/D7: the clip context menu, drawn last so its items see the
    // click before anything below the pointer does.
    if let Some(pos) = state.clip_menu {
        draw_clip_menu(
            ui.ctx(),
            state,
            pos,
            midi_tracks,
            control_tracks,
            audio_tracks,
            p.midi_data,
            p.curve_data,
            &mut actions,
        );
    }
    // One-shot: the reveal request is spent once the rows have been laid out.
    state.scroll_to_selection = false;
    actions
}

/// W3c: every clip in the arrangement, in table order (MIDI → control →
/// audio, by track then clip). Empty tracks contribute nothing, so the
/// result doubles as the "did anything get selected?" count.
pub(crate) fn all_clips(
    midi: &[MidiTrack],
    control: &[ControlTrack],
    audio: &[AudioTrack],
) -> Vec<ClipSel> {
    let mut out = Vec::new();
    for (track, data) in midi.iter().enumerate() {
        for clip in 0..data.clips.len() {
            out.push(ClipSel {
                lane: TimelineLane::Midi,
                track,
                clip,
            });
        }
    }
    for (track, data) in control.iter().enumerate() {
        for clip in 0..data.clips.len() {
            out.push(ClipSel {
                lane: TimelineLane::Control,
                track,
                clip,
            });
        }
    }
    for (track, data) in audio.iter().enumerate() {
        for clip in 0..data.clips.len() {
            out.push(ClipSel {
                lane: TimelineLane::Audio,
                track,
                clip,
            });
        }
    }
    out
}

/// W3b: every clip that shares a group with any selected clip, in table
/// order. Groups are cross-track and cross-lane by design, so the result can
/// mix MIDI / control / audio entries. Selections without grouped clips are
/// returned unchanged.
pub(crate) fn expand_group_selection(
    midi: &[MidiTrack],
    control: &[ControlTrack],
    audio: &[AudioTrack],
    selection: &[ClipSel],
) -> Vec<ClipSel> {
    let group_of = |sel: &ClipSel| -> Option<u32> {
        match sel.lane {
            TimelineLane::Midi => midi
                .get(sel.track)
                .and_then(|track| track.clips.get(sel.clip))
                .and_then(Placement::group),
            TimelineLane::Control => control
                .get(sel.track)
                .and_then(|track| track.clips.get(sel.clip))
                .and_then(Placement::group),
            TimelineLane::Audio => audio
                .get(sel.track)
                .and_then(|track| track.clips.get(sel.clip))
                .and_then(Placement::group),
        }
    };
    let mut groups: Vec<u32> = Vec::new();
    for sel in selection {
        if let Some(id) = group_of(sel)
            && !groups.contains(&id)
        {
            groups.push(id);
        }
    }
    if groups.is_empty() {
        return selection.to_vec();
    }
    let mut out = selection.to_vec();
    let mut add = |lane: TimelineLane, track: usize, clip: usize, group: Option<u32>| {
        if group.is_some_and(|id| groups.contains(&id)) {
            let sel = ClipSel { lane, track, clip };
            if !out.contains(&sel) {
                out.push(sel);
            }
        }
    };
    for (ti, track) in midi.iter().enumerate() {
        for (ci, clip) in track.clips.iter().enumerate() {
            add(TimelineLane::Midi, ti, ci, clip.group());
        }
    }
    for (ti, track) in control.iter().enumerate() {
        for (ci, clip) in track.clips.iter().enumerate() {
            add(TimelineLane::Control, ti, ci, clip.group());
        }
    }
    for (ti, track) in audio.iter().enumerate() {
        for (ci, clip) in track.clips.iter().enumerate() {
            add(TimelineLane::Audio, ti, ci, clip.group());
        }
    }
    out
}

/// F-046 D6/D7: the clip context menu.
///
/// It lives at the view level rather than in `lane_row` because its items act
/// on the **selection**, which can span tracks and lane kinds — a row only
/// knows its own track. Availability follows D8: mute always, grouping from
/// two clips, link for two or more clips of one non-audio lane, unlink when
/// any of them still shares its data, delete always.
#[allow(clippy::too_many_arguments)]
fn draw_clip_menu(
    ctx: &egui::Context,
    state: &mut TimelineState,
    pos: Pos2,
    midi: &[MidiTrack],
    control: &[ControlTrack],
    audio: &[AudioTrack],
    midi_data: &[MidiData],
    curve_data: &[CurveData],
    actions: &mut Vec<TimelineAction>,
) {
    let selection = state.selection.clone();
    if selection.is_empty() {
        state.clip_menu = None;
        return;
    }
    // Mute / group / data lookups over the three lane tables.
    let muted = |sel: &ClipSel| -> bool {
        match sel.lane {
            TimelineLane::Midi => midi
                .get(sel.track)
                .and_then(|t| t.clips.get(sel.clip))
                .is_some_and(|c| c.muted),
            TimelineLane::Control => control
                .get(sel.track)
                .and_then(|t| t.clips.get(sel.clip))
                .is_some_and(|c| c.muted),
            TimelineLane::Audio => audio
                .get(sel.track)
                .and_then(|t| t.clips.get(sel.clip))
                .is_some_and(|c| c.muted),
        }
    };
    let grouped = |sel: &ClipSel| -> bool {
        match sel.lane {
            TimelineLane::Midi => midi
                .get(sel.track)
                .and_then(|t| t.clips.get(sel.clip))
                .is_some_and(|c| c.group.is_some()),
            TimelineLane::Control => control
                .get(sel.track)
                .and_then(|t| t.clips.get(sel.clip))
                .is_some_and(|c| c.group.is_some()),
            TimelineLane::Audio => audio
                .get(sel.track)
                .and_then(|t| t.clips.get(sel.clip))
                .is_some_and(|c| c.group.is_some()),
        }
    };
    let data_of = |sel: &ClipSel| -> Option<(DataKind, u32)> {
        match sel.lane {
            TimelineLane::Midi => midi
                .get(sel.track)
                .and_then(|t| t.clips.get(sel.clip))
                .map(|c| (DataKind::Midi, c.data)),
            TimelineLane::Control => control
                .get(sel.track)
                .and_then(|t| t.clips.get(sel.clip))
                .map(|c| (DataKind::Curve, c.data)),
            TimelineLane::Audio => None,
        }
    };

    let all_muted = selection.iter().all(muted);
    let any_grouped = selection.iter().any(grouped);
    let same_lane = selection.iter().all(|sel| sel.lane == selection[0].lane);
    let linkable = selection.len() >= 2 && same_lane && selection[0].lane != TimelineLane::Audio;
    let mut midi_refs = vec![0usize; midi_data.len()];
    for track in midi {
        for clip in &track.clips {
            if let Some(slot) = midi_refs.get_mut(clip.data as usize) {
                *slot += 1;
            }
        }
    }
    let mut curve_refs = vec![0usize; curve_data.len()];
    for track in control {
        for clip in &track.clips {
            if let Some(slot) = curve_refs.get_mut(clip.data as usize) {
                *slot += 1;
            }
        }
    }
    let unlinkable = selection.iter().any(|sel| match data_of(sel) {
        Some((DataKind::Midi, index)) => midi_refs.get(index as usize).copied().unwrap_or(0) > 1,
        Some((DataKind::Curve, index)) => curve_refs.get(index as usize).copied().unwrap_or(0) > 1,
        None => false,
    });
    let mut close = false;
    let area = egui::Area::new(egui::Id::unique("glitcherz_clip_menu"))
        .order(egui::Order::Foreground)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            egui::Frame::menu(ui.style()).show(ui, |ui| {
                ui.set_min_width(190.0);
                if ui
                    .button(if all_muted { "Unmute" } else { "Mute" })
                    .clicked()
                {
                    actions.push(TimelineAction::SetClipMuted {
                        clips: selection.clone(),
                        muted: !all_muted,
                    });
                    close = true;
                }
                ui.separator();
                if ui
                    .add_enabled(selection.len() >= 2, egui::Button::new("Group Clips"))
                    .clicked()
                {
                    actions.push(TimelineAction::GroupClips {
                        clips: selection.clone(),
                    });
                    close = true;
                }
                if ui
                    .add_enabled(any_grouped, egui::Button::new("Ungroup"))
                    .clicked()
                {
                    actions.push(TimelineAction::UngroupClips {
                        clips: selection.clone(),
                    });
                    close = true;
                }
                ui.separator();
                if ui
                    .add_enabled(linkable, egui::Button::new("Link Data"))
                    .on_hover_text("Point every selected clip at the first one's data")
                    .clicked()
                {
                    actions.push(TimelineAction::LinkClipData {
                        clips: selection.clone(),
                    });
                    close = true;
                }
                if ui
                    .add_enabled(unlinkable, egui::Button::new("Unlink Data"))
                    .on_hover_text("Give every selected clip its own copy of the data")
                    .clicked()
                {
                    actions.push(TimelineAction::UnlinkClipData {
                        clips: selection.clone(),
                    });
                    close = true;
                }
                if ui
                    .button("Properties")
                    .on_hover_text("Open the clip/panel with this clip's properties")
                    .clicked()
                {
                    actions.push(TimelineAction::ShowClipPanel);
                    close = true;
                }
                ui.separator();
                // D12: Lock/Unlock goes here when it exists — additive field,
                // no version bump, so only the items above move.
                if ui
                    .add(egui::Button::new("Delete").shortcut_text("Del / ⌫"))
                    .clicked()
                {
                    actions.push(TimelineAction::RemoveClipsBatch {
                        clips: selection.clone(),
                    });
                    close = true;
                }
            });
        });
    // Clicking outside dismisses. Primary only: the right-click that opened
    // the menu is itself a click, and would close it in its first frame.
    let clicked_outside = ctx.input(|i| i.pointer.primary_clicked())
        && !ctx
            .pointer_latest_pos()
            .is_some_and(|p| area.response.rect.contains(p));
    if close || clicked_outside {
        state.clip_menu = None;
    }
}

/// Draws one audio clip's waveform body (U6 D6): min/max peak columns
/// spread across the clip rect.
///
/// F-048: the peaks cover the whole **file**, the clip rect covers the
/// **trim window** — the columns are mapped through `source_offset` /
/// `source_len` instead of stretching the entire file into the block. Before
/// this the preview slid with the edge while playback read the window, so a
/// trimmed clip looked like the wav had been squeezed rather than cropped.
fn draw_waveform(
    painter: &egui::Painter,
    rect: Rect,
    data: &glitcherz_engine::SampleData,
    source_offset: f64,
    source_len: f64,
    color: Color32,
) {
    let peaks = data.peaks();
    if peaks.is_empty() || rect.width() < 2.0 {
        return;
    }
    let rate = f64::from(data.sample_rate().max(1));
    let file_secs = data.frames().len() as f64 / rate;
    if file_secs <= 0.0 || source_len <= 0.0 {
        return;
    }
    let mid = rect.center().y;
    let half = (rect.height() / 2.0).max(2.0);
    let columns = (rect.width() / 1.5).floor().max(1.0) as usize;
    let stroke = Stroke::new(1.0, color);
    for column in 0..columns {
        // The column's **window** seconds, then the file frames they map to.
        // Ticks outside the file (a window dragged past the tail) simply do
        // not draw, so the block keeps its blank right edge.
        let t0 = source_offset + source_len * column as f64 / columns as f64;
        let t1 = source_offset + source_len * (column + 1) as f64 / columns as f64;
        let (a, b) = (t0.max(0.0), t1.min(file_secs));
        if b <= a {
            continue;
        }
        let from = (a / file_secs * peaks.len() as f64).floor() as usize;
        let to = ((b / file_secs * peaks.len() as f64).ceil() as usize)
            .max(from + 1)
            .min(peaks.len());
        let mut lo = f32::INFINITY;
        let mut hi = f32::NEG_INFINITY;
        for &(p_min, p_max) in &peaks[from..to] {
            lo = lo.min(p_min);
            hi = hi.max(p_max);
        }
        if lo > hi {
            continue;
        }
        // Centre the stroke on the part of the column that has content.
        let left = f64::from(rect.left());
        let width = f64::from(rect.width());
        let x0 = left + (a - source_offset) / source_len * width;
        let x1 = left + (b - source_offset) / source_len * width;
        let x = ((x0 + x1) * 0.5) as f32;
        let y0 = mid - hi.clamp(-1.0, 1.0) * half;
        let y1 = mid - lo.clamp(-1.0, 1.0) * half;
        let (y0, y1) = (y0.min(y1), y0.max(y1).max(y0 + 1.0));
        painter.line_segment([pos2(x, y0), pos2(x, y1)], stroke);
    }
}

/// A chip in a row header (the track-name cell or its ×), hand-painted at a
/// **fixed** footprint.
///
/// `egui::Button` sizes itself to its caption (`add_sized` is a minimum, not a
/// maximum), so a long track name ("sidestick01") widened its cell and the ×
/// rendered 31 px wide against an 18 px budget. Either way the lane started
/// right of the ruler's lane — the grid no longer lined up with the bar numbers
/// and the playhead broke in two at the ruler boundary. Allocating the cell at
/// exactly `size` and truncating the caption keeps every lane starting at the
/// same x as the ruler.
fn header_chip(
    ui: &mut egui::Ui,
    label: &str,
    size: Vec2,
    font_size: f32,
    fill: Option<Color32>,
    hover_text: &str,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let visuals = ui.visuals();
    let radius = visuals.widgets.inactive.corner_radius;
    let fill = fill.unwrap_or(visuals.widgets.inactive.weak_bg_fill);
    let text = visuals.text_color();
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, radius, fill);
    painter.rect_stroke(
        rect,
        radius,
        visuals.widgets.inactive.bg_stroke,
        StrokeKind::Inside,
    );
    if resp.hovered() {
        // One hover treatment for a plain and for a selected (tinted) chip.
        painter.rect_filled(rect, radius, Color32::from_white_alpha(14));
    }
    // Inset by the button padding the native button would have used, so the
    // caption keeps its old inset and truncates before the cell edge; centred
    // like the button's own caption, so short labels look unchanged.
    let pad = ui.spacing().button_padding;
    let inner = rect.shrink2(Vec2::new(pad.x, pad.y));
    let mut job = egui::text::LayoutJob::simple_singleline(
        label.to_owned(),
        FontId::proportional(font_size),
        text,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(inner.width().max(1.0));
    let galley = painter.layout_job(job);
    painter.galley(
        Pos2::new(
            inner.center().x - galley.size().x * 0.5,
            inner.center().y - galley.size().y * 0.5,
        ),
        galley,
        text,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(hover_text.to_owned())
}

/// A row header's name cell: the name button, or — once a right-click opened
/// the inline rename editor — a same-size singleline field (so opening it
/// never re-lays-out the row). Enter or a click elsewhere commits through
/// [`TimelineAction::RenameTrack`], Esc cancels, and an empty draft clears the
/// custom name back to `default_label` ("Track 3", "Curve 1", …).
#[allow(clippy::too_many_arguments)]
fn track_header_cell(
    ui: &mut egui::Ui,
    state: &mut TimelineState,
    actions: &mut Vec<TimelineAction>,
    lane: TimelineLane,
    index: usize,
    name: &str,
    raw_name: String,
    width: f32,
    height: f32,
    selected_fill: Option<Color32>,
    select_action: TimelineAction,
    default_label: &str,
) {
    if state
        .rename
        .as_ref()
        .is_some_and(|(l, i, _)| *l == lane && *i == index)
    {
        let mut cancel = false;
        let mut commit = false;
        if let Some((_, _, draft)) = state.rename.as_mut() {
            let resp = ui.add_sized(
                [width, height],
                egui::TextEdit::singleline(draft)
                    .font(egui::TextStyle::Small)
                    .hint_text(default_label.to_owned()),
            );
            if std::mem::take(&mut state.rename_focus) {
                resp.request_focus();
            }
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                cancel = true;
            } else if resp.lost_focus() {
                actions.push(TimelineAction::RenameTrack {
                    lane,
                    track: index,
                    name: draft.trim().to_owned(),
                });
                commit = true;
            }
        }
        if cancel || commit {
            state.rename = None;
        }
    } else {
        // F-063: the × delete button shares the header footprint with the
        // name cell — the column must keep matching the ruler's left spacer,
        // so the name cell narrows by the button plus one gap (the rename
        // editor above keeps the full width; its frame has no × beside it).
        // The cell budget is `name_w + gap + DEL_W + DEL_CLEARANCE` and the
        // lane follows one more gap, which is exactly the ruler's
        // `HEADER_WIDTH + gap` — but only because **both** chips are
        // hand-painted at their exact size. A native `egui::Button` sizes
        // itself to its caption (`add_sized` is a minimum, not a maximum), so
        // the × alone rendered 31 px wide against a 18 px budget and pushed
        // every lane ~5 px right of the ruler: the lane grid no longer lined
        // up with the bar numbers and the playhead broke in two at the ruler.
        // The × also ends a further `DEL_CLEARANCE` before the lane: egui
        // grows a widget's interact rect by the interact radius, and the
        // precise (smaller) hit box wins — without the clearance the ×'s hot
        // zone bled into the lane's first pixels and a click meant to select
        // the clip deleted the track instead.
        const DEL_W: f32 = 18.0;
        const DEL_CLEARANCE: f32 = 8.0;
        let gap = ui.spacing().item_spacing.x;
        let name_w = (width - DEL_W - gap - DEL_CLEARANCE).max(30.0);
        let resp = header_chip(
            ui,
            name,
            Vec2::new(name_w, height),
            11.0,
            selected_fill,
            "Right-click to rename this track",
        );
        if resp.clicked() {
            actions.push(select_action);
        }
        if resp.secondary_clicked() {
            state.rename = Some((lane, index, raw_name));
            state.rename_focus = true;
        }
        if header_chip(
            ui,
            "×",
            Vec2::new(DEL_W, height),
            12.0,
            None,
            "Delete this track (clips on it are removed)",
        )
        .clicked()
        {
            actions.push(TimelineAction::RemoveTrack { lane, track: index });
        }
        ui.add_space(DEL_CLEARANCE);
    }
}

/// One row: header cell + clip lane (grid, clips, playhead, interactions).
#[allow(clippy::too_many_arguments)]
/// F-041 M9: applies a clip click to the selection.
///
/// A plain click selects (or keeps a multi-selection if the clip is already
/// in it); `Ctrl` toggles; `Shift` selects the same-track span between the
/// anchor and the clicked clip, ordered by start tick. A cross-track `Shift`
/// falls back to a single clip.
fn select_clip_click<T: Placement>(
    state: &mut TimelineState,
    clips: &[T],
    lane: TimelineLane,
    track: usize,
    index: usize,
    shift: bool,
    ctrl: bool,
    alt: bool,
) {
    state.break_group = alt;
    let sel = ClipSel {
        lane,
        track,
        clip: index,
    };

    if shift && !ctrl {
        let anchor = state
            .selection_anchor
            .filter(|anchor| anchor.lane == lane && anchor.track == track);
        let Some(anchor) = anchor else {
            state.selection = vec![sel];
            state.selection_anchor = Some(sel);
            return;
        };
        let mut order: Vec<usize> = (0..clips.len()).collect();
        order.sort_by_key(|&clip| clips[clip].start());
        let from = order.iter().position(|&clip| clip == anchor.clip);
        let to = order.iter().position(|&clip| clip == index);
        if let (Some(from), Some(to)) = (from, to) {
            let (lo, hi) = if from <= to { (from, to) } else { (to, from) };
            state.selection = order[lo..=hi]
                .iter()
                .map(|&clip| ClipSel { lane, track, clip })
                .collect();
            return;
        }
        state.selection = vec![sel];
        state.selection_anchor = Some(sel);
        return;
    }

    if ctrl {
        if let Some(at) = state.selection.iter().position(|other| *other == sel) {
            state.selection.remove(at);
        } else {
            state.selection.push(sel);
        }
        state.selection_anchor = Some(sel);
        return;
    }

    if !state.selection.contains(&sel) {
        state.selection = vec![sel];
    }
    state.selection_anchor = Some(sel);
}

/// Waveform source for a clip body: decoded samples plus the clip's trim
/// window (start, length) in seconds. `source_offset` / `source_len` pick the
/// slice of the file the preview draws (F-048).
type WaveformSource = (std::sync::Arc<glitcherz_engine::SampleData>, f64, f64);

#[allow(clippy::too_many_arguments)]
fn lane_row<T: Placement>(
    parent: &mut egui::Ui,
    state: &mut TimelineState,
    router: &mut crate::focus::FocusRouter,
    actions: &mut Vec<TimelineAction>,
    marquee_hits: &mut Vec<(RowKind, Vec<usize>)>,
    geom: &mut Vec<(RowKind, Rect)>,
    header: HeaderKind,
    row: RowKind,
    clips: &[T],
    px_per_tick: f32,
    meter: &MeterMap,
    sec_per_tick: f64,
    row_h: f32,
    content_px: f32,
    playhead_ticks: f32,
    colors: RowColors,
    highlight: Option<usize>,
    clip_label: &dyn Fn(&T) -> String,
    // Waveform source for the clip bodies (U6): `Some` renders peaks
    // columns instead of the flat fill. The window `(offset, length)` is in
    // seconds — F-048 draws only the trimmed slice of the file.
    // MIDI/control rows pass `&|_| None`.
    waveform_of: &dyn Fn(&T) -> Option<WaveformSource>,
    // Optional per-clip body decoration drawn over the clip block (U12: the
    // read-only control curve preview). MIDI/audio rows pass a no-op.
    clip_body: &dyn Fn(&T, &egui::Painter, Rect),
    // F-041: the clip's content length (MIDI / control read the shared pool,
    // audio reports its own span).
    content_len: &dyn Fn(&T) -> u32,
    // F-041 M10: the clip's explicit loop period, if any.
    content_loop: &dyn Fn(&T) -> Option<u32>,
    // F-045 D5: the clip's content boundaries in arrangement ticks (note
    // on/off for MIDI, anchor ticks for a curve) — the magnet targets for the
    // edge drags. Audio passes a no-op: it has no note-level content.
    content_edges: &dyn Fn(&T) -> Vec<u32>,
    // F-041: how many clips reference the same content (1 = private).
    data_refs: &dyn Fn(&T) -> usize,
    // W3b: group table for the colour stripe + name tag.
    clip_groups: &[ClipGroup],
) {
    // F-045: Ctrl is the temporary tick override; otherwise the grid comes
    // from the toolbar choice (Bar / Beat / Step, default Beat). Both are
    // absolute-time snaps — `Snap::at` resolves a musical grid's width from
    // the segment the pointer is in, so a drag across a meter change switches
    // basis at the boundary.
    let snap = if parent.ctx().input(crate::mod_keys::mod1_held) {
        Snap::OFF
    } else {
        Snap::musical(state.snap_grid)
    };
    // The row's widget ids must be STABLE. The lane is the keyboard focus
    // carrier, and egui auto ids are positional: anything above the rows
    // appearing or disappearing (the focus chip, the knife / modal hints,
    // the status message — all drawn after the rows were show()'d this
    // way) shifts every row's id, so the focused lane "disappears" and the
    // focus stays parked on a phantom id forever (egui's dead-man switch
    // grants one frame of grace, which only hides the problem for a frame:
    // `has_focus` reports false, so every focus-gated key is dead and the
    // "no keyboard focus" chip comes back no matter how often you click).
    // `push_id` cannot help (it salts the parent id but still mixes in the
    // positional counter); `UiBuilder::id` gives the row an id that is
    // independent of everything drawn above it.
    //
    // The max_rect must be clamped to ONE row. A raw `new_child` (unlike
    // `ui.horizontal`, which pre-allocates only `interact_size.y`) hands
    // the child the FULL remaining rect, and a Center-aligned horizontal
    // frame then fills its whole available height (`Layout::
    // next_frame_ignore_wrap`): the first row would swallow the entire
    // scroll area and every later row would land below the fold — the
    // "only the last track remains" bug.
    let mut row_rect = parent.available_rect_before_wrap();
    row_rect.max.y = row_rect.min.y + row_h;
    let mut row_ui = parent.new_child(
        egui::UiBuilder::new()
            // Same layout as `ui.horizontal`, but with an explicit id.
            .layout(egui::Layout::left_to_right(egui::Align::Center))
            .scope_id(egui::Id::unique("glitcherz_timeline_row").with(row.key()))
            .max_rect(row_rect),
    );
    let ui = &mut row_ui;
    // Every header must occupy the same horizontal footprint as the ruler's
    // left spacer (HEADER_WIDTH plus one item gap), otherwise each lane —
    // and the playhead drawn from it — starts at a different x. Every row
    // carries a reorder grip, so the name cell is narrowed by that grip plus
    // the gap instead of letting the header grow past the column.
    let header_gap = ui.spacing().item_spacing.x;
    // Reorder grab handle: a drag on the dots moves the track. Sense::drag
    // only — a plain click on it does nothing (selecting stays with the name
    // button).
    let (grip_rect, grip_response) =
        ui.allocate_exact_size(Vec2::new(REORDER_GRIP_WIDTH, row_h - 4.0), Sense::drag());
    let grip_color = if state.reorder == Some(row) {
        SELECTED
    } else {
        Color32::from_gray(110)
    };
    let grip_painter = ui.painter_at(grip_rect);
    let mid = grip_rect.center().y;
    for dy in [-3.0, 0.0, 3.0] {
        for dx in [-3.0, 0.0] {
            grip_painter.circle_filled(pos2(grip_rect.center().x + dx, mid + dy), 1.2, grip_color);
        }
    }
    if grip_response.drag_started_by(egui::PointerButton::Primary) {
        state.reorder = Some(row);
    }
    if grip_response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }
    // Header cell.
    match header {
        HeaderKind::Midi {
            index,
            name,
            raw_name,
            selected,
        } => {
            track_header_cell(
                ui,
                state,
                actions,
                TimelineLane::Midi,
                index,
                &name,
                raw_name,
                HEADER_WIDTH - REORDER_GRIP_WIDTH - header_gap,
                row_h - 4.0,
                selected.then_some(Color32::from_rgb(60, 90, 140)),
                TimelineAction::SelectTrack(index),
                &format!("Track {}", index + 1),
            );
        }
        HeaderKind::Control {
            index,
            name,
            raw_name,
            selected,
        } => {
            track_header_cell(
                ui,
                state,
                actions,
                TimelineLane::Control,
                index,
                &name,
                raw_name,
                HEADER_WIDTH - REORDER_GRIP_WIDTH - header_gap,
                row_h - 4.0,
                selected.then_some(Color32::from_rgb(120, 90, 40)),
                TimelineAction::SelectControlTrack(index),
                &format!("Curve {}", index + 1),
            );
        }
        HeaderKind::Audio {
            index,
            name,
            raw_name,
            selected,
        } => {
            track_header_cell(
                ui,
                state,
                actions,
                TimelineLane::Audio,
                index,
                &name,
                raw_name,
                HEADER_WIDTH - REORDER_GRIP_WIDTH - header_gap,
                row_h - 4.0,
                selected.then_some(Color32::from_rgb(60, 52, 34)),
                TimelineAction::SelectAudioTrack(index),
                &format!("Audio {}", index + 1),
            );
        }
    }

    // Lane surface.
    let (lane, response) =
        ui.allocate_exact_size(Vec2::new(content_px, row_h), Sense::click_and_drag());
    // The lane is a keyboard surface of the app-level FocusRouter: hovering
    // it grants focus, hovering another surface or chrome releases it. The
    // explicit click is a fallback that also pulls focus out of an inline
    // DragValue edit, which the router is frozen on.
    router.register_keyboard(response.id, lane);
    if response.clicked() {
        response.request_focus();
    }
    if response.has_focus() {
        state.had_focus = true;
        state.focus_id = Some(response.id);
    }
    // First row of the frame: the panel-wide keyboard surface anchors on its
    // id (registered at the top of the next frame — see `show`).
    if state.frame_lane.is_none() {
        state.frame_lane = Some(response.id);
    }
    let painter = ui.painter_at(lane);
    painter.rect_filled(lane, 0.0, colors.lane_bg);
    geom.push((row, lane));

    // Bar grid (viewport-culled: the lane spans the whole arrangement, so
    // iterating from bar 0 would walk hundreds of off-screen bars every
    // frame). Met M4: the grid follows the meter segments, so a 6/8 section
    // shows its own bar lines while the pixel mapping stays linear.
    let clip_x = ui.clip_rect();
    let first_tick = ((clip_x.left() - lane.left()) / px_per_tick).max(0.0);
    let last_tick = ((clip_x.right() - lane.left()) / px_per_tick).max(0.0);
    for_each_bar_line(
        meter,
        f64::from(first_tick),
        f64::from(last_tick),
        |_bar, tick, _seg_bar_ticks| {
            let x = lane.left() + tick as f32 * px_per_tick;
            painter.line_segment(
                [pos2(x, lane.top()), pos2(x, lane.bottom())],
                Stroke::new(1.0, colors.grid),
            );
        },
    );

    let tick_at = |x: f32| ((x - lane.left()) / px_per_tick).max(0.0);

    let lane_kind = row.lane();
    let track = row.track();

    // Clip blocks.
    // F-061 D9: (start, end, rect) per visible block, so the overlap marks can
    // be drawn after every block has painted its body.
    let mut blocks: Vec<(u32, u32, Rect)> = Vec::new();
    for (index, clip) in clips.iter().enumerate() {
        let x0 = lane.left() + clip.start() as f32 * px_per_tick;
        let x1 = lane.left() + (clip.start() + clip.span(sec_per_tick)) as f32 * px_per_tick;
        let rect = Rect::from_min_max(
            pos2(x0 + 1.0, lane.top() + 2.0),
            pos2(x1 - 1.0, lane.bottom() - 2.0),
        );
        // F-046 D11: the data panel's reference jump asked the rows to reveal
        // the selection. The request is checked before the viewport cull —
        // the clip that needs revealing is usually the off-screen one.
        if state.scroll_to_selection
            && state.selection.contains(&ClipSel {
                lane: lane_kind,
                track,
                clip: index,
            })
        {
            ui.scroll_to_rect(rect, Some(egui::Align::Center));
        }
        if rect.right() < lane.left() || rect.left() > lane.right() || rect.width() < 2.0 {
            continue;
        }
        blocks.push((clip.start(), clip.start() + clip.span(sec_per_tick), rect));
        // Modal convention (M4a.5): originals dim while the ghost is
        // live, so the preview stays visible where they overlap.
        let selected = state.selection.contains(&ClipSel {
            lane: lane_kind,
            track,
            clip: index,
        });
        // B2: a muted clip is drawn faded (a lane-coloured veil over the
        // whole block, see below). Its geometry, tiling and content preview
        // all stay in place, so "muted" never reads as "moved" or "deleted".
        let muted = clip.muted();
        let fill = if selected && state.modal.is_some() {
            Color32::from_rgba_unmultiplied(
                colors.clip_fill.r(),
                colors.clip_fill.g(),
                colors.clip_fill.b(),
                60,
            )
        } else {
            colors.clip_fill
        };
        painter.rect_filled(rect, 3.0, fill);
        painter.rect_stroke(
            rect,
            3.0,
            Stroke::new(1.0, colors.clip_stroke),
            StrokeKind::Inside,
        );
        // W2 / 2026-11-04: when the container is longer than one period, mark
        // every repeat seam and tint the repeated periods — the same tiling
        // the sequencer does (`start + k·loop`), so what is drawn is what
        // plays. Single-period clips stay a plain solid block.
        let span_ticks = clip.span(sec_per_tick).max(1);
        let loop_period = content_loop(clip);
        let loop_ticks = loop_period
            .unwrap_or_else(|| content_len(clip))
            .clamp(1, span_ticks);
        let repeat = loop_period.is_some();
        if repeat && loop_ticks < span_ticks {
            let seam_color = colors.clip_stroke.gamma_multiply(0.55);
            draw_tile_seams(&painter, rect, loop_ticks, px_per_tick, seam_color);
        }
        // U6: a clip with waveform data draws min/max peak columns across
        // its body. F-048: the columns follow the clip's trim window, so a
        // cropped clip shows the cropped part of the file (the same slice
        // playback reads).
        if let Some((data, offset, len)) = waveform_of(clip) {
            draw_waveform(&painter, rect, &data, offset, len, colors.clip_stroke);
        }
        // U12: per-clip preview drawn over the block (control curve).
        clip_body(clip, &painter, rect);
        // W3b: group stripe + name. Drawn after the content preview so the
        // tag is never hidden by a waveform or curve.
        if let Some(group_id) = clip.group()
            && let Some(group) = clip_groups.iter().find(|group| group.id == group_id)
        {
            let color = Color32::from_rgb(group.color[0], group.color[1], group.color[2]);
            let stripe = Rect::from_min_max(
                pos2(rect.left() + 1.0, rect.top() + 2.0),
                pos2(rect.left() + 4.0, rect.bottom() - 2.0),
            );
            painter.rect_filled(stripe, 1.0, color);
            if rect.width() > 110.0 && !group.name.is_empty() {
                painter.text(
                    pos2(rect.right() - 4.0, rect.bottom() - 2.0),
                    Align2::RIGHT_BOTTOM,
                    &group.name,
                    FontId::proportional(9.0),
                    color,
                );
            }
        }
        // B2: the mute veil. Drawn over everything the block has produced
        // (seams, waveform, curve preview, group stripe) so the clip reads
        // as "parked" at a glance without any of its content disappearing;
        // the selection / edit strokes come after and stay full strength.
        if muted {
            painter.rect_filled(
                rect,
                3.0,
                Color32::from_rgba_unmultiplied(
                    colors.lane_bg.r(),
                    colors.lane_bg.g(),
                    colors.lane_bg.b(),
                    165,
                ),
            );
        }
        if state.selection.contains(&ClipSel {
            lane: lane_kind,
            track,
            clip: index,
        }) {
            painter.rect_stroke(rect, 3.0, Stroke::new(2.0, SELECTED), StrokeKind::Inside);
        }
        if highlight == Some(index) {
            painter.rect_stroke(
                rect,
                3.0,
                Stroke::new(2.0, colors.edit_highlight),
                StrokeKind::Inside,
            );
        }
        // W3a: an inline rename field replaces the label while it is open.
        // It is a real widget on top of the painted block, so typing and
        // focus behave like the track-header editor.
        let sel = ClipSel {
            lane: lane_kind,
            track,
            clip: index,
        };
        if state
            .clip_rename
            .as_ref()
            .is_some_and(|(clip_sel, _)| *clip_sel == sel)
        {
            let mut cancel = false;
            let mut commit = false;
            if let Some((_, draft)) = state.clip_rename.as_mut() {
                let width = rect
                    .width()
                    .max(72.0)
                    .min((lane.right() - rect.left() - 4.0).max(24.0));
                let inner = Rect::from_min_size(
                    rect.min + Vec2::new(2.0, 1.0),
                    Vec2::new(width, (rect.height() - 2.0).max(14.0)),
                );
                let resp = ui.put(
                    inner,
                    egui::TextEdit::singleline(draft)
                        .font(egui::TextStyle::Small)
                        .hint_text("Clip name"),
                );
                if std::mem::take(&mut state.clip_rename_focus) {
                    resp.request_focus();
                }
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    cancel = true;
                } else if resp.lost_focus() {
                    actions.push(TimelineAction::RenameClip {
                        lane: lane_kind,
                        track,
                        clip: index,
                        name: draft.trim().to_owned(),
                    });
                    commit = true;
                }
            }
            if cancel || commit {
                state.clip_rename = None;
            }
            continue;
        }
        // Empty name = unnamed: show the content summary instead (W3a).
        let custom_name = clip.name();
        let mut label = if custom_name.is_empty() {
            clip_label(clip)
        } else {
            custom_name.to_owned()
        };
        // W2: `×N` tells how many content periods the container covers.
        let repeats = if repeat {
            span_ticks.div_ceil(loop_ticks)
        } else {
            1
        };
        if repeats > 1 {
            label = format!("{label} ×{repeats}");
        }
        // F-041: ASCII-only badge (egui's proportional font lacks symbol
        // glyphs, see the `●` U+25CF precedent).
        let shared = data_refs(clip);
        if shared > 1 {
            label = format!("{label} · shared:{shared}");
        }
        let text_color = if muted {
            colors.clip_text.gamma_multiply(0.5)
        } else {
            colors.clip_text
        };
        painter.text(
            pos2(rect.left() + 4.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(10.0),
            text_color,
        );
        // B2: a small `M` badge in the top-right corner — fading alone is
        // easy to mistake for a dim theme, and narrow clips lose the label.
        if muted && rect.width() > 18.0 {
            painter.text(
                pos2(rect.right() - 4.0, rect.top() + 1.0),
                Align2::RIGHT_TOP,
                "M",
                FontId::proportional(9.0),
                Color32::from_rgb(210, 160, 90),
            );
        }
    }

    // F-061 D9: two clips covering the same bars both play, and the later one
    // painted over the earlier one's extension — the overlap was invisible.
    // A deliberate tail into the next bar is a real use case (and the neighbour
    // cap makes accidental ones impossible), so mark every intersection
    // instead of forbidding it.
    for (i, a) in blocks.iter().enumerate() {
        for b in &blocks[i + 1..] {
            let (lo, hi) = (a.0.max(b.0), a.1.min(b.1));
            if hi <= lo {
                continue;
            }
            let x0 = lane.left() + lo as f32 * px_per_tick;
            let x1 = lane.left() + hi as f32 * px_per_tick;
            let band = Rect::from_min_max(
                pos2(x0, lane.top() + 2.0),
                pos2(x1.max(x0 + 2.0), lane.bottom() - 2.0),
            );
            painter.rect_filled(band, 0.0, Color32::from_rgba_unmultiplied(230, 170, 70, 40));
            let stroke = Stroke::new(1.0, Color32::from_rgba_unmultiplied(240, 190, 90, 150));
            painter.line_segment([band.left_top(), band.right_bottom()], stroke);
            painter.line_segment([band.left_bottom(), band.right_top()], stroke);
        }
    }

    // Drop a rename editor whose clip disappeared (deleted, or the track's
    // clip table was rebuilt).
    if state
        .clip_rename
        .as_ref()
        .is_some_and(|(s, _)| s.lane == lane_kind && s.track == track && s.clip >= clips.len())
    {
        state.clip_rename = None;
    }

    // Playhead.
    let playhead_x = lane.left() + playhead_ticks * px_per_tick;
    if lane.left() <= playhead_x && playhead_x <= lane.right() {
        draw_playhead(
            &painter,
            playhead_x,
            lane.top(),
            lane.bottom(),
            1.5,
            PLAYHEAD_COLOR,
        );
    }

    // Interactions (all edits are emitted as actions; nothing mutates the
    // document here).

    // Knife (K armed): an LMB click cuts the clip under the pointer at
    // the bar-snapped position. Single-shot, unified with the roll: the
    // arming is consumed by one click either way (cut, refused cut, or
    // empty lane); Esc / right-click cancel without consuming.
    if state.knife_armed && state.modal.is_none() && response.clicked() {
        state.knife_armed = false;
        if let Some(pos) = response.interact_pointer_pos() {
            if clips.len() >= MAX_CLIPS_PER_TRACK {
                state.set_status("this track is full — cannot split");
            } else {
                // F-045 D6: the blade is an edge operation, so a nearby note
                // boundary wins over the grid line under the pointer.
                let tick = tick_at(pos.x);
                let edges = hit_clip(clips, tick, sec_per_tick)
                    .map(|index| content_edges(&clips[index]))
                    .unwrap_or_default();
                match knife_target(clips, tick, meter, sec_per_tick, snap, &edges, px_per_tick) {
                    Some((index, at)) => {
                        actions.push(TimelineAction::SplitClip {
                            lane: lane_kind,
                            track,
                            clip: index,
                            at_ticks: at,
                        });
                        state
                            .selection
                            .retain(|s| s.lane != lane_kind || s.track != track || s.clip != index);
                    }
                    None if hit_clip(clips, tick, sec_per_tick).is_some() => {
                        state.set_status("a cut needs at least one grid cell on both sides");
                    }
                    None => {}
                }
            }
        }
    }

    // Knife preview: while armed, mark where the cut would land (the
    // snapped line through the hovered lane).
    if state.knife_armed
        && response.hovered()
        && let Some(pos) = response.hover_pos()
    {
        let tick = tick_at(pos.x);
        let edges = hit_clip(clips, tick, sec_per_tick)
            .map(|index| content_edges(&clips[index]))
            .unwrap_or_default();
        let at = snap_with_magnet(meter, tick, snap, &edges, px_per_tick);
        let x = lane.left() + at as f32 * px_per_tick;
        painter.line_segment(
            [pos2(x, lane.top()), pos2(x, lane.bottom())],
            Stroke::new(1.5, Color32::from_rgb(240, 190, 80)),
        );
        ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
    }

    // I6: show the resize cursor over either edge so the head handle is
    // discoverable (before I6 the left edge read as "move").
    if state.drag.is_none()
        && state.modal.is_none()
        && !state.knife_armed
        && response.hovered()
        && let Some(pos) = response.hover_pos()
        && let Some(index) = hit_clip(clips, tick_at(pos.x), sec_per_tick)
    {
        let start_x = lane.left() + clips[index].start() as f32 * px_per_tick;
        let end_x = lane.left()
            + (clips[index].start() + clips[index].span(sec_per_tick)) as f32 * px_per_tick;
        let wide_enough = end_x - start_x >= 3.0 * EDGE_GRAB;
        // F-056: a fade handle owns the clip's top band (same cursor; the
        // drag start picks the fade there instead of the trim).
        let over_fade = wide_enough
            && lane_kind == TimelineLane::Audio
            && pos.y <= lane.top() + 2.0 + FADE_BAND
            && {
                let px_per_sec = f64::from(px_per_tick) / sec_per_tick.max(1e-9);
                let (fade_in, fade_out) = clips[index].fades();
                let in_x = start_x + (fade_in * px_per_sec) as f32;
                let out_x = end_x - (fade_out * px_per_sec) as f32;
                (pos.x - in_x).abs() <= EDGE_GRAB || (pos.x - out_x).abs() <= EDGE_GRAB
            };
        if over_fade
            || (wide_enough && (pos.x - start_x).abs() <= EDGE_GRAB)
            || (pos.x - end_x).abs() <= EDGE_GRAB
        {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        }
    }

    // Double-click: open the clip's editor, or insert a new clip on empty
    // space. Not while a modal owns the pointer.

    if response.double_clicked()
        && state.modal.is_none()
        && let Some(pos) = response.interact_pointer_pos()
    {
        let tick = tick_at(pos.x);
        if let Some(index) = hit_clip(clips, tick, sec_per_tick) {
            // W3a: Alt+double-click renames instead of opening the
            // editor (same modifier family as the rest of the view).
            if ui.input(|i| i.modifiers.alt) {
                state.clip_rename = Some((
                    ClipSel {
                        lane: lane_kind,
                        track,
                        clip: index,
                    },
                    clips[index].name().to_owned(),
                ));
                state.clip_rename_focus = true;
            } else {
                match row {
                    RowKind::Midi(t) => actions.push(TimelineAction::OpenMidiEditor {
                        track: t,
                        clip: index,
                    }),
                    // U12: a control clip's curve is edited in the Edit tab (no
                    // inline band anymore).
                    RowKind::Control(t) => actions.push(TimelineAction::OpenControlEditor {
                        track: t,
                        clip: index,
                    }),
                    // U6 D2: audio clips have no editor — the double-click
                    // selects the track (highlight + `- Audio` target).
                    RowKind::Audio(t) => {
                        actions.push(TimelineAction::SelectAudioTrack(t));
                    }
                }
            }
        } else if clips.len() < MAX_CLIPS_PER_TRACK {
            let start = snap.at(meter, tick);
            let bound = ARRANGEMENT_LIMIT_TICKS - meter.ticks_per_bar_at(start).max(1);
            let start = start.min(bound);
            if let RowKind::Audio(t) = row {
                // U6 D2: an empty audio lane asks for a wav — the caller
                // opens the file dialog and creates the clip.
                actions.push(TimelineAction::AddAudioClip {
                    track: t,
                    start_ticks: start,
                });
            } else {
                let lane = row.lane();
                let track = row.track();
                // 2026-11-04: the inserted clip is selected right away so
                // G / T / Shift+D work on it without an extra pick. The
                // op pushes the clip, so its index is the current length.
                let clip = clips.len();
                actions.push(TimelineAction::AddClip {
                    lane,
                    track,
                    start_ticks: start,
                });
                state.selection = vec![ClipSel { lane, track, clip }];
                // The second press may have started a rubber band; the
                // inserted clip's selection must survive the release.
                state.marquee = None;
                state.marquee_ending = false;
            }
        }
    }

    // Drag start: on a clip, pick move vs resize by the grab zone at
    // the right edge (and select it if it was not); on empty space,
    // start a rubber band (M4b selection). While the knife is armed or
    // a modal is live the pointer belongs to them: no drags, no bands.
    // Left button only: the middle button owns panning, and egui's
    // unfiltered `drag_started`/`dragged`/`drag_stopped` fire for ANY
    // button (the patch filters by button everywhere for this reason).
    if response.drag_started_by(egui::PointerButton::Primary)
        && !state.knife_armed
        && state.modal.is_none()
    {
        // Classify the grab by the **press point**, not the current pointer:
        // egui reports `drag_started` only after the pointer travelled past
        // `max_click_dist`, so dragging a clip's edge has already left the
        // clip by this frame — the hit test below then misses and the drag
        // degrades into a rubber band.
        let press = ui
            .ctx()
            .input(|i| i.pointer.press_origin())
            .or_else(|| response.interact_pointer_pos());
        if let Some(pos) = press {
            let tick = tick_at(pos.x);
            if let Some(index) = hit_clip(clips, tick, sec_per_tick) {
                let shift = ui.ctx().input(|i| i.modifiers.shift);
                let ctrl = ui.ctx().input(crate::mod_keys::mod1_held);
                // W3b: `Alt` picks this one clip out of its group (the
                // expansion at the end of show() is skipped while it holds).
                let alt = ui.ctx().input(|i| i.modifiers.alt);
                select_clip_click(state, clips, lane_kind, track, index, shift, ctrl, alt);
                let origin_start = clips[index].start();
                let origin_span = clips[index].span(sec_per_tick);

                let start_x = lane.left() + origin_start as f32 * px_per_tick;
                let end_x = lane.left() + (origin_start + origin_span) as f32 * px_per_tick;
                // I6: both edges resize. The left edge is only a handle when
                // the clip is wide enough to keep a body to grab for a move
                // (a narrow clip would otherwise be impossible to move).
                let wide_enough = end_x - start_x >= 3.0 * EDGE_GRAB;
                // F-056: the top band of an audio clip belongs to the fade
                // handles and wins over the edge trim — a zero-length fade
                // sits exactly on the corner, so the edge would shadow it.
                // Narrow clips keep only the edges (the clip panel can still
                // set a fade).
                let fade = if wide_enough && row.lane() == TimelineLane::Audio {
                    let band = Rect::from_min_max(
                        pos2(start_x, lane.top() + 2.0),
                        pos2(end_x, lane.top() + 2.0 + FADE_BAND),
                    );
                    if band.contains(pos) {
                        let px_per_sec = f64::from(px_per_tick) / sec_per_tick.max(1e-9);
                        let (fade_in, fade_out) = clips[index].fades();
                        let in_x = start_x + (fade_in * px_per_sec) as f32;
                        let out_x = end_x - (fade_out * px_per_sec) as f32;
                        if (pos.x - in_x).abs() <= EDGE_GRAB {
                            Some(FadeEdge::In)
                        } else if (pos.x - out_x).abs() <= EDGE_GRAB {
                            Some(FadeEdge::Out)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                let edge = if wide_enough && (pos.x - start_x).abs() <= EDGE_GRAB {
                    Some(ResizeEdge::Start)
                } else if (pos.x - end_x).abs() <= EDGE_GRAB {
                    Some(ResizeEdge::End)
                } else {
                    None
                };
                if let Some(edge) = fade {
                    state.drag = Some(Drag::Fade {
                        row,
                        clip: index,
                        edge,
                        start_ticks: origin_start,
                        span_secs: f64::from(origin_span) * sec_per_tick,
                    });
                } else if let Some(edge) = edge {
                    state.drag = Some(Drag::Resize {
                        row,
                        clip: index,
                        edge,
                        origin_start,
                        origin_span,
                    });
                } else {
                    let grab = tick - origin_start as f32;
                    state.drag = Some(Drag::Move {
                        row,
                        clip: index,
                        grab_ticks: grab,
                    });
                }
            } else {
                let additive = ui
                    .ctx()
                    .input(|i| i.modifiers.shift || crate::mod_keys::mod1_held(i));
                // A fresh band starts from group-expanded semantics.
                state.break_group = false;
                state.selection_anchor = None;
                state.marquee = Some(Marquee {
                    origin: pos,
                    current: pos,
                    additive,
                });
            }
        }
    }

    if response.dragged_by(egui::PointerButton::Primary)
        && let Some(pos) = response.interact_pointer_pos()
    {
        if let Some(m) = state.marquee.as_mut() {
            m.current = pos;
        } else {
            match state.drag {
                Some(Drag::Move {
                    clip, grab_ticks, ..
                }) if clip < clips.len() => {
                    let span = clips[clip].span(sec_per_tick);
                    let limit = ARRANGEMENT_LIMIT_TICKS - span;
                    let start = snap.at(meter, tick_at(pos.x) - grab_ticks).min(limit);
                    if clips[clip].start() != start {
                        let lane = row.lane();
                        let track = row.track();
                        actions.push(TimelineAction::MoveResizeClip {
                            lane,
                            track,
                            clip,
                            start_ticks: start,
                            span_ticks: span,
                            loop_ticks: None,
                        });
                    }
                }
                Some(Drag::Resize {
                    clip,
                    edge,
                    origin_start,
                    origin_span,
                    ..
                }) if clip < clips.len() => match edge {
                    ResizeEdge::Start => {
                        // I6 + F-041 M10.7: the left edge adjusts the head
                        // trim both ways — deeper to the right, restore to
                        // the left (bounded by the data start in the model
                        // layer). Grid-snapped with the content magnet
                        // (F-045 D6), never closer than one beat to the
                        // tail.
                        let new_start = trim_head_start(
                            tick_at(pos.x),
                            origin_start,
                            origin_span,
                            meter,
                            snap,
                            &content_edges(&clips[clip]),
                            px_per_tick,
                        );
                        let delta = i64::from(new_start) - i64::from(origin_start);
                        if delta != 0 {
                            actions.push(TimelineAction::TrimClipHead {
                                lane: row.lane(),
                                track: row.track(),
                                clip,
                                delta_ticks: delta,
                            });
                        }
                    }
                    ResizeEdge::End => {
                        let start = clips[clip].start();
                        let limit = ARRANGEMENT_LIMIT_TICKS - start;
                        // The edge is snapped in ABSOLUTE ticks and then
                        // expressed as a span: a musical grid is anchored
                        // to its meter segment, so snapping the local
                        // length would anchor it to the clip start instead.
                        // F-045 D6: a nearby note-off wins over the grid.
                        let edge_abs = snap_with_magnet(
                            meter,
                            tick_at(pos.x),
                            snap,
                            &content_edges(&clips[clip]),
                            px_per_tick,
                        );
                        let edge = edge_abs.saturating_sub(start);
                        // F-045 D10: the structural floor is one beat here
                        // too, so a short clip stays usable at fast tempos.
                        let min_span = meter.ticks_per_beat_at(start).max(1);
                        let edge = edge.clamp(min_span, limit.max(min_span));
                        // 2026-11-04: the plain right edge extends/trims
                        // the clip time. A single-period clip grows its
                        // content with the container; a tiled clip keeps
                        // its repeat count and scales its period. The
                        // origin snapshot avoids drift across the
                        // per-frame updates.
                        let span = edge;
                        if clips[clip].span(sec_per_tick) != span {
                            let lane = row.lane();
                            let track = row.track();
                            actions.push(TimelineAction::MoveResizeClip {
                                lane,
                                track,
                                clip,
                                start_ticks: start,
                                span_ticks: span,
                                loop_ticks: None,
                            });
                        }
                    }
                },
                // F-056: the handle position *is* the fade length, so the
                // pointer maps straight onto seconds from the clip edge.
                Some(Drag::Fade {
                    clip,
                    edge,
                    start_ticks,
                    span_secs,
                    ..
                }) if clip < clips.len() => {
                    let span_ticks = clips[clip].span(sec_per_tick);
                    let tick = tick_at(pos.x);
                    let secs = match edge {
                        FadeEdge::In => (tick - start_ticks as f32) as f64 * sec_per_tick,
                        FadeEdge::Out => {
                            (start_ticks as f32 + span_ticks as f32 - tick) as f64 * sec_per_tick
                        }
                    };
                    // A fade can cover the clip but never run past it.
                    let secs = secs.clamp(0.0, span_secs);
                    let (mut fade_in, mut fade_out) = clips[clip].fades();
                    match edge {
                        FadeEdge::In => fade_in = secs,
                        FadeEdge::Out => fade_out = secs,
                    }
                    if (fade_in, fade_out) != clips[clip].fades() {
                        actions.push(TimelineAction::SetClipFade {
                            lane: row.lane(),
                            track: row.track(),
                            clip,
                            fade_in_s: fade_in,
                            fade_out_s: fade_out,
                        });
                    }
                }
                _ => {}
            }
        }
    }

    if response.drag_stopped_by(egui::PointerButton::Primary) {
        // F-056: close the merged undo step the fade drag opened (same
        // protocol as the meter-marker gesture).
        if matches!(state.drag, Some(Drag::Fade { .. })) {
            actions.push(TimelineAction::EndClipFadeEdit);
        }
        state.drag = None;
        if state.head_trim.take().is_some() {
            actions.push(TimelineAction::EndClipTrim);
        }
        if state.marquee.is_some() {
            state.marquee_ending = true;
        }
    }

    // Marquee hit reporting: every row contributes the clips its lane
    // segment of the band covers, every frame the band is live.
    if let Some(m) = &state.marquee {
        let band = Rect::from_two_pos(m.origin, m.current);
        let hits = clips
            .iter()
            .enumerate()
            .filter(|(_, clip)| {
                let x0 = lane.left() + clip.start() as f32 * px_per_tick;
                let x1 =
                    lane.left() + (clip.start() + clip.span(sec_per_tick)) as f32 * px_per_tick;
                Rect::from_min_max(pos2(x0, lane.top()), pos2(x1, lane.bottom())).intersects(band)
            })
            .map(|(index, _)| index)
            .collect();
        marquee_hits.push((row, hits));
    }

    // The band itself, clipped to this row's lane segment.
    if let Some(m) = &state.marquee {
        let band = Rect::from_two_pos(m.origin, m.current);
        let segment = band.intersect(lane);
        if segment.is_positive() {
            painter.rect_filled(
                segment,
                0.0,
                Color32::from_rgba_unmultiplied(80, 140, 220, 40),
            );
            painter.rect_stroke(
                segment,
                0.0,
                Stroke::new(1.0, Color32::from_rgb(80, 140, 220)),
                StrokeKind::Inside,
            );
        }
    }

    // A plain click (press + release without moving past the click
    // threshold) picks the clip under the pointer. egui only reports
    // `drag_started` once the pointer MOVED, so without this a click
    // selects nothing and every command key (G / T / Shift+D) just
    // flashes "nothing selected" — the roll hit the same trap. Clicking
    // empty space deselects; a modifier click on empty space leaves the
    // selection alone. The SECOND click of a double-click is skipped: it
    // would clear the selection the double-click handler just set on an
    // inserted clip (2026-11-04).
    if response.clicked()
        && !response.double_clicked()
        && !state.knife_armed
        && state.modal.is_none()
        && let Some(pos) = response.interact_pointer_pos()
    {
        let shift = ui.ctx().input(|i| i.modifiers.shift);
        let ctrl = ui.ctx().input(crate::mod_keys::mod1_held);
        // W3b: Alt keeps the selection on the clicked clip only.
        state.break_group = ui.ctx().input(|i| i.modifiers.alt);
        match hit_clip(clips, tick_at(pos.x), sec_per_tick) {
            Some(index) => {
                select_clip_click(state, clips, lane_kind, track, index, shift, ctrl, false);
            }
            None if shift || ctrl => {}
            None => {
                state.selection.clear();
                state.selection_anchor = None;
            }
        }
    }

    // B2: Ctrl + middle click toggles the mute flag of the clip under the
    // pointer (the single-clip counterpart of H, which acts on the
    // selection). Middle is otherwise the pan button, so `show()` skips
    // panning exactly while Ctrl is held; a plain middle click still pans and
    // never toggles.
    if response.clicked_by(egui::PointerButton::Middle)
        && state.modal.is_none()
        && ui.ctx().input(crate::mod_keys::mod1_held)
        && let Some(pos) = response.interact_pointer_pos()
        && let Some(index) = hit_clip(clips, tick_at(pos.x), sec_per_tick)
    {
        let muted = !clips[index].muted();
        actions.push(TimelineAction::SetClipMuted {
            clips: vec![ClipSel {
                lane: lane_kind,
                track,
                clip: index,
            }],
            muted,
        });
        state.set_status(if muted { "clip muted" } else { "clip unmuted" });
    }

    // Right-click: cancel a live band, disarm the knife, otherwise open the
    // clip menu (F-046 D6 — it used to delete the clip on the spot).
    if response.secondary_clicked() && state.modal.is_none() {
        if state.knife_armed {
            state.knife_armed = false;
        } else if let Some(pos) = response.interact_pointer_pos()
            && state.marquee.take().is_none()
            && let Some(index) = hit_clip(clips, tick_at(pos.x), sec_per_tick)
        {
            state.drag = None;
            if state.head_trim.take().is_some() {
                actions.push(TimelineAction::EndClipTrim);
            }
            // D9: a right-click inside the selection keeps it — the
            // menu acts on the whole selection — while a click on a
            // clip outside it makes that clip the selection first.
            let sel = ClipSel {
                lane: lane_kind,
                track,
                clip: index,
            };
            if !state.selection.contains(&sel) {
                state.selection = vec![sel];
                state.selection_anchor = Some(sel);
                state.break_group = false;
            }
            state.clip_menu = Some(pos);
        }
    }

    // Keyboard: focus-gated, roll-style. M4b.1 wires Escape (clear the
    // selection / cancel the band) and Delete (remove the selection as
    // one undo step); the command family lands in M4b.2+.
    if response.has_focus() {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                response.id,
                EventFilter {
                    escape: true,
                    // egui's arrow-key focus navigation is the same trap
                    // the roll hit in M4a.4: unclaimed directional keys
                    // hand focus to whatever widget points that way.
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    ..Default::default()
                },
            )
        });
        let escape = ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        // F-046 D13: Backspace deletes too. The three delete surfaces (clips,
        // roll notes, patch nodes) used to disagree; patch already took both.
        let delete = ui.ctx().input_mut(|i| {
            i.consume_key(Modifiers::NONE, Key::Delete)
                || i.consume_key(Modifiers::NONE, Key::Backspace)
        });
        let knife = ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::K));
        // Alt+T must be distinguished from plain T. Scan the raw key event
        // and also accept a plain T while Alt is held: winit can deliver the
        // modifier state one frame late, and `consume_key` only matches the
        // event's own modifier snapshot.
        let (alt_t, t) = ui.ctx().input_mut(|i| {
            let alt_held = i.modifiers.alt;
            let mut alt_t = false;
            let mut plain_t = false;
            i.events.retain(|event| {
                if let egui::Event::Key {
                    key,
                    physical_key,
                    pressed: true,
                    modifiers,
                    ..
                } = event
                    && (*key == Key::T || physical_key.as_ref() == Some(&Key::T))
                {
                    if modifiers.alt || alt_held {
                        alt_t = true;
                    } else {
                        plain_t = true;
                    }
                    return false;
                }
                true
            });
            (alt_t, plain_t)
        });
        // F-041 M10.7: S flips a live Stretch between the end edge and the start
        // edge — the start edge adjusts the left trim (deeper, or restore).
        let s = ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::S));
        let g = ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::G));
        // F-061 D4/D11: F fits the selected MIDI clips back to their content
        // and re-arms the follow — the remedy the clipped-write status hint
        // points at.
        let f = ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::F));
        if f {
            actions.push(TimelineAction::FitClips {
                clips: state.selection.clone(),
            });
        }
        // Shift+D must be consumed before plain D would ever match
        // (consume_key ignores the shift qualifier when matching).
        // F-041 revision: Shift+D duplicates with fresh, detached data;
        // Alt+D (view-level scan above) shares the source content.
        let shift_d = ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::D));
        // F-040: the app-wide clipboard. egui-winit turns the shortcut into
        // `Event::Copy` / `Event::Paste` and never pushes a Key event for it,
        // so the events are the real path; the key checks keep headless tests
        // and non-winit backends working. `COMMAND` is Ctrl on Windows/Linux
        // and Cmd on macOS.
        let (copy, paste) = ui.ctx().input_mut(|i| {
            (
                crate::clipboard::take_copy_event(i) || i.consume_key(Modifiers::COMMAND, Key::C),
                crate::clipboard::take_paste_event(i) || i.consume_key(Modifiers::COMMAND, Key::V),
            )
        });
        if copy {
            actions.push(TimelineAction::CopySelection);
        }
        if paste {
            actions.push(TimelineAction::PasteClips);
        }
        let x = ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::X));
        let y = ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::Y));
        // W3a: F2 renames the first selected clip on this row (Windows /
        // explorer convention; Alt+double-click is the pointer equivalent).
        let f2 = ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::F2));
        if f2 && let Some(target) = clip_rename_target(&state.selection, lane_kind, track, clips) {
            state.clip_rename = Some(target);
            state.clip_rename_focus = true;
            state.modal = None;
        }
        // W3b: mod1+G groups the selection (cross-track / cross-lane),
        // mod1+Shift+G dissolves every group it touches.
        let shift_g = ui
            .ctx()
            .input_mut(|i| crate::mod_keys::consume_mod1_shift(i, Key::G));
        let ctrl_g = ui
            .ctx()
            .input_mut(|i| crate::mod_keys::consume_mod1(i, Key::G));
        if !state.selection.is_empty() {
            if shift_g {
                actions.push(TimelineAction::UngroupClips {
                    clips: state.selection.clone(),
                });
            } else if ctrl_g {
                actions.push(TimelineAction::GroupClips {
                    clips: state.selection.clone(),
                });
            }
        }
        if knife {
            // Single-shot, unified with the roll: K arms, one click
            // consumes; Esc / right-click cancel. Not a toggle.
            state.knife_armed = true;
            state.modal = None;
        }
        // X / Y lock an axis mid-modal (Blender convention, unified with
        // the roll): X = time only, Y = rows only. The same key again
        // releases the lock; the other axis takes over.
        if (x || y)
            && let Some(modal) = &mut state.modal
        {
            let axis = if x { Axis::Time } else { Axis::Row };
            match &mut modal.kind {
                ModalKind::Grab { locked } | ModalKind::Duplicate { locked } => {
                    *locked = if *locked == Some(axis) {
                        None
                    } else {
                        Some(axis)
                    };
                }
                ModalKind::Stretch { .. } | ModalKind::Tile => {}
            }
        }
        // A live modal owns the keyboard: only the qualifiers answer —
        // S flips a Stretch between the end edge and the start edge (the
        // start edge adjusts the left trim, F-041 M10.7).
        if s && let Some(modal) = &mut state.modal
            && let ModalKind::Stretch { start_edge } = modal.kind
        {
            modal.kind = ModalKind::Stretch {
                start_edge: !start_edge,
            };
        }
        // Arm G / Shift+D / T / Alt+T (Blender-style modal; arming one
        // tool clears the other).
        if (g || shift_d || t || alt_t) && state.modal.is_none() {
            state.knife_armed = false;
            // Shift+D and the toolbar arm the detached-copy mode; only the
            // view-level Alt+D sets `duplicate_shared`.
            state.duplicate_shared = false;
            let arm = if alt_t {
                Arm::Tile
            } else if g {
                Arm::Grab
            } else if shift_d {
                Arm::Duplicate
            } else {
                Arm::Stretch
            };
            // Holding Alt can drop the egui cursor on Windows (CursorLeft →
            // PointerGone), so a missing pointer is VISIBLE rather than a
            // silent no-op — it used to fail silently here. Tile is the one
            // arm that proceeds without it: it latches its grab on the first
            // valid pointer instead (the toolbar arms the same way, I3).
            let ptr = ui.ctx().pointer_hover_pos();
            if ptr.is_none() && !matches!(arm, Arm::Tile) {
                state.set_status("move the pointer over the timeline first");
            } else {
                arm_modal(state, arm, ptr);
            }
        }
        if escape {
            if state.modal.is_some() {
                state.modal = None;
            } else {
                state.selection.clear();
                state.marquee = None;
                state.marquee_ending = false;
                state.knife_armed = false;
            }
        }
        if delete && state.modal.is_none() && !state.selection.is_empty() {
            actions.push(TimelineAction::RemoveClipsBatch {
                clips: state.selection.clone(),
            });
            state.selection.clear();
        }
    }
    // `new_child` does not allocate any space in the parent (egui 0.36
    // docs) — `ui.horizontal` reserves its child's min_rect via
    // `scope_dyn`; a raw `new_child` must hand the parent its extent
    // explicitly or every row lays out at the parent's unmoved cursor.
    parent.advance_cursor_after_rect(row_ui.min_rect());
}

/// Consumes a tile-shortcut press (Shift+T, with Alt+T as a fallback) and
/// reports whether it was one. Accepts the event's modifier snapshot and the
/// current held state (winit can deliver the modifier state one frame late,
/// and `consume_key` only checks the event's own snapshot), plus the
/// physical key for non-Latin layouts. Shift is the PRIMARY qualifier: on
/// Windows Alt+letter is `WM_SYSKEYDOWN`, and releasing Alt raises
/// `SC_KEYMENU`, whose menu mode swallows the following mouse events until
/// Esc — the reported "hint shows Tile but nothing responds" symptom (D29).
fn take_tile_shortcut(ctx: &egui::Context) -> bool {
    ctx.input_mut(|i| {
        let shift_held = i.modifiers.shift;
        let alt_held = i.modifiers.alt;
        let mut found = false;
        i.events.retain(|event| {
            if let egui::Event::Key {
                key,
                physical_key,
                pressed: true,
                modifiers,
                ..
            } = event
                && (*key == Key::T || physical_key.as_ref() == Some(&Key::T))
                && !crate::mod_keys::mod1(*modifiers)
                && (modifiers.shift || shift_held || modifiers.alt || alt_held)
            {
                found = true;
                return false;
            }
            true
        });
        found
    })
}

/// Consumes an `Alt+D` press (Blender's linked duplicate) and reports whether
/// it was one. Like [`take_tile_shortcut`], this is a view-level scan: holding
/// Alt lets Windows drop the egui cursor and the lane's keyboard focus, so a
/// focus-gated lane key would silently do nothing. Shift / Ctrl variants are
/// not this shortcut (`Alt+D` shares the content; `Shift+D` is the plain,
/// detached duplicate).
fn take_linked_duplicate_shortcut(ctx: &egui::Context) -> bool {
    ctx.input_mut(|i| {
        let alt_held = i.modifiers.alt;
        let mut found = false;
        i.events.retain(|event| {
            if let egui::Event::Key {
                key,
                physical_key,
                pressed: true,
                modifiers,
                ..
            } = event
                && (*key == Key::D || physical_key.as_ref() == Some(&Key::D))
                && !crate::mod_keys::mod1(*modifiers)
                && !modifiers.shift
                && (modifiers.alt || alt_held)
            {
                found = true;
                return false;
            }
            true
        });
        found
    })
}

/// Consumes the clip-mute shortcut (B2) and classifies it.
///
/// `Some(true)` = Alt+H (reveal / unmute everything), `Some(false)` = plain
/// H (mute the selection), `None` = not pressed. Like the tile shortcut it
/// reads the event's modifier snapshot AND the currently held state: winit
/// can deliver modifiers one frame late, and `consume_key` would only see
/// the snapshot. Ctrl+H is deliberately left alone (not ours to eat).
fn take_mute_shortcut(ctx: &egui::Context) -> Option<bool> {
    ctx.input_mut(|i| {
        let alt_held = i.modifiers.alt;
        let ctrl_held = crate::mod_keys::mod1_held(i);
        let mut plain = false;
        let mut with_alt = false;
        i.events.retain(|event| {
            let egui::Event::Key {
                key,
                physical_key,
                pressed: true,
                modifiers,
                ..
            } = event
            else {
                return true;
            };
            if *key != Key::H && physical_key.as_ref() != Some(&Key::H) {
                return true;
            }
            if modifiers.alt || alt_held {
                with_alt = true;
            } else if crate::mod_keys::mod1(*modifiers) || ctrl_held {
                return true;
            } else {
                plain = true;
            }
            false
        });
        if with_alt {
            Some(true)
        } else if plain {
            Some(false)
        } else {
            None
        }
    })
}

/// B2: one clip's mute flag, resolved across the three track tables (the
/// reveal-all / mute-selection shortcuts only act on clips whose state would
/// actually change).
fn clip_is_muted(
    sel: &ClipSel,
    midi: &[MidiTrack],
    control: &[ControlTrack],
    audio: &[AudioTrack],
) -> bool {
    match sel.lane {
        TimelineLane::Midi => midi
            .get(sel.track)
            .and_then(|track| track.clips.get(sel.clip))
            .is_some_and(Placement::muted),
        TimelineLane::Control => control
            .get(sel.track)
            .and_then(|track| track.clips.get(sel.clip))
            .is_some_and(Placement::muted),
        TimelineLane::Audio => audio
            .get(sel.track)
            .and_then(|track| track.clips.get(sel.clip))
            .is_some_and(Placement::muted),
    }
}

/// Which modal G / Shift+D / T / Alt+T arms (M4b.3/4).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Arm {
    Grab,
    Duplicate,
    Stretch,
    Tile,
}

/// The X/Y axis-lock suffix for the Move / Duplicate hints.
fn axis_hint(locked: Option<Axis>) -> &'static str {
    match locked {
        Some(Axis::Time) => " · X: time only (X again releases)",
        Some(Axis::Row) => " · Y: rows only (Y again releases)",
        None => " · X: time only · Y: rows only",
    }
}

/// Arms a modal from the current selection. G and Shift+D require a
/// single track kind (cross-kind moves are meaningless); all need a
/// non-empty selection and a pointer position to grab from.
///
/// `grab` is the pointer the transform measures from. `None` means **defer**:
/// the modal latches its grab on the first frame the pointer is over a lane.
/// That is what the toolbar (I3) passes — a click there lands on a button, and
/// measuring from the button's position would shove the selection sideways as
/// soon as the pointer reaches the lanes.
fn arm_modal(state: &mut TimelineState, arm: Arm, grab: Option<Pos2>) {
    if state.selection.is_empty() {
        state.set_status("nothing selected \u{2014} G / Shift+D / T need a selection");
        return;
    }
    // U11: the modal family is three-table now — audio clips arm G / T /
    // Shift+D just like MIDI/control (the geometry layer derives audio spans
    // from the seconds window at the base tempo).
    let kind = match arm {
        Arm::Grab => ModalKind::Grab { locked: None },
        Arm::Duplicate => ModalKind::Duplicate { locked: None },
        Arm::Stretch => ModalKind::Stretch { start_edge: false },
        Arm::Tile => {
            if state
                .selection
                .iter()
                .any(|s| s.lane == TimelineLane::Audio)
            {
                state.set_status("audio clips have no content period \u{2014} cannot tile");
                return;
            }
            ModalKind::Tile
        }
    };
    state.modal = Some(Modal {
        kind,
        origin: state.selection.clone(),
        // A deferred grab is the sentinel the latch looks for (see the modal
        // block in `show`): the first real hover replaces it.
        grab: grab.unwrap_or(pos2(f32::INFINITY, f32::INFINITY)),
    });
}

fn hit_clip<T: Placement>(clips: &[T], tick: f32, sec_per_tick: f64) -> Option<usize> {
    clips
        .iter()
        .position(|c| tick >= c.start() as f32 && tick < (c.start() + c.span(sec_per_tick)) as f32)
}

/// Knife targeting (M4b.2): resolve a click at `tick` into the clip index
/// and a snapped cut position, requiring at least one grid cell of clip on
/// both sides of the cut. `None` when the click misses every clip or the
/// snapped position is too close to either edge. Met M4: the cell width is
/// the one at the snapped cut (F-045: a bar, a beat or a step depending on
/// the timeline's grid choice).
fn knife_target<T: Placement>(
    clips: &[T],
    tick: f32,
    meter: &MeterMap,
    sec_per_tick: f64,
    snap: Snap,
    edges: &[u32],
    px_per_tick: f32,
) -> Option<(usize, u32)> {
    let index = hit_clip(clips, tick, sec_per_tick)?;
    let clip = &clips[index];
    let at = snap_with_magnet(meter, tick, snap, edges, px_per_tick);
    let unit = snap.width_at(meter, at).clamp(1, i64::from(u32::MAX)) as u32;
    let left_ok = at >= clip.start() + unit;
    let right_ok = at + unit <= clip.start() + clip.span(sec_per_tick);
    (left_ok && right_ok).then_some((index, at))
}

/// Enumerates every bar line inside `[from_tick, to_tick]`, following the
/// meter segments (Met M4). `f` receives the 0-based **global** bar number,
/// the line's tick, and the bar length of the segment it belongs to — the
/// ruler needs the last one to thin its numbers out per segment. A segment
/// boundary is emitted once, by the segment it starts.
fn for_each_bar_line(
    meter: &MeterMap,
    from_tick: f64,
    to_tick: f64,
    mut f: impl FnMut(u32, u32, u32),
) {
    if to_tick < from_tick {
        return;
    }
    let to = to_tick.min(f64::from(u32::MAX)) as u64;
    let segments = meter.segments();
    for (index, seg) in segments.iter().enumerate() {
        let has_next = index + 1 < segments.len();
        let seg_end = segments
            .get(index + 1)
            .map_or(u64::from(u32::MAX), |next| u64::from(next.tick));
        if (seg_end as f64) < from_tick {
            continue;
        }
        if f64::from(seg.tick) > to_tick {
            break;
        }
        let bar_ticks = seg.signature.ticks_per_bar().max(1);
        let offset = (from_tick - f64::from(seg.tick)).max(0.0);
        let mut k = (offset / f64::from(bar_ticks)).ceil().max(0.0) as u64;
        loop {
            let tick = u64::from(seg.tick) + k * u64::from(bar_ticks);
            if has_next && tick >= seg_end {
                break;
            }
            if tick > to {
                return;
            }
            f(seg.bar + k as u32, tick as u32, bar_ticks);
            k += 1;
        }
    }
}

/// Clamps a dragged meter marker (Met M5a): tick 0 belongs to the base meter
/// (D3), and a marker may not cross its neighbours (they must stay sorted).
fn clamp_meter_tick(markers: &[MeterMarker], index: usize, tick: u32) -> u32 {
    let lo = index
        .checked_sub(1)
        .and_then(|i| markers.get(i))
        .map_or(1, |prev| prev.tick.saturating_add(1));
    let hi = markers
        .get(index + 1)
        .map_or(u32::MAX, |next| next.tick.saturating_sub(1));
    tick.max(lo).min(hi)
}

/// Screen distance inside which a dragged edge prefers a content boundary over
/// the grid line (F-045 D7).
const MAGNET_PX: f32 = 8.0;

/// F-045 D5–D7: snap an edge drag, letting a nearby content boundary win over
/// the grid line.
///
/// `edges` are **arrangement** ticks (already mapped through the clip's
/// `source_offset` by [`midi_content_edges`] / [`curve_content_edges`]). Both
/// candidates are compared in screen pixels; the boundary must also be
/// strictly closer than the grid, so an exact tie stays on the grid and the
/// result never flickers between the two. The Ctrl override disables both.
fn snap_with_magnet(
    meter: &MeterMap,
    raw: f32,
    snap: Snap,
    edges: &[u32],
    px_per_tick: f32,
) -> u32 {
    let grid = snap.at(meter, raw);
    if snap.is_off() || edges.is_empty() || px_per_tick <= 0.0 {
        return grid;
    }
    let raw = raw.max(0.0);
    let Some(edge) = edges.iter().copied().min_by(|a, b| {
        let da = (*a as f32 - raw).abs();
        let db = (*b as f32 - raw).abs();
        da.total_cmp(&db)
    }) else {
        return grid;
    };
    let edge_dist = (edge as f32 - raw).abs();
    let grid_dist = (grid as f32 - raw).abs();
    if edge_dist <= MAGNET_PX / px_per_tick && edge_dist < grid_dist {
        edge
    } else {
        grid
    }
}

/// F-045 D5/D8: a MIDI clip's note boundaries in arrangement ticks — every
/// note-on and note-off inside the clip's window. Data ticks are mapped
/// through `source_offset`, which is what lets a head trim hit a note even
/// when the data starts earlier than the window.
fn midi_content_edges(clip: &MidiClip, data: Option<&MidiData>) -> Vec<u32> {
    let Some(data) = data else {
        return Vec::new();
    };
    let window_end = clip
        .source_offset
        .saturating_add(i64::from(clip.span_ticks));
    let mut edges = Vec::with_capacity(data.notes().len() * 2);
    for note in data.notes() {
        let on = note.start;
        let off = on.saturating_add(note.length.max(1));
        for tick in [on, off] {
            if tick < clip.source_offset || tick > window_end {
                continue;
            }
            let arrangement = i64::from(clip.start_ticks)
                .saturating_add(tick)
                .saturating_sub(clip.source_offset);
            if let Ok(tick) = u32::try_from(arrangement) {
                edges.push(tick);
            }
        }
    }
    edges
}

/// Control-clip counterpart: the anchors are the only content boundaries a
/// curve has, so both ends of the window can land exactly on one.
fn curve_content_edges(clip: &ControlClip, data: Option<&CurveData>) -> Vec<u32> {
    let Some(data) = data else {
        return Vec::new();
    };
    let window_end = clip
        .source_offset
        .saturating_add(i64::from(clip.span_ticks));
    data.points
        .iter()
        .filter_map(|point| {
            let tick = i64::from(point.tick);
            if tick < clip.source_offset || tick > window_end {
                return None;
            }
            u32::try_from(
                i64::from(clip.start_ticks)
                    .saturating_add(tick)
                    .saturating_sub(clip.source_offset),
            )
            .ok()
        })
        .collect()
}

/// I6: the snapped start of a head trim.
///
/// Clamped to `[0, origin_start + origin_span - 1 beat]`: the drag adjusts the
/// left trim both ways (F-041 M10.7) — deeper to the right, restore to the
/// left (bounded by the arrangement start; the model layer caps the restore
/// at the window's data start) — and never closes the clip past one beat
/// (F-045 D10: the floor is a beat, not a bar, so short clips stay usable at
/// fast tempos). The beat length is the one at the clip origin.
pub(crate) fn trim_head_start(
    pointer_tick: f32,
    origin_start: u32,
    origin_span: u32,
    meter: &MeterMap,
    snap: Snap,
    edges: &[u32],
    px_per_tick: f32,
) -> u32 {
    let beat = meter.ticks_per_beat_at(origin_start).max(1);
    let max_start = origin_start
        .saturating_add(origin_span)
        .saturating_sub(beat);
    snap_with_magnet(meter, pointer_tick, snap, edges, px_per_tick).clamp(0, max_start)
}

/// The insertion row a track-reorder drag points at, plus the screen y the
/// insert indicator should draw at. `rows` are the MIDI lane rects in
/// track order; `to` is the insertion index in ORIGINAL track coordinates
/// (0..=rows.len() — above row 0, between rows, or below the last row);
/// `to == from` / `to == from + 1` are identity drops the caller skips.
/// `None` when there are no rows.
fn reorder_target(ptr_y: f32, rows: &[Rect]) -> Option<(usize, f32)> {
    let first = rows.first()?;
    if ptr_y <= first.top() {
        return Some((0, first.top()));
    }
    for (i, rect) in rows.iter().enumerate() {
        if ptr_y <= rect.bottom() {
            let (to, y) = if ptr_y < rect.center().y {
                (i, rect.top())
            } else {
                (i + 1, rect.bottom())
            };
            return Some((to, y));
        }
    }
    let last = rows.last().expect("rows is non-empty (checked above)");
    Some((rows.len(), last.bottom()))
}

/// The old→new index permutation a MIDI-track reorder produces: the track
/// at `from` is removed and re-inserted so it ends up just before original
/// index `to` (the geometry's insertion semantics). Reordering is applied
/// atomically at the document level (track table, per-track node `track`
/// fields, `MidiTrack` cable indices all move together); this permutation
/// is the shared math the app applies and the tests verify.
pub(crate) fn track_permutation(len: usize, from: usize, to: usize) -> Vec<usize> {
    let insert_at = if to > from { to - 1 } else { to };
    (0..len)
        .map(|old| {
            if old == from {
                insert_at
            } else {
                let r = if old > from { old - 1 } else { old };
                if r >= insert_at { r + 1 } else { r }
            }
        })
        .collect()
}

/// Marks repeat seams inside a clip block: the first period stays plain, each
/// following period gets a faint tint and a dashed seam. Matches the
/// sequencer's `start + k·loop` tiling, so a single-period clip looks clearly
/// different from a tiled one.
fn draw_tile_seams(
    painter: &egui::Painter,
    rect: Rect,
    loop_ticks: u32,
    px_per_tick: f32,
    seam_color: Color32,
) {
    if loop_ticks == 0 || px_per_tick <= 0.0 {
        return;
    }
    let loop_px = loop_ticks as f32 * px_per_tick;
    if loop_px < 1.0 {
        return;
    }
    let mut seam = rect.left() + loop_px;
    let mut guard = 0;
    while seam < rect.right() - 0.5 && guard < 1024 {
        let band = Rect::from_min_max(
            pos2(seam, rect.top()),
            pos2((seam + loop_px).min(rect.right()), rect.bottom()),
        );
        painter.rect_filled(
            band,
            0.0,
            Color32::from_rgba_unmultiplied(255, 255, 255, 14),
        );
        let mut y = rect.top() + 1.0;
        while y < rect.bottom() - 1.0 {
            let y1 = (y + 2.5).min(rect.bottom() - 1.0);
            painter.line_segment(
                [pos2(seam, y), pos2(seam, y1)],
                Stroke::new(1.0, seam_color),
            );
            y += 5.0;
        }
        seam += loop_px;
        guard += 1;
    }
}

/// Draws a read-only note preview inside one MIDI clip block (2026-11-04,
/// same role as [`draw_control_preview`] for curve clips).
///
/// Notes are laid out at their windows position (x) and pitch (y, adaptive
/// range) and clipped to the block. A looping clip (`repeat`) repeats the
/// content past `length_ticks`; a plain window goes blank there, matching the
/// sequencer. There is no editing here: notes are edited in the piano roll.
/// F-041 M10.5: shows where the content actually lives inside the window.
/// A thin line spans the first..last event. A manual trim that cuts into that
/// content draws a full-height zig-zag band along the clipped edge — corner
/// teeth were too small to tell a trimmed edge from a plain one. An adaptive
/// fit never cuts, so it reads as "flush" (no band).
fn draw_content_extent(
    painter: &egui::Painter,
    rect: Rect,
    content_start: i64,
    content_end: i64,
    source_offset: i64,
    span_ticks: u32,
) {
    let span = i64::from(span_ticks.max(1));
    if span <= 0 || rect.width() < 6.0 {
        return;
    }
    let window_end = source_offset.saturating_add(span);
    let x_of =
        |tick: i64| rect.left() + ((tick - source_offset) as f32 / span as f32) * rect.width();
    let x0 = x_of(content_start).clamp(rect.left(), rect.right());
    let x1 = x_of(content_end).clamp(rect.left(), rect.right());
    if x1 > x0 + 1.0 {
        painter.line_segment(
            [pos2(x0, rect.bottom() - 2.0), pos2(x1, rect.bottom() - 2.0)],
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(140, 175, 215, 135)),
        );
    }
    // F-041 M10.5: a trimmed edge wears a full-height zig-zag band — short
    // diagonal strokes stacked down the clipped side, unmistakable next to a
    // plain edge.
    draw_crop_teeth(
        painter,
        rect,
        content_start < source_offset,
        content_end > window_end,
    );
}

/// Full-height zig-zag down the clip's cropped edge(s).
///
/// Shared by every lane kind (F-048 gives audio the same mark): `left` / `right`
/// say which side the window cuts into the content. Corner teeth were too
/// small to tell a trimmed edge from a plain one.
fn draw_crop_teeth(painter: &egui::Painter, rect: Rect, left: bool, right: bool) {
    const TOOTH_W: f32 = 4.0;
    const TOOTH_H: f32 = 5.0;
    let tooth = Stroke::new(1.3, Color32::from_rgba_unmultiplied(175, 215, 255, 255));
    if left {
        let mut y = rect.top() + 1.0;
        while y + TOOTH_H <= rect.bottom() {
            painter.line_segment(
                [
                    pos2(rect.left() + 1.0, y),
                    pos2(rect.left() + 1.0 + TOOTH_W, y + TOOTH_H),
                ],
                tooth,
            );
            y += TOOTH_H;
        }
    }
    if right {
        let mut y = rect.top() + 1.0;
        while y + TOOTH_H <= rect.bottom() {
            painter.line_segment(
                [
                    pos2(rect.right() - 1.0 - TOOTH_W, y),
                    pos2(rect.right() - 1.0, y + TOOTH_H),
                ],
                tooth,
            );
            y += TOOTH_H;
        }
    }
}

/// F-056: one fade ramp inside an audio clip body. The line runs from the
/// fully-attenuated corner up to unity `fade_px` from that edge; the square
/// marks the draggable end (drawn while the clip is hovered, so an idle clip
/// shows only its real fades).
fn draw_fade(
    painter: &egui::Painter,
    rect: Rect,
    fade_px: f32,
    fade_in: bool,
    color: Color32,
    handle: bool,
) {
    let x_fade = if fade_in {
        (rect.left() + fade_px).min(rect.right())
    } else {
        (rect.right() - fade_px).max(rect.left())
    };
    if fade_px >= 0.5 {
        let (from, to) = if fade_in {
            (pos2(rect.left(), rect.bottom()), pos2(x_fade, rect.top()))
        } else {
            (pos2(x_fade, rect.top()), pos2(rect.right(), rect.bottom()))
        };
        painter.line_segment([from, to], Stroke::new(1.0, color));
    }
    if handle {
        let square = Rect::from_center_size(pos2(x_fade, rect.top() + 1.5), Vec2::splat(5.0));
        painter.rect_filled(square, 1.0, color);
    }
}

fn draw_midi_preview(
    painter: &egui::Painter,
    rect: Rect,
    span_ticks: u32,
    source_offset: i64,
    loop_ticks: Option<u32>,
    data: &glitcherz_model::MidiData,
) {
    let notes = data.notes();
    if notes.is_empty() || span_ticks == 0 || rect.width() < 6.0 || rect.height() < 6.0 {
        return;
    }
    let content_start = notes.iter().map(|note| note.start).min().unwrap_or(0);
    let content_end = notes
        .iter()
        .map(|note| note.start.saturating_add(note.length))
        .max()
        .unwrap_or(0);
    draw_content_extent(
        painter,
        rect,
        content_start,
        content_end,
        source_offset,
        span_ticks,
    );
    let mut lo = u8::MAX;
    let mut hi = 0u8;
    for n in notes {
        lo = lo.min(n.note);
        hi = hi.max(n.note);
    }
    let lo = i32::from(lo).saturating_sub(2).max(0);
    let hi = (i32::from(hi) + 2).min(127);
    let pitch_span = (hi - lo).max(11) as f32;
    let usable = (rect.height() - 2.0).max(1.0);
    let row_h = (usable / (pitch_span + 1.0)).max(1.0);
    let note_h = (row_h - 0.5).max(1.0);
    let span = i64::from(span_ticks.max(1));
    let length = i64::from(data.length_ticks.max(1));
    let looping = loop_ticks.is_some();
    let period = loop_ticks.map_or(length, |loop_ticks| i64::from(loop_ticks.max(1)));
    // A head trim can move the window past the content: nothing to draw.
    if source_offset >= length {
        return;
    }
    let offset = source_offset.max(0);
    // The content ends at `length - offset` inside the window; only a
    // looping clip fills the rest (F-041 revision).
    let play_end = if looping {
        span
    } else {
        span.min(length - offset)
    };
    let px_per_tick = rect.width() / span as f32;
    if px_per_tick <= 0.0 || play_end <= 0 {
        return;
    }
    let color = Color32::from_rgba_unmultiplied(215, 232, 255, 220);
    let cycles = if looping {
        (play_end + offset).div_euclid(period) + 2
    } else {
        1
    };
    for k in 0..cycles.min(1024) {
        for n in notes {
            // Same phase formula as the sequencer: `note.start - offset + k·length`.
            let local = n.start - offset + k * period;
            let start = local.max(0);
            let end = (local + n.length.max(1)).min(play_end);
            if end <= start || start >= span {
                continue;
            }
            let x0 = rect.left() + start as f32 * px_per_tick;
            let x1 = (rect.left() + end as f32 * px_per_tick)
                .max(x0 + 1.0)
                .min(rect.right());
            if x1 <= rect.left() || x0 >= rect.right() {
                continue;
            }
            let pitch = i32::from(n.note).clamp(lo, hi);
            let y = rect.top() + 1.0 + (hi - pitch) as f32 * row_h;
            let y1 = (y + note_h).min(rect.bottom() - 1.0);
            painter.rect_filled(Rect::from_min_max(pos2(x0, y), pos2(x1, y1)), 0.5, color);
        }
    }
}

/// Draws a read-only curve preview inside one control clip block (U12).
///
/// The preview samples the clip's curve with the **same** interpolation the
/// engine uses (`glitcherz_model::sample_curve`) over the clip's span. A
/// looping clip wraps past `length_ticks`; a plain window goes blank there
/// (F-041 revision) — exactly what plays, mirrored on the block. There is
/// no editing here: anchors are edited in the Edit tab (spec §8 D14).
fn draw_control_preview(
    painter: &egui::Painter,
    rect: Rect,
    span_ticks: u32,
    source_offset: i64,
    loop_ticks: Option<u32>,
    data: &glitcherz_model::CurveData,
) {
    if data.points.is_empty() || span_ticks == 0 || rect.width() < 6.0 || rect.height() < 6.0 {
        return;
    }
    if let (Some(first), Some(last)) = (data.points.first(), data.points.last()) {
        draw_content_extent(
            painter,
            rect,
            i64::from(first.tick),
            i64::from(last.tick).saturating_add(1),
            source_offset,
            span_ticks,
        );
    }
    let height = rect.height() - 2.0;
    // Anchors are normalized (`curve-map.md` D1): the preview shows the stored
    // shape, the same way the Edit tab does, with no target axis involved.
    let value_y = |value: f32| rect.bottom() - 1.0 - crate::curve::y_of(value) * height;
    let color = Color32::from_rgb(150, 200, 250);
    let span = f64::from(span_ticks.max(1));
    let span_px = rect.width();
    let length = f64::from(data.length_ticks.max(1));
    let offset = source_offset as f64;
    let looping = loop_ticks.is_some();
    let period = loop_ticks.map_or(length, |loop_ticks| f64::from(loop_ticks.max(1)));
    if offset >= length {
        return;
    }
    let play_end = if looping {
        span
    } else {
        span.min(length - offset)
    };
    if play_end <= 0.0 {
        return;
    }
    let mut prev: Option<Pos2> = None;
    let mut x = rect.left();
    while x <= rect.right() + 0.5 {
        let local = (f64::from(x - rect.left()) / f64::from(span_px)) * span;
        if local >= play_end {
            break;
        }
        let phase = if looping {
            (offset + local).rem_euclid(period)
        } else {
            offset + local
        };
        if let Some(value) = glitcherz_model::sample_curve(&data.points, data.interp, phase) {
            let p = pos2(x, value_y(value));
            if let Some(prev) = prev {
                painter.line_segment([prev, p], Stroke::new(1.5, color));
            }
            prev = Some(p);
        }
        x += 2.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The tests lock the 4/4 behavior: bar_ticks is the document's meter in
    // production, the constant is the 4/4 case they exercise.
    use glitcherz_model::{AutoPoint, MeterMarker, MidiClip, Note, TICKS_PER_BAR, TimeSignature};

    /// A single-segment meter at `(numerator, denominator)` (Met M4).
    fn meter(signature: (u8, u8)) -> MeterMap {
        MeterMap::new(TimeSignature::new(signature.0, signature.1), &[])
    }

    /// Seconds per tick at 120 BPM / 960 PPQ — the base-tempo conversion the
    /// placement helpers take (U11 D3); MIDI/control clips ignore it.
    const SPT: f64 = 60.0 / (120.0 * 960.0);

    /// F-047: the wheel and the `-` / `=` keys share one anchor formula — the
    /// tick under `anchor` must land on the same screen x after the step.
    #[test]
    fn zoom_time_axis_keeps_the_anchor_tick_in_place() {
        let ctx = egui::Context::default();
        let scroll_id = Id::unique("test_scroll");
        let mut state = TimelineState {
            px_per_bar: 56.0,
            rows_viewport: Some(Rect::from_min_max(pos2(100.0, 40.0), pos2(900.0, 400.0))),
            ..TimelineState::default()
        };
        let anchor = 500.0;
        let old_ppt = state.px_per_bar / TICKS_PER_BAR as f32;
        let tick = (anchor - 100.0) / old_ppt;

        let target = state
            .zoom_time_axis(&ctx, scroll_id, TICKS_PER_BAR, anchor, ZOOM_STEP)
            .expect("the first step is inside the bounds");
        assert!((state.px_per_bar - 56.0 * ZOOM_STEP).abs() < 1e-4);

        // `x(tick) = viewport.min.x + tick * ppt - offset`; the anchored tick
        // has to come back to the same x, or the step drifts the view.
        let new_ppt = state.px_per_bar / TICKS_PER_BAR as f32;
        let x = 100.0 + tick * new_ppt - target.x;
        assert!((x - anchor).abs() < 1e-2, "anchored tick moved to {x}");
        assert_eq!(target.y, 0.0);
    }

    /// A step into the clamp reports "nothing to compensate", so the caller
    /// leaves the scroll offset alone instead of pinning the view.
    #[test]
    fn zoom_time_axis_reports_the_clamped_end() {
        let ctx = egui::Context::default();
        let scroll_id = Id::unique("test_scroll");
        let mut state = TimelineState {
            px_per_bar: PX_PER_BAR_MAX,
            rows_viewport: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(800.0, 400.0))),
            ..TimelineState::default()
        };

        assert!(
            state
                .zoom_time_axis(&ctx, scroll_id, TICKS_PER_BAR, 400.0, ZOOM_STEP)
                .is_none()
        );
        assert_eq!(state.px_per_bar, PX_PER_BAR_MAX);
    }

    /// F-041 M9: Shift-click selects the same-track span between the anchor
    /// and the clicked clip, ordered by start tick rather than clip index.
    #[test]
    fn shift_click_selects_a_same_track_range() {
        let lane = TimelineLane::Midi;
        let mut state = TimelineState::default();
        let mut clips = vec![MidiClip::default(); 4];
        // Deliberately out of start order: 3, 1, 2, 0 bars.
        clips[0].start_ticks = 3 * TICKS_PER_BAR;
        clips[1].start_ticks = TICKS_PER_BAR;
        clips[2].start_ticks = 2 * TICKS_PER_BAR;
        clips[3].start_ticks = 0;

        select_clip_click(&mut state, &clips, lane, 0, 1, false, false, false);
        assert_eq!(
            state.selection,
            vec![ClipSel {
                lane,
                track: 0,
                clip: 1
            }]
        );

        select_clip_click(&mut state, &clips, lane, 0, 0, true, false, false);
        let picked: Vec<usize> = state.selection.iter().map(|sel| sel.clip).collect();
        assert_eq!(picked, vec![1, 2, 0], "start order, anchor..clicked");

        // A cross-track Shift falls back to a single clip.
        select_clip_click(&mut state, &clips, lane, 1, 3, true, false, false);
        assert_eq!(
            state.selection,
            vec![ClipSel {
                lane,
                track: 1,
                clip: 3
            }]
        );
    }

    /// Ctrl keeps toggling one clip at a time (the pre-M9 behavior).
    #[test]
    fn ctrl_click_toggles_a_single_clip() {
        let lane = TimelineLane::Midi;
        let mut state = TimelineState::default();
        let clips = vec![MidiClip::default(); 3];
        select_clip_click(&mut state, &clips, lane, 0, 0, false, false, false);
        select_clip_click(&mut state, &clips, lane, 0, 1, false, true, false);
        assert_eq!(state.selection.len(), 2);
        select_clip_click(&mut state, &clips, lane, 0, 0, false, true, false);
        assert_eq!(
            state.selection,
            vec![ClipSel {
                lane,
                track: 0,
                clip: 1
            }]
        );
    }

    /// I6 + F-041 M10.7: the head-trim start is grid-snapped, restores left of
    /// the drag origin (down to the arrangement start), and always leaves at
    /// least one BEAT of clip (F-045 D10 — a bar floor was too coarse).
    #[test]
    fn head_trim_start_is_snapped_and_clamped() {
        let bar = TICKS_PER_BAR;
        let beat = TICKS_PER_BAR / 4;
        let start = 2 * bar;
        let span = 4 * bar;
        // Pointer left of the origin: restores all the way to the start.
        assert_eq!(
            trim_head_start(
                0.0,
                start,
                span,
                &meter((4, 4)),
                Snap::musical(SnapGrid::Bar),
                &[],
                0.0
            ),
            0
        );
        // Inside the clip: follows the bar grid.
        assert_eq!(
            trim_head_start(
                (3 * bar) as f32 + 20.0,
                start,
                span,
                &meter((4, 4)),
                Snap::musical(SnapGrid::Bar),
                &[],
                0.0
            ),
            3 * bar
        );
        // Past the tail: the tail keeps one beat.
        assert_eq!(
            trim_head_start(
                (99 * bar) as f32,
                start,
                span,
                &meter((4, 4)),
                Snap::musical(SnapGrid::Bar),
                &[],
                0.0
            ),
            start + span - beat
        );
    }

    /// F-045 D6/D8: a dragged edge within the magnet radius lands exactly on a
    /// note boundary even when that boundary is off the grid; beyond the radius
    /// (or with Ctrl) the grid wins.
    #[test]
    fn the_magnet_wins_inside_its_radius_and_loses_outside() {
        let map = meter((4, 4));
        let beat = Snap::musical(SnapGrid::Beat);
        // A note-off at 1000, deliberately off the 960 beat grid. 8 px at
        // 1 tick/px is a 8-tick radius.
        let edges = [1000u32];
        assert_eq!(
            snap_with_magnet(&map, 996.0, beat, &edges, 1.0),
            1000,
            "within 8 px the note-off wins"
        );
        assert_eq!(
            snap_with_magnet(&map, 940.0, beat, &edges, 1.0),
            960,
            "outside the radius the beat grid wins"
        );
        assert_eq!(
            snap_with_magnet(&map, 996.0, Snap::OFF, &edges, 1.0),
            996,
            "Ctrl disables the magnet and the grid alike"
        );
    }

    /// F-045 D7: an exact tie stays on the grid — a magnet that sometimes wins
    /// a tie would flicker between two equally valid answers.
    #[test]
    fn the_magnet_yields_to_the_grid_on_a_tie() {
        let map = meter((4, 4));
        let beat = Snap::musical(SnapGrid::Beat);
        // Grid line 960 and boundary 960: same tick, so the grid answers.
        assert_eq!(snap_with_magnet(&map, 960.0, beat, &[960], 1.0), 960);
        // Midway between grid (960) and boundary (1000): 40 > 8 px at 1:1.
        assert_eq!(snap_with_magnet(&map, 980.0, beat, &[1000], 1.0), 960);
    }

    /// F-045 D5/D8: a clip whose data starts before the window still exposes
    /// the boundaries that fall inside it, mapped into arrangement ticks.
    #[test]
    fn content_edges_are_mapped_through_the_source_offset() {
        let data = MidiData {
            name: String::new(),
            sequence: glitcherz_model::Sequence {
                notes: vec![
                    glitcherz_model::Note {
                        start: 0,
                        length: 480,
                        ..glitcherz_model::Note::default()
                    },
                    glitcherz_model::Note {
                        start: 960,
                        length: 480,
                        ..glitcherz_model::Note::default()
                    },
                ],
                ctrls: Vec::new(),
            },
            length_ticks: 4 * TICKS_PER_BAR,
        };
        // Window starts at data tick 960 and sits at arrangement tick 3840:
        // the second note's on/off map to 3840 and 4320; the first note is
        // behind the window start and drops out.
        let clip = MidiClip {
            start_ticks: TICKS_PER_BAR,
            span_ticks: 2 * TICKS_PER_BAR,
            source_offset: 960,
            ..MidiClip::default()
        };
        assert_eq!(
            midi_content_edges(&clip, Some(&data)),
            vec![TICKS_PER_BAR, TICKS_PER_BAR + 480]
        );
        assert_eq!(midi_content_edges(&clip, None), Vec::<u32>::new());
    }

    /// F-041 M10.7: a head trim moves the window (positive delta) and a
    /// restore moves it back (negative delta); the content is untouched.
    #[test]
    fn head_trim_moves_the_window_without_touching_content() {
        let mut clip = MidiClip {
            start_ticks: 0,
            span_ticks: 2 * TICKS_PER_BAR,
            source_offset: 0,
            ..MidiClip::default()
        };
        let delta: i64 = 1200;
        clip.retain_from(delta, SPT);
        assert_eq!(clip.source_offset, delta);
        assert_eq!(clip.span_ticks as i64, 2 * i64::from(TICKS_PER_BAR) - delta);
        // Restore: bounded at the data start (offset never goes below 0).
        clip.retain_from(-delta - 500, SPT);
        assert_eq!(clip.source_offset, 0, "restore stops at the data start");
        assert_eq!(
            clip.span_ticks as i64,
            2 * i64::from(TICKS_PER_BAR),
            "the window is whole again"
        );
    }

    /// W3a: clip names are optional and the `Placement` helpers are the
    /// single read/write path the timeline uses for all three clip kinds.
    #[test]
    fn clip_names_are_optional_and_writable() {
        let mut midi = MidiClip::default();
        assert!(Placement::name(&midi).is_empty());
        Placement::set_name(&mut midi, "Verse".to_owned());
        assert_eq!(Placement::name(&midi), "Verse");

        let mut control = ControlClip::default();
        Placement::set_name(&mut control, "Sweep".to_owned());
        assert_eq!(Placement::name(&control), "Sweep");

        let mut audio = AudioClip::default();
        Placement::set_name(&mut audio, "Vox".to_owned());
        assert_eq!(Placement::name(&audio), "Vox");
    }

    /// W3b: one grouped clip expands the selection to every member — across
    /// tracks and lane kinds; ungrouped clips stay untouched.
    #[test]
    fn group_selection_expands_across_tracks_and_lanes() {
        let mut midi = vec![MidiTrack::default(), MidiTrack::default()];
        midi[0].clips.push(MidiClip {
            group: Some(1),
            ..MidiClip::default()
        });
        midi[1].clips.push(MidiClip {
            group: Some(1),
            ..MidiClip::default()
        });
        midi[1].clips.push(MidiClip::default());
        let mut control = vec![ControlTrack::default()];
        control[0].clips.push(ControlClip {
            group: Some(1),
            ..ControlClip::default()
        });
        let mut audio = vec![AudioTrack::default()];
        audio[0].clips.push(AudioClip {
            group: Some(2),
            ..AudioClip::default()
        });

        let start = vec![ClipSel {
            lane: TimelineLane::Midi,
            track: 0,
            clip: 0,
        }];
        let expanded = expand_group_selection(&midi, &control, &audio, &start);
        assert_eq!(expanded.len(), 3, "two MIDI + one control member");
        assert!(expanded.contains(&ClipSel {
            lane: TimelineLane::Control,
            track: 0,
            clip: 0,
        }));
        assert!(
            !expanded.iter().any(|sel| sel.lane == TimelineLane::Audio),
            "another group's clips must stay out"
        );

        // An ungrouped selection is returned unchanged.
        let lone = vec![ClipSel {
            lane: TimelineLane::Midi,
            track: 1,
            clip: 1,
        }];
        assert_eq!(expand_group_selection(&midi, &control, &audio, &lone), lone);
    }

    /// W3c: Ctrl+A takes every clip of every lane, in table order; empty
    /// tracks and empty tables contribute nothing.
    #[test]
    fn all_clips_covers_every_lane_in_table_order() {
        let mut midi = vec![MidiTrack::default(), MidiTrack::default()];
        midi[0].clips.push(MidiClip::default());
        midi[0].clips.push(MidiClip::default());
        midi[1].clips.push(MidiClip::default());
        let mut control = vec![ControlTrack::default()];
        control[0].clips.push(ControlClip::default());
        let mut audio = vec![AudioTrack::default()];
        audio[0].clips.push(AudioClip::default());

        let all = all_clips(&midi, &control, &audio);
        assert_eq!(all.len(), 5, "three MIDI + one control + one audio");
        assert_eq!(
            all[0],
            ClipSel {
                lane: TimelineLane::Midi,
                track: 0,
                clip: 0
            }
        );
        assert_eq!(
            all[2],
            ClipSel {
                lane: TimelineLane::Midi,
                track: 1,
                clip: 0
            }
        );
        assert_eq!(
            all[3],
            ClipSel {
                lane: TimelineLane::Control,
                track: 0,
                clip: 0
            }
        );
        assert_eq!(
            all[4],
            ClipSel {
                lane: TimelineLane::Audio,
                track: 0,
                clip: 0
            }
        );
        // Nothing loaded: nothing to select (the caller reports it).
        assert!(all_clips(&[], &[], &[]).is_empty());
        assert!(all_clips(&[MidiTrack::default()], &[], &[]).is_empty());
    }

    /// 2026-11-04: a mixed-kind selection clamps the shared row delta
    /// against EACH kind's own row count (intersection of all limits).
    #[test]
    fn clamp_row_delta_respects_each_kind() {
        let midi_top = ClipSel {
            lane: TimelineLane::Midi,
            track: 0,
            clip: 0,
        };
        let ctrl_top = ClipSel {
            lane: TimelineLane::Control,
            track: 0,
            clip: 0,
        };
        // Two MIDI rows, one control row, both groups at track 0: the
        // control group (single row) forbids moving in either direction.
        let mixed = vec![
            ClipSel {
                lane: TimelineLane::Midi,
                track: 0,
                clip: 0,
            },
            ClipSel {
                lane: TimelineLane::Control,
                track: 0,
                clip: 0,
            },
        ];
        assert_eq!(clamp_row_delta(1, &mixed, 2, 1, 0), 0);
        assert_eq!(clamp_row_delta(-1, &mixed, 2, 1, 0), 0);
        // MIDI-only selection: one row up is free, one row down is free.
        assert_eq!(clamp_row_delta(1, &[midi_top], 2, 1, 0), 1);
        assert_eq!(clamp_row_delta(-1, &[midi_top], 2, 1, 0), 0);
        // Control-only selection stays within its single row.
        assert_eq!(clamp_row_delta(1, &[ctrl_top], 2, 1, 0), 0);
    }

    /// F-041 M11: the tile modal counts copies, one per current clip width.
    #[test]
    fn tile_targets_counts_copies() {
        let clip = MidiClip {
            start_ticks: 0,
            span_ticks: 4 * TICKS_PER_BAR,
            ..MidiClip::default()
        };
        let midi = vec![MidiTrack {
            clips: vec![clip],
            ..MidiTrack::default()
        }];
        let modal = Modal {
            kind: ModalKind::Tile,
            origin: vec![ClipSel {
                lane: TimelineLane::Midi,
                track: 0,
                clip: 0,
            }],
            grab: pos2(100.0, 100.0),
        };
        let target = |dx_bars: f32, tracks: &[MidiTrack]| {
            tile_targets(
                &modal,
                Some(pos2(100.0 + dx_bars * 56.0, 100.0)),
                56.0,
                TICKS_PER_BAR,
                tracks,
                &[],
                SPT,
            )
            .unwrap()
        };
        // No movement: one copy (the clip itself).
        assert_eq!(target(0.0, &midi)[0].count, 1);
        // Partial travel does not count until a full clip width.
        assert_eq!(target(2.0, &midi)[0].count, 1);
        assert_eq!(target(4.0, &midi)[0].count, 2);
        assert_eq!(target(8.0, &midi)[0].count, 3);
        // Left of the grab point never drops below one copy.
        assert_eq!(target(-3.0, &midi)[0].count, 1);
        assert_eq!(target(4.0, &midi)[0].span_ticks, 4 * TICKS_PER_BAR);

        let one_bar = vec![MidiTrack {
            clips: vec![MidiClip {
                start_ticks: 0,
                span_ticks: TICKS_PER_BAR,
                ..MidiClip::default()
            }],
            ..MidiTrack::default()
        }];
        assert_eq!(target(1.0, &one_bar)[0].count, 2);
    }

    /// F-041: a long window can be split; both halves share the content.
    #[test]
    fn a_long_window_can_be_split() {
        let mut clips = vec![MidiClip {
            start_ticks: 0,
            span_ticks: 2 * TICKS_PER_BAR,
            source_offset: 0,
            data: 7,
            ..MidiClip::default()
        }];
        assert!(split_clip_in(
            &mut clips,
            TICKS_PER_BAR + TICKS_PER_BAR / 2,
            0,
            SPT
        ));
        assert_eq!(clips.len(), 2);
        assert_eq!(clips[0].data, 7);
        assert_eq!(clips[1].data, 7);
        assert_eq!(
            clips[1].source_offset,
            i64::from(TICKS_PER_BAR + TICKS_PER_BAR / 2)
        );
    }

    /// W3a: F2 targets the first selection entry on the focused row and
    /// refuses stale indices / other lanes.
    #[test]
    fn f2_targets_the_selected_clip_on_its_own_row() {
        let clips = vec![
            MidiClip {
                name: "Verse".to_owned(),
                ..MidiClip::default()
            },
            MidiClip::default(),
        ];
        let sel = |lane, track, clip| ClipSel { lane, track, clip };

        assert_eq!(
            clip_rename_target(
                &[sel(TimelineLane::Midi, 1, 0)],
                TimelineLane::Midi,
                1,
                &clips
            ),
            Some((sel(TimelineLane::Midi, 1, 0), "Verse".to_owned()))
        );
        assert_eq!(
            clip_rename_target(
                &[sel(TimelineLane::Midi, 1, 1)],
                TimelineLane::Midi,
                1,
                &clips
            ),
            Some((sel(TimelineLane::Midi, 1, 1), String::new()))
        );
        // Wrong track / wrong lane: not this row's business.
        assert_eq!(
            clip_rename_target(
                &[sel(TimelineLane::Midi, 0, 0)],
                TimelineLane::Midi,
                1,
                &clips
            ),
            None
        );
        assert_eq!(
            clip_rename_target(
                &[sel(TimelineLane::Audio, 1, 0)],
                TimelineLane::Midi,
                1,
                &clips
            ),
            None
        );
        // Stale index.
        assert_eq!(
            clip_rename_target(
                &[sel(TimelineLane::Midi, 1, 9)],
                TimelineLane::Midi,
                1,
                &clips
            ),
            None
        );
        assert_eq!(clip_rename_target(&[], TimelineLane::Midi, 1, &clips), None);
    }

    /// U12: the read-only curve preview on a control clip block draws a
    /// normal clip and is a silent no-op for degenerate inputs (empty curve,
    /// zero span, tiny rect) — it must never panic inside the lane draw.
    #[test]
    fn control_preview_handles_degenerate_inputs() {
        let curve = glitcherz_model::CurveData {
            points: vec![
                AutoPoint {
                    tick: 0,
                    value: 0.0,
                },
                AutoPoint {
                    tick: TICKS_PER_BAR / 2,
                    value: 127.0,
                },
            ],
            length_ticks: TICKS_PER_BAR,
            ..glitcherz_model::CurveData::default()
        };
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(360.0, 120.0));
        let mut viewports = egui::ViewportIdMap::default();
        viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                inner_rect: Some(screen),
                ..Default::default()
            },
        );
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            viewports,
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |root| {
            egui::CentralPanel::default().show(root, |ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(300.0, 60.0), egui::Sense::hover());
                let painter = ui.painter_at(rect);
                draw_control_preview(
                    &painter,
                    rect,
                    TICKS_PER_BAR,
                    0,
                    Some(TICKS_PER_BAR),
                    &curve,
                );
                // Degenerate cases: empty curve, and a rect too small to draw.
                draw_control_preview(
                    &painter,
                    rect,
                    TICKS_PER_BAR,
                    0,
                    None,
                    &glitcherz_model::CurveData::default(),
                );
                let tiny = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3.0, 3.0));
                draw_control_preview(&painter, tiny, TICKS_PER_BAR, 0, None, &curve);
            });
        });
        out.textures_delta.clear();
    }

    /// 2026-11-04: the MIDI note preview is a silent no-op for degenerate
    /// inputs (empty notes, zero span, tiny rect) and tiles a tiled clip.
    #[test]
    fn midi_preview_handles_degenerate_inputs() {
        let data = glitcherz_model::MidiData {
            name: String::new(),
            sequence: glitcherz_model::Sequence {
                notes: vec![
                    Note {
                        start: 0,
                        length: 240,
                        note: 60,
                        ..Note::default()
                    },
                    Note {
                        start: i64::from(TICKS_PER_BAR) / 2,
                        length: 480,
                        note: 67,
                        ..Note::default()
                    },
                ],
                ctrls: Vec::new(),
            },
            length_ticks: TICKS_PER_BAR,
        };
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(360.0, 120.0));
        let mut viewports = egui::ViewportIdMap::default();
        viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                inner_rect: Some(screen),
                ..Default::default()
            },
        );
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            viewports,
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |root| {
            egui::CentralPanel::default().show(root, |ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(300.0, 60.0), egui::Sense::hover());
                let painter = ui.painter_at(rect);
                draw_midi_preview(
                    &painter,
                    rect,
                    2 * TICKS_PER_BAR,
                    0,
                    Some(TICKS_PER_BAR),
                    &data,
                );
                draw_midi_preview(
                    &painter,
                    rect,
                    2 * TICKS_PER_BAR,
                    0,
                    None,
                    &glitcherz_model::MidiData::default(),
                );
                let tiny = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3.0, 3.0));
                draw_midi_preview(&painter, tiny, 2 * TICKS_PER_BAR, 0, None, &data);
            });
        });
        out.textures_delta.clear();
    }

    fn clip(start: u32, span: u32) -> MidiClip {
        MidiClip {
            start_ticks: start,
            span_ticks: span,
            ..MidiClip::default()
        }
    }

    #[test]
    fn knife_targets_the_bar_line_under_the_pointer() {
        let clips = vec![clip(0, 8 * TICKS_PER_BAR)];
        // 2.6 bars in → snaps to bar 3.
        let tick = 2.6 * TICKS_PER_BAR as f32;
        assert_eq!(
            knife_target(
                &clips,
                tick,
                &meter((4, 4)),
                SPT,
                Snap::musical(SnapGrid::Bar),
                &[],
                0.0
            ),
            Some((0, 3 * TICKS_PER_BAR)),
            "the cut lands on the nearest bar line"
        );
    }

    #[test]
    fn knife_rejects_cuts_without_a_bar_on_both_sides() {
        let clips = vec![clip(0, 2 * TICKS_PER_BAR)];
        // Middle of a 2-bar clip snaps to bar 1 — valid.
        assert_eq!(
            knife_target(
                &clips,
                TICKS_PER_BAR as f32,
                &meter((4, 4)),
                SPT,
                Snap::musical(SnapGrid::Bar),
                &[],
                0.0
            ),
            Some((0, TICKS_PER_BAR))
        );
        // Near the start edge: snap lands on bar 0 → zero-length left half.
        assert_eq!(
            knife_target(
                &clips,
                0.2 * TICKS_PER_BAR as f32,
                &meter((4, 4)),
                SPT,
                Snap::musical(SnapGrid::Bar),
                &[],
                0.0
            ),
            None
        );
        // Near the end edge: snap lands on the clip's end → zero right half.
        assert_eq!(
            knife_target(
                &clips,
                1.8 * TICKS_PER_BAR as f32,
                &meter((4, 4)),
                SPT,
                Snap::musical(SnapGrid::Bar),
                &[],
                0.0
            ),
            None
        );
        // One-bar clips can never be split.
        assert_eq!(
            knife_target(
                &[clip(4 * TICKS_PER_BAR, TICKS_PER_BAR)],
                4.4 * TICKS_PER_BAR as f32,
                &meter((4, 4)),
                SPT,
                Snap::musical(SnapGrid::Bar),
                &[],
                0.0
            ),
            None
        );
    }

    /// F-045 D1: with the default Beat grid the blade lands on beats, and the
    /// "both sides" margin shrinks from a bar to a beat — otherwise a beat
    /// cut near a clip edge would still be refused as if it were a bar cut.
    #[test]
    fn knife_cuts_on_beats_when_the_grid_is_a_beat() {
        let beat = TICKS_PER_BAR / 4;
        let clips = vec![clip(0, 4 * TICKS_PER_BAR)];
        assert_eq!(
            knife_target(
                &clips,
                (3 * beat) as f32 + 100.0,
                &meter((4, 4)),
                SPT,
                Snap::musical(SnapGrid::Beat),
                &[],
                0.0
            ),
            Some((0, 3 * beat)),
            "the cut lands on the nearest beat"
        );
        // Two beats of clip: a cut on the middle beat is legal (one beat on
        // each side), which a bar-wide margin would have refused.
        let short = vec![clip(0, 2 * beat)];
        assert_eq!(
            knife_target(
                &short,
                beat as f32,
                &meter((4, 4)),
                SPT,
                Snap::musical(SnapGrid::Beat),
                &[],
                0.0
            ),
            Some((0, beat))
        );
        // The edges themselves still have nothing to cut.
        assert_eq!(
            knife_target(
                &short,
                20.0,
                &meter((4, 4)),
                SPT,
                Snap::musical(SnapGrid::Beat),
                &[],
                0.0
            ),
            None
        );
    }

    #[test]
    fn knife_misses_empty_lane() {
        let clips = vec![clip(0, 4 * TICKS_PER_BAR)];
        assert_eq!(
            knife_target(
                &clips,
                6.0 * TICKS_PER_BAR as f32,
                &meter((4, 4)),
                SPT,
                Snap::musical(SnapGrid::Bar),
                &[],
                0.0
            ),
            None
        );
    }

    #[test]
    fn snapping_follows_the_document_meter() {
        // 6/8 bars are 2880 ticks: a clip of four 4/4 bars spans 15360 ticks,
        // i.e. 5.33 six-eight bars, so a pointer at 1.6 bars of 6/8 snaps to
        // bar 2 = 5760 — not to a 4/4 line.
        const SIX_EIGHT: u32 = 2880;
        let clips = vec![clip(0, 4 * TICKS_PER_BAR)];
        assert_eq!(
            knife_target(
                &clips,
                1.6 * SIX_EIGHT as f32,
                &meter((6, 8)),
                SPT,
                Snap::musical(SnapGrid::Bar),
                &[],
                0.0
            ),
            Some((0, 2 * SIX_EIGHT))
        );
        assert_eq!(
            Snap::musical(SnapGrid::Bar).at(&meter((6, 8)), 1.6 * SIX_EIGHT as f32),
            2 * SIX_EIGHT
        );
        // A 3/4 clip of exactly one bar still cannot be cut (one bar minimum
        // on both sides), even though it is shorter than a 4/4 bar.
        let short = vec![clip(0, SIX_EIGHT)];
        assert_eq!(
            knife_target(
                &short,
                0.4 * SIX_EIGHT as f32,
                &meter((6, 8)),
                SPT,
                Snap::musical(SnapGrid::Bar),
                &[],
                0.0
            ),
            None
        );
    }

    #[test]
    fn bar_lines_follow_meter_segments() {
        // 6/8 for five bars, then 4/4. Numbering is global and continuous.
        let six_eight = TimeSignature::new(6, 8);
        let map = MeterMap::new(
            six_eight,
            &[MeterMarker {
                tick: 2880 * 5,
                signature: TimeSignature::COMMON,
            }],
        );
        let mut lines = Vec::new();
        for_each_bar_line(&map, 0.0, 25_000.0, |bar, tick, bar_ticks| {
            lines.push((bar, tick, bar_ticks));
        });
        assert_eq!(
            &lines[..8],
            &[
                (0, 0, 2880),
                (1, 2880, 2880),
                (2, 5760, 2880),
                (3, 8640, 2880),
                (4, 11_520, 2880),
                (5, 14_400, 3840),
                (6, 18_240, 3840),
                (7, 22_080, 3840),
            ],
            "bar lines switch length and keep counting at the marker"
        );
    }

    #[test]
    fn snapping_switches_basis_at_a_meter_change() {
        let start = 4 * TICKS_PER_BAR;
        let map = MeterMap::new(
            TimeSignature::COMMON,
            &[MeterMarker {
                tick: start,
                signature: TimeSignature::new(6, 8),
            }],
        );
        // 4/4 side: still the 3840 grid.
        assert_eq!(
            Snap::musical(SnapGrid::Bar).at(&map, 3.6 * TICKS_PER_BAR as f32),
            start
        );
        // 6/8 side: grid relative to the segment, so 1.6 bars in snaps to the
        // second 2880 line.
        let t = (f64::from(start) + 1.6 * 2880.0) as f32;
        assert_eq!(Snap::musical(SnapGrid::Bar).at(&map, t), start + 2 * 2880);
        // Ctrl (Snap::OFF) lands on the nearest tick, not a bar line.
        assert_eq!(Snap::OFF.at(&map, 100.4), 100);
    }

    #[test]
    fn meter_drag_stays_sorted_and_off_tick_zero() {
        let markers = [
            MeterMarker {
                tick: 2880,
                signature: TimeSignature::new(6, 8),
            },
            MeterMarker {
                tick: 9600,
                signature: TimeSignature::new(3, 4),
            },
        ];
        // The first marker may not reach tick 0.
        assert_eq!(clamp_meter_tick(&markers, 0, 0), 1);
        // ... nor cross the next one.
        assert_eq!(clamp_meter_tick(&markers, 0, 99_999), 9599);
        // The last one may not cross the previous.
        assert_eq!(clamp_meter_tick(&markers, 1, 0), 2881);
        assert_eq!(clamp_meter_tick(&markers, 1, 30_000), 30_000);
    }

    #[test]
    fn split_halves_keep_start_end_and_content() {
        let mut clip = MidiClip {
            start_ticks: 2 * TICKS_PER_BAR,
            span_ticks: 4 * TICKS_PER_BAR,
            data: 3,
            ..MidiClip::default()
        };
        clip.legacy_sequence.notes = vec![
            Note {
                start: 0,
                length: 240,
                note: 60,
                ..Note::default()
            },
            // Crosses the cut at 2 bars: continues in both halves.
            Note {
                start: 3 * i64::from(TICKS_PER_BAR) / 2,
                length: i64::from(TICKS_PER_BAR),
                note: 62,
                ..Note::default()
            },
            Note {
                start: 5 * i64::from(TICKS_PER_BAR) / 2,
                length: 240,
                note: 64,
                ..Note::default()
            },
        ];
        let mut clips = vec![clip];
        let at = 4 * TICKS_PER_BAR;
        assert!(split_clip_in(&mut clips, at, 0, SPT));
        assert_eq!(clips.len(), 2);
        // Left: same start, ends at the cut.
        assert_eq!(clips[0].start_ticks, 2 * TICKS_PER_BAR);
        assert_eq!(clips[0].span_ticks, 2 * TICKS_PER_BAR);
        assert_eq!(clips[0].source_offset, 0);
        // Right: starts at the cut and shares the content.
        assert_eq!(clips[1].start_ticks, at);
        assert_eq!(clips[1].span_ticks, 2 * TICKS_PER_BAR);
        assert_eq!(clips[1].source_offset, i64::from(2 * TICKS_PER_BAR));
        assert_eq!(clips[0].data, clips[1].data);
    }

    #[test]
    fn split_shifts_control_curve_anchors() {
        let mut clip = ControlClip {
            start_ticks: TICKS_PER_BAR,
            span_ticks: 2 * TICKS_PER_BAR,
            data: 4,
            ..ControlClip::default()
        };
        clip.legacy_curve = vec![
            AutoPoint {
                tick: 0,
                value: 0.0,
            },
            AutoPoint {
                tick: TICKS_PER_BAR,
                value: 0.5,
            },
            AutoPoint {
                tick: 3 * TICKS_PER_BAR / 2,
                value: 1.0,
            },
        ];
        let mut clips = vec![clip];
        let at = 2 * TICKS_PER_BAR;
        assert!(split_clip_in(&mut clips, at, 0, SPT));
        // Left keeps its window and the shared curve content.
        assert_eq!(clips[0].span_ticks, TICKS_PER_BAR);
        assert_eq!(clips[0].source_offset, 0);
        // Right starts at the cut and points into the same content.
        assert_eq!(clips[1].start_ticks, at);
        assert_eq!(clips[1].span_ticks, TICKS_PER_BAR);
        assert_eq!(clips[1].source_offset, i64::from(TICKS_PER_BAR));
        assert_eq!(clips[0].data, clips[1].data);
    }

    #[test]
    fn split_refuses_edges_and_out_of_bounds() {
        let mut clips = vec![clip(0, 2 * TICKS_PER_BAR)];
        assert!(!split_clip_in(&mut clips, 0, 0, SPT), "at the start");
        assert!(
            !split_clip_in(&mut clips, 2 * TICKS_PER_BAR, 0, SPT),
            "at the end"
        );
        assert!(
            !split_clip_in(&mut clips, TICKS_PER_BAR, 5, SPT),
            "bad index"
        );
        assert_eq!(clips.len(), 1, "failed splits must not mutate");
    }

    #[test]
    fn split_respects_the_per_track_cap() {
        let mut clips: Vec<MidiClip> = (0..MAX_CLIPS_PER_TRACK)
            .map(|i| clip(i as u32 * 2 * TICKS_PER_BAR, 2 * TICKS_PER_BAR))
            .collect();
        assert!(!split_clip_in(&mut clips, TICKS_PER_BAR, 0, SPT));
        assert_eq!(clips.len(), MAX_CLIPS_PER_TRACK);
    }

    #[test]
    fn row_delta_clamps_globally_not_per_clip() {
        // Selection on rows 0 and 1 of three rows: delta +2 must clamp to
        // +1 so the whole group fits, not push row 1 out.
        let sel = vec![
            ClipSel {
                lane: TimelineLane::Midi,
                track: 0,
                clip: 0,
            },
            ClipSel {
                lane: TimelineLane::Midi,
                track: 1,
                clip: 0,
            },
        ];
        assert_eq!(clamp_row_delta(2, &sel, 3, 0, 0), 1);
        // Track 0 anchors the group: no downward move at all.
        assert_eq!(clamp_row_delta(-5, &sel, 3, 0, 0), 0);
        // Selection on rows 1 and 2 can move down by one, not further.
        let low = vec![
            ClipSel {
                lane: TimelineLane::Midi,
                track: 1,
                clip: 0,
            },
            ClipSel {
                lane: TimelineLane::Midi,
                track: 2,
                clip: 0,
            },
        ];
        assert_eq!(clamp_row_delta(-1, &low, 3, 0, 0), -1);
        assert_eq!(clamp_row_delta(-5, &low, 3, 0, 0), -1);
    }

    #[test]
    fn full_coverage_is_refused_but_crossing_is_not() {
        // Target 0..8 fully covers 2..4: refused.
        assert!(fully_covers((0, 8), &[(2, 2)]));
        // Target 0..4 crosses 2..6: partial overlap, allowed.
        assert!(!fully_covers((0, 4), &[(2, 4)]));
        // Touching edges are not coverage.
        assert!(!fully_covers((0, 4), &[(4, 2)]));
    }

    #[test]
    fn grab_moves_by_bars_and_rows_within_kind() {
        let midi = vec![MidiTrack {
            clips: vec![clip(2 * TICKS_PER_BAR, 2 * TICKS_PER_BAR)],
            ..MidiTrack::default()
        }];
        let modal = Modal {
            kind: ModalKind::Grab { locked: None },
            origin: vec![ClipSel {
                lane: TimelineLane::Midi,
                track: 0,
                clip: 0,
            }],
            grab: pos2(100.0, 100.0),
        };
        // Pointer 1.6 bars right, one row down.
        let ptr = pos2(100.0 + 1.6 * 56.0, 100.0 + ROW_HEIGHT);
        let targets = grab_targets(
            &modal,
            Some(ptr),
            56.0,
            TICKS_PER_BAR,
            ROW_HEIGHT,
            2,
            1,
            0,
            &midi,
            &[],
            &[],
            SPT,
        )
        .unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].to_track, 1);
        // 1.6 bars → rounds to 2 bars.
        assert_eq!(targets[0].start_ticks, 4 * TICKS_PER_BAR);
        // X locks the movement to the time axis: the row delta dies.
        let locked = Modal {
            kind: ModalKind::Grab {
                locked: Some(Axis::Time),
            },
            ..modal.clone()
        };
        let targets = grab_targets(
            &locked,
            Some(ptr),
            56.0,
            TICKS_PER_BAR,
            ROW_HEIGHT,
            2,
            1,
            0,
            &midi,
            &[],
            &[],
            SPT,
        )
        .unwrap();
        assert_eq!(targets[0].to_track, 0);
        assert_eq!(targets[0].start_ticks, 4 * TICKS_PER_BAR);
        // Y locks the movement to the rows: the bar delta dies.
        let row_locked = Modal {
            kind: ModalKind::Grab {
                locked: Some(Axis::Row),
            },
            ..modal.clone()
        };
        let targets = grab_targets(
            &row_locked,
            Some(ptr),
            56.0,
            TICKS_PER_BAR,
            ROW_HEIGHT,
            2,
            1,
            0,
            &midi,
            &[],
            &[],
            SPT,
        )
        .unwrap();
        assert_eq!(targets[0].to_track, 1);
        assert_eq!(targets[0].start_ticks, 2 * TICKS_PER_BAR);
    }

    #[test]
    fn timeline_state_defaults() {
        let state = TimelineState::default();
        assert_eq!(state.px_per_bar, 56.0);
        // View navigation starts at the identity (base row height, no
        // pending reorder, no recorded row geometry yet).
        assert_eq!(state.row_zoom, 1.0);
        assert_eq!(state.reorder, None);
        assert_eq!(state.rows_rect, None);
    }

    /// The reorder permutation: applying `perm[old] = new` to a track list
    /// must equal remove(from) + insert at the original-index target.
    #[test]
    fn track_permutation_matches_remove_insert() {
        // Track 0 dropped below track 2 ([A,B,C] → [B,A,C]).
        assert_eq!(track_permutation(3, 0, 2), vec![1, 0, 2]);
        // Track 2 lifted to the top ([A,B,C] → [C,A,B]).
        assert_eq!(track_permutation(3, 2, 0), vec![1, 2, 0]);
        // Track 1 pushed to the end ([A,B,C] → [A,C,B]).
        assert_eq!(track_permutation(3, 1, 3), vec![0, 2, 1]);
        // Identity neighbours: dropping onto yourself or just below is a
        // no-op the caller filters, and the permutation reflects that.
        assert_eq!(track_permutation(3, 1, 1), vec![0, 1, 2]);
        assert_eq!(track_permutation(3, 1, 2), vec![0, 1, 2]);
        // The permutation is a bijection for every from/to pair.
        for len in 1..=6usize {
            for from in 0..len {
                for to in 0..=len {
                    let perm = track_permutation(len, from, to);
                    let mut seen = vec![false; len];
                    for &new in &perm {
                        assert!(!seen[new], "duplicate target index in {perm:?}");
                        seen[new] = true;
                    }
                }
            }
        }
    }

    /// The reorder drop target: pointer position → insertion row +
    /// indicator y, in original track coordinates.
    #[test]
    fn reorder_target_picks_the_insertion_row() {
        let rows = vec![
            Rect::from_min_size(pos2(100.0, 0.0), Vec2::new(500.0, 28.0)),
            Rect::from_min_size(pos2(100.0, 28.0), Vec2::new(500.0, 28.0)),
            Rect::from_min_size(pos2(100.0, 56.0), Vec2::new(500.0, 28.0)),
        ];
        // Above everything: insert at the top.
        assert_eq!(reorder_target(-10.0, &rows), Some((0, 0.0)));
        // Upper half of row 1: insert before it.
        assert_eq!(reorder_target(30.0, &rows), Some((1, 28.0)));
        // Lower half of row 1: insert after it.
        assert_eq!(reorder_target(48.0, &rows), Some((2, 56.0)));
        // Below everything: insert at the end.
        assert_eq!(reorder_target(500.0, &rows), Some((3, 84.0)));
        // No rows: nothing to target.
        assert_eq!(reorder_target(10.0, &[]), None);
    }

    #[test]
    fn stretch_keeps_one_bar_minimum() {
        let midi = vec![MidiTrack {
            clips: vec![clip(2 * TICKS_PER_BAR, 2 * TICKS_PER_BAR)],
            ..MidiTrack::default()
        }];
        let grab = pos2(0.0, 0.0);
        // End edge, pointer 3 bars left: span would go negative → clamps
        // to one bar.
        let end = Modal {
            kind: ModalKind::Stretch { start_edge: false },
            origin: vec![ClipSel {
                lane: TimelineLane::Midi,
                track: 0,
                clip: 0,
            }],
            grab,
        };
        let targets = stretch_targets(
            &end,
            Some(pos2(-3.0 * 56.0, 0.0)),
            56.0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &midi,
            &[],
            &[],
            SPT,
        )
        .unwrap();
        assert_eq!(targets[0].span_ticks, TICKS_PER_BAR);
        assert_eq!(targets[0].start_ticks, 2 * TICKS_PER_BAR);
        // F-041 M10.7: the start edge adjusts the head trim — pointer 3 bars
        // right trims deeper, clamped at one bar kept (2 bars + 1 bar deep).
        let start = Modal {
            kind: ModalKind::Stretch { start_edge: true },
            origin: vec![ClipSel {
                lane: TimelineLane::Midi,
                track: 0,
                clip: 0,
            }],
            grab,
        };
        let targets = stretch_targets(
            &start,
            Some(pos2(3.0 * 56.0, 0.0)),
            56.0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &midi,
            &[],
            &[],
            SPT,
        )
        .unwrap();
        assert_eq!(targets[0].start_ticks, 3 * TICKS_PER_BAR);
        assert_eq!(targets[0].span_ticks, TICKS_PER_BAR);
    }

    // ---- U11: audio clips take the same modal geometry ------------------

    fn audio_clip(start_ticks: u32, source_offset: f64, source_len: f64) -> AudioClip {
        AudioClip {
            path: "a.wav".to_string(),
            start_ticks,
            source_offset,
            source_len,
            gain: 1.0,
            ..AudioClip::default()
        }
    }

    /// F-056: only audio clips expose a fade pair; the placement trait's
    /// default keeps MIDI / control clips out of the handle code entirely.
    #[test]
    fn fades_are_audio_only() {
        let mut audio = audio_clip(0, 0.0, 2.0);
        assert_eq!(audio.fades(), (0.0, 0.0));
        audio.fade_in_s = 0.25;
        audio.fade_out_s = 1.5;
        assert_eq!(audio.fades(), (0.25, 1.5));

        let midi = MidiClip::default();
        assert_eq!(midi.fades(), (0.0, 0.0));
        assert_eq!(ControlClip::default().fades(), (0.0, 0.0));
    }

    /// U11 D3: the audio tick span is derived from the seconds window at the
    /// base tempo (2.0 s = one 3840-tick bar at 120 BPM).
    #[test]
    fn audio_clip_geometry_derives_the_span_from_seconds() {
        let audio = vec![AudioTrack {
            name: String::new(),
            clips: vec![audio_clip(TICKS_PER_BAR, 0.25, 4.0)],
        }];
        let sel = ClipSel {
            lane: TimelineLane::Audio,
            track: 0,
            clip: 0,
        };
        let (start, span) = clip_geometry(&[], &[], &audio, SPT, sel).unwrap();
        assert_eq!(start, TICKS_PER_BAR);
        assert_eq!(span, 2 * TICKS_PER_BAR, "4.0 s = two bars at 120 BPM");
    }

    /// U11: the G modal moves audio clips (three-table geometry).
    #[test]
    fn audio_clips_arm_the_grab_modal() {
        let audio = vec![AudioTrack {
            name: String::new(),
            clips: vec![audio_clip(TICKS_PER_BAR, 0.0, 2.0)],
        }];
        let modal = Modal {
            kind: ModalKind::Grab { locked: None },
            origin: vec![ClipSel {
                lane: TimelineLane::Audio,
                track: 0,
                clip: 0,
            }],
            grab: pos2(100.0, 100.0),
        };
        let ptr = pos2(100.0 + 2.0 * 56.0, 100.0);
        let targets = grab_targets(
            &modal,
            Some(ptr),
            56.0,
            TICKS_PER_BAR,
            ROW_HEIGHT,
            0,
            0,
            1,
            &[],
            &[],
            &audio,
            SPT,
        )
        .unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].to_track, 0);
        assert_eq!(targets[0].start_ticks, 3 * TICKS_PER_BAR);
    }

    /// U11: the T modal changes an audio clip's derived span (the app layer
    /// turns it into a seconds-window trim).
    #[test]
    fn audio_clip_stretch_targets_grow_the_derived_span() {
        let audio = vec![AudioTrack {
            name: String::new(),
            clips: vec![audio_clip(TICKS_PER_BAR, 0.0, 4.0)],
        }];
        let modal = Modal {
            kind: ModalKind::Stretch { start_edge: false },
            origin: vec![ClipSel {
                lane: TimelineLane::Audio,
                track: 0,
                clip: 0,
            }],
            grab: pos2(100.0, 100.0),
        };
        let ptr = pos2(100.0 + 1.0 * 56.0, 100.0);
        let targets = stretch_targets(
            &modal,
            Some(ptr),
            56.0,
            TICKS_PER_BAR,
            TICKS_PER_BAR,
            &[],
            &[],
            &audio,
            SPT,
        )
        .unwrap();
        assert_eq!(targets[0].start_ticks, TICKS_PER_BAR);
        assert_eq!(targets[0].span_ticks, 3 * TICKS_PER_BAR);
    }
}
