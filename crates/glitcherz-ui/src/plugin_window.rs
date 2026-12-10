//! Native window plumbing for embedded plugin editors (spec
//! `.agents/spec/plugin-gui.md` §4, geometry contract in
//! `.agents/spec/embedded-view.md` F-062).
//!
//! The host does **not** manipulate the plugin's own window (it never learns
//! its handle). Instead it creates a plain native child *container* window
//! (a `STATIC`-class HWND with no painting) and hands that to the plugin via
//! the gui extension's `set_parent`. The plugin's real window is then a
//! grandchild, and the host freely repositions the container each frame to
//! wherever egui laid out the editor area.
//!
//! Where that area is comes from `egui::EmbeddedView`: the panel places a
//! view widget, and the pass reports back the clipped visible rect plus the
//! parts egui paints over it. This module only turns that report into
//! `SetWindowPos` / `SetWindowRgn` (F-062 D1).
//!
//! # SAFETY (module-level rationale)
//!
//! - All `unsafe` here is confined to Win32 calls on window handles that
//!   this module itself created (the container) or that the caller obtained
//!   from `eframe` (the main window HWND via `raw-window-handle`, valid for
//!   the whole app lifetime). No plugin-provided pointers are dereferenced.
//! - Container handles are used only from the UI thread (egui's main
//!   thread), matching Win32's per-thread message affinity; the container
//!   is a system class (`STATIC`) with no message handling of its own.
//! - Destruction order is the caller's contract (spec §4.3): the plugin
//!   editor must be closed (`ClapInstanceGuard::close_editor`) **before**
//!   the container is dropped, so the plugin never sees its parent window
//!   vanish. `PluginWindowContainer::drop` destroys the bare container;
//!   any children still attached (a misbehaving plugin) are destroyed by
//!   the system as part of that, which is safe but undesired.
// SAFETY: the unsafe calls below are confined to Win32 calls on handles
// this module created (or the eframe main-window handle); see the
// module-level rationale above. This is the crate's only unsafe module.
#![cfg_attr(not(windows), allow(unused_variables))]
#![allow(unsafe_code)]

use std::ffi::c_void;

/// Stable `egui::EmbeddedView` id for one document node's editor (F-062 D3).
///
/// Must be identical in the panel (which places the view) and in the frame
/// tail (which looks the view up in `PlatformOutput::embedded_views`), and
/// must not change between frames.
pub fn editor_view_id(doc_node: u64) -> eframe::egui::Id {
    // `Id::unique` over a tuple: globally unique, no allocation.
    eframe::egui::Id::unique(("plugin_editor_view", doc_node))
}

/// A native child-container window owned by the host.
///
/// Platform-stub on non-Windows targets (the G2 v1 scope is Windows-only;
/// the constructor returns `Err` there).
#[derive(Debug)]
pub struct PluginWindowContainer {
    #[cfg(windows)]
    hwnd: windows_sys::Win32::Foundation::HWND,
    /// Last applied container rect (parent-client pixels); skips no-op
    /// reposition calls that would otherwise disturb plugin
    /// interactions on every repaint. `None` = force the next
    /// reposition (fresh container, or after a hide).
    #[cfg(windows)]
    placed: std::cell::Cell<Option<(i32, i32, i32, i32)>>,
    /// Token of the last applied window region: `None` = unclipped,
    /// `Some(hash)` = clipped to a shape with that hash. Compared together
    /// with `placed` so an unchanged frame stays a no-op (F-062 D6).
    #[cfg(windows)]
    mask: std::cell::Cell<Option<u64>>,
}

/// Platform-window errors (creation failure / unsupported platform).
#[derive(Debug, thiserror::Error)]
pub enum PlatformWindowError {
    #[error("native child window creation failed (os error {0})")]
    CreateFailed(u32),
    #[error("embedded plugin editors are not supported on this platform yet")]
    UnsupportedPlatform,
}

impl PluginWindowContainer {
    /// Creates a hidden child container under `parent_hwnd`.
    pub fn new(parent_hwnd: *mut c_void) -> Result<Self, PlatformWindowError> {
        Self::new_platform(parent_hwnd)
    }

    /// The handle to pass to the plugin's gui extension `set_parent`.
    pub fn raw_handle(&self) -> *mut c_void {
        self.raw_platform()
    }

    /// Moves/resizes the container to `x, y, w, h` (physical pixels,
    /// parent-client coordinates). Shows the window if it was hidden.
    pub fn reposition(&self, x: i32, y: i32, w: i32, h: i32) {
        self.reposition_platform(x, y, w, h);
    }

