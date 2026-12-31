//! The logins that the vault fills in and saves, on the window's side: what the person has asked for,
//! and what there is to save. See `docs/logins.md`.
//!
//! No page hears about any of this. It only gets a login that the person has picked.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::thread;
use std::time::{Duration, Instant};

use constellation::logins::{self, Field, Sent};
use rustybrowser_vault::protocol::{Answer, ItemId, Offer, Origins, Reason, Request};
use rustybrowser_vault::secret::SecretString;
use servo::WebViewId;
use servo_constellation_traits::Login;
use url::Url;

use crate::over::Line;
use crate::shown_text::{self, Address};
use crate::vault::Vault;

/// How long the person can save a login that they have sent.
const OFFER: Duration = Duration::from_secs(2 * 60);
const LONGEST_NAME: usize = 200;

/// Calls the window's thread.
type Wake = Arc<dyn Fn() + Send + Sync>;

/// `Field` leads back to the page that gets a login. Only the tests have another one.
pub struct Logins<Field> {
    vault: &'static Vault,
    wake: Wake,
    /// Something has changed in a page.
    has_news: Arc<AtomicBool>,
    /// What the vault works on. That can take minutes, because it may ask the person. There is one at
    /// a time.
    waiting: Option<(Wanted<Field>, Receiver<Option<Answer>>)>,
    tabs: HashMap<WebViewId, Tab>,
    /// Makes the numbers for [`Tab::filled`].
    numbers: RandomState,
}

/// The page with the field, as the constellation knows it.
#[derive(Clone, PartialEq)]
pub struct Page {
    pub tab: WebViewId,
    /// As in [`Field`].
    pub origins: Vec<String>,
}

enum Wanted<Field> {
    List(Page),
    Fill(Page, Field),
    /// The person can try again with this if it fails.
    Save(WebViewId, Sent),
}

#[derive(Default)]
struct Tab {
    /// The person can save this login until then.
    offer: Option<(Sent, Instant)>,
    /// Numbers for the login that was filled in last, without its user name and with it. They are enough
    /// to know that login again, but don't say what it is. Many websites ask for the user name on a
    /// page of its own, and then only the password is sent.
    filled: [u64; 2],
}

/// What the window does with an answer.
pub enum Then<Field> {
    /// The logins to choose from, and whether the vault has more.
    Show(Vec<Offer>, bool),
    Fill(Field, Login),
    Tell(&'static str),
}

impl Logins<Field> {
    /// Hears from the pages from now on. There can only be one that does.
    pub fn listen(&self) {
        let (has_news, wake) = (self.has_news.clone(), self.wake.clone());
        logins::listen(move |_| {
            has_news.store(true, Ordering::Relaxed);
            wake();
        });
    }

    /// Takes what was sent in these tabs. False if nothing has changed in any page.
    pub fn look(&mut self, tabs: impl Iterator<Item = WebViewId>) -> bool {
        let has_news = self.has_news.swap(false, Ordering::Relaxed);
        if has_news {
            for tab in tabs {
                if let Some(sent) = logins::take_sent(tab) {
                    self.sent(tab, sent, Instant::now());
                }
            }
        }
        has_news
    }
}

impl<Field> Logins<Field> {
    pub fn new(vault: &'static Vault, wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            vault,
            wake: Arc::new(wake),
            has_news: Arc::default(),
            waiting: None,
            tabs: HashMap::new(),
            numbers: RandomState::new(),
        }
    }

    /// Looks for the logins of a page, because the person has clicked on the button for that.
    pub fn find(&mut self, page: Page) {
        let from_the_tab = page.origins.clone();
        let request = Request::FindLogins {
            page: Origins { from_the_tab },
            ask: true,
        };
        self.ask(Wanted::List(page), request);
    }

    /// Gets the login that the person has picked.
    pub fn fill(&mut self, page: Page, field: Field, id: ItemId) {
        let from_the_tab = page.origins.clone();
        let request = Request::FillLogin {
            page: Origins { from_the_tab },
            id,
        };
        self.ask(Wanted::Fill(page, field), request);
    }

    /// Saves what was sent in a tab. The vault asks the person about it.
    pub fn save(&mut self, tab: WebViewId) {
        if self.is_waiting() {
            return;
        }
        let offer = self.tabs.get_mut(&tab).and_then(|tab| tab.offer.take());
        let Some((sent, _)) = offer else {
            return;
        };
        let request = Request::SaveLogin {
            page: Origins {
                from_the_tab: sent.origins.clone(),
            },
            username: sent.login.username.clone(),
            password: SecretString::new(sent.login.password.clone()),
        };
        self.ask(Wanted::Save(tab, sent), request);
    }

    fn ask(&mut self, wanted: Wanted<Field>, request: Request) {
        if self.is_waiting() {
            return;
        }
        let (sender, answer) = channel();
        let (vault, wake) = (self.vault, self.wake.clone());
        thread::spawn(move || {
            let _ = sender.send(vault.ask(&request));
            wake();
        });
        self.waiting = Some((wanted, answer));
    }

    pub fn is_waiting(&self) -> bool {
        self.waiting.is_some()
    }

