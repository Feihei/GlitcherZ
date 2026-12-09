//! MIDI note editing (the piano roll's command surface).
//!
//! Every command follows the same contract: it locates its target, mutates
//! through [`Session::project_mut`], restores the sequence sort invariant,
//! and returns the note's new index. Returning the index matters — sorting
//! permutes the vector, so an index-based selection held across the call
//! would otherwise point at a different note.

use glitcherz_model::Note;
use serde_json::{Value, json};

use crate::registry::{always, i64_or, indices};
use crate::{Session, bad_params};

/// Every MIDI command.
pub fn specs() -> Vec<crate::CommandSpec> {
    vec![
        crate::cmd!(
            "midi.note_add",
            "Add Note",
            ["Midi"],
            None,
            "{track, clip, note, start_ticks, length_ticks?: 240, velocity?: 100, channel?: 0}",
            always,
            note_add
        ),
        crate::cmd!(
            "midi.note_edit",
            "Edit Note",
            ["Midi"],
            None,
            "{track, clip, index, note?, start_ticks?, length_ticks?, velocity?}",
            always,
            note_edit
        ),
        crate::cmd!(
            "midi.note_delete",
            "Delete Notes",
            ["Midi"],
            Some("Delete"),
            "{track, clip, indices: [n]}",
            always,
            note_delete
        ),
        crate::cmd!(
            "midi.notes_move",
            "Move Notes",
            ["Midi"],
            None,
            "{track, clip, indices: [n], ticks?: 0, semitones?: 0} → {indices: [n]}",
            always,
            notes_move
        ),
        crate::cmd!(
            "midi.notes_edit_delta",
            "Resize Notes",
            ["Midi"],
            None,
            "{track, clip, indices: [n], delta_start?: 0, delta_length?: 0} → {indices: [n]}",
            always,
            notes_edit_delta
        ),
        crate::cmd!(
            "midi.notes_duplicate",
            "Duplicate Notes",
            ["Midi"],
            Some("Duplicate"),
            "{track, clip, indices: [n]} → {indices: [n]}",
            always,
            notes_duplicate
        ),
        crate::cmd!(
            "midi.notes_paste",
            "Paste Notes",
            ["Midi"],
            None,
            "{track, clip, notes: [{start_ticks, length_ticks, note, velocity?, channel?}]} → {pasted, indices: [n]}",
            always,
            notes_paste
        ),
        crate::cmd!(
            "midi.notes_scale",
            "Scale Notes",
            ["Midi"],
            Some("Scale"),
            "{track, clip, indices: [n], pivot_tick, factor} → {indices: [n]}",
            always,
            notes_scale
        ),
        crate::cmd!(
            "midi.notes_split",
            "Split Notes",
            ["Midi"],
            Some("Split"),
            "{track, clip, cuts: [{index, tick}]} → {split: n, indices: [n]}",
            always,
            notes_split
        ),
        crate::cmd!(
            "midi.change_velocity",
            "Change Velocity",
            ["Midi", "Event"],
            None,
            "{track, clip, indices: [n], set?|add?|scale?}",
            crate::registry::has_notes,
            change_velocity
        ),
        crate::cmd!(
            "midi.quantize",
            "Quantize",
            ["Midi", "Event"],
            None,
            "{track, clip, indices?, grid_ticks?, strength? 0..1, swing? 0..1, include_within? 0..1, exclude_within? 0..1, quantize_ends?, preserve_duration?, random? 0..1}",
            always,
            quantize_cmd
        ),
        crate::cmd!(
            "midi.transpose",
            "Transpose",
            ["Midi", "Event"],
            None,
            "{track, clip, indices?, semitones}",
            always,
            transpose_cmd
        ),
        crate::cmd!(
            "midi.velocity_op",
            "Velocity Op",
            ["Midi", "Event"],
            None,
            "{track, clip, indices?, op: set|add|scale|limit|ramp|humanize, value?, from?, to?, min?, max?}",
            always,
            velocity_op_cmd
        ),
        crate::cmd!(
            "midi.duration_op",
            "Duration Op",
            ["Midi", "Event"],
            None,
            "{track, clip, indices?, op: set|add|scale|legato|remove_overlap, value?, gap?}",
            always,
            duration_op_cmd
        ),
        crate::cmd!(
            "midi.legato",
            "Legato",
            ["Midi", "Event"],
            None,
            "{track, clip, indices?, gap? 0} → {changed, indices: [n]}",
            always,
            legato_cmd
        ),
        crate::cmd!(
            "midi.glue",
            "Glue",
            ["Midi", "Event"],
            None,
            "{track, clip, indices?, gap? 0} → {merged, indices: [n]}",
            always,
            glue_cmd
        ),
        crate::cmd!(
            "midi.remove_overlap",
            "Remove Overlap",
            ["Midi", "Event"],
            None,
            "{track, clip, indices?} → {changed, indices: [n]}",
            always,
            remove_overlap_cmd
        ),
        crate::cmd!(
            "midi.randomize",
            "Randomize",
            ["Midi", "Event"],
            None,
            "{track, clip, indices?, pitch? ±semitones, start? ±ticks, length? ±ticks, velocity? ±, probability? 0..1, seed?}",
            always,
            randomize_cmd
        ),
        crate::cmd!(
            "midi.strum",
            "Strum",
            ["Midi", "Event"],
            None,
            "{track, clip, indices?, direction? up|down|alternate|random, spread_ticks?, group_window_ticks?, velocity_ramp?, jitter_ticks?, seed?}",
            always,
            strum_cmd
        ),
        crate::cmd!(query "midi.query", "Query Notes", [], None, "{track, clip}", always, query),
    ]
}

