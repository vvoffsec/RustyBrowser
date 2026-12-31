//! The logins that the vault fills in and saves, on the window's side: what the person has asked for,
//! and what there is to save. See `docs/logins.md`.
//!
//! No page hears about any of this. It only gets a login that the person has picked.

use std::collections::{HashMap, HashSet};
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
use servo_constellation_traits::{Login, LoginToFill};
use url::Url;

use crate::over::Line;
use crate::shown_text::{self, Address};
use crate::vault::Vault;

/// How long the person can save a login that they have sent.
const OFFER: Duration = Duration::from_secs(2 * 60);
const LONGEST_NAME: usize = 200;

/// The page can still refuse the password, so the person hears where it is.
pub const FILLED_IN: &str = "The new password is saved in the vault.";
/// The person hears this if they have left the page that a new password was made up for. Otherwise
/// nobody would tell them that it's there.
pub const NOT_FILLED_IN: &str =
    "You left the page, so the new password wasn't filled in. It's saved in the vault.";

/// Calls the window's thread.
type Wake = Arc<dyn Fn() + Send + Sync>;

/// What the vault works on, and where its answer comes. Nothing comes if it didn't give one.
type Asked<T> = Option<(T, Receiver<Option<Answer>>)>;

/// `Field` leads back to the page that gets a login. Only the tests have another one.
pub struct Logins<Field> {
    vault: &'static Vault,
    wake: Wake,
    /// Something has changed in a page.
    has_news: Arc<AtomicBool>,
    /// What the person waits for. That can take minutes, because the vault may ask them. There is one
    /// at a time.
    waiting: Asked<Wanted<Field>>,
    /// The tab and the number of a login that was sent, which the vault is asked about without the
    /// person. There is one at a time too, because pages can send as many as they like.
    checking: Asked<(WebViewId, u64)>,
    tabs: HashMap<WebViewId, Tab>,
    /// Numbers for the websites where the person never wants to save a login, as far as the vault has
    /// said so. It can't say it while it's locked.
    never: HashSet<u64>,
    /// Makes the numbers for [`Tab::filled`] and `never`.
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
    Fill {
        page: Page,
        field: Field,
        /// The vault makes up the password.
        is_new: bool,
    },
    /// The person can try again with this if it fails.
    Save(WebViewId, Unsaved),
}

/// A login that the person has sent.
struct Unsaved {
    sent: Sent,
    /// As in [`Tab::filled`].
    number: u64,
    /// As in [`Logins::never`].
    website: u64,
    /// It's wiped then.
    end: Instant,
    next: Next,
}

/// A user name that was sent alone.
struct Name {
    /// Without a password.
    sent: Sent,
    /// It's forgotten then.
    end: Instant,
}

/// What happens next with a login that was sent.
#[derive(Clone, Copy, PartialEq)]
enum Next {
    /// The vault has made up its password, and gets the user name.
    Name,
    /// The vault says whether the person never wants to save it.
    Check,
    /// The person can save it.
    Offer,
}

#[derive(Default)]
struct Tab {
    unsaved: Option<Unsaved>,
    /// The person has sent it without a password, which the next page may ask for.
    name: Option<Name>,
    /// Numbers for the login that was filled in last, without its user name and with it. They are enough
    /// to know that login again, but don't say what it is. Many websites ask for the user name on a
    /// page of its own, and then only the password is sent.
    filled: [u64; 2],
    /// The vault has made up its password, and doesn't know the user name.
    is_made_up: bool,
}

/// What the window does with an answer.
pub enum Then<Field> {
    /// The logins to choose from, and whether the vault has more.
    Show(Vec<Offer>, bool),
    Fill(Field, LoginToFill),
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

    /// Takes what was sent in these tabs. False if nothing has changed for the buttons.
    pub fn look(&mut self, tabs: impl Iterator<Item = WebViewId>) -> bool {
        let has_news = self.has_news.swap(false, Ordering::Relaxed);
        if has_news {
            for tab in tabs {
                for sent in logins::take_sent(tab) {
                    self.sent(tab, sent, Instant::now());
                }
            }
        }
        self.check() || has_news
    }
}

impl Page {
    pub fn new(tab: WebViewId, field: &Field) -> Self {
        let origins = field.origins.clone();
        Self { tab, origins }
    }

