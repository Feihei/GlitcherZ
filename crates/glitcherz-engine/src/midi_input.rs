//! Hardware MIDI input (R3, spec `.agents/spec/recording.md` §3.2).
//!
//! *Non-real-time*: [`MidiInputHub`] owns the `midir` connections, and their
//! callbacks run on the driver's own thread — never on the audio callback.
//! Every callback parses one raw message, resolves the routing snapshot shared
//! with the UI and pushes [`EngineCommand`]s straight into the command queue
//! through [`CommandSender`]. That is the whole point of the hub: a note played
//! on a keyboard controller reaches the engine at the next block boundary
//! instead of waiting for the UI's next frame (16-50 ms of avoidable latency).
//!
//! The document owns the binding ([`glitcherz_model::MidiSource::Device`] on a
//! keyboard node); this module only executes it. Nothing here knows what a
//! track, a take or a cable is — the UI resolves the node's cabled instruments
//! and hands over a target list.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use midir::{MidiInput, MidiInputConnection};

use crate::engine::CommandSender;
use crate::realtime::commands::{EngineCommand, NoteEvent};
use crate::realtime::sequencer::{RtCtrl, RtCtrlKind};

/// Where one hardware input port delivers its events.
///
/// A live performance source plays the instruments its node is cabled to. A
/// node wired into timeline recording inputs (R6) is taken over: its events go
/// to those tracks instead (D33), so the device plays and records through the
/// same path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidiTarget {
    /// One instrument node, addressed by engine node ID.
    Node(u64),
    /// A timeline MIDI track and its routed instruments (R6 D31). Notes and
    /// controllers both take this path.
    Track(usize),
}

/// Upper bound on targets copied out of the routing lock per message. The
/// callback copies into a stack array so it never allocates; a snapshot longer
/// than this is truncated (the document's fan-out cap is far smaller).
const MAX_CALLBACK_TARGETS: usize = 8;

/// What one open port's callback reads: the live destination list plus the
/// notes the port has turned on and not yet turned off.
///
/// The held table is what lets the hub **release** a controller's notes when
/// the route changes underneath it — the node retargeted, muted, or the port
/// disappearing. A controller never sends note-offs for keys it was still
/// holding when the destination stopped listening, so without this table those
/// notes stay stuck on forever.
struct PortRoute {
    /// Live destinations (see [`MidiTarget`]).
    targets: Vec<MidiTarget>,
    /// 128 pitches, never allocated: the callback must not allocate, and MIDI
    /// pitches are a fixed `0..=127` domain. Channels are folded together
    /// because [`NoteEvent`] carries no channel — a note held on any channel is
    /// held, which is also how the engine hears it downstream.
    held: [bool; 128],
    /// A route that arrived while notes were sounding. Applied when the last
    /// key comes up (F-064 D8), so clicking another synth mid-chord moves the
    /// *next* note instead of splitting the held chord across two instruments.
    /// Muting is not deferred: it has to cut what is sounding right away.
    pending: Option<Vec<MidiTarget>>,
}

impl PortRoute {
    fn new(targets: Vec<MidiTarget>) -> Self {
        Self {
            targets,
            held: [false; 128],
            pending: None,
        }
    }

    /// Records the note state one parsed message implies, and reports whether
    /// it released the **last** sounding pitch — that edge is what a deferred
    /// retarget waits for, and it has to be an event: a player who lifts a key
    /// and presses the next one inside one UI frame never shows an empty table
    /// to a per-frame sampler.
    fn track(&mut self, parsed: ParsedEvent) -> bool {
        let was_sounding = self.held.iter().any(|on| *on);
        match parsed {
            ParsedEvent::Note(NoteEvent::On { note, .. }) => self.hold(note, true),
            ParsedEvent::Note(NoteEvent::Off { note }) => self.hold(note, false),
            // Controllers are stateless at this level: pitch bend and CCs are
            // absolute or re-sent, so they need no release.
            ParsedEvent::Ctrl(_) => {}
        }
        was_sounding && !self.held.iter().any(|on| *on)
    }

    fn hold(&mut self, note: u8, on: bool) {
        if let Some(slot) = self.held.get_mut(usize::from(note)) {
            *slot = on;
        }
    }