    /// Applies one frame's `EmbeddedViewOutput` to the container (F-062).
    ///
    /// `rect` is the view's visible area and `mask` the part of it the view
    /// may still occupy (both in egui points, client-relative — the same
    /// space `egui::Context` reports); an empty `mask` means "not clipped".
    /// A degenerate `rect` hides the container. No-op on non-Windows
    /// platforms.
    pub fn apply_embedded_view(
        &self,
        rect: eframe::egui::Rect,
        mask: &[eframe::egui::Rect],
        pixels_per_point: f32,
    ) {
        self.apply_view_platform(rect, mask, pixels_per_point);
    }

    /// Hides the container without destroying it (tab-away semantics).
    pub fn hide(&self) {
        self.hide_platform();
    }
}

impl Drop for PluginWindowContainer {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            // SAFETY: the handle was created by `new` (system class) and is
            // used only from the creating thread (UI thread). Destroying a
            // `STATIC` child needs no message pump interaction.
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(self.hwnd);
        }
    }
}

/// Extracts the main window's native handle (Windows: HWND) from an
/// eframe frame. Returns `None` on platforms without a Win32 window.
pub fn main_window_handle(frame: &eframe::Frame) -> Option<*mut c_void> {
    use raw_window_handle::HasWindowHandle;
    let window = frame.winit_window()?;
    let handle = window.window_handle().ok()?;
    match handle.as_raw() {
        raw_window_handle::RawWindowHandle::Win32(win32) => Some(win32.hwnd.get() as *mut c_void),
        _ => None,
    }
}

// ---- Platform implementations ----

#[cfg(windows)]
mod windows_impl {
    use super::*;

    impl PluginWindowContainer {
        pub(super) fn new_platform(parent_hwnd: *mut c_void) -> Result<Self, PlatformWindowError> {
            use windows_sys::Win32::Foundation::*;
            use windows_sys::Win32::UI::WindowsAndMessaging::*;
            let parent: HWND = parent_hwnd;
            // SAFETY: `parent` is the live main-window HWND owned by eframe
            // (caller contract); `STATIC` is a pre-registered system class,
            // so no class registration is needed. The window is created
            // hidden (no WS_VISIBLE). It must stay **enabled**: a
            // WS_DISABLED parent window breaks mouse hit-testing through it
            // for plugin child windows (embedded editors stopped receiving
            // any input) and blocks keyboard focus.
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    windows_sys::core::w!("STATIC"),
                    windows_sys::core::w!(""),
                    WS_CHILD,
                    0,
                    0,
                    0,
                    0,
                    parent,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            if hwnd.is_null() {
                return Err(PlatformWindowError::CreateFailed(unsafe { GetLastError() }));
            }
            Ok(Self {
                hwnd,
                placed: std::cell::Cell::new(None),
                mask: std::cell::Cell::new(None),
            })
        }

        pub(super) fn raw_platform(&self) -> *mut c_void {
            self.hwnd
        }

        pub(super) fn reposition_platform(&self, x: i32, y: i32, w: i32, h: i32) {
            use windows_sys::Win32::UI::WindowsAndMessaging::*;
            // SAFETY: the handle was created by this module on this thread.
            // SWP_SHOWWINDOW flips visibility on; NOZORDER/NOACTIVATE keep
            // the egui main window's focus and stacking untouched.
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    std::ptr::null_mut(),
                    x,
                    y,
                    w.max(1),
                    h.max(1),
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }

        pub(super) fn hide_platform(&self) {
            use windows_sys::Win32::Foundation::TRUE;
            use windows_sys::Win32::Graphics::Gdi::SetWindowRgn;
            use windows_sys::Win32::UI::WindowsAndMessaging::*;
            // SAFETY: the handle was created by this module on this thread.
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
                // A stale region would clip the next show; drop it here (the
                // token below forces the mask to be re-applied anyway).
                SetWindowRgn(self.hwnd, std::ptr::null_mut(), TRUE);
            }
            // The next reposition must run unconditionally (its
            // SWP_SHOWWINDOW is what reveals the container again).
            self.placed.set(None);
            self.mask.set(None);
        }

