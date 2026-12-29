//! Decides about every request: whether the vault has to be unlocked, whether the person has to
//! be asked, and whether the page may have what it wants.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use crate::launch::Connection;
use crate::model::{About, Address, Item, ItemId, Login, Matching, Summary, now};
use crate::passkeys;
use crate::protocol::{Answer, Offer, Origins, Reason, Request, decode, encode};
use crate::secret::{Key, SecretString};
use crate::setup::{self, Places};
use crate::sign_ins::{Hints, SignIns};
use crate::sites::{self, Fit, Name, Page, Shown};
use crate::store::{self, Keys, Store};
use crate::{Error, backup};

/// How long passwords and passkeys stay open. The person has to type the master password each
/// time until Windows Hello and Touch ID work, and will then be asked after 5 minutes instead.
const OPEN_FOR: Duration = Duration::from_secs(15 * 60);
/// This many logins can be filled in this time. After that the person has to prove who they are,
/// so that a program that has taken over the browser can't quietly collect everything.
const MOST_LOGINS: usize = 10;
const LOGINS_WITHIN: Duration = Duration::from_secs(5 * 60);
/// Logins can be looked for on this many different websites in this time. After that the person
/// has to prove who they are, so that such a program can't quietly try every website there is.
const MOST_SITES: usize = 30;
const SITES_WITHIN: Duration = Duration::from_secs(5 * 60);
/// The website can count on it that the person was checked at most this long before a passkey was
/// made or used.
const CHECKED_WITHIN: Duration = Duration::from_secs(2 * 60);
/// How long a question stays open. The keys are in memory all that time.
const QUESTION_LIMIT: Duration = Duration::from_secs(2 * 60);
/// After this many refusals for one website, it has to wait until the person is asked again. The
/// time doubles with each further refusal, up to about an hour. Nothing about refusals is saved, so
/// a program that has taken over the browser can start the vault again to be rid of all pauses.
/// They are there for websites.
const MOST_REFUSALS: u32 = 3;
const FIRST_PAUSE: Duration = Duration::from_secs(60);
const MOST_DOUBLINGS: u32 = 6;
/// Without a refusal for this long, a website starts from zero, as it does when the vault starts.
const REMEMBER_REFUSALS: Duration = Duration::from_secs(24 * 60 * 60);
/// The limit for all websites together, as one attacker can have many. They can use it to stop
/// questions for other websites, so the right password ends it, and [`UnlockButton`] ignores it.
const MOST_REFUSALS_ANYWHERE: usize = 10;
const REFUSALS_ANYWHERE_WITHIN: Duration = Duration::from_secs(15 * 60);
const PASSWORD_TRIES: usize = 5;
/// How often the vault looks whether it has to lock itself, while it's open.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How many requests are read ahead while a question is open, to notice when the browser closes.
const MOST_WAITING: usize = 1000;

const MOST_IN_TEXT: usize = 4096;

/// What the vault shows the person. All texts are ready to show: see [`Shown`] and [`Name`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Question {
    /// The person wants to unlock the vault, and no website is involved.
    UnlockByPerson,
    /// To find or fill logins on this page.
    Unlock(Shown),
    /// To stay signed in to this site.
    UnlockSignIns(Shown),
    /// Many logins were filled in a short time.
    ManyLogins(Shown),
    /// Logins were looked for on many websites in a short time.
    ManySites(Shown),
    /// Fill a login on a website that is related to its own.
    FillRelated {
        page: Shown,
        login: Name,
    },
    SaveLogin {
        page: Shown,
        username: Name,
        /// Replaces the password of a login that this website has already.
        replaces: bool,
    },
    CreatePasskey {
        page: Shown,
        user_name: Name,
        /// The name in the passkey that the website has for the same account. That one stays until
        /// the website shows that it knows the new one, but it may not accept it any more.
        replaces: Option<Name>,
    },
    SignWithPasskey {
        page: Shown,
        user_name: Name,
    },
}

/// One of several passkeys that the person can use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub user_name: Name,
    /// There is a newer one for the same account above this. The website may accept only one of
    /// them, and the vault can't know which.
    pub replaced: bool,
}

/// When a question has to be closed.
pub struct Limit {
    asked: Time,
    browser_gone: Arc<AtomicBool>,
}