/// The `indices` parameter, or every note when absent (whole-clip operation).
fn indices_or_all(params: &Value, len: usize) -> Vec<usize> {
    let selected = indices(params, "indices");
    if selected.is_empty() {
        (0..len).collect()
    } else {
        selected
    }
}

fn quantize_cmd(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let options = glitcherz_model::QuantizeOptions {
        grid_ticks: i64_or(
            params,
            "grid_ticks",
            i64::from(glitcherz_model::TICKS_PER_STEP),
        ),
        strength: crate::registry::f64_or(params, "strength", 1.0) as f32,
        swing: crate::registry::f64_or(params, "swing", 0.0) as f32,
        include_within: crate::registry::f64_or(params, "include_within", 1.0) as f32,
        exclude_within: crate::registry::f64_or(params, "exclude_within", 0.0) as f32,
        quantize_ends: params
            .get("quantize_ends")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        preserve_duration: params
            .get("preserve_duration")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        random: crate::registry::f64_or(params, "random", 0.0) as f32,
    };
    let notes = notes_mut(session, "midi.quantize", params)?;
    let selected = indices_or_all(params, notes.len());
    glitcherz_model::apply_to_selected(notes, &selected, |slice| {
        glitcherz_model::quantize(slice, &options)
    });
    let chosen: Vec<Note> = selected
        .iter()
        .filter_map(|&index| notes.get(index).copied())
        .collect();
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "quantized": selected.len(), "indices": locate(notes, &chosen) }))
}

fn transpose_cmd(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let semitones = i64_or(params, "semitones", 0).clamp(-127, 127) as i32;
    let notes = notes_mut(session, "midi.transpose", params)?;
    let selected = indices_or_all(params, notes.len());
    glitcherz_model::apply_to_selected(notes, &selected, |slice| {
        glitcherz_model::transpose(slice, semitones)
    });
    let chosen: Vec<Note> = selected
        .iter()
        .filter_map(|&index| notes.get(index).copied())
        .collect();
    // Pitch is part of the sort key: same-start notes may reorder.
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "transposed": selected.len(), "indices": locate(notes, &chosen) }))
}

