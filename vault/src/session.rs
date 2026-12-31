//! Decides about every request: whether the vault has to be unlocked, whether the person has to
//! be asked, and whether the page may have what it wants.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, channel, sync_channel};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use self::orders::Order;
pub use self::orders::Orders;
use crate::crypto::sha256;
use crate::device::{self, DeviceSecret};
use crate::launch::Connection;
use crate::model::{About, Address, Item, ItemId, Login, Matching, Summary, now};
use crate::passkeys;
use crate::passwords;
use crate::presence::{Method, Sealed};
use crate::protocol::{Answer, Offer, Origins, PasskeyOffer, Reason, Request, decode, encode};
use crate::secret::{Key, SecretString};
use crate::setup::{self, Notices, Places};
use crate::sign_ins::{SignIns, might_have};
use crate::sites::{self, Fit, Name, Page, Shown};
use crate::store::{self, Header, Keys, Store};
use crate::transfer::{self, FileId};
use crate::{Error, away, backup};

mod orders;

/// How long passwords and passkeys stay open where only the master password opens them again.
pub(crate) const OPEN_FOR: Duration = Duration::from_secs(15 * 60);
/// The same with Windows Hello or Touch ID, where it's little trouble to come back.
pub(crate) const OPEN_FOR_WITH_METHOD: Duration = Duration::from_secs(5 * 60);
/// This many logins can be filled in this time. After that the person has to prove who they are,
/// so that a program that has taken over the browser can't quietly collect everything.
const MOST_LOGINS: usize = 10;
const LOGINS_WITHIN: Duration = Duration::from_secs(5 * 60);
/// Something can be looked for on this many different websites in this time, whatever it is. After
/// that the person has to prove who they are, so that such a program can't quietly try every
/// website there is.
const MOST_SITES: usize = 30;
/// The same for sign-ins, which have a count of their own. A browser that opens all tabs of last
/// time asks for many at once, and that mustn't use up the other limit.
const MOST_SIGN_IN_SITES: usize = 300;
const SITES_WITHIN: Duration = Duration::from_secs(5 * 60);
/// The website can count on it that the person was checked at most this long before a passkey was
/// made or used.
const CHECKED_WITHIN: Duration = Duration::from_secs(2 * 60);
/// How long a question stays open. The keys can be in memory all that time.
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
/// The limit for all websites together, as one attacker can have many. Then nothing can be looked
/// for either: otherwise the difference between "paused" and "not found" would say what is in the
/// vault, and nobody would see it. An attacker can use this to stop other websites, so the right
/// password ends it, and what the person does in the vault's own window ignores it.
const MOST_REFUSALS_ANYWHERE: usize = 10;
const REFUSALS_ANYWHERE_WITHIN: Duration = Duration::from_secs(15 * 60);
const PASSWORD_TRIES: usize = 5;
/// How often the vault looks whether it has to lock itself, while it's open.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How many requests are read ahead while a question is open, to notice when the browser closes.
const MOST_WAITING: usize = 1000;
/// A request takes one more place for each of these bytes, so that all together can't use up the
/// memory.
const BYTES_PER_PLACE: usize = 64 * 1024;
/// How long the browser can take to read an answer. After that something is wrong with it.
const SEND_LIMIT: Duration = Duration::from_secs(60);
/// The browser can bring the vault's window to the front this often, and only this long after a
/// question. Otherwise a hacked one could keep the person from using the computer.
const SHOW_WINDOW_EVERY: Duration = Duration::from_secs(1);
/// An answer by a click that comes sooner after the question was meant for something else, such as
/// the last question or a page under the window.
pub const TIME_TO_READ: Duration = Duration::from_millis(500);

const MOST_IN_TEXT: usize = 4096;
/// The length of a password that the vault makes up, if the website takes that many characters.
const NEW_PASSWORD: usize = 20;
/// So many offers always fit in a message, and nobody reads more.
const MOST_OFFERS: usize = 100;

/// What the vault shows the person. All texts are ready to show: see [`Shown`] and [`Name`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Question {
    /// The person wants to unlock the vault, and no website is involved.
    UnlockByPerson,
    /// Everything will be written to a file, without encryption.
    ExportCsv,
    /// Everything will be written to an encrypted file for another RustyBrowser.
    WriteTransfer,
    /// The person wants to see a password in the vault's own window.
    ShowPassword { login: Name },
    /// To find or fill logins on this page.
    Unlock(Shown),
    /// To stay signed in to this site.
    UnlockSignIns(Shown),
    /// Many logins were filled in a short time.
    ManyLogins(Shown),
    /// Logins or passkeys were looked for on many websites in a short time.
    ManySites(Shown),
    /// Sign-ins were looked for on very many websites in a short time.
    ManySignIns(Shown),
    /// Fill a login on a website that is related to its own.
    FillRelated { page: Shown, login: Name },
    /// Make up a password for a new login.
    NewLogin(Shown),
    SaveLogin {
        page: Shown,
        username: Name,
        /// The login that gets the new password, if there is one already.
        replaces: Option<Replaced>,
    },
    CreatePasskey {
        page: Shown,
        /// Where else the passkey can be used: on this website and on all below it.
        wider: Option<Shown>,
        user_name: Name,
        /// The name in the passkey that the website has for the same account. That one stays until
        /// the person removes it, but the website may not accept it any more.
        replaces: Option<Name>,
    },
    SignWithPasskey {
        page: Shown,
        /// As in `CreatePasskey`.
        wider: Option<Shown>,
        user_name: Name,
    },
}

impl Question {
    /// Whether the person can also say "never for this website".
    pub fn can_be_never(&self) -> bool {
        matches!(self, Self::SaveLogin { replaces: None, .. })
    }
}

/// A login whose password will be replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replaced {
    pub login: Name,
    /// Its address for the page that asks.
    pub address: Shown,
    /// All other websites that will get the new password too. The person may have never seen
    /// them, if the login was imported. So show every one of them.
    pub also_for: Vec<Shown>,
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
    asks_nothing: Arc<AtomicBool>,
}

impl Limit {
    pub fn is_over(&self, now: Time) -> bool {
        self.asks_nothing.load(Ordering::Relaxed) || now.is_past(QUESTION_LIMIT, self.asked)
    }
}

