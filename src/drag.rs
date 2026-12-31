//! Files that the person drags over the window from another program. winit says which ones, but not
//! where they are, and the window doesn't hear of the mouse meanwhile. So this asks the system.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use servo::WebView;
use winit::dpi::PhysicalPosition;
use winit::window::Window;

/// How often the page hears where the files are.
pub const STEP: Duration = Duration::from_millis(50);

pub struct Drag {
    /// When to look for the pointer again.
    pub next: Instant,
    /// The page that the files are over.
    pub page: Option<WebView>,
    /// The page hasn't answered yet.
    pub is_busy: Rc<Cell<bool>>,
    /// What the person has let go of.
    pub dropped: Vec<PathBuf>,
    #[cfg(target_os = "linux")]
    display: Option<x11rb::rust_connection::RustConnection>,
}

impl Drag {
    pub fn new() -> Self {
        Self {
            next: Instant::now(),
            page: None,
            is_busy: Rc::default(),
            dropped: Vec::new(),
            #[cfg(target_os = "linux")]
            display: x11rb::connect(None).ok().map(|(display, _)| display),
        }
    }

    /// Where the pointer is in the window.
    #[cfg(target_os = "linux")]
    pub fn place(&self, window: &Window) -> Option<PhysicalPosition<f64>> {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use x11rb::protocol::xproto::ConnectionExt;

        let window = match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Xlib(handle) => u32::try_from(handle.window).ok()?,
            RawWindowHandle::Xcb(handle) => handle.window.get(),
            // winit doesn't hear of files on Wayland.
            _ => return None,
        };
        let asked = self.display.as_ref()?.query_pointer(window).ok()?;
        let place = asked.reply().ok()?;
        Some(PhysicalPosition::new(
            place.win_x.into(),
            place.win_y.into(),
        ))
    }

    /// Where the pointer is in the window.
    #[cfg(windows)]
    pub fn place(&self, window: &Window) -> Option<PhysicalPosition<f64>> {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

        let RawWindowHandle::Win32(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        let mut place = POINT { x: 0, y: 0 };
        // SAFETY: both only write to `place`, and the window is still open.
        let is_known = unsafe {
            GetCursorPos(&mut place) != 0 && ScreenToClient(handle.hwnd.get() as _, &mut place) != 0
        };
        is_known.then(|| PhysicalPosition::new(place.x.into(), place.y.into()))
    }

    /// Where the pointer is in the window.
    #[cfg(target_os = "macos")]
    pub fn place(&self, window: &Window) -> Option<PhysicalPosition<f64>> {
        use objc2_app_kit::NSView;
        use winit::dpi::LogicalPosition;
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

        let RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        // SAFETY: winit's window has this view for as long as it lives.
        let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
        let place = view.window()?.mouseLocationOutsideOfEventStream();
        let place = view.convertPoint_fromView(place, None);
        Some(LogicalPosition::new(place.x, place.y).to_physical(window.scale_factor()))
    }
}
