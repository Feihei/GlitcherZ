//! Native window plumbing for embedded plugin editors (spec
//! `.agents/spec/plugin-gui.md` §4, geometry contract in
//! `.agents/spec/embedded-view.md` F-062).
//!
//! The host does **not** manipulate the plugin's own window (it never learns
//! its handle). Instead it creates a plain native *container* (on Windows a
//! `STATIC`-class HWND child with no painting, on macOS a bare `NSView`
//! subview, on Linux an unmapped X11 child window) and hands that to the
//! plugin via the gui extension's `set_parent`. The plugin's real view is
//! then a child of the container, and the host freely repositions the
//! container each frame to wherever egui laid out the editor area.
//!
//! Where that area is comes from `egui::EmbeddedView`: the panel places a
//! view widget, and the pass reports back the clipped visible rect plus the
//! parts egui paints over it. This module only turns that report into
//! platform placement (F-062 D1): `SetWindowPos` / `SetWindowRgn` on Windows,
//! `setFrame:` / `setHidden:` on macOS, `configure_window` / `map_window` /
//! SHAPE on X11.
//!
//! # SAFETY (module-level rationale)
//!
//! - All `unsafe` here is confined to Win32 calls on window handles that
//!   this module itself created (the container) or that the caller obtained
//!   from `eframe` (the main window HWND via `raw-window-handle`, valid for
//!   the whole app lifetime), plus the matching `NSView` pointer on macOS.
//!   No plugin-provided pointers are dereferenced. The X11 backend goes
//!   through `x11rb`, which is safe Rust — it adds no `unsafe` here.
//! - Container handles are used only from the UI thread (egui's main
//!   thread), matching Win32's per-thread message affinity and AppKit's
//!   main-thread-only rule for views; the Windows container is a system class
//!   (`STATIC`) with no message handling of its own, the macOS one is a plain
//!   `NSView` with no drawing of its own, and the X11 one is driven over the
//!   host's own connection (X has no per-thread affinity).
//! - Destruction order is the caller's contract (spec §4.3): the plugin
//!   editor must be closed (`ClapInstanceGuard::close_editor`) **before**
//!   the container is dropped, so the plugin never sees its parent window
//!   vanish. `PluginWindowContainer::drop` destroys the bare container;
//!   any children still attached (a misbehaving plugin) are destroyed by
//!   the system as part of that, which is safe but undesired.
// SAFETY: the unsafe calls below are confined to Win32 calls on handles
// this module created (or the eframe main-window handle), and to AppKit calls
// on the view this module created; see the module-level rationale above.
// This is the crate's only unsafe module.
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

/// A native container owned by the host (HWND child on Windows, `NSView`
/// subview on macOS, X11 child window on Linux).
///
/// Platform-stub on other targets (the constructor returns `Err` there).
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
    /// The container view handed to the plugin as its parent.
    #[cfg(target_os = "macos")]
    view: objc2::rc::Retained<objc2_app_kit::NSView>,
    /// The view's superview: kept to map egui's top-left rects into AppKit's
    /// (possibly flipped) coordinate space.
    #[cfg(target_os = "macos")]
    parent: objc2::rc::Retained<objc2_app_kit::NSView>,
    /// Last applied frame (points, egui space) + visibility; the macOS twin
    /// of the `placed` short-circuit (F-062 D6).
    #[cfg(target_os = "macos")]
    placed: std::cell::Cell<Option<(f32, f32, f32, f32)>>,
    /// The X11 container window handed to the plugin as its parent (XID).
    #[cfg(target_os = "linux")]
    window: u32,
    /// The host's own X connection. X resources are server-global, so an XID
    /// winit created is usable here and the host never has to share winit's
    /// event loop.
    #[cfg(target_os = "linux")]
    conn: x11rb::rust_connection::RustConnection,
    /// Last applied container rect (parent pixels) — same short-circuit as
    /// the Win32 twin (F-062 D6). `None` also means "currently unmapped".
    #[cfg(target_os = "linux")]
    placed: std::cell::Cell<Option<(i32, i32, i32, i32)>>,
    /// Token of the last applied SHAPE mask (same meaning as on Windows).
    #[cfg(target_os = "linux")]
    mask: std::cell::Cell<Option<u64>>,
    /// `false` once the server refused a SHAPE request: the container then
    /// only honours the visible rect (graceful degrade, no clipping).
    #[cfg(target_os = "linux")]
    shape_ok: std::cell::Cell<bool>,
}