impl Limit {
    pub fn is_over(&self, now: Time) -> bool {
        self.browser_gone.load(Ordering::Relaxed) || now.is_past(QUESTION_LIMIT, self.asked)
    }
}

/// The person and the clocks. The vault's window does this, and tests imitate it.
///
/// While a question is open, nothing else happens in the vault: it can't lock itself or finish
/// what the browser still sent. So look at the [`Limit`] at least ten times a second, and as soon
/// as it's over, close the question and return, as if the person had closed it. An answer after
/// that doesn't count.
pub trait Surroundings {
    /// Asks for the master password. `None` if the person closes the window.
    fn password(
        &mut self,
        question: &Question,
        was_wrong: bool,
        limit: &Limit,
    ) -> Option<SecretString>;
    fn agrees(&mut self, question: &Question, limit: &Limit) -> bool;
    /// Lets the person pick one of several passkeys. The newest comes first.
    fn choose(&mut self, page: &Shown, choices: &[Choice], limit: &Limit) -> Option<usize>;
    fn time(&self) -> Time {
        Time {
            steady: Instant::now(),
            of_day: now(),
        }
    }
}

/// Two clocks, because some systems stop the steady one while the computer sleeps, and the other
/// one can be set back.
#[derive(Clone, Copy, Debug)]
pub struct Time {
    pub steady: Instant,
    /// Seconds since 1970.
    pub of_day: u64,
}

impl Time {
    /// Whether it's time to lock. Also true if a clock went backwards, to be safe.
    fn is_past(self, limit: Duration, start: Self) -> bool {
        let steady = self.steady.checked_duration_since(start.steady);
        let of_day = self.of_day.checked_sub(start.of_day);
        steady.is_none_or(|passed| passed >= limit)
            || of_day.is_none_or(|passed| passed >= limit.as_secs())
    }
}

/// Whether `limit` is over, for what the vault remembers to protect the person. In doubt it isn't,
/// so this uses only the steady clock, which nobody can set.
fn is_over(limit: Duration, start: Instant, now: Instant) -> bool {
    now.checked_duration_since(start)
        .is_some_and(|passed| passed >= limit)
}

/// What a refusal counts against.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Cause {
    /// Anyone on the same network can be a website on http, so that one counts for itself.
    Site { https: bool, site: String },
    /// The vault can't be opened, which is the same trouble for every website.
    Broken,
}

/// Keeps a page from asking until the person gives in.
#[derive(Default)]
struct Refusals {
    /// How many there were, and when the last one was.
    by_cause: HashMap<Cause, (u32, Instant)>,
    anywhere: Vec<Instant>,
}

impl Refusals {
    fn add(&mut self, cause: Cause, now: Instant) {
        let (count, last) = self.by_cause.entry(cause).or_insert((0, now));
        *count = count.saturating_add(1);
        *last = now;
    }

    fn is_paused(&mut self, site: &Cause, now: Instant) -> bool {
        (self.anywhere).retain(|refused| !is_over(REFUSALS_ANYWHERE_WITHIN, *refused, now));
        (self.by_cause).retain(|_, (_, last)| !is_over(REMEMBER_REFUSALS, *last, now));
        let waits = |cause| {
            self.by_cause.get(cause).is_some_and(|(count, last)| {
                count.checked_sub(MOST_REFUSALS).is_some_and(|more| {
                    let pause = FIRST_PAUSE * (1 << more.min(MOST_DOUBLINGS));
                    !is_over(pause, *last, now)
                })
            })
        };
        self.anywhere.len() >= MOST_REFUSALS_ANYWHERE || waits(site) || waits(&Cause::Broken)
    }
}

enum Event {
    Message(Zeroizing<Vec<u8>>),
    BrowserGone,
    ButtonPressed,
}

/// Lets the person unlock the vault in its own window, while [`Session::serve`] runs on another
/// thread. The vault then asks for the password, whatever websites have done before.
#[derive(Clone)]
pub struct UnlockButton {
    pressed: Arc<AtomicBool>,
    events: SyncSender<Event>,
}

impl UnlockButton {
    pub fn press(&self) {
        self.pressed.store(true, Ordering::Relaxed);
        // Only wakes the session. If there is no room, it's awake already.
        let _ = self.events.try_send(Event::ButtonPressed);
    }
}