    fn origins(&self) -> Origins {
        let from_the_tab = self.origins.clone();
        Origins { from_the_tab }
    }
}

impl Unsaved {
    fn request(&self) -> Request {
        let page = Origins {
            from_the_tab: self.sent.origins.clone(),
        };
        let Login { username, password } = &self.sent.login;
        let (username, password) = (username.clone(), SecretString::new(password.clone()));
        match self.next {
            Next::Name => Request::NameLogin {
                page,
                username,
                password,
            },
            Next::Check => Request::MaySaveLogin { page },
            Next::Offer => Request::SaveLogin {
                page,
                username,
                password,
            },
        }
    }
}

impl<Field> Logins<Field> {
    pub fn new(vault: &'static Vault, wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            vault,
            wake: Arc::new(wake),
            has_news: Arc::default(),
            waiting: None,
            checking: None,
            tabs: HashMap::new(),
            never: HashSet::new(),
            numbers: RandomState::new(),
        }
    }

    /// Looks for the logins of a page, because the person has clicked on the button for that.
    pub fn find(&mut self, page: Page) {
        let request = Request::FindLogins {
            page: page.origins(),
            ask: true,
        };
        self.ask(Wanted::List(page), request);
    }

    /// Gets the login that the person has picked.
    pub fn fill(&mut self, page: Page, field: Field, id: ItemId) {
        let request = Request::FillLogin {
            page: page.origins(),
            id,
        };
        let is_new = false;
        self.ask(
            Wanted::Fill {
                page,
                field,
                is_new,
            },
            request,
        );
    }

    /// Has a new password made up that the page takes, with at most `longest` characters.
    pub fn make_up(&mut self, page: Page, field: Field, longest: u32) {
        let request = Request::NewLogin {
            page: page.origins(),
            longest,
        };
        let is_new = true;
        self.ask(
            Wanted::Fill {
                page,
                field,
                is_new,
            },
            request,
        );
    }

    /// Saves what was sent in a tab. The vault asks the person about it.
    pub fn save(&mut self, tab: WebViewId) {
        if self.is_waiting() {
            return;
        }
        let unsaved = self.tabs.get_mut(&tab).map(|tab| &mut tab.unsaved);
        let Some(unsaved) = unsaved.and_then(|it| it.take_if(|it| it.next == Next::Offer)) else {
            return;
        };
        let request = unsaved.request();
        self.ask(Wanted::Save(tab, unsaved), request);
    }

    fn ask(&mut self, wanted: Wanted<Field>, request: Request) {
        if !self.is_waiting() {
            self.waiting = Some((wanted, self.send(request, true)));
        }
    }

    /// `asks` is as for [`Vault::ask`].
    fn send(&self, request: Request, asks: bool) -> Receiver<Option<Answer>> {
        let (sender, answer) = channel();
        let (vault, wake) = (self.vault, self.wake.clone());
        thread::spawn(move || {
            let _ = sender.send(vault.ask(&request, asks));
            wake();
        });
        answer
    }

    /// Goes on with the logins that were sent, one after the other, without the person. Returns
    /// whether that may have changed a button.
    fn check(&mut self) -> bool {
        let answered = answer_to(&mut self.checking);
        let has_changed = answered.is_some();
        // The tab may be closed by now, or have a newer login.
        if let Some(((id, number), answer)) = answered
            && let Some(tab) = self.tabs.get_mut(&id)
            && let Some(unsaved) = tab.unsaved.take_if(|it| it.number == number)
        {
            let website = unsaved.website;
            if let Some(Answer::MaySaveLogin(may_save)) = answer {
                if may_save {
                    self.never.remove(&website);
                } else {
                    self.never.insert(website);
                }
            }
            let next = match (unsaved.next, answer) {
                (Next::Name, Some(Answer::Saved { .. })) => {
                    tab.filled[1] = number;
                    // From now on, it's like any other login from the vault.
                    tab.is_made_up = false;
                    None
                }
                (Next::Name, _) => Some(Next::Check),
                _ if self.never.contains(&website) => None,
                _ => Some(Next::Offer),
            };
            tab.unsaved = next.map(|next| Unsaved { next, ..unsaved });
        }
        if self.checking.is_none() {
            let all = (self.tabs.iter()).filter_map(|(id, tab)| Some((*id, tab.unsaved.as_ref()?)));
            // The oldest one, so that no tab holds up the others.
            let first = (all.filter(|(_, it)| it.next != Next::Offer)).min_by_key(|(_, it)| it.end);
            self.checking = first.map(|(id, it)| ((id, it.number), self.send(it.request(), false)));
        }
        has_changed
    }

    pub fn is_waiting(&self) -> bool {
        self.waiting.is_some()
    }

    /// What comes of the vault's answer, once it's there. `front` is the page with a field in the tab
    /// in front. Any other page may have been left while the vault asked the person, so nothing comes
    /// of an answer for that.
    pub fn answered(&mut self, front: Option<&Page>) -> Option<Then<Field>> {
        let (wanted, answer) = answer_to(&mut self.waiting)?;
        // The vault takes a "never" back when it makes up a password there.
        if let Wanted::Fill {
            page, is_new: true, ..
        } = &wanted
            && matches!(answer, Some(Answer::Login { .. }))
        {
            self.never.remove(&self.website(&page.origins));
        }
        if let Wanted::List(page) | Wanted::Fill { page, .. } = &wanted
            && front != Some(page)
        {
            let is_lost = matches!(wanted, Wanted::Fill { is_new: true, .. })
                && matches!(answer, Some(Answer::Login { .. }));
            return is_lost.then_some(Then::Tell(NOT_FILLED_IN));
        }
        match (wanted, answer) {
            (Wanted::List(_), Some(Answer::Logins { offers, more })) => {
                Some(Then::Show(offers, more))
            }
            (
                Wanted::Fill {
                    page,
                    field,
                    is_new,
                },
                Some(Answer::Login { username, password }),
            ) => {
                let password = password.reveal().to_owned();
                let login = Login { username, password };
                let filled = self.numbers_for(&page.origins, &login);
                let tab = self.tabs.entry(page.tab).or_default();
                (tab.filled, tab.is_made_up) = (filled, is_new);
                Some(Then::Fill(field, LoginToFill { login, is_new }))
            }
            (Wanted::Save(_, unsaved), Some(Answer::Refused(Reason::Never))) => {
                self.never.insert(unsaved.website);
                None
            }
            (Wanted::Save(tab, unsaved), Some(Answer::Saved { .. })) => {
                let Sent { origins, login } = &unsaved.sent;
                let filled = self.numbers_for(origins, login);
                if let Some(tab) = self.tabs.get_mut(&tab) {
                    // From now on, it's like any other login from the vault.
                    (tab.filled, tab.is_made_up) = (filled, false);
                }
                None
            }
            (Wanted::Save(..), Some(Answer::Refused(Reason::Declined))) => None,
            (wanted, answer) => {
                let text = refusal(&wanted, answer);
                // The person may do what the note says, such as unlocking the vault.
                if let Wanted::Save(tab, unsaved) = wanted
                    && let Some(tab) = self.tabs.get_mut(&tab)
                    && tab.unsaved.is_none()
                {
                    let end = Instant::now() + OFFER;
                    tab.unsaved = Some(Unsaved { end, ..unsaved });
                }
                text.map(Then::Tell)
            }
        }
    }

    /// The person has sent this login. It takes the place of the last one, and isn't offered if the
    /// vault has just filled it in. A password that was made up can still get its user name.
    fn sent(&mut self, id: WebViewId, mut sent: Sent, now: Instant) {
        let website = self.website(&sent.origins);
        let end = now + OFFER;
        let is_there = self.vault.is_there();
        let tab = self.tabs.entry(id).or_default();
        if sent.login.password.is_empty() {
            tab.name = is_there.then_some(Name { sent, end });
            return;
        }
        let has_no_name = sent.login.username.is_empty();
        // Another page of the website may be less careful with what it sends, above all without https.
        let belongs = |name: &&Name| name.sent.origins == sent.origins && now < name.end;
        if !has_no_name {
            // The person may be somebody else by now.
            tab.name = None;
        } else if let Some(name) = tab.name.as_ref().filter(belongs) {
            sent.login.username.clone_from(&name.sent.login.username);
        }

        let [without_name, number] = self.numbers_for(&sent.origins, &sent.login);
        let tab = self.tabs.entry(id).or_default();
        let fits = tab.filled[0] == without_name;
        let (is_new, next) = if fits && tab.is_made_up {
            (number != tab.filled[1], Next::Name)
        } else {
            let is_filled_in = fits && has_no_name || number == tab.filled[1];
            (!is_filled_in, Next::Check)
        };
        tab.unsaved = (is_new && is_there).then_some(Unsaved {
            sent,
            number,
            website,
            end,
            next,
        });
    }

    /// As in [`Tab::filled`].
    fn numbers_for(&self, origins: &[String], login: &Login) -> [u64; 2] {
        ["", &login.username]
            .map(|username| self.numbers.hash_one((origins, username, &login.password)))
    }

    /// The same for all pages of a website, as a "never" is. Only on unusual ports and in home networks
    /// can the vault see it another way, and its answer counts as soon as it's open.
    fn website(&self, origins: &[String]) -> u64 {
        self.numbers.hash_one(site(origins))
    }

    pub fn can_save(&self, tab: WebViewId) -> bool {
        let unsaved = self.tabs.get(&tab).and_then(|tab| tab.unsaved.as_ref());
        let can_save = |it: &Unsaved| it.next == Next::Offer && !self.never.contains(&it.website);
        self.vault.is_there() && unsaved.is_some_and(can_save)
    }

    /// Wipes the logins that weren't saved in time, and the names that no password came for. Returns
    /// whether there were any logins, and when the next one has to go.
    pub fn end_offers(&mut self, now: Instant) -> (bool, Option<Instant>) {
        let mut has_ended = false;
        for tab in self.tabs.values_mut() {
            has_ended |= tab.unsaved.take_if(|it| now >= it.end).is_some();
            tab.name.take_if(|it| now >= it.end);
        }
        let ends = self.tabs.values().flat_map(|tab| {
            let name = tab.name.as_ref().map(|it| it.end);
            [tab.unsaved.as_ref().map(|it| it.end), name]
        });
        (has_ended, ends.flatten().min())
    }

    /// The tab was closed.
    pub fn forget(&mut self, tab: WebViewId) {
        self.tabs.remove(&tab);
    }
}