impl core::fmt::Debug for PluginWindowContainer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PluginWindowContainer")
            .finish_non_exhaustive()
    }
}

/// Platform-window errors (creation failure / unsupported platform).
#[derive(Debug, thiserror::Error)]
pub enum PlatformWindowError {
    #[error("native child window creation failed (os error {0})")]
    CreateFailed(u32),
    #[error("the native container needs the UI (main) thread")]
    NotMainThread,
    #[error("embedded plugin editors are not supported on this platform yet")]
    UnsupportedPlatform,
}

impl PluginWindowContainer {
    /// Creates a hidden container inside `parent_hwnd` (Windows: HWND),
    /// `parent_ns_view` (macOS: `NSView*`) or `parent_window` (Linux: X11
    /// window id).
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
    /// A degenerate `rect` hides the container. No-op on platforms without a
    /// backend.
    ///
    /// `mask` is honoured on Windows (window region) and on X11 (the SHAPE
    /// extension's bounding + input shapes). macOS has no per-view clip
    /// shape; AppKit menus and popovers are separate, higher-level windows,
    /// so they already draw over an embedded view.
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
        #[cfg(target_os = "macos")]
        {
            // Detach before the last release: AppKit holds a weak reference to
            // subviews, and a plugin that outlives us must not keep a dead
            // parent. Dropping the `Retained` afterwards releases our +1.
            self.view.removeFromSuperview();
        }
        #[cfg(target_os = "linux")]
        {
            use x11rb::connection::Connection as _;
            use x11rb::protocol::xproto::ConnectionExt as _;
            // Destroying the container takes the plugin's child windows with
            // it (the X11 twin of `DestroyWindow`); the plugin editor must
            // already be closed (spec §4.3).
            let _ = self.conn.destroy_window(self.window);
            let _ = self.conn.flush();
        }
    }
}

/// Extracts the main window's native parent from an eframe frame: the HWND on
/// Windows, the content `NSView*` on macOS, the X11 window id on Linux (both
/// handle flavours winit can hand out). `None` elsewhere — including a
/// Wayland-native session, where there is no XID to embed into.
pub fn main_window_handle(frame: &eframe::Frame) -> Option<*mut c_void> {
    use raw_window_handle::HasWindowHandle;
    let window = frame.winit_window()?;
    let handle = window.window_handle().ok()?;
    match handle.as_raw() {
        raw_window_handle::RawWindowHandle::Win32(win32) => Some(win32.hwnd.get() as *mut c_void),
        raw_window_handle::RawWindowHandle::AppKit(appkit) => Some(appkit.ns_view.as_ptr()),
        raw_window_handle::RawWindowHandle::Xlib(xlib) => Some(xlib.window as *mut c_void),
        raw_window_handle::RawWindowHandle::Xcb(xcb) => Some(xcb.window.get() as *mut c_void),
        _ => None,
    }
}