struct OpenItems {
    store: Store,
    key: Key,
    since: Time,
}

struct OpenSignIns {
    all: SignIns,
    key: Key,
}

pub struct Session<S> {
    places: Places,
    device: Key,
    surroundings: S,
    items: Option<OpenItems>,
    sign_ins: Option<OpenSignIns>,
    /// When logins were filled since the person last proved who they are.
    filled: Vec<Instant>,
    /// The websites that logins were looked for on since then, and when.
    searched: Vec<(String, Instant)>,
    refusals: Refusals,
    /// The website that the person was asked about for the current request.
    asked: Option<Cause>,
    /// Once the sign-ins couldn't be opened, they wait for the next unlock. Otherwise every tab
    /// would ask when the browser starts.
    sign_ins_wait: bool,
    /// When the right password was typed last.
    checked: Option<Time>,
    browser_gone: Arc<AtomicBool>,
    button: UnlockButton,
    events: Receiver<Event>,
}

type Outcome<T> = Result<T, Reason>;

impl From<Error> for Reason {
    fn from(error: Error) -> Self {
        match error {
            Error::Locked => Self::Locked,
            Error::NotFound => Self::NotFound,
            Error::Refused(_) | Error::Unsupported(_) => Self::NotAllowed,
            Error::WrongKey | Error::Damaged(_) | Error::Io(_) => Self::Failed,
        }
    }
}

impl<S: Surroundings> Session<S> {
    pub fn new(places: Places, device: Key, surroundings: S) -> Self {
        let (sender, events) = sync_channel(MOST_WAITING);
        Self {
            places,
            device,
            surroundings,
            items: None,
            sign_ins: None,
            filled: Vec::new(),
            searched: Vec::new(),
            refusals: Refusals::default(),
            asked: None,
            sign_ins_wait: false,
            checked: None,
            browser_gone: Arc::default(),
            button: UnlockButton {
                pressed: Arc::default(),
                events: sender,
            },
            events,
        }
    }

    /// For the vault's own window.
    pub fn unlock_button(&self) -> UnlockButton {
        self.button.clone()
    }

    /// Answers the browser until it closes the connection. What it sent before that, such as the
    /// last sign-ins to save, is still finished, but without asking the person anything.
    pub fn serve(&mut self, connection: &Connection) {
        std::thread::scope(|scope| {
            let gone = self.browser_gone.clone();
            let events = self.button.events.clone();
            scope.spawn(move || {
                // Ends on damage too: nobody knows where the next message would begin.
                while let Ok(Some(message)) = connection.receive() {
                    if events.send(Event::Message(message)).is_err() {
                        return;
                    }
                }
                gone.store(true, Ordering::Relaxed);
                let _ = events.send(Event::BrowserGone);
            });
            loop {
                if self.button.pressed.swap(false, Ordering::Relaxed) {
                    // The window has shown already how it went.
                    let _ = self.unlock_by_person();
                }
                let event = if self.items.is_some() {
                    let Ok(event) = self.events.recv_timeout(LOOK_EVERY) else {
                        self.lock_if_due();
                        continue;
                    };
                    event
                } else {
                    let Ok(event) = self.events.recv() else {
                        return;
                    };
                    event
                };
                let message = match event {
                    Event::Message(message) => message,
                    Event::ButtonPressed => continue,
                    Event::BrowserGone => return,
                };
                let answer = match decode(&message) {
                    Ok(request) => self.handle(request),
                    Err(_) => Answer::Refused(Reason::Invalid),
                };
                drop(message);
                if self.is_browser_gone() {
                    continue;
                }
                let sent = encode(&answer)
                    .or_else(|_| encode(&Answer::Refused(Reason::Failed)))
                    .and_then(|answer| connection.send(&answer));
                if sent.is_err() {
                    self.browser_gone.store(true, Ordering::Relaxed);
                }
            }
        });
    }

    fn is_browser_gone(&self) -> bool {
        self.browser_gone.load(Ordering::Relaxed)
    }

    /// Unlocks the vault because the person wants to, and not a website. So this ignores all
    /// pauses, and ends them if the password is right.
    pub fn unlock_by_person(&mut self) -> Result<(), Reason> {
        self.lock_if_due();
        if !self.places.has_vault() {
            return Err(Reason::NotFound);
        }
        if self.is_browser_gone() {
            return Err(Reason::Declined);
        }
        let keys = self.ask_password(&Question::UnlockByPerson)?;
        self.open_with(keys)?;
        self.refusals = Refusals::default();
        Ok(())
    }

