//! Stamps the executable's icon and version metadata into the PE resource
//! section (Windows targets only).
//!
//! Explorer, a taskbar pin and the Alt-Tab switcher all read the icon from the
//! file itself, not from the running process, so `eframe`'s
//! `ViewportBuilder::with_icon` cannot cover this case: that one draws the
//! window and taskbar entry of a live window. Both are needed, and both come
//! from the same `assets/app-icon/glitcherz.ico`.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=../../assets/app-icon/glitcherz.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let icon = manifest_dir.join("../../assets/app-icon/glitcherz.ico");

    let mut res = winresource::WindowsResource::new();
    res.set_icon(&icon.to_string_lossy());
    res.set("ProductName", "GlitcherZ");
    res.set("FileDescription", "GlitcherZ - digital audio workstation");
    // Windows version fields are numeric-only; the package version may carry a
    // pre-release suffix ("0.1.0-preview.2"), so keep the leading numeric part.
    let version = numeric_version(env!("CARGO_PKG_VERSION"));
    res.set("FileVersion", &version);
    res.set("ProductVersion", &version);

    if let Err(err) = res.compile() {
        // A missing resource compiler must not fail the build: the icon is
        // cosmetic and the binary is fully functional without it.
        println!("cargo:warning=could not embed the Windows icon: {err}");
    }
}

/// Trims a semver string down to the numeric prefix the PE format accepts.
fn numeric_version(version: &str) -> String {
    let trimmed: String = version
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let trimmed = trimmed.trim_matches('.');
    if trimmed.is_empty() {
        "0.0.0".to_owned()
    } else {
        trimmed.to_owned()
    }
}
