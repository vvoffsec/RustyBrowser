//! <https://specifications.freedesktop.org/notification-spec/latest/>

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use futures_util::StreamExt;
use servo::WebViewId;
use zbus::{Connection, Proxy, Variant};

use super::{News, Reply, Shown};

const NAME: &str = "org.freedesktop.Notifications";
/// What a click on the note itself is called.
const CLICK: &str = "default";
/// More than anybody goes back to.
const MOST: usize = 100;

pub struct System {
    desktop: Proxy<'static>,
    /// The tabs of the notes, by the desktop's numbers.
    tabs: Arc<Mutex<HashMap<u32, WebViewId>>>,
    numbers: HashMap<(String, String), u32>,
}

impl System {
    pub fn new(reply: &Reply) -> Option<Self> {
        let desktop = zbus::block_on(async {
            let bus = Connection::session().await?;
            Proxy::new_owned(bus, NAME, "/org/freedesktop/Notifications", NAME).await
        });
        let desktop = desktop.ok()?;
        let tabs = Arc::<Mutex<HashMap<_, _>>>::default();
        let (listener, all, reply) = (desktop.clone(), tabs.clone(), reply.clone());
        thread::spawn(move || zbus::block_on(listen(listener, all, reply)));
        Some(Self {
            desktop,
            tabs,
            numbers: HashMap::new(),
        })
    }

    pub fn show(&mut self, note: Shown) -> bool {
        let last = note.key.as_ref().and_then(|key| self.numbers.get(key));
        let last = last.copied().unwrap_or_default();
        // Some desktops read the text as markup, but never the title.
        let text = [("&", "&amp;"), ("<", "&lt;"), (">", "&gt;")]
            .into_iter()
            .fold(note.text, |text, (sign, name)| text.replace(sign, name));
        let text = format!("{}\n{text}", note.site);
        let about = (
            "RustyBrowser",
            last,
            "web-browser",
            note.title,
            text,
            [CLICK, "Open"],
            HashMap::<&str, Variant>::new(),
            -1,
        );
        let answer = zbus::block_on(self.desktop.call_method("Notify", &about));
        let Some(number) = answer.ok().and_then(|it| it.body().deserialize().ok()) else {
            return false;
        };
        let mut tabs = self.tabs.lock().unwrap_or_else(PoisonError::into_inner);
        if tabs.len() >= MOST {
            tabs.clear();
            self.numbers.clear();
        }
        tabs.insert(number, note.tab);
        if let Some(key) = note.key {
            self.numbers.insert(key, number);
        }
        true
    }
}

async fn listen(
    desktop: Proxy<'static>,
    tabs: Arc<Mutex<HashMap<u32, WebViewId>>>,
    reply: Reply,
) -> zbus::Result<()> {
    let mut clicks = desktop.receive_signal("ActionInvoked").await?;
    while let Some(click) = clicks.next().await {
        // Other programs' notes are in here too.
        let Ok((number, action)) = click.body().deserialize::<(u32, String)>() else {
            continue;
        };
        let mut tabs = tabs.lock().unwrap_or_else(PoisonError::into_inner);
        if action == CLICK
            && let Some(tab) = tabs.remove(&number)
        {
            reply.send(News::Clicked(tab));
        }
    }
    Ok(())
}