    pub fn handle(&mut self, request: Request) -> Answer {
        self.lock_if_due();
        self.asked = None;
        let result = self.answer(request);
        if let Some(site) = self.asked.take() {
            match result {
                Ok(_) => {
                    self.refusals.by_cause.remove(&site);
                }
                // The person did what they were asked, and the website isn't to blame.
                Err(Reason::Failed) => {}
                // Whatever the reason was, the person was bothered for nothing.
                Err(_) => {
                    let now = self.surroundings.time().steady;
                    self.refusals.add(site, now);
                    self.refusals.anywhere.push(now);
                }
            }
        }
        result.unwrap_or_else(Answer::Refused)
    }

    fn answer(&mut self, request: Request) -> Outcome<Answer> {
        match request {
            Request::Status => Ok(Answer::Status {
                exists: self.places.has_vault(),
                items_open: self.items.is_some(),
                sign_ins_open: self.sign_ins.is_some(),
            }),
            Request::FindLogins { page, ask } => self.find_logins(&page, ask),
            Request::FillLogin { page, id } => self.fill_login(&page, id),
            Request::SaveLogin {
                page,
                username,
                password,
            } => self.save_login(&page, username, password),
            request @ Request::CreatePasskey { .. } => self.create_passkey(request),
            Request::SignWithPasskey {
                page,
                rp_id,
                allowed,
                client_data_hash,
            } => self.sign_with_passkey(&page, &rp_id, &allowed, &client_data_hash),
            Request::MightHaveSignIn { site } => {
                let site = parse_site(&site)?.origin();
                let hints = Hints::read(&self.places.sign_ins());
                Ok(Answer::MightHaveSignIn(
                    hints.might_have(&site, &self.device),
                ))
            }
            Request::LoadSignIn { site } => {
                let page = parse_site(&site)?;
                if self.sign_ins.is_none() {
                    if self.sign_ins_wait {
                        return Err(Reason::Paused);
                    }
                    self.unlock_sign_ins(&page)?;
                }
                let open = self.open_sign_ins()?;
                Ok(Answer::SignIn(open.all.get(&page.origin(), &open.key)?))
            }
            Request::SaveSignIn { site, cookies } => {
                let site = parse_site(&site)?.origin();
                let open = self.open_sign_ins()?;
                open.all.put(&site, cookies.reveal(), &open.key)?;
                Ok(Answer::Done)
            }
            Request::RemoveSignIn { site } => {
                let site = parse_site(&site)?.origin();
                self.open_sign_ins()?.all.remove(&site)?;
                Ok(Answer::Done)
            }
            Request::Lock => {
                self.lock();
                Ok(Answer::Done)
            }
        }
    }

    fn find_logins(&mut self, page: &Origins, ask: bool) -> Outcome<Answer> {
        let page = parse(page)?;
        if ask {
            self.open_items(&page)?;
        } else if self.places.has_vault() {
            self.opened()?;
        } else {
            return Err(Reason::NotFound);
        }
        self.limit_sites(&page, ask)?;
        let offers = self.summaries()?.iter().filter_map(|summary| {
            let About::Login { name, username, .. } = &summary.about else {
                return None;
            };
            let from_related_site = match sites::fits(&page, &summary.about) {
                Fit::Yes | Fit::Approved => false,
                Fit::AskFirst(_) => true,
                Fit::No => return None,
            };
            Some(Offer {
                id: summary.id,
                name: Name::new(name).text().to_owned(),
                username: Name::new(username).text().to_owned(),
                from_related_site,
            })
        });
        Ok(Answer::Logins(offers.collect()))
    }

    /// Counts a website that logins are looked for on, and checks the person if there were many.
    fn limit_sites(&mut self, page: &Page, ask: bool) -> Outcome<()> {
        let now = self.surroundings.time().steady;
        let site = sites::site(page);
        // One that was there already is counted again below, so it always has room.
        self.searched
            .retain(|(other, when)| other != site && !is_over(SITES_WITHIN, *when, now));
        if self.searched.len() >= MOST_SITES {
            if !ask {
                return Err(Reason::Locked);
            }
            self.check_person(page, &Question::ManySites(sites::display(page)))?;
            self.searched.clear();
        }
        self.searched.push((site.to_owned(), now));
        Ok(())
    }

