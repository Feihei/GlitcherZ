//! Throwaway diagnostic (not shipped): list every MIDI input port the backend
//! reports, open all of them, and print each raw message.
//!
//! Run it next to a controller to separate "the device does not reach the
//! backend" from "our routing drops it":
//!
//! ```text
//! cargo run -p glitcherz-engine --example midi_monitor -- 120
//! ```

use std::io::Write;
use std::time::{Duration, Instant};

/// Line-per-message output must reach the pipe at once: this runs in the
/// background while someone plays, so a block-buffered `println!` would hide
/// the very evidence it exists for.
fn say(line: String) {
    println!("{line}");
    let _ = std::io::stdout().flush();
}

fn main() {
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);

    let probe = match midir::MidiInput::new("GlitcherZ monitor") {
        Ok(input) => input,
        Err(err) => {
            say(format!("[monitor] no MIDI backend: {err}"));
            return;
        }
    };
    let ports = probe.ports();
    say(format!("[monitor] {} input port(s) reported:", ports.len()));
    let mut names = Vec::new();
    for port in &ports {
        let name = probe.port_name(port).unwrap_or_else(|_| "<unnamed>".into());
        say(format!("[monitor]   {name:?}"));
        names.push(name);
    }

    let mut conns = Vec::new();
    for (index, name) in names.iter().enumerate() {
        let input = match midir::MidiInput::new(&format!("GlitcherZ monitor {index}")) {
            Ok(input) => input,
            Err(err) => {
                say(format!("[monitor] backend error: {err}"));
                continue;
            }
        };
        // Re-resolve the handle against this fresh instance: `MidiInputPort`
        // does not outlive the `MidiInput` that produced it.
        let Some(handle) = input
            .ports()
            .into_iter()
            .find(|p| input.port_name(p).is_ok_and(|n| &n == name))
        else {
            say(format!(
                "[monitor] {name:?} vanished before it could be opened"
            ));
            continue;
        };
        let label = name.clone();
        match input.connect(
            &handle,
            "monitor",
            move |stamp, message, _| {
                say(format!("[monitor] +{stamp}us {label} <- {message:02x?}"));
            },
            (),
        ) {
            Ok(conn) => {
                say(format!("[monitor] opened {name:?}"));
                conns.push(conn);
            }
            Err(err) => say(format!("[monitor] open failed for {name:?}: {err}")),
        }
    }

    if conns.is_empty() {
        say("[monitor] nothing opened; closing".to_string());
        return;
    }
    say(format!("[monitor] listening for {secs}s — play something"));
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    say("[monitor] done".to_string());
}