fn velocity_op_cmd(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let name = params.get("op").and_then(Value::as_str).unwrap_or("");
    let op = match name {
        "set" => glitcherz_model::VelocityOp::Set(i64_or(params, "value", 100).clamp(1, 127) as u8),
        "add" => {
            glitcherz_model::VelocityOp::Add(i64_or(params, "value", 0).clamp(-126, 126) as i32)
        }
        "scale" => {
            glitcherz_model::VelocityOp::Scale(crate::registry::f64_or(params, "value", 1.0) as f32)
        }
        "limit" => glitcherz_model::VelocityOp::Limit {
            min: i64_or(params, "min", 1).clamp(1, 127) as u8,
            max: i64_or(params, "max", 127).clamp(1, 127) as u8,
        },
        "ramp" => glitcherz_model::VelocityOp::Ramp {
            from: i64_or(params, "from", 40).clamp(1, 127) as u8,
            to: i64_or(params, "to", 100).clamp(1, 127) as u8,
        },
        "humanize" => {
            glitcherz_model::VelocityOp::Humanize(i64_or(params, "value", 20).clamp(0, 126) as u8)
        }
        other => {
            return Err(bad_params(
                "midi.velocity_op",
                format!("`op` must be set|add|scale|limit|ramp|humanize, got {other:?}"),
            ));
        }
    };
    let notes = notes_mut(session, "midi.velocity_op", params)?;
    let selected = indices_or_all(params, notes.len());
    glitcherz_model::apply_to_selected(notes, &selected, |slice| {
        glitcherz_model::apply_velocity(slice, &op, glitcherz_model::DEFAULT_SEED)
    });
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "changed": selected.len() }))
}

fn duration_op_cmd(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let name = params.get("op").and_then(Value::as_str).unwrap_or("");
    let op = match name {
        "set" => glitcherz_model::DurationOp::Set(i64_or(params, "value", 240)),
        "add" => glitcherz_model::DurationOp::Add(i64_or(params, "value", 0)),
        "scale" => {
            glitcherz_model::DurationOp::Scale(crate::registry::f64_or(params, "value", 1.0) as f32)
        }
        "legato" => glitcherz_model::DurationOp::Legato {
            gap: i64_or(params, "gap", 0),
        },
        "remove_overlap" => glitcherz_model::DurationOp::RemoveOverlap,
        other => {
            return Err(bad_params(
                "midi.duration_op",
                format!("`op` must be set|add|scale|legato|remove_overlap, got {other:?}"),
            ));
        }
    };
    let notes = notes_mut(session, "midi.duration_op", params)?;
    let selected = indices_or_all(params, notes.len());
    glitcherz_model::apply_to_selected(notes, &selected, |slice| {
        glitcherz_model::apply_duration(slice, &op)
    });
    let chosen: Vec<Note> = selected
        .iter()
        .filter_map(|&index| notes.get(index).copied())
        .collect();
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "changed": selected.len(), "indices": locate(notes, &chosen) }))
}

fn legato_cmd(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let gap = i64_or(params, "gap", 0).max(0);
    let notes = notes_mut(session, "midi.legato", params)?;
    let selected = indices_or_all(params, notes.len());
    let mut chosen: Vec<Note> = selected
        .iter()
        .filter_map(|&index| notes.get(index).copied())
        .collect();
    glitcherz_model::apply_duration(&mut chosen, &glitcherz_model::DurationOp::Legato { gap });
    for (&index, updated) in selected.iter().zip(chosen.iter()) {
        if let Some(slot) = notes.get_mut(index) {
            *slot = *updated;
        }
    }
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "changed": chosen.len(), "indices": locate(notes, &chosen) }))
}

fn glue_cmd(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let gap = i64_or(params, "gap", 0).max(0);
    let notes = notes_mut(session, "midi.glue", params)?;
    let selected = indices_or_all(params, notes.len());
    let before = selected.len();
    let survivors = glitcherz_model::glue_selected(
        notes,
        &glitcherz_model::GlueOptions { gap_ticks: gap },
        &selected,
    );
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({
        "merged": before.saturating_sub(survivors.len()),
        "indices": locate(notes, &survivors),
    }))
}