    fn fill_login(&mut self, page: &Origins, id: ItemId) -> Outcome<Answer> {
        let page = parse(page)?;
        self.open_items(&page)?;
        // The answer is the same whether it doesn't exist or belongs elsewhere.
        let summary = self.summaries()?.iter().find(|summary| summary.id == id);
        let Some(Summary {
            about: about @ About::Login { name, .. },
            ..
        }) = summary
        else {
            return Err(Reason::NotAllowed);
        };
        let fit = sites::fits(&page, about);
        let name = Name::new(name);
        if fit == Fit::No {
            return Err(Reason::NotAllowed);
        }
        self.limit_logins(&page)?;
        if matches!(fit, Fit::AskFirst(_)) {
            let question = Question::FillRelated {
                page: sites::display(&page),
                login: name,
            };
            self.ask(&page, &question)?;
        }

        let open = self.opened()?;
        let Item::Login(mut login) = open.store.get(id, &open.key)? else {
            return Err(Reason::NotAllowed);
        };
        if let Fit::AskFirst(site) = fit {
            login.approved_sites.push(site);
            let item = Item::Login(login);
            open.store.put(Some(id), &item, &open.key)?;
            let Item::Login(changed) = item else {
                return Err(Reason::Failed);
            };
            login = changed;
        }
        Ok(Answer::Login {
            username: login.username,
            password: login.password,
        })
    }

    /// Counts a login that is about to be filled, and checks the person if there were many.
    fn limit_logins(&mut self, page: &Page) -> Outcome<()> {
        let now = self.surroundings.time().steady;
        self.filled
            .retain(|filled| !is_over(LOGINS_WITHIN, *filled, now));
        if self.filled.len() >= MOST_LOGINS {
            self.check_person(page, &Question::ManyLogins(sites::display(page)))?;
            self.filled.clear();
        }
        self.filled.push(now);
        Ok(())
    }

    fn save_login(
        &mut self,
        page: &Origins,
        username: String,
        password: SecretString,
    ) -> Outcome<Answer> {
        let page = parse(page)?;
        if username.len() > MOST_IN_TEXT || password.reveal().len() > MOST_IN_TEXT {
            return Err(Reason::Invalid);
        }
        self.open_items(&page)?;
        // A related website gets a login of its own, even if it may fill in this one. The person
        // allowed only that, and a page there shouldn't be able to destroy a password elsewhere.
        let there = self.summaries()?.iter().find(|summary| {
            let same_name = matches!(&summary.about,
                About::Login { username: own, .. } if *own == username);
            same_name && sites::fits(&page, &summary.about) == Fit::Yes
        });
        let id = there.map(|summary| summary.id);
        let question = Question::SaveLogin {
            page: sites::display(&page),
            username: Name::new(&username),
            replaces: id.is_some(),
        };
        self.ask(&page, &question)?;

        let open = self.opened()?;
        let mut login = match id.map(|id| open.store.get(id, &open.key)).transpose()? {
            Some(Item::Login(login)) => login,
            _ => Login {
                name: sites::readable_host(&page).0,
                addresses: vec![Address {
                    url: page.origin(),
                    matching: Matching::WholeSite,
                }],
                username,
                ..Login::default()
            },
        };
        login.replace_password(password);
        if sites::is_https(&page) {
            sites::upgrade(&mut login.addresses);
        }
        let id = open.store.put(id, &Item::Login(login), &open.key)?;
        Ok(Answer::Saved {
            id,
            backed_up: self.back_up(),
        })
    }

