//! Puts text with its formatting on the system's clipboard, and gets it from there.

use std::cell::{OnceCell, RefCell};
use std::time::{Duration, Instant};

use arboard::{Clipboard, Error};
use servo::{ClipboardDelegate, StringRequest, WebView};
use servo_constellation_traits::clip::Clip;

/// The program that has copied something may hang, and is asked for each part by itself.
const PATIENCE: Duration = Duration::from_secs(1);
/// Other programs would guess which letters these are. On Windows and macOS, arboard says it.
const LETTERS: &str = r#"<meta charset="utf-8">"#;

/// For all tabs of the window's thread.
#[derive(Default)]
pub struct SystemClipboard {
    clipboard: OnceCell<Option<RefCell<Clipboard>>>,
    /// Stands in for a clipboard that can't be reached.
    own: RefCell<Clip>,
}

impl SystemClipboard {
    fn with<T>(&self, use_it: impl FnOnce(&mut Clipboard) -> Result<T, Error>) -> Option<T> {
        let clipboard = self
            .clipboard
            .get_or_init(|| Clipboard::new().ok().map(RefCell::new));
        use_it(&mut clipboard.as_ref()?.borrow_mut()).ok()
    }

    fn read(&self) -> Clip {
        let begin = Instant::now();
        let text = self.with(|it| it.get_text());
        let hangs = text.is_none() && begin.elapsed() > PATIENCE;
        let html = match hangs {
            true => None,
            false => self.with(|it| it.get().html()),
        };
        if text.is_none() && html.is_none() {
            return self.own.borrow().clone();
        }
        let html = html.filter(|html| html.len() <= Clip::LONGEST_HTML);
        Clip {
            text: text.unwrap_or_default(),
            html: html.unwrap_or_default(),
        }
    }

    fn write(&self, mut clip: Clip) {
        if clip.html.len() > Clip::LONGEST_HTML {
            clip.html.clear();
        }
        let is_done = self.with(|it| {
            if clip.html.is_empty() {
                return it.set_text(&clip.text);
            }
            let letters = if cfg!(target_os = "linux") {
                LETTERS
            } else {
                ""
            };
            it.set_html(format!("{letters}{}", clip.html), Some(clip.text.clone()))
        });
        self.own.replace(match is_done {
            Some(()) => Clip::default(),
            None => clip,
        });
    }
}

impl ClipboardDelegate for SystemClipboard {
    fn clear(&self, _: WebView) {
        if self.with(|it| it.clear()).is_none() {
            self.own.take();
        }
    }

    fn get_text(&self, _: WebView, request: StringRequest) {
        request.success(self.read().to_message());
    }

    fn set_text(&self, _: WebView, message: String) {
        if let Some(clip) = Clip::from_message(&message) {
            self.write(clip);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_parts_come_back() {
        for (text, html) in [("", ""), ("a b", ""), ("", "<b>ä</b>"), ("12 ä\n", "5 <i>")] {
            let clip = Clip {
                text: text.to_owned(),
                html: html.to_owned(),
            };
            assert_eq!(Clip::from_message(&clip.to_message()), Some(clip));
        }
        for message in ["", "a", "3 ab", "-1 ab", "1 ä"] {
            assert_eq!(Clip::from_message(message), None);
        }
    }
}