/// W4: random pitch / timing / duration / velocity perturbation over a
/// selection (or the whole clip). Every field is a **half-range**; the
/// probability skips notes instead of deleting them, preserving the ops
/// contract and the caller's selection count.
fn remove_overlap_cmd(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let notes = notes_mut(session, "midi.remove_overlap", params)?;
    let selected = indices_or_all(params, notes.len());
    glitcherz_model::apply_to_selected(notes, &selected, |slice| {
        glitcherz_model::apply_duration(slice, &glitcherz_model::DurationOp::RemoveOverlap)
    });
    let chosen: Vec<Note> = selected
        .iter()
        .filter_map(|&index| notes.get(index).copied())
        .collect();
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "changed": selected.len(), "indices": locate(notes, &chosen) }))
}

fn randomize_cmd(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let bar = i64::from(glitcherz_model::TICKS_PER_BAR);
    let options = glitcherz_model::RandomizeOptions {
        pitch: i64_or(params, "pitch", 0).clamp(0, 24) as i32,
        start: i64_or(params, "start", 0).clamp(0, 4 * bar),
        length: i64_or(params, "length", 0).clamp(0, 4 * bar),
        velocity: i64_or(params, "velocity", 0).clamp(0, 127) as u8,
        probability: crate::registry::f64_or(params, "probability", 1.0).clamp(0.0, 1.0) as f32,
    };
    let seed = params
        .get("seed")
        .and_then(Value::as_u64)
        .unwrap_or(glitcherz_model::DEFAULT_SEED);
    let notes = notes_mut(session, "midi.randomize", params)?;
    let selected = indices_or_all(params, notes.len());
    // Copy the selection, randomize it in one pass (the RNG stream must see
    // the whole selection, not one note at a time), then write back.
    let mut chosen: Vec<Note> = selected
        .iter()
        .filter_map(|&index| notes.get(index).copied())
        .collect();
    glitcherz_model::randomize(&mut chosen, &options, seed);
    for (&index, updated) in selected.iter().zip(chosen.iter()) {
        if let Some(slot) = notes.get_mut(index) {
            *slot = *updated;
        }
    }
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "randomized": chosen.len(), "indices": locate(notes, &chosen) }))
}

/// W5: stagger chord attacks. `direction` picks the attack order, `spread`
/// the gap, `group_window` the chord tolerance; lengths are untouched.
fn strum_cmd(session: &mut Session, params: &Value) -> crate::Result<Value> {
    use glitcherz_model::StrumDirection;
    let direction = match params
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("up")
    {
        "up" => StrumDirection::Up,
        "down" => StrumDirection::Down,
        "alternate" => StrumDirection::Alternate,
        "random" => StrumDirection::Random,
        other => {
            return Err(bad_params(
                "midi.strum",
                format!("`direction` must be up|down|alternate|random, got {other:?}"),
            ));
        }
    };
    let bar = i64::from(glitcherz_model::TICKS_PER_BAR);
    let options = glitcherz_model::StrumOptions {
        spread_ticks: i64_or(params, "spread_ticks", 0).clamp(0, 4 * bar),
        group_window_ticks: i64_or(params, "group_window_ticks", 0).clamp(0, 4 * bar),
        velocity_ramp: i64_or(params, "velocity_ramp", 0).clamp(-127, 127) as i32,
        jitter_ticks: i64_or(params, "jitter_ticks", 0).clamp(0, bar),
        direction,
    };
    let seed = params
        .get("seed")
        .and_then(Value::as_u64)
        .unwrap_or(glitcherz_model::DEFAULT_SEED);
    let notes = notes_mut(session, "midi.strum", params)?;
    let selected = indices_or_all(params, notes.len());
    let mut chosen: Vec<Note> = selected
        .iter()
        .filter_map(|&index| notes.get(index).copied())
        .collect();
    glitcherz_model::strum(&mut chosen, &options, seed);
    for (&index, updated) in selected.iter().zip(chosen.iter()) {
        if let Some(slot) = notes.get_mut(index) {
            *slot = *updated;
        }
    }
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "strummed": chosen.len(), "indices": locate(notes, &chosen) }))
}