    fn create_passkey(&mut self, request: Request) -> Outcome<Answer> {
        let Request::CreatePasskey {
            page,
            rp_id,
            rp_name,
            user_handle,
            user_name,
            user_display_name,
            algorithms,
            excluded,
            client_data_hash,
        } = request
        else {
            return Err(Reason::Invalid);
        };
        let page = parse(&page)?;
        if !sites::rp_id_allowed(&page, &rp_id) {
            return Err(Reason::NotAllowed);
        }
        let create = passkeys::Create {
            rp_id,
            rp_name,
            user_handle,
            user_name,
            user_display_name,
            algorithms,
            client_data_hash,
            user_verified: true,
        };
        passkeys::check(&create)?;
        let just_checked = self.open_items(&page)?;
        let there = self.passkeys(&create.rp_id)?;
        let replaced = there
            .iter()
            .find(|passkey| passkey.user_handle == create.user_handle);
        let question = Question::CreatePasskey {
            page: sites::display(&page),
            user_name: Name::new(&create.user_name),
            replaces: replaced.map(|passkey| passkey.user_name.clone()),
        };
        self.verify(&page, &question, just_checked)?;

        let known: Vec<&[u8]> = there
            .iter()
            .map(|passkey| passkey.credential_id.as_slice())
            .collect();
        // Only now, so that a page can't find out without the person agreeing.
        if passkeys::is_excluded(&known, &excluded) {
            return Err(Reason::AlreadyThere);
        }
        let created = passkeys::create(&create)?;
        let open = self.opened()?;
        // WebAuthn replaces the one of the same account at once. But the website may never take the
        // new one, or a page on another host of the website may do this to take away the old one. So
        // it stays until `sign_with_passkey` sees that the website knows the new one.
        let item = Item::Passkey(created.passkey);
        open.store.put(None, &item, &open.key)?;
        Ok(Answer::PasskeyCreated {
            credential_id: created.credential_id,
            attestation_object: created.attestation_object,
            authenticator_data: created.authenticator_data,
            public_key_cose: created.public_key_cose,
            public_key_der: created.public_key_der,
            backed_up: self.back_up(),
        })
    }

    fn sign_with_passkey(
        &mut self,
        page: &Origins,
        rp_id: &str,
        allowed: &[Vec<u8>],
        client_data_hash: &[u8; 32],
    ) -> Outcome<Answer> {
        let page = parse(page)?;
        if !sites::rp_id_allowed(&page, rp_id) {
            return Err(Reason::NotAllowed);
        }
        let shown = sites::display(&page);
        let just_checked = self.open_items(&page)?;

        let there = self.passkeys(rp_id)?;
        let is_allowed = |passkey: &StoredPasskey| allowed.contains(&passkey.credential_id);
        let fitting: Vec<&StoredPasskey> = there
            .iter()
            .filter(|passkey| allowed.is_empty() || is_allowed(passkey))
            .collect();
        let chosen = if fitting.len() > 1 {
            let choices: Vec<Choice> = (fitting.iter().enumerate())
                .map(|(place, passkey)| Choice {
                    user_name: passkey.user_name.clone(),
                    replaced: (fitting.iter().take(place)).any(|newer| newer.same_account(passkey)),
                })
                .collect();
            self.may_ask(&page)?;
            self.answer_in_time(|person, limit| person.choose(&shown, &choices, limit))
                .and_then(|choice| fitting.get(choice))
                .ok_or(Reason::Declined)?
        } else {
            fitting.first().ok_or(Reason::NotFound)?
        };
        let question = Question::SignWithPasskey {
            page: shown,
            user_name: chosen.user_name.clone(),
        };
        self.verify(&page, &question, just_checked)?;

        let open = self.opened()?;
        let Item::Passkey(passkey) = open.store.get(chosen.id, &open.key)? else {
            return Err(Reason::Failed);
        };
        let signed = passkeys::sign(&passkey, rp_id, client_data_hash, true)?;

        // The website asks for this one by its id, and not for older ones of the same account. So
        // it knows this one, and has no use for those. If it names none, nobody can tell.
        let older = there.iter().skip_while(|other| other.id != chosen.id);
        let mut removed = false;
        for old in older.skip(1) {
            if is_allowed(chosen) && !is_allowed(old) && old.same_account(chosen) {
                // The signature is good even if this fails, and the next one tries again.
                removed |= open.store.remove(old.id, &open.key).is_ok();
            }
        }
        if removed {
            self.back_up();
        }
        Ok(Answer::PasskeySignature {
            credential_id: passkey.credential_id,
            authenticator_data: signed.authenticator_data,
            signature: signed.signature,
            user_handle: signed.user_handle,
        })
    }