    /// Hands a waiting route over once nothing is held.
    ///
    /// Called *after* the current message has been delivered: a note-off that
    /// empties the table must go to the targets it was played on, not to the
    /// route that is waiting to take over.
    fn apply_pending(&mut self) {
        let Some(next) = self.pending.take() else {
            return;
        };
        if self.held.iter().any(|on| *on) {
            self.pending = Some(next);
            return;
        }
        log::debug!("MIDI route deferred target applied: {next:?}");
        self.targets = next;
    }

    /// Sends a note-off for every held pitch to the **current** targets, then
    /// clears the table. Returns how many pitches were released.
    ///
    /// Dropping a command on a full queue is fine here: the note never played
    /// or the queue is already draining, and a stuck note is worse than a lost
    /// one.
    fn release(&mut self, sender: &CommandSender) -> usize {
        let mut released = 0;
        for note in 0..128u8 {
            if !self.held[usize::from(note)] {
                continue;
            }
            for &target in &self.targets {
                deliver(sender, target, ParsedEvent::Note(NoteEvent::Off { note }));
            }
            released += 1;
        }
        self.held = [false; 128];
        self.pending = None;
        released
    }

    /// Replaces the destination list. Returns how many pitches had to be
    /// released **now**.
    ///
    /// Three cases, and the difference matters musically:
    ///
    /// * the same list — nothing happens ( [`MidiInputHub::set_bindings`]
    ///   republishes every frame; re-releasing there would cut every note);
    /// * a route that becomes **empty** (muted, target removed) — release at
    ///   once, since nothing else will ever send those note-offs;
    /// * a route that moves from A to B — **wait** for the last key to come up,
    ///   the same rule the computer keyboard follows (D8). Cutting a held
    ///   chord because the user clicked another synth is worse than making them
    ///   lift their hands first.
    fn retarget(&mut self, next: Vec<MidiTarget>, sender: &CommandSender) -> usize {
        if self.targets == next {
            self.pending = None;
            return 0;
        }
        if next.is_empty() {
            let released = self.release(sender);
            self.targets = next;
            self.pending = None;
            return released;
        }
        if self.held.iter().any(|on| *on) {
            log::debug!(
                "MIDI route deferred: {:?} -> {next:?} ({} note(s) held)",
                self.targets,
                self.held.iter().filter(|on| **on).count()
            );
            self.pending = Some(next);
            return 0;
        }
        log::debug!("MIDI route {:?} -> {next:?}", self.targets);
        self.targets = next;
        self.pending = None;
        0
    }
}

/// One open port: the connection (kept alive by `_conn`) plus the route its
/// callback reads.
struct OpenPort {
    port: String,
    route: Arc<Mutex<PortRoute>>,
    _conn: MidiInputConnection<()>,
}

/// Cumulative counters for the status bar. Written by the callbacks, read by
/// the UI — a pair of relaxed additions per message is cheaper than any lock
/// and cannot be starved.
#[derive(Debug, Default)]
pub struct MidiInputStats {
    /// Messages received (including ones that map to no engine event).
    received: AtomicU64,
    /// Messages or commands dropped because a queue was full.
    dropped: AtomicU64,
    /// How many times the last sounding key came up. A counter, not a flag:
    /// the UI samples it once per frame, and a player who lifts a key and
    /// presses the next one inside that frame would never be seen holding
    /// "nothing" — the counter lets the *event* survive the sampling.
    all_off: AtomicU64,
}

impl MidiInputStats {
    /// Total messages seen since the hub was created.
    pub fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    /// Total events dropped on a full queue.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// How many times a port went from "something sounding" to "nothing".
    pub fn all_off(&self) -> u64 {
        self.all_off.load(Ordering::Relaxed)
    }
}