    /// What comes of the vault's answer, once it's there. `front` is the page with a field in the tab
    /// in front. Any other page may have been left while the vault asked the person, so nothing comes
    /// of an answer for that.
    pub fn answered(&mut self, front: Option<&Page>) -> Option<Then<Field>> {
        let (_, answer) = self.waiting.as_ref()?;
        let answer = match answer.try_recv() {
            Err(TryRecvError::Empty) => return None,
            answer => answer.ok().flatten(),
        };
        let (wanted, _) = self.waiting.take()?;
        if let Wanted::List(page) | Wanted::Fill(page, _) = &wanted
            && front != Some(page)
        {
            return None;
        }
        match (wanted, answer) {
            (Wanted::List(_), Some(Answer::Logins { offers, more })) => {
                Some(Then::Show(offers, more))
            }
            (Wanted::Fill(page, field), Some(Answer::Login { username, password })) => {
                let password = password.reveal().to_owned();
                let login = Login { username, password };
                let filled = ["", &login.username]
                    .map(|username| self.number(&page.origins, username, &login.password));
                self.tabs.entry(page.tab).or_default().filled = filled;
                Some(Then::Fill(field, login))
            }
            (Wanted::Save(..), Some(Answer::Saved { .. } | Answer::Refused(Reason::Declined))) => {
                None
            }
            (wanted, answer) => {
                let text = refusal(&wanted, answer);
                // The person may do what the note says, such as unlocking the vault.
                if let Wanted::Save(tab, sent) = wanted
                    && let Some(tab) = self.tabs.get_mut(&tab)
                    && tab.offer.is_none()
                {
                    tab.offer = Some((sent, Instant::now() + OFFER));
                }
                text.map(Then::Tell)
            }
        }
    }

    /// The person has sent this login. It takes the place of the last one, and isn't offered if the
    /// vault has just filled it in.
    fn sent(&mut self, tab: WebViewId, sent: Sent, now: Instant) {
        let Login { username, password } = &sent.login;
        let number = self.number(&sent.origins, username, password);
        let tab = self.tabs.entry(tab).or_default();
        let is_new = !tab.filled.contains(&number);
        tab.offer = (is_new && self.vault.is_there()).then_some((sent, now + OFFER));
    }

    fn number(&self, origins: &[String], username: &str, password: &str) -> u64 {
        self.numbers.hash_one((origins, username, password))
    }

    pub fn can_save(&self, tab: WebViewId) -> bool {
        self.vault.is_there() && self.tabs.get(&tab).is_some_and(|tab| tab.offer.is_some())
    }

    /// Wipes the logins that weren't saved in time. Returns whether there were any, and when the next
    /// one has to go.
    pub fn end_offers(&mut self, now: Instant) -> (bool, Option<Instant>) {
        let mut has_ended = false;
        for tab in self.tabs.values_mut() {
            has_ended |= tab.offer.take_if(|(_, end)| now >= *end).is_some();
        }
        let ends = self.tabs.values().filter_map(|tab| tab.offer.as_ref());
        (has_ended, ends.map(|(_, end)| *end).min())
    }

    /// The tab was closed.
    pub fn forget(&mut self, tab: WebViewId) {
        self.tabs.remove(&tab);
    }
}

/// What the person hears if there is no login. They know it already if they said no themselves.
fn refusal<Field>(wanted: &Wanted<Field>, answer: Option<Answer>) -> Option<&'static str> {
    Some(match answer {
        Some(Answer::Refused(Reason::Declined)) => return None,
        Some(Answer::Refused(Reason::Paused)) => {
            "The vault is paused. You can unlock it in its own window."
        }
        Some(Answer::Refused(Reason::NotFound)) => {
            "There is no vault yet. The key at the right end of the bar shows where to make one."
        }
        _ if matches!(wanted, Wanted::Save(..)) => "The login wasn't saved.",
        _ => "The vault couldn't fill in a login.",
    })
}

/// The list to choose from. The key of a login is its place in `offers`, and the last line has the
/// key after those.
pub fn lines(origins: &[String], offers: &[Offer], more: bool) -> Vec<Line> {
    let own = origins.last().and_then(|origin| Url::parse(origin).ok());
    let site = (own.as_ref()).map_or("this page".into(), |url| Address::of(url).site);
    let host = own.as_ref().and_then(Url::host_str).unwrap_or_default();

    let mut lines = vec![Line::Heading(format!("Logins for {site}"))];
    let mut has_related = false;
    for (key, offer) in offers.iter().enumerate() {
        // The vault puts these last.
        if offer.from_related_site && !has_related {
            has_related = true;
            lines.push(Line::Heading("Saved for a related website".into()));
        }
        let name = shown_text::clean(&offer.name, LONGEST_NAME);
        let mut text = shown_text::clean(&offer.username, LONGEST_NAME);
        if text.is_empty() {
            text = "No user name".into();
        }
        // The vault names a login after its website if the person doesn't.
        if !["", &text, &site, host].contains(&&*name) {
            text += &format!(" ({name})");
        }
        lines.push(Line::Choice {
            key,
            text,
            is_enabled: true,
            is_inset: true,
        });
    }
    if offers.is_empty() {
        let text = "There is no saved login for this website.";
        lines.push(Line::Heading(text.into()));
    }
    if more {
        lines.push(Line::Heading("There are more in the vault".into()));
    }
    lines.push(Line::Gap);
    lines.push(Line::Choice {
        key: offers.len(),
        text: "Open the vault".into(),
        is_enabled: true,
        is_inset: false,
    });
    lines
}

#[cfg(test)]
mod tests;
