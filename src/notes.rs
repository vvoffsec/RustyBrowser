//! What websites tell the person outside of their page, shown by the system. macOS has no part in this
//! yet, and there the window shows it.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, TryIter, channel};
use std::thread;

use constellation::permissions::Note;
use servo::WebViewId;

use crate::shown_text;

#[cfg(target_os = "linux")]
#[path = "notes/linux.rs"]
mod system;
#[cfg(target_os = "macos")]
#[path = "notes/macos.rs"]
mod system;
#[cfg(windows)]
#[path = "notes/windows.rs"]
mod system;

/// A note as the person sees it.
#[cfg_attr(target_os = "macos", expect(dead_code))]
struct Shown {
    tab: WebViewId,
    site: String,
    title: String,
    text: String,
    /// Those with the same one take each other's place.
    key: Option<(String, String)>,
}

#[cfg_attr(target_os = "macos", expect(dead_code))]
pub enum News {
    /// The person has clicked on a note of this tab.
    Clicked(WebViewId),
    /// The system couldn't show this, so the window has to.
    NotShown(String),
}

/// Leads back to the window from any thread.
#[derive(Clone)]
struct Reply {
    news: Sender<News>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Reply {
    fn send(&self, news: News) {
        let _ = self.news.send(news);
        (self.wake)();
    }
}

pub struct Notes {
    system: Sender<Shown>,
    news: Receiver<News>,
}

impl Notes {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (sender, news) = channel();
        let wake = Arc::new(wake);
        let reply = Reply { news: sender, wake };
        let (system, notes) = channel::<Shown>();
        thread::spawn(move || {
            let mut system = None;
            for note in notes {
                let text = format!("{} says: {} {}", note.site, note.title, note.text);
                let system = system.get_or_insert_with(|| system::System::new(&reply));
                if !system.as_mut().is_some_and(|system| system.show(note)) {
                    reply.send(News::NotShown(shown_text::clean(&text, 200)));
                }
            }
        });
        Self { system, news }
    }

    pub fn show(&self, site: String, note: Note) {
        let Note { tab, origin, note } = note;
        let _ = self.system.send(Shown {
            tab,
            site,
            title: shown_text::clean(&note.title, 100),
            text: shown_text::clean(&note.text, 300),
            key: (!note.tag.is_empty()).then_some((origin, note.tag)),
        });
    }

    pub fn news(&self) -> TryIter<'_, News> {
        self.news.try_iter()
    }
}