    /// The passkeys of a website, the newest first. Opens each of them, as the list of items doesn't
    /// say which account they are for.
    fn passkeys(&mut self, site: &str) -> Outcome<Vec<StoredPasskey>> {
        let open = self.opened()?;
        let mut found = Vec::new();
        // New items are at the end, for those that were made in the same second.
        for summary in open.store.list().iter().rev() {
            if !matches!(&summary.about, About::Passkey { rp_id, .. } if rp_id == site) {
                continue;
            }
            if let Item::Passkey(passkey) = open.store.get(summary.id, &open.key)? {
                found.push(StoredPasskey {
                    id: summary.id,
                    made: summary.changed,
                    credential_id: passkey.credential_id,
                    user_handle: passkey.user_handle,
                    user_name: Name::new(&passkey.user_name),
                });
            }
        }
        found.sort_by_key(|passkey| Reverse(passkey.made));
        Ok(found)
    }

    /// Makes sure that the person agrees, and that they were checked for this request and not long
    /// ago. `just_checked` says that they typed the password for it already.
    fn verify(&mut self, page: &Page, question: &Question, just_checked: bool) -> Outcome<()> {
        if just_checked {
            // The password didn't say yes to this.
            self.ask(page, question)?;
            let now = self.surroundings.time();
            if (self.checked).is_some_and(|checked| !now.is_past(CHECKED_WITHIN, checked)) {
                return Ok(());
            }
        }
        self.check_person(page, question)
    }

    /// Makes sure that the items are open. True if the person had to unlock them for this.
    fn open_items(&mut self, page: &Page) -> Outcome<bool> {
        self.open_items_for(page, &Question::Unlock(sites::display(page)))
    }

    fn open_items_for(&mut self, page: &Page, question: &Question) -> Outcome<bool> {
        // The person may have taken a while to answer the last question.
        self.lock_if_due();
        if self.items.is_some() {
            return Ok(false);
        }
        self.may_ask(page)?;
        let keys = self.ask_password(question)?;
        self.open_with(keys)?;
        Ok(true)
    }

    fn open_with(&mut self, keys: Keys) -> Outcome<()> {
        let mut store =
            Store::load(&self.places.vault(), &keys.items).map_err(|error| self.broken(error))?;
        self.refusals.by_cause.remove(&Cause::Broken);
        // Finishes what a crash may have interrupted. The person can go on without it, and the
        // next change reports it if backups don't work.
        let _ = setup::check_backups(&self.places, &mut store, &keys.items);
        if self.sign_ins.is_none() {
            // The passwords are of use without the sign-ins too.
            let all = setup::open_sign_ins(&self.places, &keys.sign_ins, &self.device);
            self.sign_ins = all.ok().map(|all| OpenSignIns {
                all,
                key: keys.sign_ins,
            });
        }
        self.items = Some(OpenItems {
            store,
            key: keys.items,
            since: self.surroundings.time(),
        });
        // The person has just proved who they are.
        self.filled.clear();
        self.searched.clear();
        Ok(())
    }

    /// Counts that the vault couldn't be opened, so that the person isn't asked over and over.
    fn broken(&mut self, error: Error) -> Reason {
        let now = self.surroundings.time().steady;
        self.refusals.add(Cause::Broken, now);
        error.into()
    }

    /// Opens only the sign-ins, because the person was asked about nothing else.
    fn unlock_sign_ins(&mut self, page: &Page) -> Outcome<()> {
        self.may_ask(page)?;
        // Until it has worked.
        self.sign_ins_wait = true;
        let question = Question::UnlockSignIns(sites::display(page));
        let key = self.ask_password(&question)?.sign_ins;
        let all = setup::open_sign_ins(&self.places, &key, &self.device)?;
        self.sign_ins = Some(OpenSignIns { all, key });
        Ok(())
    }

    /// Makes sure that the person is here now, even if the vault is open. Leaves it open.
    fn check_person(&mut self, page: &Page, question: &Question) -> Outcome<()> {
        if self.open_items_for(page, question)? {
            return Ok(());
        }
        self.may_ask(page)?;
        let keys = self.ask_password(question)?;
        let since = self.surroundings.time();
        match &mut self.items {
            Some(open) if open.key == keys.items => {
                open.since = since;
                Ok(())
            }
            // The file could have been exchanged for one with another password.
            Some(_) => Err(self.broken(Error::WrongKey)),
            // It had to be locked in the meantime.
            None => self.open_with(keys),
        }
    }