/// Mutable shared content of the clip at `track`/`clip` (F-041).
fn data_mut<'a>(
    session: &'a mut Session,
    command: &str,
    params: &Value,
) -> crate::Result<&'a mut glitcherz_model::MidiData> {
    let track = i64_or(params, "track", 0).max(0) as usize;
    let clip = i64_or(params, "clip", 0).max(0) as usize;
    // Resolve the pool index first so the two table borrows never overlap.
    let data = session
        .project()
        .midi_tracks
        .get(track)
        .and_then(|t| t.clips.get(clip))
        .map(|clip| clip.data)
        .ok_or_else(|| bad_params(command, format!("no clip {clip} on track {track}")))?;
    session
        .project_mut()
        .midi_data
        .get_mut(data as usize)
        .ok_or_else(|| {
            bad_params(
                command,
                format!("clip {clip} on track {track} references missing data {data}"),
            )
        })
}

/// Mutable note slice of the targeted clip.
fn notes_mut<'a>(
    session: &'a mut Session,
    command: &str,
    params: &Value,
) -> crate::Result<&'a mut Vec<Note>> {
    Ok(data_mut(session, command, params)?.notes_mut())
}

/// Position of `note` in the sequence, by value.
fn index_of(notes: &[Note], note: &Note) -> usize {
    notes.iter().position(|n| n == note).unwrap_or(0)
}

/// New positions of `edited` notes after a sort: for each edited note in
/// order, the first not-yet-claimed equal note. Value-equal twins are
/// interchangeable, so first-match assignment is always valid — this is how
/// an index-based selection survives a command that re-sorts the clip.
fn locate(notes: &[Note], edited: &[Note]) -> Vec<usize> {
    let mut claimed = vec![false; notes.len()];
    let mut found = Vec::with_capacity(edited.len());
    for want in edited {
        if let Some((at, _)) = notes
            .iter()
            .enumerate()
            .find(|(at, note)| !claimed[*at] && *note == want)
        {
            claimed[at] = true;
            found.push(at);
        }
    }
    found
}

fn note_add(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let note = Note {
        start: i64_or(params, "start_ticks", 0),
        length: i64_or(params, "length_ticks", 240).max(1),
        note: i64_or(params, "note", 60).clamp(0, 127) as u8,
        velocity: i64_or(
            params,
            "velocity",
            i64::from(glitcherz_model::DEFAULT_VELOCITY),
        )
        .clamp(i64::from(glitcherz_model::MIN_VELOCITY), 127) as u8,
        channel: i64_or(params, "channel", 0).clamp(0, 15) as u8,
    };
    let notes = notes_mut(session, "midi.note_add", params)?;
    notes.push(note);
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    let index = index_of(notes, &note);
    Ok(json!({ "index": index, "notes": notes.len() }))
}

fn note_edit(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let raw = i64_or(params, "index", -1);
    if raw < 0 {
        return Err(bad_params("midi.note_edit", "`index` is required"));
    }
    let index = raw as usize;
    let notes = notes_mut(session, "midi.note_edit", params)?;
    let note = notes
        .get_mut(index)
        .ok_or_else(|| bad_params("midi.note_edit", "index out of range"))?;
    if let Some(value) = params.get("note").and_then(Value::as_i64) {
        note.note = value.clamp(0, 127) as u8;
    }
    if let Some(value) = params.get("start_ticks").and_then(Value::as_i64) {
        note.start = value.max(0);
    }
    if let Some(value) = params.get("length_ticks").and_then(Value::as_i64) {
        note.length = value.max(1);
    }
    if let Some(value) = params.get("velocity").and_then(Value::as_i64) {
        note.velocity = value.clamp(i64::from(glitcherz_model::MIN_VELOCITY), 127) as u8;
    }
    if let Some(value) = params.get("channel").and_then(Value::as_i64) {
        note.channel = value.clamp(0, 15) as u8;
    }
    let edited = *note;
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "note": edited, "index": index_of(notes, &edited) }))
}