        pub(super) fn apply_view_platform(
            &self,
            rect: eframe::egui::Rect,
            mask: &[eframe::egui::Rect],
            pixels_per_point: f32,
        ) {
            use windows_sys::Win32::UI::WindowsAndMessaging::*;

            // egui screen coords are **client-area relative** (egui_winit
            // builds `RawInput::screen_rect` from `Pos2::ZERO`), and a child
            // window's position is relative to its parent's client area too —
            // so `rect * ppp` maps 1:1 onto the child coordinates. Subtracting
            // the client origin here was the old bug: it shifted the container
            // up by one title bar, covering the UI row above the editor.
            let x = (rect.left() * pixels_per_point).round() as i32;
            let y = (rect.top() * pixels_per_point).round() as i32;
            let w = (rect.width() * pixels_per_point).round() as i32;
            let h = (rect.height() * pixels_per_point).round() as i32;
            if w <= 0 || h <= 0 {
                // Fully scrolled away / clipped out: same as absent.
                self.hide_platform();
                return;
            }

            // Mask rects become window-local pixels (the region's origin is
            // the container's own top-left corner), clamped into the window.
            let mut local: Vec<(i32, i32, i32, i32)> = Vec::new();
            for part in mask {
                let left = ((part.left() * pixels_per_point).round() as i32 - x).clamp(0, w);
                let top = ((part.top() * pixels_per_point).round() as i32 - y).clamp(0, h);
                let right = ((part.right() * pixels_per_point).round() as i32 - x).clamp(0, w);
                let bottom = ((part.bottom() * pixels_per_point).round() as i32 - y).clamp(0, h);
                if right > left && bottom > top {
                    local.push((left, top, right, bottom));
                }
            }
            // One rect covering the whole window (or nothing at all) means
            // "not clipped" — resetting the region is cheaper and avoids
            // rounding seams along the edges.
            let unclipped = local.is_empty() || local[..] == [(0, 0, w, h)];
            let mask_token = if unclipped {
                None
            } else {
                Some(hash_rects(&local))
            };

            let target = (x, y, w, h);
            let same_place = self.placed.get() == Some(target);
            // Skip no-op frames: the frame loop runs this every repaint
            // (~20 Hz); repeated SetWindowPos on an unchanged rect sends
            // spurious WM_WINDOWPOSCHANGING/CHANGED bursts that disrupt
            // plugin-side mouse drags (spec `plugin-gui.md` §4.2).
            if same_place && self.mask.get() == mask_token {
                return;
            }
            // SAFETY: the handle was created by this module on this thread.
            // SWP_SHOWWINDOW flips visibility on; NOZORDER/NOACTIVATE keep
            // the egui main window's focus and stacking untouched.
            unsafe {
                if !same_place {
                    SetWindowPos(
                        self.hwnd,
                        std::ptr::null_mut(),
                        target.0,
                        target.1,
                        target.2,
                        target.3,
                        SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
                apply_region(self.hwnd, if unclipped { &[] } else { &local });
            }
            self.placed.set(Some(target));
            self.mask.set(mask_token);
        }
    }

    /// Cheap order-sensitive fingerprint of the clamped mask rects.
    fn hash_rects(rects: &[(i32, i32, i32, i32)]) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        rects.hash(&mut hasher);
        hasher.finish()
    }

    /// Sets the container's window region to the union of `rects` (window
    /// pixels), or clears it when empty. A region clips drawing *and*
    /// hit-testing of the window and its children — the single-shape case
    /// `EmbeddedViewOutput::view_input_and_paint_areas` is documented for.
    fn apply_region(hwnd: windows_sys::Win32::Foundation::HWND, rects: &[(i32, i32, i32, i32)]) {
        use windows_sys::Win32::Foundation::TRUE;
        use windows_sys::Win32::Graphics::Gdi::*;
        if rects.is_empty() {
            // SAFETY: handle created by this module on this thread; a null
            // region is the documented "no region" reset.
            unsafe {
                SetWindowRgn(hwnd, std::ptr::null_mut(), TRUE);
            }
            return;
        }
        // SAFETY: GDI region creation/deletion with integer coordinates; the
        // final region's ownership passes to the window with SetWindowRgn,
        // intermediate ones are deleted here (no leaks).
        unsafe {
            let mut region: windows_sys::Win32::Graphics::Gdi::HRGN = std::ptr::null_mut();
            for &(left, top, right, bottom) in rects {
                let part = CreateRectRgn(left, top, right, bottom);
                if part.is_null() {
                    continue;
                }
                if region.is_null() {
                    region = part;
                } else {
                    CombineRgn(region, region, part, RGN_OR);
                    DeleteObject(part);
                }
            }
            if !region.is_null() {
                SetWindowRgn(hwnd, region, TRUE);
            }
        }
    }
}

#[cfg(not(windows))]
mod other_impl {
    use super::*;

    impl PluginWindowContainer {
        pub(super) fn new_platform(_parent_hwnd: *mut c_void) -> Result<Self, PlatformWindowError> {
            Err(PlatformWindowError::UnsupportedPlatform)
        }

        pub(super) fn raw_platform(&self) -> *mut c_void {
            std::ptr::null_mut()
        }

        pub(super) fn reposition_platform(&self, _x: i32, _y: i32, _w: i32, _h: i32) {}

        pub(super) fn apply_view_platform(
            &self,
            _rect: eframe::egui::Rect,
            _mask: &[eframe::egui::Rect],
            _pixels_per_point: f32,
        ) {
        }