/// The person and the clocks. The vault's window does this, and tests imitate it.
///
/// While a question is open, the vault can lock itself, but it does nothing else, such as finish what
/// the browser still sent. So look at the [`Limit`] at least ten times a second, and as soon as it's
/// over, close the question and return, as if the person had closed it. An answer after that doesn't
/// count.
///
/// Questions can come right after each other, and from different websites. A click that was meant
/// for the last one, or for a page under the window, must not answer the next one:
/// - Each question starts from nothing, with no button chosen in advance.
/// - Ignore all clicks and keys until the question could be seen for [`TIME_TO_READ`], also when
///   the window comes back to the front, and those that began before that.
///
/// The session counts a yes or a choice that comes sooner as none. That's only the last resort: it
/// doesn't know when the window appeared, and the person would have to start again.
pub trait Surroundings {
    /// Asks for the master password. `None` if the person closes the window.
    fn password(
        &mut self,
        question: &Question,
        was_wrong: bool,
        limit: &Limit,
    ) -> Option<SecretString>;
    /// What this computer has besides the master password.
    fn method(&self) -> Option<Method> {
        None
    }
    /// Locks a key away behind Windows Hello or Touch ID, without asking anything. `None` if there
    /// is neither.
    fn seal(&mut self, _key: &Key) -> Option<Sealed> {
        None
    }
    /// Shows the question, and lets the person answer with Windows Hello or Touch ID, or choose
    /// the master password instead. A camera can recognize a face before its owner has read
    /// anything, so start the system's prompt only after a click.
    fn unseal(&mut self, _question: &Question, _sealed: &Sealed, _limit: &Limit) -> Unsealed {
        Unsealed::UsePassword
    }
    fn agrees(&mut self, question: &Question, limit: &Limit) -> Agreed;
    /// Lets the person pick one of several passkeys. The newest comes first.
    fn choose(&mut self, page: &Shown, choices: &[Choice], limit: &Limit) -> Option<usize>;
    /// What the check at an unlock, or a backup after a change, has found, and what is wrong with the
    /// saved sign-ins or the device secret. An error means that there is no new backup. The browser
    /// isn't trusted to pass this on, so the window has to show it, without waiting for an answer.
    fn hears_about_backups(&mut self, found: crate::Result<Notices>);
    /// The vault has just been locked, so nothing in it may stay readable. Doesn't wait for anything.
    fn hears_about_lock(&mut self) {}
    /// The person wants to see the vault's window, or so the browser says. Never comes while a
    /// question is open, and doesn't wait for anything.
    fn show_window(&mut self) {}
    /// Brings the window to the front if it has a question and isn't there. Other threads can call this
    /// while the question is open.
    fn raiser(&self) -> Box<dyn Fn() + Send> {
        Box::new(|| {})
    }
    /// The person has chosen in the browser whether windows are dark, or leaves it to the system.
    fn set_theme(&mut self, _is_dark: Option<bool>) {}
    fn time(&self) -> Time {
        Time::now()
    }
}

/// How the person answered [`Surroundings::agrees`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Agreed {
    Yes,
    No,
    /// Only counts if [`Question::can_be_never`].
    Never,
}

/// How the person answered [`Surroundings::unseal`].
pub enum Unsealed {
    Key(Key),
    /// They want to type the master password, or Windows Hello or Touch ID doesn't work now.
    UsePassword,
    Declined,
}

/// Two clocks, because some systems stop the steady one while the computer sleeps, and the other
/// one can be set back.
#[derive(Clone, Copy, Debug)]
pub struct Time {
    pub steady: Instant,
    /// Seconds since 1970.
    pub of_day: u64,
    /// How long the computer has slept since it was started.
    pub slept: Duration,
}

impl Time {
    pub fn now() -> Self {
        Self {
            steady: Instant::now(),
            of_day: now(),
            slept: away::slept(),
        }
    }

    /// Whether it's time to lock. Also true if the computer has slept, whatever the limit is, or if a
    /// clock went backwards, to be safe.
    fn is_past(self, limit: Duration, start: Self) -> bool {
        let steady = self.steady.checked_duration_since(start.steady);
        let of_day = self.of_day.checked_sub(start.of_day);
        steady.is_none_or(|passed| passed >= limit)
            || of_day.is_none_or(|passed| passed >= limit.as_secs())
            // The clocks aren't read at exactly the same time.
            || self.slept.saturating_sub(start.slept) >= Duration::from_secs(1)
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

    /// Whether nobody may be asked, or anything looked for, whatever website it's about.
    fn are_all_paused(&mut self, now: Instant) -> bool {
        (self.anywhere).retain(|refused| !is_over(REFUSALS_ANYWHERE_WITHIN, *refused, now));
        self.anywhere.len() >= MOST_REFUSALS_ANYWHERE || self.waits(&Cause::Broken, now)
    }

    fn is_paused(&mut self, site: &Cause, now: Instant) -> bool {
        self.are_all_paused(now) || self.waits(site, now)
    }

    fn waits(&mut self, cause: &Cause, now: Instant) -> bool {
        (self.by_cause).retain(|_, (_, last)| !is_over(REMEMBER_REFUSALS, *last, now));
        self.by_cause.get(cause).is_some_and(|(count, last)| {
            count.checked_sub(MOST_REFUSALS).is_some_and(|more| {
                let pause = FIRST_PAUSE * (1 << more.min(MOST_DOUBLINGS));
                !is_over(pause, *last, now)
            })
        })
    }
}

/// The websites that something was looked for on since the person last answered about that. Opening
/// the vault again doesn't end this: the browser can lock it, and bring the window to the front.
#[derive(Clone, Default)]
struct Searched(Vec<(String, Instant)>);

impl Searched {
    /// False if there were `most` others already. One that was there already always has room.
    fn has_room(&mut self, site: &str, most: usize, now: Instant) -> bool {
        (self.0).retain(|(_, when)| !is_over(SITES_WITHIN, *when, now));
        self.0.iter().filter(|(other, _)| other != site).count() < most
    }

    /// Counts a website if it has room.
    fn count(&mut self, site: &str, most: usize, now: Instant) -> bool {
        let has_room = self.has_room(site, most, now);
        self.0.retain(|(other, _)| other != site);
        if has_room {
            self.0.push((site.to_owned(), now));
        }
        has_room
    }
}

enum Event {
    Message(Zeroizing<Vec<u8>>),
    /// Only takes a place, for a part of the next message.
    Filler,
    BrowserGone,
    OrderWaiting,
}

/// How the person has shown who they are. It counts only after [`Session::person_is_here`].
struct Proof {
    /// The vault file that the keys were for. An older one may have the same keys and another master
    /// password, so nothing may read it again.
    file: Zeroizing<Vec<u8>>,
    items: Key,
    /// Only the master password brings this one.
    sign_ins: Option<Key>,
}

/// The key for the items behind Windows Hello or Touch ID, for when the vault has locked itself.
struct SealedKey {
    sealed: Sealed,
    /// Tells whether the right key comes back, without saying anything about it, and whether the vault
    /// still has the master password that was typed.
    print: Key,
}

impl SealedKey {
    fn print(key: &Key, header: &Header) -> Key {
        key.combine(header, "rustybrowser vault: print of a sealed key")
    }
}

/// Tells whether a vault is the one that was open before, without saying anything about its key.
struct Known {
    print: Key,
    /// Only a new password changes it. Nothing until the file was read after that.
    header: Option<Header>,
}

impl Known {
    fn new(items: &Key, header: Option<&Header>) -> Self {
        Self {
            print: Self::print(items),
            header: header.copied(),
        }
    }