fn note_delete(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let mut selected = indices(params, "indices");
    selected.sort_unstable();
    selected.dedup();
    let notes = notes_mut(session, "midi.note_delete", params)?;
    let before = notes.len();
    // Walk with an explicit position: `retain` cannot see the index, and
    // looking each note up by value would hit the wrong copy of a duplicate.
    let mut position = 0usize;
    notes.retain(|_| {
        let keep = !selected.contains(&position);
        position += 1;
        keep
    });
    Ok(json!({ "deleted": before - notes.len() }))
}

fn notes_move(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let selected = indices(params, "indices");
    let ticks = i64_or(params, "ticks", 0);
    let semitones = i64_or(params, "semitones", 0);
    let notes = notes_mut(session, "midi.notes_move", params)?;
    // The mutated values are what we relocate after the sort: the caller's
    // selection indices go stale the moment notes cross each other.
    let mut moved = Vec::with_capacity(selected.len());
    for (index, note) in notes.iter_mut().enumerate() {
        if selected.contains(&index) {
            note.start = (note.start + ticks).max(0);
            note.note = (i64::from(note.note) + semitones).clamp(0, 127) as u8;
            moved.push(*note);
        }
    }
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "moved": moved.len(), "indices": locate(notes, &moved) }))
}

/// Uniform resize of the selection: `delta_start` shifts every start (trim
/// the left edge), `delta_length` stretches every end (right edge / draw).
/// Per-note clamping (start ≥ 0, length ≥ 1) may swallow part of the delta;
/// the returned indices track where each edited note ended up.
fn notes_edit_delta(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let selected = indices(params, "indices");
    if selected.is_empty() {
        return Err(bad_params("midi.notes_edit_delta", "`indices` is required"));
    }
    let delta_start = i64_or(params, "delta_start", 0);
    let delta_length = i64_or(params, "delta_length", 0);
    if delta_start == 0 && delta_length == 0 {
        return Err(bad_params(
            "midi.notes_edit_delta",
            "at least one of `delta_start`, `delta_length` must be nonzero",
        ));
    }
    let notes = notes_mut(session, "midi.notes_edit_delta", params)?;
    let mut edited = Vec::with_capacity(selected.len());
    for (index, note) in notes.iter_mut().enumerate() {
        if selected.contains(&index) {
            note.start = (note.start + delta_start).max(0);
            note.length = (note.length + delta_length).max(1);
            edited.push(*note);
        }
    }
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "edited": edited.len(), "indices": locate(notes, &edited) }))
}

/// Copies of the selected notes (Ctrl + drag in the piano roll). Returns the
/// copies' new indices so the UI can select and drag *them* — value-equal to
/// the originals, so first-match assignment places them on the twin slots.
fn notes_duplicate(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let selected = indices(params, "indices");
    let notes = notes_mut(session, "midi.notes_duplicate", params)?;
    let copies: Vec<Note> = selected
        .iter()
        .filter_map(|index| notes.get(*index))
        .copied()
        .collect();
    if copies.is_empty() {
        return Err(bad_params(
            "midi.notes_duplicate",
            "`indices` must name existing notes",
        ));
    }
    notes.extend(copies.iter().copied());
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "created": copies.len(), "indices": locate(notes, &copies) }))
}