/// Takes out what was asked once the vault has answered.
fn answer_to<T>(asked: &mut Asked<T>) -> Option<(T, Option<Answer>)> {
    let answer = match asked.as_ref()?.1.try_recv() {
        Err(TryRecvError::Empty) => return None,
        answer => answer.ok().flatten(),
    };
    asked.take().map(|(asked, _)| (asked, answer))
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
        Some(Answer::Refused(Reason::Invalid))
            if matches!(wanted, Wanted::Fill { is_new: true, .. }) =>
        {
            "This website only takes short passwords, so you have to choose one yourself."
        }
        _ if matches!(wanted, Wanted::Save(..)) => "The login wasn't saved.",
        _ if matches!(wanted, Wanted::Fill { is_new: true, .. }) => {
            "The vault couldn't make up a password."
        }
        _ => "The vault couldn't fill in a login.",
    })
}

/// The website that these are of. It's the same for all of them, or there is no field.
fn site(origins: &[String]) -> Option<String> {
    let own = origins.last().and_then(|origin| Url::parse(origin).ok());
    own.map(|url| Address::of(&url).site)
}

/// The list to choose from. The key of a login is its place in `offers`. The next key is for making up
/// a password, if `can_make_up`, and the one after that for opening the vault.
pub fn lines(origins: &[String], offers: &[Offer], more: bool, can_make_up: bool) -> Vec<Line> {
    let own = origins.last().and_then(|origin| Url::parse(origin).ok());
    let site = site(origins).unwrap_or("this page".into());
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
    let last = [
        ("Make up a new password", can_make_up),
        ("Open the vault", true),
    ];
    for (key, (text, is_there)) in (offers.len()..).zip(last) {
        if is_there {
            lines.push(Line::Choice {
                key,
                text: text.into(),
                is_enabled: true,
                is_inset: false,
            });
        }
    }
    lines
}

#[cfg(test)]
mod tests;