    fn print(items: &Key) -> Key {
        items.derive("rustybrowser vault: print of the open vault")
    }
}

/// Why something that isn't only for a website didn't happen.
enum No {
    /// The person said no, or wasn't there.
    Declined,
    Failed(Error),
}

impl From<Error> for No {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

/// What to tell the person who tries to open another vault than before.
const OTHER_VAULT: &str = "this isn't the vault that was open before. Somebody may have exchanged its \
     file. If that was you, close the browser and start it again";

struct OpenItems {
    store: Store,
    key: Key,
    since: Time,
    /// Whether [`setup::check_backups`] could look at the backups.
    is_checked: bool,
}

struct OpenSignIns {
    all: SignIns,
    key: Key,
}

pub struct Session<S> {
    places: Places,
    /// Nothing if it doesn't work, at least for now.
    device: Option<DeviceSecret>,
    surroundings: S,
    /// Then nobody who may use the vault is there. Asked on other threads too.
    is_screen_locked: Arc<dyn Fn() -> bool + Send + Sync>,
    items: Option<OpenItems>,
    sign_ins: Option<OpenSignIns>,
    /// The key for them, if their file is of another vault. They stay locked until the person decides.
    unfit_sign_ins: Option<Key>,
    /// Whether the next start would need the recovery code.
    device_does_not_fit: bool,
    /// Once the items or the sign-ins were open. It stays when they are locked: until the browser
    /// closes, no other vault may open unless the person has just made it.
    known: Option<Known>,
    /// Stays when the items are locked. Only there if this computer has Windows Hello or Touch ID.
    sealed: Option<Arc<SealedKey>>,
    /// When logins were filled since the person last answered about that. A lock doesn't end this.
    filled: Vec<Instant>,
    /// Where logins and passkeys were looked for.
    searched: Searched,
    searched_sign_ins: Searched,
    refusals: Refusals,
    /// The website that the person was asked about for the current request.
    asked: Option<Cause>,
    /// Once the person didn't type the password for the sign-ins, or it failed, these don't ask
    /// again until the next unlock or check of the person. Otherwise every tab would ask when the
    /// browser starts. With `unfit_sign_ins`, neither ends this.
    sign_ins_wait: bool,
    /// When the person last proved who they are.
    checked: Option<Time>,
    /// The login that was shown since then, or came back while it was being edited. Any other one
    /// needs a check of its own.
    shown: Option<ItemId>,
    /// The logins that the vault has made up since the start, and that the person hasn't changed.
    made_up: Vec<ItemId>,
    /// When the window was last brought to the front, or a question ended.
    window_used: Option<Instant>,
    /// Files whose contents are all stored, so that they may be deleted.
    stored_files: Vec<FileId>,
    browser_gone: Arc<AtomicBool>,
    /// The browser is gone, or about to be: see [`Request::EndQuestions`].
    asks_nothing: Arc<AtomicBool>,
    sender: SyncSender<Event>,
    events: Receiver<Event>,
    /// Apart from the events, so that a browser that sends a lot can't hold them up.
    orders: Receiver<Order>,
    /// For the window.
    to_orders: Orders,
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
    /// Without the device secret, only the recovery code helps: see
    /// [`crate::desk::Command::Restore`].
    pub fn new(places: Places, device: Option<DeviceSecret>, surroundings: S) -> Self {
        let (sender, events) = sync_channel(MOST_WAITING);
        let (to_orders, orders) = channel();
        Self {
            places,
            device,
            surroundings,
            is_screen_locked: Arc::new(away::is_screen_locked),
            items: None,
            sign_ins: None,
            unfit_sign_ins: None,
            device_does_not_fit: false,
            known: None,
            sealed: None,
            filled: Vec::new(),
            searched: Searched::default(),
            searched_sign_ins: Searched::default(),
            refusals: Refusals::default(),
            asked: None,
            sign_ins_wait: false,
            checked: None,
            shown: None,
            made_up: Vec::new(),
            window_used: None,
            stored_files: Vec::new(),
            browser_gone: Arc::default(),
            asks_nothing: Arc::default(),
            to_orders: Orders::new(to_orders, sender.clone()),
            sender,
            events,
            orders,
        }
    }

