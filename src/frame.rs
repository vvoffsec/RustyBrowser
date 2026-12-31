//! How large the window was and where, for the next start. This is a file of its own without a key,
//! because the window opens before the system gives that, and the file says nothing about what the
//! person did.

use std::fs;
use std::path::PathBuf;

use rustybrowser_vault::data_folder;
use serde::{Deserialize, Serialize};
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowAttributes};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    /// While it doesn't fill the screen, in points.
    width: f64,
    height: f64,
    is_large: bool,
    /// Linux decides itself where windows open.
    place: Option<(i32, i32)>,
}

fn file() -> Option<PathBuf> {
    data_folder::local().map(|it| it.join("RustyBrowser").join("Window"))
}

impl Frame {
    pub fn read() -> Option<Self> {
        Self::parse(&fs::read(file()?).ok()?)
    }

    fn parse(text: &[u8]) -> Option<Self> {
        let frame: Self = serde_json::from_slice(text).ok()?;
        let is_possible = |length| (100.0..=20_000.0).contains(&length);
        (is_possible(frame.width) && is_possible(frame.height)).then_some(frame)
    }

    /// `size` is the last one while the window didn't fill the screen.
    pub fn of(window: &Window, size: LogicalSize<f64>) -> Self {
        let is_there = cfg!(not(target_os = "linux")) && window.is_minimized() != Some(true);
        let place = window.outer_position().ok().filter(|_| is_there);
        Self {
            width: size.width,
            height: size.height,
            is_large: is_large(window),
            place: place.map(|place| (place.x, place.y)),
        }
    }

    /// Without it, the window only opens as it would without this.
    pub fn write(&self) {
        if let Some(file) = file()
            && let Ok(text) = serde_json::to_vec(self)
        {
            let _ = fs::write(file, text);
        }
    }

    pub fn apply(
        &self,
        window: WindowAttributes,
        event_loop: &ActiveEventLoop,
    ) -> WindowAttributes {
        let window = window
            .with_inner_size(LogicalSize::new(self.width, self.height))
            .with_maximized(self.is_large);
        // The screen can be gone by now. Whoever sees this part of the window can move it.
        let is_seen = |(x, y): &(i32, i32)| {
            event_loop.available_monitors().any(|screen| {
                let (corner, size) = (screen.position(), screen.size().cast::<i32>());
                (corner.x - 20..corner.x + size.width - 100).contains(x)
                    && (corner.y - 20..corner.y + size.height - 50).contains(y)
            })
        };
        match self.place.filter(is_seen) {
            Some((x, y)) => window.with_position(PhysicalPosition::new(x, y)),
            None => window,
        }
    }
}

/// Whether it fills the screen.
pub fn is_large(window: &Window) -> bool {
    window.is_maximized() || window.fullscreen().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_size_that_can_be_is_used() {
        let frame = Frame {
            width: 900.5,
            height: 700.0,
            is_large: true,
            place: Some((-8, 30)),
        };
        let text = serde_json::to_vec(&frame).unwrap();
        assert_eq!(Frame::parse(&text), Some(frame));
        for text in [
            "",
            r#"{"width": 900}"#,
            r#"{"width": 900, "height": 0, "is_large": false, "place": null}"#,
            r#"{"width": 1e300, "height": 700, "is_large": false, "place": null}"#,
        ] {
            assert_eq!(Frame::parse(text.as_bytes()), None);
        }
    }
}