        pub(super) fn hide_platform(&self) {}
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// Round-trip: create a container under a throwaway message-only
    /// parent, reposition it, read its rect back. Verifies the Win32
    /// plumbing without any plugin involved.
    #[test]
    fn container_create_reposition_destroy() {
        use windows_sys::Win32::Foundation::*;
        use windows_sys::Win32::UI::WindowsAndMessaging::*;

        // Message-only window as a stand-in parent (cheap, no screen
        // presence; HWND_MESSAGE parent).
        // SAFETY: system class + message-only parent; no message pump is
        // needed because nothing sends it messages.
        let parent = unsafe {
            CreateWindowExW(
                0,
                windows_sys::core::w!("STATIC"),
                windows_sys::core::w!(""),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!parent.is_null(), "stand-in parent creation failed");

        let container = PluginWindowContainer::new(parent).expect("container creation");
        assert!(!container.raw_handle().is_null());
        container.reposition(10, 20, 300, 200);

        // SAFETY: handle created above on this thread.
        let mut rect = RECT::default();
        let ok = unsafe { GetWindowRect(container.raw_handle() as HWND, &mut rect) };
        assert_eq!(ok, 1, "GetWindowRect failed");
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        assert!(
            (w - 300).abs() <= 1 && (h - 200).abs() <= 1,
            "container should be ~300x200, got {w}x{h}"
        );

        container.hide();
        drop(container);
        // SAFETY: parent created above on this thread.
        unsafe { DestroyWindow(parent) };
    }

    /// `GetWindowRgn` result codes (wingdi.h): 0 = error *or* no region on
    /// this system, 2 = one rect, 3 = several rects. The empty probe box is
    /// the reliable "no region" signal, so callers check both.
    const SIMPLE_REGION: i32 = 2;

    fn window_region(
        hwnd: windows_sys::Win32::Foundation::HWND,
    ) -> (i32, windows_sys::Win32::Foundation::RECT) {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::Graphics::Gdi::*;
        // SAFETY: scratch region owned here; the window is a live handle.
        unsafe {
            let probe = CreateRectRgn(0, 0, 0, 0);
            let kind = GetWindowRgn(hwnd, probe);
            let mut rect = RECT::default();
            GetRgnBox(probe, &mut rect);
            DeleteObject(probe);
            (kind, rect)
        }
    }

    /// F-062: the container takes both its position and its clip shape from
    /// one `EmbeddedView` report; a mask turns into a window region, a mask
    /// covering everything clears it, a degenerate rect hides the window.
    #[test]
    fn container_applies_embedded_view_geometry() {
        use eframe::egui;
        use windows_sys::Win32::Foundation::*;
        use windows_sys::Win32::UI::WindowsAndMessaging::*;

        // SAFETY: system class + message-only parent; nothing sends it
        // messages, so no pump is needed.
        let parent = unsafe {
            CreateWindowExW(
                0,
                windows_sys::core::w!("STATIC"),
                windows_sys::core::w!(""),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!parent.is_null(), "stand-in parent creation failed");

        let container = PluginWindowContainer::new(parent).expect("container creation");
        let hwnd = container.raw_handle() as HWND;
        let area = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(300.0, 200.0));

        // Unclipped: positioned, shown, no region.
        container.apply_embedded_view(area, &[], 1.0);
        let (_, nothing) = window_region(hwnd);
        assert_eq!(
            (nothing.left, nothing.top, nothing.right, nothing.bottom),
            (0, 0, 0, 0),
            "an unclipped view needs no region"
        );

        // Left half masked out: the region is exactly the surviving half.
        let left_half = egui::Rect::from_min_size(area.min, egui::vec2(150.0, 200.0));
        container.apply_embedded_view(area, std::slice::from_ref(&left_half), 1.0);
        let (kind, box_) = window_region(hwnd);
        assert_eq!(
            kind, SIMPLE_REGION,
            "one mask rect must give a simple region"
        );
        assert_eq!(
            (box_.left, box_.top, box_.right, box_.bottom),
            (0, 0, 150, 200),
            "the region is the mask rect in window-local pixels"
        );

        // Fully covered again: the region is dropped, not left stale.
        container.apply_embedded_view(area, &[area], 1.0);
        let (_, nothing) = window_region(hwnd);
        assert_eq!(
            (nothing.left, nothing.top, nothing.right, nothing.bottom),
            (0, 0, 0, 0),
            "a full-area mask means no clipping"
        );

        // Scrolled away: a zero-height visible rect hides the container.
        let empty = egui::Rect::from_min_size(area.min, egui::vec2(300.0, 0.0));
        container.apply_embedded_view(empty, &[], 1.0);
        // SAFETY: live handle created by this module on this thread.
        assert_eq!(unsafe { IsWindowVisible(hwnd) }, 0, "an empty rect hides");

        drop(container);
        // SAFETY: parent created above on this thread.
        unsafe { DestroyWindow(parent) };
    }
}