/// Appends a clipboard snapshot's notes (F-061 D8).
///
/// The piano roll applies the paste anchor itself (it owns the clipboard and
/// the playhead), so the command takes the notes verbatim — but it must still
/// be a command: that is what gets the write-time growth, the engine sync and
/// one undo step. Returns the pasted indices so the UI can select them.
fn notes_paste(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let pasted: Vec<Note> = params
        .get("notes")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .map(|note| Note {
                    start: note
                        .get("start_ticks")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .max(0),
                    length: note
                        .get("length_ticks")
                        .and_then(Value::as_i64)
                        .unwrap_or(240)
                        .max(1),
                    note: note
                        .get("note")
                        .and_then(Value::as_i64)
                        .unwrap_or(60)
                        .clamp(0, 127) as u8,
                    velocity: note
                        .get("velocity")
                        .and_then(Value::as_i64)
                        .unwrap_or(i64::from(glitcherz_model::DEFAULT_VELOCITY))
                        .clamp(i64::from(glitcherz_model::MIN_VELOCITY), 127)
                        as u8,
                    channel: note
                        .get("channel")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .clamp(0, 15) as u8,
                })
                .collect()
        })
        .unwrap_or_default();
    if pasted.is_empty() {
        return Err(bad_params(
            "midi.notes_paste",
            "`notes` must hold at least one note",
        ));
    }
    let notes = notes_mut(session, "midi.notes_paste", params)?;
    notes.extend(pasted.iter().copied());
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "pasted": pasted.len(), "indices": locate(notes, &pasted) }))
}

/// Time-scales the selection around `pivot_tick` by `factor` (the piano
/// roll's Scale command). The UI computes the factor from the pointer's
/// distance to the pivot relative to the grab distance; the command
/// clamps the result per note (start ≥ 0, length ≥ 1) and reports where
/// the edited notes landed after the re-sort.
fn notes_scale(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let selected = indices(params, "indices");
    if selected.is_empty() {
        return Err(bad_params("midi.notes_scale", "`indices` is required"));
    }
    let pivot_tick = i64_or(params, "pivot_tick", 0);
    let factor = crate::registry::f64_or(params, "factor", 1.0) as f32;
    if !factor.is_finite() || factor <= 0.0 {
        return Err(bad_params(
            "midi.notes_scale",
            "`factor` must be a positive number",
        ));
    }
    let notes = notes_mut(session, "midi.notes_scale", params)?;
    glitcherz_model::apply_to_selected(notes, &selected, |slice| {
        glitcherz_model::scale_notes(slice, pivot_tick, factor);
    });
    // The mutated values are what we relocate after the sort: the caller's
    // selection indices go stale the moment notes cross each other.
    let edited: Vec<Note> = selected
        .iter()
        .filter_map(|index| notes.get(*index).copied())
        .collect();
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "scaled": edited.len(), "indices": locate(notes, &edited) }))
}

/// Splits every selected note that spans `tick` into two halves (the Cut
/// command's `k`): pitch, velocity and channel are preserved on both
/// halves. A note that starts or ends exactly on the tick is left alone —
/// a zero-length half is unrepresentable. Selected notes that do not span
/// the tick stay selected, so the result reads as "the same selection,
/// cut where I clicked".
fn notes_split(session: &mut Session, params: &Value) -> crate::Result<Value> {
    use std::collections::BTreeMap;
    // `cuts`: [{"index": n, "tick": t}, ...] — one entry per cut point. The
    // knife gathers several in one stroke; a single cut is a one-entry
    // list. Multiple ticks on one note dice it into several pieces.
    let cuts: BTreeMap<usize, Vec<i64>> = params
        .get("cuts")
        .and_then(Value::as_array)
        .map(|list| {
            let mut map: BTreeMap<usize, Vec<i64>> = BTreeMap::new();
            for cut in list {
                if let (Some(index), Some(tick)) = (
                    cut.get("index").and_then(Value::as_u64),
                    cut.get("tick").and_then(Value::as_i64),
                ) {
                    map.entry(index as usize).or_default().push(tick.max(0));
                }
            }
            map
        })
        .unwrap_or_default();
    if cuts.is_empty() {
        return Err(bad_params("midi.notes_split", "`cuts` is required"));
    }
    let notes = notes_mut(session, "midi.notes_split", params)?;
    // Rebuild the vector: a split replaces one note with several, so the
    // length changes and the in-place op contract does not apply here.
    let mut cut = 0usize;
    let mut rebuilt: Vec<Note> = Vec::with_capacity(notes.len() + cuts.len());
    let mut results: Vec<Note> = Vec::new();
    for (index, note) in notes.iter().enumerate() {
        match cuts.get(&index) {
            None => rebuilt.push(*note),
            Some(ticks) => {
                let mut sorted: Vec<i64> = ticks.clone();
                sorted.sort_unstable();
                sorted.dedup();
                // Dice the note at every valid tick, in order.
                let mut pieces: Vec<Note> = vec![*note];
                for tick in sorted {
                    let Some(last) = pieces.last().copied() else {
                        continue; // unreachable: a note always starts with one piece
                    };
                    if last.start < tick && tick < last.end() {
                        pieces.pop();
                        pieces.push(Note {
                            length: tick - last.start,
                            ..last
                        });
                        pieces.push(Note {
                            start: tick,
                            length: last.end() - tick,
                            ..last
                        });
                        cut += 1;
                    }
                }
                if pieces.len() > 1 {
                    results.extend(pieces.iter().copied());
                    rebuilt.extend(pieces);
                } else {
                    rebuilt.push(*note);
                }
            }
        }
    }
    *notes = rebuilt;
    notes.sort_by_key(|n| (n.start, n.note, n.channel, n.length, n.velocity));
    Ok(json!({ "split": cut, "indices": locate(notes, &results) }))
}