    /// Answers the browser until it closes the connection. What it sent before that, such as the
    /// last sign-ins to save, is still finished, but without asking the person anything.
    ///
    /// Also returns if the browser doesn't read an answer in time. End the program then: a thread
    /// may still hold the connection.
    pub fn serve(&mut self, connection: Connection) {
        let connection = Arc::new(connection);
        let gone = self.browser_gone.clone();
        let asks_nothing = self.asks_nothing.clone();
        let events = self.sender.clone();
        let input = connection.clone();
        let raise = self.surroundings.raiser();
        std::thread::spawn(move || {
            let is = |message: &[u8], request| encode(&request).is_ok_and(|it| *it == *message);
            let mut raised = None;
            // Ends on damage too: nobody knows where the next message would begin.
            while let Ok(Some(message)) = input.receive() {
                // Here, because the session waits for the person while a question is open.
                if is(&message, Request::EndQuestions) {
                    asks_nothing.store(true, Ordering::Relaxed);
                    continue;
                }
                if is(&message, Request::Raise) {
                    let now = Instant::now();
                    if raised.is_none_or(|last| is_over(SHOW_WINDOW_EVERY, last, now)) {
                        raised = Some(now);
                        raise();
                    }
                    continue;
                }
                let fillers = (0..message.len() / BYTES_PER_PLACE).map(|_| Event::Filler);
                for event in fillers.chain([Event::Message(message)]) {
                    if events.send(event).is_err() {
                        return;
                    }
                }
            }
            gone.store(true, Ordering::Relaxed);
            asks_nothing.store(true, Ordering::Relaxed);
            let _ = events.send(Event::BrowserGone);
        });
        // On a thread of its own, because only this one can lock the vault, and a browser that
        // doesn't read would stop it.
        let (answers, to_send) = sync_channel::<Zeroizing<Vec<u8>>>(1);
        let (report, sent) = sync_channel(1);
        std::thread::spawn(move || {
            for answer in to_send {
                if report.send(connection.send(&answer).is_ok()).is_err() {
                    return;
                }
            }
        });
        loop {
            let event = if self.items.is_some() {
                self.events.recv_timeout(LOOK_EVERY).ok()
            } else {
                self.events.recv().ok()
            };
            // On every turn, so that no message can keep the vault open.
            self.look_after();
            let message = match event {
                Some(Event::Message(message)) => message,
                Some(Event::OrderWaiting | Event::Filler) | None => continue,
                Some(Event::BrowserGone) => return,
            };
            let answer = match decode(&message) {
                Ok(request) => self.handle(request),
                Err(_) => Answer::Refused(Reason::Invalid),
            };
            drop(message);
            if self.is_browser_gone() {
                continue;
            }
            let Ok(answer) = encode(&answer).or_else(|_| encode(&Answer::Refused(Reason::Failed)))
            else {
                return;
            };
            if answers.send(answer).is_err() {
                return;
            }
            let start = self.surroundings.time().steady;
            let was_sent = loop {
                match sent.recv_timeout(LOOK_EVERY) {
                    Ok(was_sent) => break was_sent,
                    Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                if is_over(SEND_LIMIT, start, self.surroundings.time().steady) {
                    return;
                }
                // Can take longer than the limit, so the next turn looks for the browser first.
                self.look_after();
            };
            if !was_sent {
                self.browser_gone.store(true, Ordering::Relaxed);
                self.asks_nothing.store(true, Ordering::Relaxed);
            }
        }
    }

    /// What has to be done whatever the browser does.
    fn look_after(&mut self) {
        self.lock_if_due();
        self.follow_orders();
    }

    fn is_browser_gone(&self) -> bool {
        self.browser_gone.load(Ordering::Relaxed)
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
                Err(refused) => {
                    let now = self.surroundings.time().steady;
                    // This was an answer to the question, and the same server may have more websites.
                    if refused != Reason::Never {
                        self.refusals.add(site, now);
                    }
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
            Request::NewLogin { page, longest } => self.new_login(&page, longest),
            Request::NameLogin {
                page,
                username,
                password,
            } => self.name_login(&page, username, &password),
            Request::MaySaveLogin { page } => {
                let page = parse(&page)?;
                self.search(&page, false)?;
                Ok(Answer::MaySaveLogin(self.never_save(&page)?.is_none()))
            }
            request @ Request::CreatePasskey { .. } => self.create_passkey(request),
            Request::FindPasskeys { page, rp_id } => self.find_passkeys(&page, &rp_id),
            Request::SignWithPasskey {
                page,
                challenge,
                rp_id,
                allowed,
            } => self.sign_with_passkey(&page, &challenge, &rp_id, &allowed),
            Request::MightHaveSignIn { site } => {
                let page = parse_site(&site)?;
                self.search_sign_ins(&page, false)?;
                let might = if let Some(open) = &self.sign_ins {
                    open.all.has(&page.origin())
                } else {
                    if self.device.is_none() && self.places.has_vault() {
                        self.device().map_err(|_| Reason::Failed)?;
                    }
                    match &self.device {
                        Some(it) => might_have(&self.places.sign_ins(), &page.origin(), &it.key)?,
                        None => false,
                    }
                };
                Ok(Answer::MightHaveSignIn(might))
            }
            Request::LoadSignIn { site } => {
                let page = parse_site(&site)?;
                self.search_sign_ins(&page, true)?;
                let open = self.open_sign_ins()?;
                // A damaged one is as good as none. Then the next sign-in there takes its place.
                let cookies = open.all.get(&page.origin(), &open.key);
                Ok(Answer::SignIn(cookies.unwrap_or_default()))
            }
            Request::SaveSignIns { sites } => {
                let open = self.open_sign_ins()?;
                // One that isn't an origin is refused below.
                let origin = |site: String| Page::of_site(&site).map_or(site, |page| page.origin());
                let sites = (sites.into_iter()).map(|(site, cookies)| (origin(site), cookies));
                let refused = open.all.put_all(sites, &open.key)?;
                Ok(Answer::SignInsSaved { refused })
            }
            Request::RemoveSignIn { site } => {
                let site = parse_site(&site)?.origin();
                self.open_sign_ins()?.all.remove(&site)?;
                Ok(Answer::Done)
            }
            Request::RemoveSignIns => {
                let removed = setup::remove_sign_ins(&self.places);
                // Also after an error, or those in memory could come back. New ones can be saved right
                // away, if they could be before. Those that don't fit the vault were a warning for the
                // person, so that stays.
                if let Some(open) = self.sign_ins.take() {
                    // If this fails, the window says what is wrong.
                    let _ = self.load_sign_ins(open.key);
                }
                removed?;
                Ok(Answer::Done)
            }
            Request::Lock => {
                self.lock();
                Ok(Answer::Done)
            }
            Request::ShowWindow => {
                let now = self.surroundings.time().steady;
                let is_quiet =
                    (self.window_used).is_none_or(|last| is_over(SHOW_WINDOW_EVERY, last, now));
                if is_quiet && !self.is_browser_gone() {
                    self.window_used = Some(now);
                    self.surroundings.show_window();
                }
                Ok(Answer::Done)
            }
            Request::SetTheme { is_dark } => {
                self.surroundings.set_theme(is_dark);
                Ok(Answer::Done)
            }
            // `serve` keeps them, as they have no answer.
            Request::Raise | Request::EndQuestions => Err(Reason::Invalid),
        }
    }

    fn find_logins(&mut self, page: &Origins, ask: bool) -> Outcome<Answer> {
        let page = parse(page)?;
        self.search(&page, ask)?;
        self.count_related(&page, ask)?;
        let mut found: Vec<_> = (self.summaries()?.iter())
            .filter_map(|summary| {
                let About::Login {
                    name,
                    username,
                    addresses,
                    ..
                } = &summary.about
                else {
                    return None;
                };
                let rank = match sites::fits(&page, &summary.about) {
                    Fit::Yes if sites::address_here(&page, addresses).is_some() => 0,
                    Fit::Yes => 1,
                    Fit::Approved => 2,
                    Fit::AskFirst(_) => 3,
                    Fit::No => return None,
                };
                Some((rank, Reverse(summary.changed), summary.id, name, username))
            })
            .collect();
        found.sort_by_key(|(rank, changed, ..)| (*rank, *changed));
        let more = found.len() > MOST_OFFERS;
        let offers = found.into_iter().take(MOST_OFFERS);
        let offers = offers.map(|(rank, _, id, name, username)| Offer {
            id,
            name: Name::new(name).text().to_owned(),
            username: Name::new(username).text().to_owned(),
            from_related_site: rank == 3,
        });
        Ok(Answer::Logins {
            offers: offers.collect(),
            more,
        })
    }

    /// Comes before anything about a website is looked up in the items, and opens them. Whatever
    /// this answers, it must be the same whether there is something for the website or not. Only
    /// `count_related` is an exception. True if the person typed the password for this.
    fn search(&mut self, page: &Page, ask: bool) -> Outcome<bool> {
        self.not_all_paused()?;
        let mut just_checked = false;
        if ask {
            just_checked = self.open_items(page)?;
        } else if self.places.has_vault() {
            self.opened()?;
        } else {
            return Err(Reason::NotFound);
        }
        let now = self.surroundings.time().steady;
        if !self.searched.count(&sites::website(page), MOST_SITES, now) {
            if !ask {
                return Err(Reason::Locked);
            }
            self.check_person(page, &Question::ManySites(sites::display(page)))?;
            self.searched.count(&sites::website(page), MOST_SITES, now);
            just_checked = true;
        }
        Ok(just_checked)
    }

    /// The answer to `FindLogins` also names other websites of the same organization. So they count as
    /// if the browser had asked about each of them, or none of them if there isn't room for all.
    ///
    /// Then the answer tells that there are logins of related websites, but not of which ones. The
    /// person may also get this question right after the one that opened the items, which didn't say
    /// that so many websites were looked for.
    fn count_related(&mut self, page: &Page, ask: bool) -> Outcome<()> {
        let summaries = self.summaries()?.iter();
        let related: Vec<_> = summaries
            .flat_map(|summary| sites::related_sites(page, &summary.about))
            .collect();
        let now = self.surroundings.time().steady;
        let count = |searched: &mut Searched| {
            (related.iter()).all(|site| searched.count(site, MOST_SITES, now))
        };
        let mut searched = self.searched.clone();
        if count(&mut searched) {
            self.searched = searched;
            return Ok(());
        }
        if !ask {
            return Err(Reason::Locked);
        }
        self.check_person(page, &Question::ManySites(sites::display(page)))?;
        self.searched.count(&sites::website(page), MOST_SITES, now);
        count(&mut self.searched);
        Ok(())
    }

    /// The same for the sign-ins. Without `ask`, they stay locked if they are.
    ///
    /// Requests that only save or remove one don't come here. They would lose something, and their
    /// answer doesn't say what was there.
    fn search_sign_ins(&mut self, page: &Page, ask: bool) -> Outcome<()> {
        self.not_all_paused()?;
        // Also without `ask`. Otherwise the time that it takes would tell a website whether there is
        // something for another one, and the person sees no question any more.
        if self.sign_ins_wait {
            return Err(Reason::Paused);
        }
        let now = self.surroundings.time().steady;
        let has_room =
            (self.searched_sign_ins).has_room(sites::site(page), MOST_SIGN_IN_SITES, now);
        if ask && has_room && self.sign_ins.is_none() {
            self.unlock_sign_ins(page, &Question::UnlockSignIns(sites::display(page)))?;
        }
        let now = self.surroundings.time().steady;
        if !(self.searched_sign_ins).count(sites::site(page), MOST_SIGN_IN_SITES, now) {
            if !ask {
                return Err(Reason::Locked);
            }
            self.unlock_sign_ins(page, &Question::ManySignIns(sites::display(page)))?;
            self.searched_sign_ins = Searched::default();
            (self.searched_sign_ins).count(sites::site(page), MOST_SIGN_IN_SITES, now);
        }
        Ok(())
    }

    fn fill_login(&mut self, page: &Origins, id: ItemId) -> Outcome<Answer> {
        let page = parse(page)?;
        self.search(&page, true)?;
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
            // If this fails, such as on a full disk, the person is asked again next time.
            let _ = open.store.put(Some(id), &item, &open.key);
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
        if self.were_many_filled(now) {
            self.check_person(page, &Question::ManyLogins(sites::display(page)))?;
        }
        self.filled.push(now);
        Ok(())
    }

    fn were_many_filled(&mut self, now: Instant) -> bool {
        (self.filled).retain(|filled| !is_over(LOGINS_WITHIN, *filled, now));
        self.filled.len() >= MOST_LOGINS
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
        self.search(&page, true)?;
        // It has the password already, and only its user name is missing.
        let made_up = self.made_up_login(&page, &password)?;
        // Only a login of exactly this host gets the new password. Anyone who can put a page on
        // another host of the website could destroy it otherwise, and the person would take the
        // question for one about that page. A second login does no harm.
        let there = (self.summaries()?.iter())
            .filter_map(|summary| {
                let About::Login {
                    name,
                    username: own,
                    addresses,
                    approved_sites,
                } = &summary.about
                else {
                    return None;
                };
                if *own != username || sites::fits(&page, &summary.about) != Fit::Yes {
                    return None;
                }
                let replaced = Replaced {
                    login: Name::new(name),
                    address: sites::address_here(&page, addresses)?,
                    also_for: sites::other_sites(&page, addresses, approved_sites)?,
                };
                Some((summary.id, replaced))
            })
            .min_by_key(|(_, replaced)| replaced.also_for.len());
        let (id, replaces) = match &made_up {
            Some((id, _)) => (Some(*id), None),
            None => there.unzip(),
        };
        let question = Question::SaveLogin {
            page: sites::display(&page),
            username: Name::new(&username),
            replaces,
        };
        self.ask(&page, &question)?;

        let open = self.opened()?;
        let mut login = match id.map(|id| open.store.get(id, &open.key)).transpose()? {
            Some(Item::Login(login)) => login,
            _ => login_for(&page),
        };
        login.username = username;
        login.replace_password(password);
        if sites::is_https(&page) {
            sites::upgrade(&mut login.addresses);
        }
        self.store_login(&page, id, login)
    }

    /// Saves a login that the person wants on this website, which ends a "never" about it.
    fn store_login(&mut self, page: &Page, id: Option<ItemId>, login: Login) -> Outcome<Answer> {
        let never = self.never_save(page)?;
        let open = self.opened()?;
        // Whatever the reason is, neither the website nor the person is to blame.
        let id =
            (open.store.put(id, &Item::Login(login), &open.key)).map_err(|_| Reason::Failed)?;
        if let Some(never) = never {
            // If this fails, the login is saved all the same.
            let _ = open.store.remove(never, &open.key);
        }
        Ok(Answer::Saved {
            id,
            backed_up: self.back_up(),
        })
    }

    fn new_login(&mut self, page: &Origins, longest: u32) -> Outcome<Answer> {
        let page = parse(page)?;
        let length = NEW_PASSWORD.min(longest as usize);
        if length < passwords::SHORTEST {
            return Err(Reason::Invalid);
        }
        self.search(&page, true)?;
        self.ask(&page, &Question::NewLogin(sites::display(&page)))?;
        let password = passwords::random(length, passwords::FOR_WEBSITES);
        let login = Login {
            password: password.clone(),
            ..login_for(&page)
        };
        if let Answer::Saved { id, .. } = self.store_login(&page, None, login)? {
            self.made_up.push(id);
        }
        Ok(Answer::Login {
            username: String::new(),
            password,
        })
    }

    /// Nobody is asked, so this says nothing that the browser doesn't know already: it got these
    /// passwords from [`Session::new_login`].
    fn name_login(
        &mut self,
        page: &Origins,
        username: String,
        password: &SecretString,
    ) -> Outcome<Answer> {
        let page = parse(page)?;
        if username.is_empty() || username.len() > MOST_IN_TEXT {
            return Err(Reason::Invalid);
        }
        self.search(&page, false)?;
        let made_up = self.made_up_login(&page, password)?;
        let (id, mut login) = made_up.ok_or(Reason::NotFound)?;
        login.username = username;
        let open = self.opened()?;
        let item = Item::Login(login);
        (open.store.put(Some(id), &item, &open.key)).map_err(|_| Reason::Failed)?;
        Ok(Answer::Saved {
            id,
            backed_up: self.back_up(),
        })
    }

    /// A login for exactly this host that has this password from [`Session::new_login`], and no user
    /// name yet. So each gets one once. More often would lose the name from before, and each time
    /// makes a backup, which can take the place of an older one.
    fn made_up_login(
        &mut self,
        page: &Page,
        password: &SecretString,
    ) -> Outcome<Option<(ItemId, Login)>> {
        let made_up = self.made_up.clone();
        let open = self.opened()?;
        Ok(made_up.into_iter().find_map(|id| {
            // The person may have deleted it.
            let Ok(Item::Login(login)) = open.store.get(id, &open.key) else {
                return None;
            };
            let fits = login.password == *password
                && login.username.is_empty()
                && sites::address_here(page, &login.addresses).is_some();
            fits.then_some((id, login))
        }))
    }

    /// What says that the person wants no offers to save a login on this website.
    fn never_save(&mut self, page: &Page) -> Outcome<Option<ItemId>> {
        let website = sites::website(page);
        let is_it = |about: &About| matches!(about, About::NeverSave { site } if *site == website);
        let mut all = self.summaries()?.iter();
        Ok(all.find(|it| is_it(&it.about)).map(|it| it.id))
    }

    fn create_passkey(&mut self, request: Request) -> Outcome<Answer> {
        let Request::CreatePasskey {
            page,
            challenge,
            rp_id,
            rp_name,
            user_handle,
            user_name,
            user_display_name,
            algorithms,
            excluded,
        } = request
        else {
            return Err(Reason::Invalid);
        };
        let page = parse(&page)?;
        if !sites::rp_id_allowed(&page, &rp_id) {
            return Err(Reason::NotAllowed);
        }
        let client_data = passkeys::client_data(true, &challenge, &page).ok_or(Reason::Invalid)?;
        let create = passkeys::Create {
            rp_id,
            rp_name,
            user_handle,
            user_name,
            user_display_name,
            algorithms,
        };
        passkeys::check(&create)?;
        let just_checked = self.search(&page, true)?;
        let there = self.passkeys(&create.rp_id)?;
        let replaced = there
            .iter()
            .find(|passkey| passkey.user_handle == create.user_handle);
        let question = Question::CreatePasskey {
            page: sites::display(&page),
            wider: sites::wider_than_host(&page, &create.rp_id),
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
        // it stays, and only the person can remove it.
        let item = Item::Passkey(created.passkey);
        (open.store.put(None, &item, &open.key)).map_err(|_| Reason::Failed)?;
        Ok(Answer::PasskeyCreated {
            client_data,
            credential_id: created.credential_id,
            attestation_object: created.attestation_object,
            authenticator_data: created.authenticator_data,
            public_key_cose: created.public_key_cose,
            public_key_der: created.public_key_der,
            backed_up: self.back_up(),
        })
    }

    fn find_passkeys(&mut self, page: &Origins, rp_id: &str) -> Outcome<Answer> {
        let page = parse(page)?;
        if !sites::rp_id_allowed(&page, rp_id) {
            return Err(Reason::NotAllowed);
        }
        self.search(&page, false)?;
        let found = self.passkeys(rp_id)?;
        let more = found.len() > MOST_OFFERS;
        let choices = choices(&found);
        let offers = found.iter().zip(choices).take(MOST_OFFERS);
        let offers = offers.map(|(passkey, choice)| PasskeyOffer {
            credential_id: passkey.credential_id.clone(),
            username: choice.user_name.text().to_owned(),
            is_replaced: choice.replaced,
        });
        Ok(Answer::Passkeys {
            offers: offers.collect(),
            more,
        })
    }

    fn sign_with_passkey(
        &mut self,
        page: &Origins,
        challenge: &str,
        rp_id: &str,
        allowed: &[Vec<u8>],
    ) -> Outcome<Answer> {
        let page = parse(page)?;
        let client_data = passkeys::client_data(false, challenge, &page).ok_or(Reason::Invalid)?;
        if !sites::rp_id_allowed(&page, rp_id) {
            return Err(Reason::NotAllowed);
        }
        let shown = sites::display(&page);
        let just_checked = self.search(&page, true)?;
        // Before it matters whether there is a passkey to ask about.
        self.not_paused(&page)?;

        let there = self.passkeys(rp_id)?;
        let is_allowed = |passkey: &StoredPasskey| allowed.contains(&passkey.credential_id);
        let fitting: Vec<&StoredPasskey> = there
            .iter()
            .filter(|passkey| allowed.is_empty() || is_allowed(passkey))
            .collect();
        let chosen = if fitting.len() > 1 {
            let choices = choices(fitting.iter().copied());
            self.may_ask(&page)?;
            self.clicked(|person, limit| person.choose(&shown, &choices, limit))
                .and_then(|choice| fitting.get(choice))
                .ok_or(Reason::Declined)?
        } else {
            fitting.first().ok_or(Reason::NotFound)?
        };
        let question = Question::SignWithPasskey {
            page: shown,
            wider: sites::wider_than_host(&page, rp_id),
            user_name: chosen.user_name.clone(),
        };
        self.verify(&page, &question, just_checked)?;

        let open = self.opened()?;
        let Item::Passkey(passkey) = open.store.get(chosen.id, &open.key)? else {
            return Err(Reason::Failed);
        };
        let signed = passkeys::sign(&passkey, rp_id, &sha256(client_data.as_bytes()))?;

        Ok(Answer::PasskeySignature {
            client_data,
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
            if self.was_just_checked() {
                return Ok(());
            }
        }
        self.check_person(page, question)
    }

    fn was_just_checked(&self) -> bool {
        let now = self.surroundings.time();
        (self.checked).is_some_and(|checked| !now.is_past(CHECKED_WITHIN, checked))
    }

    /// Makes sure that the items are open. True if the person had to unlock them for this.
    fn open_items(&mut self, page: &Page) -> Outcome<bool> {
        // The person may have taken a while to answer the last question.
        self.lock_if_due();
        if self.items.is_some() {
            return Ok(false);
        }
        // The person should hear what happened before the lock.
        let now = self.surroundings.time().steady;
        let page_shown = sites::display(page);
        let question = if self.were_many_filled(now) {
            Question::ManyLogins(page_shown)
        } else if !self
            .searched
            .has_room(&sites::website(page), MOST_SITES, now)
        {
            Question::ManySites(page_shown)
        } else {
            Question::Unlock(page_shown)
        };
        self.check_person(page, &question)?;
        Ok(true)
    }

    /// Opens the items with what the person has proved.
    fn open_proved(&mut self, proof: Proof) -> crate::Result<()> {
        let store = Store::parse(&self.places.vault(), &proof.file, &proof.items);
        self.open_with(store, proof.items, proof.sign_ins)
    }

    fn open_with(
        &mut self,
        store: crate::Result<Store>,
        items: Key,
        sign_ins: Option<Key>,
    ) -> crate::Result<()> {
        let mut store = match store {
            Ok(store) => store,
            Err(error) => {
                // It may be of an earlier vault, so the master password has to come next.
                self.sealed = None;
                return Err(self.broken(error));
            }
        };
        self.is_known(&items)?;
        self.refusals.by_cause.remove(&Cause::Broken);
        self.person_is_here(&items, store.header(), sign_ins.is_some());
        self.look_at_device();
        // Finishes what a crash may have interrupted. The person can go on without it.
        let found = setup::check_backups(&self.places, &mut store, &items);
        let is_checked = found.is_ok();
        self.surroundings
            .hears_about_backups(found.map(|found| Notices {
                has_opened: true,
                ..found
            }));
        if !is_checked {
            // These matter all the same.
            let unfinished_exports = transfer::unfinished_exports(&self.places.folder);
            self.surroundings.hears_about_backups(Ok(Notices {
                unfinished_exports,
                has_opened: true,
                ..Notices::default()
            }));
        }
        self.try_sign_ins(sign_ins);
        self.items = Some(OpenItems {
            store,
            key: items,
            since: self.surroundings.time(),
            is_checked,
        });
        Ok(())
    }

    /// The passwords are of use without the sign-ins too.
    fn try_sign_ins(&mut self, key: Option<Key>) {
        if let Some(key) = key {
            let _ = self.load_sign_ins(key);
        }
        // Those that are still locked would ask for the password again.
        self.sign_ins_wait &= self.sign_ins.is_none();
    }

    /// Makes sure that the key is of the vault that was open before, if there was one. The password
    /// of another one says nothing about who is there.
    fn is_known(&mut self, items: &Key) -> crate::Result<()> {
        let print = Known::print(items);
        if (self.known.as_ref()).is_some_and(|known| known.print != print) {
            return Err(self.broken(Error::Refused(OTHER_VAULT)));
        }
        Ok(())
    }

    /// Whether the vault file is there, before the device secret in memory goes beside it. Refused if
    /// it's another one than the person has opened, or has another password. An older state with the
    /// same password needs the same secret.
    fn look_at_vault(&self) -> crate::Result<bool> {
        let file = match store::read(&self.places.vault()) {
            Err(Error::NotFound) => return Ok(false),
            file => file?,
        };
        if self.is_exchanged(store::header(&file)?) {
            return Err(Error::Refused(
                "another vault file has taken the place of yours. Before you close the browser, put \
                 yours back, or lock the vault and unlock it again. Then try again",
            ));
        }
        Ok(true)
    }

    fn is_exchanged(&self, header: &Header) -> bool {
        let known = self.known.as_ref().and_then(|known| known.header);
        known.is_some_and(|known| known != *header)
    }

    /// Tries a password on the vault that was in `file`. If it doesn't fit, and the file is another one
    /// than before, the person hears that. The password may be right for their own.
    fn try_password(&mut self, file: &[u8], password: &SecretString) -> crate::Result<Keys> {
        let device = self.device()?;
        let result = store::open_keys(file, password, &device.key);
        if !matches!(result, Err(Error::WrongKey)) {
            return result;
        }
        if self.is_exchanged(store::header(file)?) {
            return Err(Error::Refused(OTHER_VAULT));
        }
        // The one in memory hasn't opened anything yet, and the vault's folder may have changed since
        // the start.
        if self.known.is_none()
            && let Ok(found) = device::load(&self.places.folder)
            && self.device.as_ref().is_none_or(|it| it.key != found.key)
        {
            let keys = store::open_keys(file, password, &found.key)?;
            self.device = Some(found);
            return Ok(keys);
        }
        result
    }

    /// The browser only learns that it didn't work, so the vault's window says why.
    fn say_why<T>(&mut self, result: Result<T, No>) -> Outcome<T> {
        result.map_err(|no| match no {
            No::Failed(error) => {
                self.surroundings.hears_about_backups(Ok(Notices {
                    not_usable: Some(error),
                    ..Notices::default()
                }));
                Reason::Failed
            }
            No::Declined => Reason::Declined,
        })
    }

    /// If they are open already, those in memory are the right ones, whatever is in the file.
    fn load_sign_ins(&mut self, key: Key) -> crate::Result<()> {
        // It may be of another vault, which must not get this one's sign-ins later.
        self.unfit_sign_ins = None;
        if let Some(open) = self.sign_ins.as_mut().filter(|open| open.key == key) {
            // If this fails, such as on a full disk, they are still of use.
            let _ = open.all.repair();
            return Ok(());
        }
        let device = self.device.as_ref().ok_or(Error::NotFound)?;
        match setup::open_sign_ins(&self.places, &key, &device.key) {
            Ok(all) => {
                self.sign_ins = Some(OpenSignIns { all, key });
                Ok(())
            }
            Err(error) => {
                let is_unfit = matches!(error, Error::WrongKey);
                if is_unfit {
                    self.unfit_sign_ins = Some(key);
                    // The password wouldn't help.
                    self.sign_ins_wait = true;
                } else {
                    // Only the master password brings their key again.
                    self.sealed = None;
                }
                self.surroundings.hears_about_backups(Ok(Notices {
                    sign_ins_do_not_fit: is_unfit,
                    sign_ins_are_unreadable: !is_unfit,
                    ..Notices::default()
                }));
                Err(error)
            }
        }
    }

    /// The next start needs the file with the device secret, and it may have vanished or changed.
    fn look_at_device(&mut self) {
        // Writes it again if it's gone. Without a secret, nothing is open.
        let folder = self.places.folder.clone();
        let Ok(device) = self.device() else {
            return;
        };
        self.device_does_not_fit = !device::fits(&folder, device);
        if self.device_does_not_fit {
            self.surroundings.hears_about_backups(Ok(Notices {
                device_does_not_fit: true,
                ..Notices::default()
            }));
        }
    }

    /// Counts that the vault couldn't be opened, so that the person isn't asked over and over.
    fn broken(&mut self, error: Error) -> Error {
        let now = self.surroundings.time().steady;
        self.refusals.add(Cause::Broken, now);
        error
    }

    /// Opens only the sign-ins, because the person was asked about nothing else. If they are open
    /// already, this makes sure that the person is here.
    fn unlock_sign_ins(&mut self, page: &Page, question: &Question) -> Outcome<()> {
        self.may_ask(page)?;
        // Until it has worked.
        self.sign_ins_wait = true;
        let proof = if self.sign_ins.is_some() {
            self.ask_person(question)
        } else {
            self.ask_password(question)
        };
        let proof = proof.and_then(|proof| {
            self.is_known(&proof.items)?;
            Ok(proof)
        });
        let proof = self.say_why(proof)?;
        // Also if the sign-ins don't fit: no other vault may open after this one.
        self.person_is_here(
            &proof.items,
            store::header(&proof.file)?,
            proof.sign_ins.is_some(),
        );
        // Nobody looks at the backups here, but the window may still say that the vault doesn't open.
        self.surroundings.hears_about_backups(Ok(Notices {
            has_opened: true,
            ..Notices::default()
        }));
        self.look_at_device();
        if let Some(key) = proof.sign_ins {
            self.load_sign_ins(key)?;
        }
        self.sign_ins_wait = false;
        Ok(())
    }

    /// Makes sure that the person is here now, even if the vault is open. It's open afterwards.
    fn check_person(&mut self, page: &Page, question: &Question) -> Outcome<()> {
        self.may_ask(page)?;
        let result = self.prove_person(question);
        self.say_why(result)?;
        // Only an answer about these ends them.
        match question {
            Question::ManyLogins(_) => self.filled.clear(),
            Question::ManySites(_) => self.searched = Searched::default(),
            _ => {}
        }
        Ok(())
    }

    /// Call [`Session::may_ask`] first, unless the person started this.
    fn prove_person(&mut self, question: &Question) -> Result<(), No> {
        let proof = self.ask_person(question)?;
        let since = self.surroundings.time();
        match &mut self.items {
            Some(open) => {
                open.since = since;
                let header = store::header(&proof.file)?;
                self.person_is_here(&proof.items, header, proof.sign_ins.is_some());
                self.try_sign_ins(proof.sign_ins);
                Ok(())
            }
            // It was locked, or had to be in the meantime.
            None => Ok(self.open_proved(proof)?),
        }
    }

    /// Reads the vault file. While the vault is open, no other file will do: another one could have a
    /// password that says nothing about who is there.
    fn file(&mut self) -> crate::Result<Zeroizing<Vec<u8>>> {
        let file = match &self.items {
            Some(open) => open.store.check_file(),
            None => store::read(&self.places.vault()),
        };
        file.map_err(|error| self.broken(error))
    }

    /// Asks who the person is, with Windows Hello or Touch ID if they can. The keys belong to the open
    /// vault, or still have to open it.
    fn ask_person(&mut self, question: &Question) -> Result<Proof, No> {
        let Some(kept) = self.sealed.clone() else {
            return self.ask_password(question);
        };
        let asked = self.surroundings.time().steady;
        let answer =
            self.answer_in_time(|person, limit| Some(person.unseal(question, &kept.sealed, limit)));
        let now = self.surroundings.time().steady;
        match answer {
            Some(Unsealed::Key(items)) => {
                let file = self.file()?;
                // Another key proves nothing, whatever the system says about the person.
                if SealedKey::print(&items, store::header(&file)?) != kept.print {
                    return self.ask_password(question);
                }
                // One that comes at once was meant for something else, like a click.
                if !is_over(TIME_TO_READ, asked, now) {
                    return Err(No::Declined);
                }
                Ok(Proof {
                    file,
                    items,
                    sign_ins: None,
                })
            }
            Some(Unsealed::UsePassword) => self.ask_password(question),
            Some(Unsealed::Declined) | None => Err(No::Declined),
        }
    }

    fn ask_password(&mut self, question: &Question) -> Result<Proof, No> {
        if !self.places.has_vault() {
            return Err(Error::NotFound.into());
        }
        if let Err(error) = self.device() {
            let error = match error {
                // Nobody has typed a password yet that could be wrong.
                Error::WrongKey | Error::NotFound => Error::Refused(
                    "the part of your key that stays on this computer is missing or doesn't fit. If \
                     you moved the vault's files, put them back. Otherwise start the browser again. \
                     Restore a backup only if that doesn't help",
                ),
                error => error,
            };
            return Err(self.broken(error).into());
        }
        for attempt in 0..PASSWORD_TRIES {
            let Some(password) =
                self.answer_in_time(|person, limit| person.password(question, attempt > 0, limit))
            else {
                break;
            };
            let file = self.file()?;
            match self.try_password(&file, &password) {
                Err(Error::WrongKey) => {}
                Err(error) => return Err(self.broken(error).into()),
                Ok(Keys { items, sign_ins }) => {
                    return Ok(Proof {
                        file,
                        items,
                        sign_ins: Some(sign_ins),
                    });
                }
            }
        }
        Err(No::Declined)
    }

    /// Call this only once the keys that the person brought have opened the vault or fit the open
    /// one. The password of another file says nothing about who is there.
    fn person_is_here(&mut self, items: &Key, header: &Header, was_typed: bool) {
        self.known = Some(Known::new(items, Some(header)));
        self.checked = Some(self.surroundings.time());
        self.shown = None;
        // So the browser isn't alone with its questions.
        self.refusals.anywhere.clear();
        // Only the master password locks the key away again.
        if was_typed {
            let sealed = self.surroundings.seal(items);
            self.sealed = sealed.map(|sealed| {
                let print = SealedKey::print(items, header);
                Arc::new(SealedKey { sealed, print })
            });
        }
    }

    /// Tries again if it didn't work before: a security chip may not have been ready.
    fn device(&mut self) -> crate::Result<&DeviceSecret> {
        let device = match self.device.take() {
            Some(mut device) => {
                // If this fails, the one in memory is still the right one.
                let _ = device::put_back(&self.places.folder, &mut device);
                device
            }
            None => device::load(&self.places.folder)?,
        };
        Ok(self.device.insert(device))
    }

    /// Asks for a yes. The items are open afterwards, even if they had to be locked while the
    /// person was thinking. A "never" is saved here, and then it's a no.
    fn ask(&mut self, page: &Page, question: &Question) -> Outcome<()> {
        self.may_ask(page)?;
        let agreed = self.clicked(|person, limit| Some(person.agrees(question, limit)));
        let is_never = agreed == Some(Agreed::Never) && question.can_be_never();
        if agreed != Some(Agreed::Yes) && !is_never {
            return Err(Reason::Declined);
        }
        self.open_items(page)?;
        if !is_never {
            return Ok(());
        }
        if self.never_save(page)?.is_none() {
            let site = sites::website(page);
            let open = self.opened()?;
            (open.store)
                .put(None, &Item::NeverSave { site }, &open.key)
                .map_err(|_| Reason::Failed)?;
            self.back_up();
        }
        Err(Reason::Never)
    }

    /// Asks for something that takes only a click. One that comes at once doesn't count.
    fn clicked<T>(&mut self, ask: impl FnOnce(&mut S, &Limit) -> Option<T>) -> Option<T> {
        let asked = self.surroundings.time().steady;
        let answer = self.answer_in_time(ask);
        let now = self.surroundings.time().steady;
        answer.filter(|_| is_over(TIME_TO_READ, asked, now))
    }

    /// Asks the person something. An answer after the limit is none. If the vault has to be locked
    /// while the question is open, that doesn't wait for the answer: the system's own prompt can stay
    /// open for as long as it likes.
    fn answer_in_time<T>(&mut self, ask: impl FnOnce(&mut S, &Limit) -> Option<T>) -> Option<T> {
        if self.asks_nothing.load(Ordering::Relaxed) {
            return None;
        }
        let limit = Limit {
            asked: self.surroundings.time(),
            asks_nothing: self.asks_nothing.clone(),
        };
        let items = self.items.take().map(|open| {
            let left = self
                .open_for()
                .saturating_sub(limit.asked.steady - open.since.steady);
            let (answered, wait) = channel::<()>();
            let is_screen_locked = self.is_screen_locked.clone();
            let start = Time::now();
            // Often, because the steady clock can stop while the computer sleeps, and the screen can
            // be locked at any time.
            let keeper = move || {
                while !Time::now().is_past(left, start) && !is_screen_locked() {
                    let left = left.saturating_sub(start.steady.elapsed());
                    match wait.recv_timeout(left.min(Duration::from_secs(1))) {
                        Err(RecvTimeoutError::Timeout) => {}
                        _ => return Some(open),
                    }
                }
                None
            };
            // Without a thread, the vault is locked at once.
            (answered, std::thread::Builder::new().spawn(keeper))
        });
        let answer = ask(&mut self.surroundings, &limit);
        if let Some((answered, keeper)) = items {
            drop(answered);
            self.items = keeper.ok().and_then(|keeper| keeper.join().ok()?);
            if self.items.is_none() {
                self.surroundings.hears_about_lock();
            }
        }
        self.lock_if_due();
        let now = self.surroundings.time();
        self.window_used = Some(now.steady);
        answer.filter(|_| !limit.is_over(now))
    }

    /// Comes before every question that a request leads to.
    fn may_ask(&mut self, page: &Page) -> Outcome<()> {
        if self.asks_nothing.load(Ordering::Relaxed) {
            return Err(Reason::Declined);
        }
        if !self.places.has_vault() {
            return Err(Reason::NotFound);
        }
        self.asked = Some(self.not_paused(page)?);
        Ok(())
    }

    fn not_paused(&mut self, page: &Page) -> Outcome<Cause> {
        let site = Cause::Site {
            https: sites::is_https(page),
            site: sites::site(page).to_owned(),
        };
        let now = self.surroundings.time().steady;
        if self.refusals.is_paused(&site, now) {
            return Err(Reason::Paused);
        }
        Ok(site)
    }

    fn not_all_paused(&mut self) -> Outcome<()> {
        let now = self.surroundings.time().steady;
        if self.refusals.are_all_paused(now) {
            return Err(Reason::Paused);
        }
        Ok(())
    }

    /// The open items, unless they had to be locked while the person was thinking.
    fn opened(&mut self) -> crate::Result<&mut OpenItems> {
        self.lock_if_due();
        let open = self.items.as_mut().ok_or(Error::Locked)?;
        // The backup of a change could hide a newer one that nobody has looked at.
        if !open.is_checked
            && let Ok(found) = setup::check_backups(&self.places, &mut open.store, &open.key)
        {
            open.is_checked = true;
            self.surroundings.hears_about_backups(Ok(found));
        }
        Ok(open)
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
        let works = backup.is_ok();
        if let Err(error) = backup {
            self.surroundings.hears_about_backups(Err(error));
        }
        works
    }

    fn lock(&mut self) {
        if self.items.take().is_some() {
            self.surroundings.hears_about_lock();
        }
    }

    fn open_for(&self) -> Duration {
        if self.sealed.is_some() {
            OPEN_FOR_WITH_METHOD
        } else {
            OPEN_FOR
        }
    }

    fn lock_if_due(&mut self) {
        let time = self.surroundings.time();
        let limit = self.open_for();
        let is_due =
            |open: &OpenItems| time.is_past(limit, open.since) || (self.is_screen_locked)();
        if self.items.as_ref().is_some_and(is_due) {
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

/// How to show these passkeys, the newest first.
fn choices<'a>(passkeys: impl IntoIterator<Item = &'a StoredPasskey>) -> Vec<Choice> {
    let mut accounts = HashSet::new();
    (passkeys.into_iter())
        .map(|passkey| Choice {
            user_name: passkey.user_name.clone(),
            replaced: !accounts.insert(&passkey.user_handle),
        })
        .collect()
}

/// A new login for this page.
fn login_for(page: &Page) -> Login {
    Login {
        name: sites::readable_host(page).0,
        addresses: vec![Address {
            url: page.origin(),
            matching: Matching::WholeSite,
        }],
        ..Login::default()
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