/// Cheap order-sensitive fingerprint of the clamped mask rects (F-062 D6).
#[cfg(any(windows, target_os = "linux"))]
fn hash_rects(rects: &[(i32, i32, i32, i32)]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    rects.hash(&mut hasher);
    hasher.finish()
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

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::*;
    use objc2::MainThreadMarker;
    use objc2::rc::Retained;
    use objc2_app_kit::NSView;
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    impl PluginWindowContainer {
        pub(super) fn new_platform(
            parent_ns_view: *mut c_void,
        ) -> Result<Self, PlatformWindowError> {
            // AppKit views are main-thread-only; the host runs on that thread,
            // but ask instead of assuming (a background call would corrupt
            // AppKit state rather than fail loudly).
            let Some(mtm) = MainThreadMarker::new() else {
                return Err(PlatformWindowError::NotMainThread);
            };
            if parent_ns_view.is_null() {
                return Err(PlatformWindowError::CreateFailed(0));
            }
            // SAFETY: `parent_ns_view` is the live content view of the eframe
            // window (`main_window_handle` read it from the winit window, and
            // the window outlives the app). `retain` takes our own +1 before
            // anything else touches it.
            let parent = unsafe { Retained::retain(parent_ns_view.cast::<NSView>()) }
                .ok_or(PlatformWindowError::CreateFailed(0))?;
            let view = NSView::initWithFrame(
                mtm.alloc(),
                NSRect {
                    origin: NSPoint { x: 0.0, y: 0.0 },
                    size: NSSize {
                        width: 0.0,
                        height: 0.0,
                    },
                },
            );
            view.setHidden(true);
            parent.addSubview(&view);
            Ok(Self {
                view,
                parent,
                placed: std::cell::Cell::new(None),
            })
        }

        pub(super) fn raw_platform(&self) -> *mut c_void {
            Retained::as_ptr(&self.view) as *mut c_void
        }

        /// Pixel-coordinate positioning is a Windows concept (`reposition` is
        /// only used by the Win32 unit test); macOS goes through
        /// `apply_view_platform` with egui points.
        pub(super) fn reposition_platform(&self, _x: i32, _y: i32, _w: i32, _h: i32) {}

        pub(super) fn hide_platform(&self) {
            self.view.setHidden(true);
            // The next apply must run unconditionally; `setHidden(false)` is
            // what reveals the view again.
            self.placed.set(None);
        }

        pub(super) fn apply_view_platform(
            &self,
            rect: eframe::egui::Rect,
            _mask: &[eframe::egui::Rect],
            _pixels_per_point: f32,
        ) {
            // egui points are AppKit points: no `pixels_per_point` scaling
            // here (that factor is about rasterization, not layout).
            if rect.width() <= 0.0 || rect.height() <= 0.0 {
                self.hide_platform();
                return;
            }
            // egui's rects have a top-left origin. AppKit's is bottom-left
            // unless the view overrides `isFlipped` (winit's content view
            // does, so the common path is the identity); ask, don't assume.
            let bounds = self.parent.bounds();
            let y = if self.parent.isFlipped() {
                rect.top() as f64
            } else {
                bounds.size.height - rect.bottom() as f64
            };
            let key = (rect.left(), rect.top(), rect.width(), rect.height());
            if self.placed.get() == Some(key) && !self.view.isHidden() {
                return;
            }
            self.view.setFrame(NSRect {
                origin: NSPoint {
                    x: rect.left() as f64,
                    y,
                },
                size: NSSize {
                    width: rect.width() as f64,
                    height: rect.height() as f64,
                },
            });
            self.view.setHidden(false);
            self.placed.set(Some(key));
        }
    }
}

#[cfg(target_os = "linux")]
mod x11_impl {
    use super::*;
    use std::cell::Cell;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::shape::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::{
        ClipOrdering, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, Rectangle,
        WindowClass,
    };

    impl PluginWindowContainer {
        pub(super) fn new_platform(
            parent_window: *mut c_void,
        ) -> Result<Self, PlatformWindowError> {
            // The XID travels through `*mut c_void` like the HWND does; 0 is
            // never a valid window.
            let parent = parent_window as u32;
            if parent == 0 {
                return Err(PlatformWindowError::CreateFailed(0));
            }
            // A second connection to the same server: X resources are
            // server-global, so winit's window id is usable here and the host
            // never has to share winit's event loop. No X server at all (a
            // Wayland-native session without XWayland) is "unsupported".
            let (conn, _screen) =
                x11rb::connect(None).map_err(|_| PlatformWindowError::UnsupportedPlatform)?;
            let window = conn
                .generate_id()
                .map_err(|_| PlatformWindowError::CreateFailed(0))?;
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                parent,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                0, // visual: CopyFromParent
                // No background: the plugin's child window covers the
                // container, and a painted background would only flash on
                // expose.
                &CreateWindowAux::new().background_pixmap(0u32),
            )
            .map_err(|_| PlatformWindowError::CreateFailed(0))?;
            conn.flush()
                .map_err(|_| PlatformWindowError::CreateFailed(0))?;
            Ok(Self {
                window,
                conn,
                placed: Cell::new(None),
                mask: Cell::new(None),
                shape_ok: Cell::new(true),
            })
        }

        pub(super) fn raw_platform(&self) -> *mut c_void {
            self.window as *mut c_void
        }

        /// Pixel-coordinate placement (parent pixels, like the Win32 twin).
        /// Only used by tests; production goes through `apply_view_platform`.
        pub(super) fn reposition_platform(&self, x: i32, y: i32, w: i32, h: i32) {
            let target = (x, y, w.max(1), h.max(1));
            self.place(target);
            self.placed.set(Some(target));
        }

