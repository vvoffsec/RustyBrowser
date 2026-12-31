//! <https://learn.microsoft.com/windows/apps/develop/notifications/app-notifications/>

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};

use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager, ToastNotifier};
use windows::core::{HSTRING, Result};

use super::{News, Reply, Shown};
use crate::default_browser;

/// Windows shows the name that the registry has for this.
const PROGRAM: &str = "RustyBrowser";
/// Windows forgets what a click does once the note is dropped here.
const MOST: usize = 100;

pub struct System {
    windows: ToastNotifier,
    last: VecDeque<ToastNotification>,
    reply: Reply,
}

impl System {
    pub fn new(reply: &Reply) -> Option<Self> {
        let key = format!(r"Software\Classes\AppUserModelId\{PROGRAM}");
        default_browser::write(&key, "DisplayName", PROGRAM).ok()?;
        let windows = ToastNotificationManager::CreateToastNotifierWithId(&PROGRAM.into()).ok()?;
        Some(Self {
            windows,
            last: VecDeque::new(),
            reply: reply.clone(),
        })
    }

    pub fn show(&mut self, note: Shown) -> bool {
        self.try_to_show(note).is_ok()
    }

    fn try_to_show(&mut self, note: Shown) -> Result<()> {
        let [title, text, site] = [&note.title, &note.text, &note.site].map(|text| escape(text));
        let about = format!(
            "<toast><visual><binding template=\"ToastGeneric\"><text>{title}</text>\
             <text>{text}</text><text placement=\"attribution\">{site}</text>\
             </binding></visual></toast>"
        );
        let document = XmlDocument::new()?;
        document.LoadXml(&HSTRING::from(about))?;
        let toast = ToastNotification::CreateToastNotification(&document)?;
        if let Some(key) = &note.key {
            let mut hasher = DefaultHasher::new();
            key.hash(&mut hasher);
            toast.SetTag(&HSTRING::from(format!("{:x}", hasher.finish())))?;
        }
        let (reply, tab) = (self.reply.clone(), note.tab);
        toast.Activated(&TypedEventHandler::new(move |_, _| {
            reply.send(News::Clicked(tab));
            Ok(())
        }))?;
        self.windows.Show(&toast)?;
        if self.last.len() >= MOST {
            self.last.pop_front();
        }
        self.last.push_back(toast);
        Ok(())
    }
}

fn escape(text: &str) -> String {
    let signs = [("&", "&amp;"), ("<", "&lt;"), (">", "&gt;")];
    (signs.into_iter()).fold(text.to_owned(), |text, (sign, name)| {
        text.replace(sign, name)
    })
}