    /// Call [`Session::may_ask`] first, unless the person started this.
    fn ask_password(&mut self, question: &Question) -> Outcome<Keys> {
        for attempt in 0..PASSWORD_TRIES {
            let Some(password) =
                self.answer_in_time(|person, limit| person.password(question, attempt > 0, limit))
            else {
                break;
            };
            match store::unlock(&self.places.vault(), &password, &self.device) {
                Err(Error::WrongKey) => {}
                Err(error) => return Err(self.broken(error)),
                Ok(keys) => {
                    self.checked = Some(self.surroundings.time());
                    // A person is here, so the browser isn't alone with its questions.
                    self.refusals.anywhere.clear();
                    return Ok(keys);
                }
            }
        }
        Err(Reason::Declined)
    }

    /// Asks for a yes. The items are open afterwards, even if they had to be locked while the
    /// person was thinking.
    fn ask(&mut self, page: &Page, question: &Question) -> Outcome<()> {
        self.may_ask(page)?;
        self.answer_in_time(|person, limit| person.agrees(question, limit).then_some(()))
            .ok_or(Reason::Declined)?;
        self.open_items(page)?;
        Ok(())
    }

    /// Asks the person something. An answer after the limit is none. Locks the vault if it was due
    /// while the question was open.
    fn answer_in_time<T>(&mut self, ask: impl FnOnce(&mut S, &Limit) -> Option<T>) -> Option<T> {
        let limit = Limit {
            asked: self.surroundings.time(),
            browser_gone: self.browser_gone.clone(),
        };
        let answer = ask(&mut self.surroundings, &limit);
        self.lock_if_due();
        answer.filter(|_| !limit.is_over(self.surroundings.time()))
    }

    /// Comes before every question that a request leads to.
    fn may_ask(&mut self, page: &Page) -> Outcome<()> {
        if self.is_browser_gone() {
            return Err(Reason::Declined);
        }
        if !self.places.has_vault() {
            return Err(Reason::NotFound);
        }
        let site = Cause::Site {
            https: sites::is_https(page),
            site: sites::site(page).to_owned(),
        };
        let now = self.surroundings.time().steady;
        if self.refusals.is_paused(&site, now) {
            return Err(Reason::Paused);
        }
        self.asked = Some(site);
        Ok(())
    }

    /// The open items, unless they had to be locked while the person was thinking.
    fn opened(&mut self) -> Outcome<&mut OpenItems> {
        self.lock_if_due();
        self.items.as_mut().ok_or(Reason::Locked)
    }

    fn summaries(&mut self) -> Outcome<&[Summary]> {
        Ok(self.opened()?.store.list())
    }

    fn open_sign_ins(&mut self) -> Outcome<&mut OpenSignIns> {
        self.sign_ins.as_mut().ok_or(Reason::Locked)
    }

    /// The change itself is saved already, so a failure here is only reported.
    fn back_up(&mut self) -> bool {
        let Some(open) = &self.items else {
            return false;
        };
        let backup = (open.store.backup_key(&open.key)).and_then(|key| {
            backup::write(&self.places.backups, &key, &open.store.contents(&open.key)?)
        });
        backup.is_ok()
    }

    fn lock(&mut self) {
        self.items = None;
    }

    fn lock_if_due(&mut self) {
        let time = self.surroundings.time();
        if (self.items.as_ref()).is_some_and(|open| time.is_past(OPEN_FOR, open.since)) {
            self.lock();
        }
    }
}

/// What is needed to choose a passkey, without its private key.
struct StoredPasskey {
    id: ItemId,
    /// Seconds since 1970.
    made: u64,
    credential_id: Vec<u8>,
    user_handle: Vec<u8>,
    user_name: Name,
}

impl StoredPasskey {
    fn same_account(&self, other: &Self) -> bool {
        // Imported ones may not have a handle.
        !self.user_handle.is_empty() && self.user_handle == other.user_handle
    }
}

fn parse(page: &Origins) -> Outcome<Page> {
    Page::parse(&page.from_the_tab).map_err(|_| Reason::NotAllowed)
}

fn parse_site(site: &str) -> Outcome<Page> {
    Page::of_site(site).map_err(|_| Reason::Invalid)
}

#[cfg(test)]
mod tests;