        pub(super) fn hide_platform(&self) {
            if self.placed.get().is_none() {
                // Already unmapped (fresh container, or a second hide): the
                // unmap + shape reset below would only cost requests.
                return;
            }
            let _ = self.conn.unmap_window(self.window);
            self.apply_shape(&[]);
            let _ = self.conn.flush();
            // The next apply must run unconditionally (its `map_window` is
            // what reveals the container again).
            self.placed.set(None);
            self.mask.set(None);
        }

        pub(super) fn apply_view_platform(
            &self,
            rect: eframe::egui::Rect,
            mask: &[eframe::egui::Rect],
            pixels_per_point: f32,
        ) {
            // X11 window coordinates are physical pixels — like Win32 and
            // unlike AppKit — so egui points scale by `pixels_per_point` (a
            // fractional Xft.dpi scale rounds per edge, as on Windows).
            let x = (rect.left() * pixels_per_point).round() as i32;
            let y = (rect.top() * pixels_per_point).round() as i32;
            let w = (rect.width() * pixels_per_point).round() as i32;
            let h = (rect.height() * pixels_per_point).round() as i32;
            if w <= 0 || h <= 0 {
                // Fully scrolled away / clipped out: same as absent.
                self.hide_platform();
                return;
            }

            // Mask rects become window-local pixels (the shape's origin is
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
            // "not clipped" — resetting the shape is cheaper and avoids
            // rounding seams along the edges.
            let unclipped = local.is_empty() || local[..] == [(0, 0, w, h)];
            let mask_token = if unclipped {
                None
            } else {
                Some(hash_rects(&local))
            };

            let target = (x, y, w, h);
            let same_place = self.placed.get() == Some(target);
            let same_mask = self.mask.get() == mask_token;
            // Skip no-op frames: this runs on every repaint, and repeated
            // configure / map / shape requests would disturb plugin-side
            // mouse drags (spec `plugin-gui.md` §4.2).
            if same_place && same_mask {
                return;
            }
            if !same_place {
                self.place(target);
            }
            if !same_mask {
                self.apply_shape(if unclipped { &[] } else { &local });
            }
            self.placed.set(Some(target));
            self.mask.set(mask_token);
        }

        /// Moves and maps the container — `map_window` is the X11 twin of
        /// Win32's `SWP_SHOWWINDOW`.
        fn place(&self, target: (i32, i32, i32, i32)) {
            let (x, y, w, h) = target;
            let _ = self.conn.configure_window(
                self.window,
                &ConfigureWindowAux::new()
                    .x(x)
                    .y(y)
                    .width(w.max(1) as u32)
                    .height(h.max(1) as u32),
            );
            let _ = self.conn.map_window(self.window);
            let _ = self.conn.flush();
        }

        /// Sets the container's bounding *and* input shape to the union of
        /// `rects` (window-local pixels), or clears both when empty — the X11
        /// twin of the Win32 window region. The cookies are dropped without
        /// checking: a server error (or a missing SHAPE extension) leaves the
        /// container unclipped instead of failing the frame.
        fn apply_shape(&self, rects: &[(i32, i32, i32, i32)]) {
            if !self.shape_ok.get() {
                return;
            }
            let rectangles: Vec<Rectangle> = rects
                .iter()
                .map(|&(left, top, right, bottom)| Rectangle {
                    x: left.clamp(0, i16::MAX as i32) as i16,
                    y: top.clamp(0, i16::MAX as i32) as i16,
                    width: (right - left).clamp(0, u16::MAX as i32) as u16,
                    height: (bottom - top).clamp(0, u16::MAX as i32) as u16,
                })
                .collect();
            for kind in [shape::SK::BOUNDING, shape::SK::INPUT] {
                let sent = if rectangles.is_empty() {
                    // Source `None` + SET = the default unbounded shape.
                    self.conn
                        .shape_mask(shape::SO::SET, kind, self.window, 0, 0, 0u32)
                } else {
                    self.conn.shape_rectangles(
                        shape::SO::SET,
                        kind,
                        ClipOrdering::UNSORTED,
                        self.window,
                        0,
                        0,
                        &rectangles,
                    )
                };
                if sent.is_err() {
                    // No SHAPE extension: stop asking and keep the visible
                    // rect only (the macOS behaviour).
                    self.shape_ok.set(false);
                    log::warn!("X11 SHAPE unavailable; the plugin editor will not be clipped");
                    return;
                }
            }
            let _ = self.conn.flush();
        }
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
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