fn change_velocity(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let selected = indices(params, "indices");
    let set = params.get("set").and_then(Value::as_i64);
    let add = params.get("add").and_then(Value::as_i64);
    let scale = params
        .get("scale")
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite());
    // `set_each` carries absolute per-note values ({"3": 90, ...}) — the
    // velocity lane's drag emits one frame with many targets, each at the
    // pointer height. Exempt from the set/add/scale requirement below.
    let set_each: Vec<(usize, i64)> = params
        .get("set_each")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| Some((k.parse::<usize>().ok()?, v.as_i64()?)))
                .collect()
        })
        .unwrap_or_default();
    if set.is_none() && add.is_none() && scale.is_none() && set_each.is_empty() {
        return Err(bad_params(
            "midi.change_velocity",
            "give `set`, `add`, `scale` or `set_each`",
        ));
    }
    let notes = notes_mut(session, "midi.change_velocity", params)?;
    let lo = i64::from(glitcherz_model::MIN_VELOCITY);
    let mut changed = 0usize;
    for (index, note) in notes.iter_mut().enumerate() {
        let next = if let Some(value) = set_each
            .iter()
            .find(|(target, _)| *target == index)
            .map(|(_, value)| *value)
        {
            value
        } else if !selected.contains(&index) {
            continue;
        } else if let Some(value) = set {
            value
        } else if let Some(value) = add {
            i64::from(note.velocity) + value
        } else {
            // The guard above rejects the call unless one of `set`/`add`/
            // `scale`/`set_each` is present, so `scale` is `Some` here;
            // 1.0 is a no-op fallback rather than a panic if that changes.
            (f64::from(note.velocity) * scale.unwrap_or(1.0)).round() as i64
        };
        note.velocity = next.clamp(lo, 127) as u8;
        changed += 1;
    }
    Ok(json!({ "changed": changed }))
}

fn query(session: &mut Session, params: &Value) -> crate::Result<Value> {
    let track = i64_or(params, "track", 0).max(0) as usize;
    let clip = i64_or(params, "clip", 0).max(0) as usize;
    let data = session
        .project()
        .midi_tracks
        .get(track)
        .and_then(|t| t.clips.get(clip))
        .map(|c| c.data)
        .ok_or_else(|| bad_params("midi.query", "no such clip"))?;
    let notes = session
        .project()
        .midi_data
        .get(data as usize)
        .map(|d| d.notes().to_vec())
        .ok_or_else(|| bad_params("midi.query", "clip references missing data"))?;
    Ok(json!({ "notes": notes }))
}