/// MIDI input failure. Every variant is a *user-visible* condition: the UI
/// shows it instead of pretending the device works.
#[derive(Debug, thiserror::Error)]
pub enum MidiInputError {
    #[error("MIDI input unavailable: {0}")]
    Backend(#[from] midir::InitError),
    #[error("MIDI port connection failed: {0}")]
    Connect(#[from] midir::ConnectError<MidiInput>),
    #[error("MIDI port '{0}' is no longer present")]
    PortMissing(String),
}

/// The set of open hardware MIDI ports and their routing snapshots.
///
/// Ports are opened lazily: [`Self::set_bindings`] is the single entry point and
/// diffs the desired binding list against what is open, so calling it every
/// frame is cheap and idempotent.
#[derive(Default)]
pub struct MidiInputHub {
    open: Vec<OpenPort>,
    /// Port names seen at the last enumeration (cached for the binding menu).
    ports: Vec<String>,
    stats: Arc<MidiInputStats>,
    /// Called from a port callback whenever a note arrives (see
    /// [`Self::set_waker`]).
    waker: WakeSlot,
}

/// Where the UI's repaint handle lives, shared with every port callback.
///
/// A `Mutex` behind an `Arc` rather than a plain `Arc<dyn Fn>` so the waker can
/// be installed before *or* after ports are opened; the lock is taken on the
/// MIDI thread only, and only for one note event.
#[derive(Clone, Default)]
struct WakeSlot(Arc<Mutex<Option<WakeFn>>>);

/// What the UI hands over: something that schedules a repaint.
pub type WakeFn = Arc<dyn Fn() + Send + Sync>;

impl WakeSlot {
    fn call(&self) {
        let guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(wake) = guard.as_ref() {
            wake();
        }
    }
}

impl MidiInputHub {
    /// An empty hub: no ports open, no enumeration done yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the callback a port runs when a **note** arrives.
    ///
    /// The UI is event driven: nothing repaints while a controller is being
    /// played, so the per-frame route resolution (`refresh_vk_targets`,
    /// `sync_midi_bindings`) simply does not run, and a retarget deferred by
    /// D8 waits for a frame that never comes — the user sees "I released and
    /// played again, but it still goes to the old synth until I click". Every
    /// note therefore wakes the UI once; controllers and clock are ignored, so
    /// a drifting CC cannot turn into a repaint firehose.
    pub fn set_waker(&self, wake: WakeFn) {
        *self.waker.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(wake);
    }

    /// Enumerates the input ports the backend currently reports. Allocates
    /// (driver queries), so this is a UI-thread / menu action, not a per-frame
    /// call.
    pub fn list_ports() -> Result<Vec<String>, MidiInputError> {
        let input = MidiInput::new("GlitcherZ")?;
        let mut names = Vec::new();
        for port in input.ports() {
            if let Ok(name) = input.port_name(&port) {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    /// Re-runs [`Self::list_ports`] and caches the result.
    pub fn refresh_ports(&mut self) -> Result<(), MidiInputError> {
        self.ports = Self::list_ports()?;
        Ok(())
    }

    /// Port names from the last [`Self::refresh_ports`].
    pub fn ports(&self) -> &[String] {
        &self.ports
    }

    /// Ports currently open, in binding order.
    pub fn open_ports(&self) -> impl Iterator<Item = &str> {
        self.open.iter().map(|p| p.port.as_str())
    }

    /// Whether `port` has a live connection.
    pub fn is_open(&self, port: &str) -> bool {
        self.open.iter().any(|p| p.port == port)
    }

    /// Drops every connection, releasing the notes each port still holds. The
    /// next [`Self::set_bindings`] reopens them from scratch — the manual
    /// "Refresh devices" escape hatch for a port whose connection went dead
    /// without the backend dropping the endpoint (so the name never leaves the
    /// enumeration and the stale handle would otherwise be kept forever).
    pub fn close_all(&mut self, sender: &CommandSender) {
        for open in self.open.drain(..) {
            let mut route = open.route.lock().unwrap_or_else(PoisonError::into_inner);
            let released = route.release(sender);
            if released > 0 {
                log::debug!(
                    "MIDI input '{}': released {released} held note(s)",
                    open.port
                );
            }
        }
    }

    /// Counters shared with the callbacks.
    pub fn stats(&self) -> Arc<MidiInputStats> {
        self.stats.clone()
    }

    /// How many times a port went from sounding to silent (see
    /// [`MidiInputStats::all_off`]).
    pub fn all_off(&self) -> u64 {
        self.stats.all_off()
    }

    /// Pitches currently sounding on any open port.
    ///
    /// The UI defers a route change while this is non-zero (F-064 D8), the same
    /// way it does for a chord held on the computer keyboard: a controller
    /// holding notes must not have its destination switched out from under it.
    /// [`PortRoute::retarget`] enforces the same rule on its own, so a caller
    /// that skips the check still cannot cut a held chord — this is what lets
    /// the *display* stay honest, too.
    pub fn held_notes(&self) -> usize {
        self.open
            .iter()
            .map(|open| {
                open.route
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .held
                    .iter()
                    .filter(|on| **on)
                    .count()
            })
            .sum()
    }

    /// Applies the desired `(port, targets)` binding list: opens ports that
    /// appeared, drops ports that left the list (or vanished from the backend),
    /// and republishes the target list of the ports that stay.
    ///
    /// **A route change releases first.** Every retarget and every close sends
    /// a note-off for each pitch the port still holds to the *old* targets, so
    /// a mute, a selection follow or an unplug can never leave a note ringing
    /// on an instrument that stopped listening. Republishing the same list is a
    /// no-op, which is what lets the UI call this every frame.
    ///
    /// Ports that are bound but absent from the backend are **skipped and
    /// reported** in the returned list rather than failing the whole batch: one
    /// unplugged controller must not take the other ports down with it. Only a
    /// backend failure (no MIDI support at all, port present but refusing to
    /// open) is an `Err`. The caller decides how loudly to report a missing
    /// port — a device unplugged mid-session is a normal condition, not an
    /// error every frame.
    pub fn set_bindings(
        &mut self,
        bindings: &[(String, Vec<MidiTarget>)],
        sender: &CommandSender,
    ) -> Result<Vec<String>, MidiInputError> {
        // 1. Close ports that are no longer wanted, and ports the backend no
        //    longer reports (unplugged): a stale connection never recovers, so
        //    dropping it lets the next enumeration reopen the device when it
        //    comes back under the same name. The cache is cloned because the
        //    `retain` closure cannot borrow `self` while `self.open` is mutably
        //    borrowed; `set_bindings` only runs when the routing snapshot
        //    changes, so the allocation is negligible.
        let present = self.ports.clone();
        self.open.retain(|open| {
            let wanted =
                present.contains(&open.port) && bindings.iter().any(|(port, _)| port == &open.port);
            if !wanted {
                let mut route = open.route.lock().unwrap_or_else(PoisonError::into_inner);
                let released = route.release(sender);
                if released > 0 {
                    log::debug!(
                        "MIDI input '{}': port closed, released {released} held note(s)",
                        open.port
                    );
                }
            }
            wanted
        });

        let mut missing = Vec::new();
        for (port, targets) in bindings {
            // 2. Existing connection: republish the targets (releasing what the
            //    old route still holds, unless it is the same route).
            if let Some(open) = self.open.iter_mut().find(|o| &o.port == port) {
                let mut route = open.route.lock().unwrap_or_else(PoisonError::into_inner);
                let released = route.retarget(targets.clone(), sender);
                if released > 0 {
                    log::debug!(
                        "MIDI input '{}': rerouted, released {released} held note(s)",
                        open.port
                    );
                }
                continue;
            }
            // 3. New binding: open the port.
            if !self.ports.iter().any(|p| p == port) {
                missing.push(port.clone());
                continue;
            }
            self.open
                .push(self.open_port(port, targets.clone(), sender)?);
        }
        Ok(missing)
    }

    /// Opens one port and spawns its callback.
    fn open_port(
        &self,
        port: &str,
        targets: Vec<MidiTarget>,
        sender: &CommandSender,
    ) -> Result<OpenPort, MidiInputError> {
        let input = MidiInput::new("GlitcherZ")?;
        let handle = input
            .ports()
            .into_iter()
            .find(|p| input.port_name(p).is_ok_and(|n| n == port))
            .ok_or_else(|| MidiInputError::PortMissing(port.to_string()))?;

        let target_count = targets.len();
        let route = Arc::new(Mutex::new(PortRoute::new(targets)));
        let cb_route = route.clone();
        let cb_sender = sender.clone();
        let stats = self.stats.clone();
        let cb_waker = self.waker.clone();
        let conn = input.connect(
            &handle,
            "glitcherz-in",
            move |_stamp_us, message, _| {
                stats.received.fetch_add(1, Ordering::Relaxed);
                let Some(parsed) = parse_message(message) else {
                    return;
                };
                // Copy the routing snapshot into a stack array: holding the
                // lock across the sends would serialize the callback against
                // the UI thread for no reason. The held table is updated under
                // the same lock, so "which notes are on" and "where they were
                // sent" can never disagree.
                let mut buf = [MidiTarget::Track(0); MAX_CALLBACK_TARGETS];
                let (count, released_all, sounding) = {
                    let mut guard = cb_route.lock().unwrap_or_else(PoisonError::into_inner);
                    let released_all = guard.track(parsed);
                    let count = guard.targets.len().min(MAX_CALLBACK_TARGETS);
                    buf[..count].copy_from_slice(&guard.targets[..count]);
                    let sounding = guard.held.iter().filter(|on| **on).count();
                    (count, released_all, sounding)
                };
                if matches!(parsed, ParsedEvent::Note(_)) {
                    // Off-by-one hunting in the held table: the edge that
                    // releases a deferred retarget is only visible if the
                    // note-off actually lands here.
                    log::debug!(
                        "MIDI in {parsed:?} -> {count} target(s), {sounding} sounding, all_off {}",
                        stats.all_off.load(Ordering::Relaxed)
                    );
                }
                if released_all {
                    stats.all_off.fetch_add(1, Ordering::Relaxed);
                }
                for target in &buf[..count] {
                    if !deliver(&cb_sender, *target, parsed) {
                        stats.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
                // A route that arrived mid-chord takes over only now, after the
                // note-off went to the instrument that was actually playing.
                if matches!(parsed, ParsedEvent::Note(NoteEvent::Off { .. })) {
                    cb_route
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .apply_pending();
                }
                // Wake the UI last: the frame this schedules must see the route
                // and the held table as the message left them.
                if matches!(parsed, ParsedEvent::Note(_)) {
                    cb_waker.call();
                }
            },
            (),
        )?;

        // One line per opened port, at `info`: "the device is fine, the
        // routing is not" is the first thing to check when a controller
        // appears to do nothing, and a silent node looks identical either way.
        log::info!("MIDI input '{port}' opened ({target_count} target(s))");

        Ok(OpenPort {
            port: port.to_string(),
            route,
            _conn: conn,
        })
    }
}

/// Sends one parsed message to one target. Returns `false` when the command
/// queue was full (the caller counts the drop).
fn deliver(sender: &CommandSender, target: MidiTarget, parsed: ParsedEvent) -> bool {
    let (node_id, track) = match target {
        MidiTarget::Node(node_id) => (node_id, None),
        MidiTarget::Track(track) => (0, Some(track)),
    };
    match parsed {
        ParsedEvent::Note(event) => match track {
            Some(track) => sender.send(EngineCommand::Note { track, event }),
            None => sender.send(EngineCommand::NoteAtNode { node_id, event }),
        },
        // R6 D31: a track target now takes controllers too — they follow the
        // same recorded route as the notes (the track's routed instruments).
        ParsedEvent::Ctrl(ctrl) => match track {
            Some(track) => sender.send(EngineCommand::Ctrl { track, ctrl }),
            None => sender.send(EngineCommand::CtrlAtNode { node_id, ctrl }),
        },
    }
}

/// What one raw MIDI message means to the engine.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ParsedEvent {
    Note(NoteEvent),
    Ctrl(RtCtrl),
}

/// Parses a raw MIDI message (status byte included).
///
/// Handles what an instrument can act on today: note on/off, control change and
/// pitch bend. Everything else — system common/real-time (`>= 0xF0`, clock and
/// sysex floods), aftertouch and program change (no consumer: SF2 programs go
/// through the document's parameter path) — returns `None`, so a controller
/// spamming active-sensing bytes cannot flood the command queue.
///
/// Running status is not reassembled: `midir` delivers one complete message per
/// callback on every backend it supports.
fn parse_message(message: &[u8]) -> Option<ParsedEvent> {
    let status = *message.first()?;
    if status >= 0xF0 {
        return None;
    }
    let channel = status & 0x0F;
    match status & 0xF0 {
        // Note off, and the note-on-with-velocity-0 idiom.
        0x80 => Some(ParsedEvent::Note(NoteEvent::Off {
            note: *message.get(1)?,
        })),
        0x90 => {
            let note = *message.get(1)?;
            let velocity = *message.get(2)?;
            if velocity == 0 {
                Some(ParsedEvent::Note(NoteEvent::Off { note }))
            } else {
                Some(ParsedEvent::Note(NoteEvent::On {
                    note,
                    velocity: f32::from(velocity) / 127.0,
                }))
            }
        }
        0xB0 => Some(ParsedEvent::Ctrl(RtCtrl::new(
            0,
            channel,
            RtCtrlKind::Cc(*message.get(1)?),
            i32::from(*message.get(2)?),
        ))),
        // Pitch bend: LSB first, 14-bit unsigned, centred on 8192.
        0xE0 => {
            let lsb = i32::from(*message.get(1)?);
            let msb = i32::from(*message.get(2)?);
            Some(ParsedEvent::Ctrl(RtCtrl::new(
                0,
                channel,
                RtCtrlKind::PitchBend,
                ((msb << 7) | lsb) - 8192,
            )))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{MidiInputHub, MidiTarget, ParsedEvent, PortRoute, deliver, parse_message};
    use crate::engine::CommandSender;
    use crate::realtime::commands::{EngineCommand, NoteEvent, command_channel};
    use crate::realtime::sequencer::{RtCtrl, RtCtrlKind};

    fn sender() -> (CommandSender, rtrb::Consumer<EngineCommand>) {
        let (tx, rx) = command_channel(16);
        (CommandSender::from_producer(tx), rx)
    }

    #[test]
    fn note_on_and_off_are_parsed() {
        assert_eq!(
            parse_message(&[0x90, 60, 100]),
            Some(ParsedEvent::Note(NoteEvent::On {
                note: 60,
                velocity: 100.0 / 127.0
            }))
        );
        assert_eq!(
            parse_message(&[0x80, 60, 0]),
            Some(ParsedEvent::Note(NoteEvent::Off { note: 60 }))
        );
    }

    #[test]
    fn note_on_with_velocity_zero_is_a_note_off() {
        // The idiom half of the controller world uses instead of 0x80.
        assert_eq!(
            parse_message(&[0x90, 64, 0]),
            Some(ParsedEvent::Note(NoteEvent::Off { note: 64 }))
        );
    }

    #[test]
    fn control_change_carries_its_number_and_channel() {
        assert_eq!(
            parse_message(&[0xB3, 1, 127]),
            Some(ParsedEvent::Ctrl(RtCtrl::new(0, 3, RtCtrlKind::Cc(1), 127)))
        );
    }

    #[test]
    fn pitch_bend_is_centred_and_fourteen_bit() {
        let centre = parse_message(&[0xE0, 0x00, 0x40]);
        assert_eq!(
            centre,
            Some(ParsedEvent::Ctrl(RtCtrl::new(
                0,
                0,
                RtCtrlKind::PitchBend,
                0
            )))
        );
        let up = parse_message(&[0xE0, 0x7F, 0x7F]);
        assert_eq!(
            up,
            Some(ParsedEvent::Ctrl(RtCtrl::new(
                0,
                0,
                RtCtrlKind::PitchBend,
                8191
            )))
        );
        let down = parse_message(&[0xE0, 0x00, 0x00]);
        assert_eq!(
            down,
            Some(ParsedEvent::Ctrl(RtCtrl::new(
                0,
                0,
                RtCtrlKind::PitchBend,
                -8192
            )))
        );
    }

    #[test]
    fn system_and_unsupported_messages_are_dropped() {
        // Clock, active sensing, sysex start: a controller streams these and
        // none of them may reach the command queue.
        assert_eq!(parse_message(&[0xF8]), None);
        assert_eq!(parse_message(&[0xFE]), None);
        assert_eq!(parse_message(&[0xF0, 0x7E]), None);
        // Aftertouch / program change: no consumer today.
        assert_eq!(parse_message(&[0xD0, 40]), None);
        assert_eq!(parse_message(&[0xC0, 5]), None);
        // Truncated message.
        assert_eq!(parse_message(&[]), None);
        assert_eq!(parse_message(&[0x90, 60]), None);
    }

    #[test]
    fn a_node_target_receives_node_addressed_commands() {
        let (tx, mut rx) = sender();
        assert!(deliver(
            &tx,
            MidiTarget::Node(7),
            ParsedEvent::Note(NoteEvent::On {
                note: 60,
                velocity: 1.0
            })
        ));
        assert!(matches!(
            rx.pop(),
            Ok(EngineCommand::NoteAtNode { node_id: 7, .. })
        ));
    }

    #[test]
    fn a_track_target_takes_notes_and_controllers() {
        // R6 D31: a track-addressed device routes both notes and controllers
        // through the track (the recorded path), not through the node.
        let (tx, mut rx) = sender();
        assert!(deliver(
            &tx,
            MidiTarget::Track(2),
            ParsedEvent::Note(NoteEvent::Off { note: 60 })
        ));
        assert!(matches!(rx.pop(), Ok(EngineCommand::Note { track: 2, .. })));
        assert!(deliver(
            &tx,
            MidiTarget::Track(2),
            ParsedEvent::Ctrl(RtCtrl::new(0, 0, RtCtrlKind::Cc(7), 100))
        ));
        assert!(matches!(rx.pop(), Ok(EngineCommand::Ctrl { track: 2, .. })));
    }

    /// R3 / F-064 M4: the hub must release what a controller is still holding
    /// when the route goes away — a rerouted or muted input otherwise leaves
    /// its notes stuck on an instrument that stopped listening.
    #[test]
    fn held_notes_are_released_to_the_old_route() {
        let (tx, mut rx) = sender();
        let mut route = PortRoute::new(vec![MidiTarget::Node(7)]);
        route.track(ParsedEvent::Note(NoteEvent::On {
            note: 60,
            velocity: 1.0,
        }));
        route.track(ParsedEvent::Note(NoteEvent::On {
            note: 64,
            velocity: 1.0,
        }));
        assert_eq!(route.release(&tx), 2);
        let mut offs = Vec::new();
        while let Ok(cmd) = rx.pop() {
            let EngineCommand::NoteAtNode { node_id, event } = cmd else {
                panic!("expected a node-addressed note");
            };
            assert_eq!(node_id, 7, "the off goes to the instrument it played");
            let NoteEvent::Off { note } = event else {
                panic!("expected a note-off");
            };
            offs.push(note);
        }
        offs.sort_unstable();
        assert_eq!(offs, vec![60, 64], "every held pitch is released");
        assert_eq!(route.release(&tx), 0, "the table is empty afterwards");
    }

    /// The UI is event driven, so a port callback has to schedule the frame in
    /// which a deferred retarget can land. Without a waker the call must stay a
    /// no-op: a headless hub (tests, CLI) has no UI to wake.
    #[test]
    fn the_waker_runs_per_call_and_is_optional() {
        let hub = MidiInputHub::new();
        hub.waker.call();
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = seen.clone();
        hub.set_waker(std::sync::Arc::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }));
        hub.waker.call();
        hub.waker.call();
        assert_eq!(seen.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    /// F-064 D8: the wake a deferred retarget waits for is the *edge* where the
    /// last key comes up. A per-frame sample misses it when the next note is
    /// pressed inside the same frame; the counter does not.
    #[test]
    fn the_last_note_off_of_a_chord_is_reported_once() {
        let mut route = PortRoute::new(vec![MidiTarget::Node(1)]);
        assert!(!route.track(ParsedEvent::Note(NoteEvent::On {
            note: 60,
            velocity: 1.0,
        })));
        assert!(!route.track(ParsedEvent::Note(NoteEvent::On {
            note: 64,
            velocity: 1.0,
        })));
        assert!(
            !route.track(ParsedEvent::Note(NoteEvent::Off { note: 60 })),
            "another key is still down"
        );
        assert!(
            route.track(ParsedEvent::Note(NoteEvent::Off { note: 64 })),
            "the last key coming up is the wake"
        );
        assert!(
            !route.track(ParsedEvent::Note(NoteEvent::Off { note: 64 })),
            "a stray note-off is not a second wake"
        );
    }

    #[test]
    fn a_note_off_clears_the_held_slot() {
        let (tx, _rx) = sender();
        let mut route = PortRoute::new(vec![MidiTarget::Node(1)]);
        route.track(ParsedEvent::Note(NoteEvent::On {
            note: 60,
            velocity: 1.0,
        }));
        route.track(ParsedEvent::Note(NoteEvent::Off { note: 60 }));
        assert_eq!(route.release(&tx), 0, "a released key needs no note-off");
    }

    #[test]
    fn republishing_the_same_route_keeps_the_notes() {
        // `set_bindings` runs whenever the UI's routing snapshot changes; the
        // document re-resolving to the same targets must not cut a note.
        let (tx, mut rx) = sender();
        let mut route = PortRoute::new(vec![MidiTarget::Node(3)]);
        route.track(ParsedEvent::Note(NoteEvent::On {
            note: 72,
            velocity: 1.0,
        }));
        assert_eq!(route.retarget(vec![MidiTarget::Node(3)], &tx), 0);
        assert!(rx.pop().is_err(), "an unchanged route sends nothing");
        assert_eq!(route.release(&tx), 1, "the note is still held");
    }

    /// F-064 D8: moving the route mid-chord is deferred, exactly like the
    /// computer keyboard. Clicking another synth must not cut a held chord in
    /// half — the next note takes the new route, the ringing ones finish where
    /// they started.
    #[test]
    fn a_retarget_waits_for_the_last_key() {
        let (tx, mut rx) = sender();
        let mut route = PortRoute::new(vec![MidiTarget::Node(3)]);
        route.track(ParsedEvent::Note(NoteEvent::On {
            note: 60,
            velocity: 1.0,
        }));
        assert_eq!(route.retarget(vec![MidiTarget::Node(9)], &tx), 0);
        assert!(
            rx.pop().is_err(),
            "a retarget mid-chord must not send a note-off"
        );
        assert_eq!(
            route.targets,
            vec![MidiTarget::Node(3)],
            "the route stays where the held note was played"
        );
        route.track(ParsedEvent::Note(NoteEvent::Off { note: 60 }));
        route.apply_pending();
        assert_eq!(
            route.targets,
            vec![MidiTarget::Node(9)],
            "the last key coming up hands the route over"
        );
    }

    /// Muting is not deferred: an empty route releases what is sounding at
    /// once, to every instrument that was playing it. Nothing else would ever
    /// send those note-offs.
    #[test]
    fn muting_releases_every_old_target_at_once() {
        let (tx, mut rx) = sender();
        let mut route = PortRoute::new(vec![MidiTarget::Node(3), MidiTarget::Track(1)]);
        route.track(ParsedEvent::Note(NoteEvent::On {
            note: 55,
            velocity: 1.0,
        }));
        assert_eq!(route.retarget(Vec::new(), &tx), 1);
        let mut node_offs = 0;
        let mut track_offs = 0;
        while let Ok(cmd) = rx.pop() {
            match cmd {
                EngineCommand::NoteAtNode { node_id, event } => {
                    assert_eq!(node_id, 3, "the off goes to the old node");
                    assert!(matches!(event, NoteEvent::Off { note: 55 }));
                    node_offs += 1;
                }
                EngineCommand::Note { track, event } => {
                    assert_eq!(track, 1);
                    assert!(matches!(event, NoteEvent::Off { note: 55 }));
                    track_offs += 1;
                }
                _ => panic!("unexpected command"),
            }
        }
        assert_eq!((node_offs, track_offs), (1, 1), "both old targets hear it");
        assert!(route.targets.is_empty());
        assert_eq!(route.release(&tx), 0, "the table was cleared on release");
    }

    #[test]
    fn a_full_queue_reports_the_drop() {
        let (tx, mut rx) = sender();
        for _ in 0..16 {
            assert!(deliver(
                &tx,
                MidiTarget::Node(1),
                ParsedEvent::Note(NoteEvent::Off { note: 1 })
            ));
        }
        assert!(
            !deliver(
                &tx,
                MidiTarget::Node(1),
                ParsedEvent::Note(NoteEvent::Off { note: 1 })
            ),
            "the seventeenth command cannot fit and must be reported"
        );
        while rx.pop().is_ok() {}
    }
}
