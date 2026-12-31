//! The browser's side of the vault, a separate program that keeps the sign-ins while the browser is
//! closed, and the logins. See `vault/docs/vault.md`.

use std::mem::take;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use net::sign_ins::{self, Change, Load, SignIns};
use rustybrowser_vault::launch::{self, MESSAGE_LIMIT};
use rustybrowser_vault::protocol::{Answer, Reason, Request, decode, encode};
use rustybrowser_vault::secret::SecretBytes;
use zeroize::Zeroizing;

use crate::app::log;

/// How often what has changed is saved.
const SAVE_EVERY: Duration = Duration::from_secs(5);

/// How long to wait after a save that didn't work. Mostly the vault is locked or there is none yet,
/// and trying again means to look through all cookies that wait.
const TRY_AGAIN: Duration = Duration::from_secs(60);

/// How long the last save may hold up the end of the browser.
const TIME_TO_FINISH: Duration = Duration::from_secs(2);

/// The vault is asked about at most this many websites in this time that the person didn't choose, and
/// about as many that they chose with a click in a page, which decides where that leads. After 300 of
/// all kinds, it wants the person to prove who they are, and no page should be able to cause that.
/// The rest is for addresses that the person has opened in the address bar.
const MOST_LED: usize = 100;
const LED_WITHIN: Duration = Duration::from_secs(5 * 60);

/// More than the lengths take that a message has for each site and for itself.
const SPACE_FOR_LENGTHS: usize = 16;

/// Sends a message to the vault and waits for the answer. Nothing comes back if the vault is gone.
type Line = Box<dyn FnMut(&[u8]) -> Option<Zeroizing<Vec<u8>>> + Send>;

/// Sends a request that the vault doesn't answer. Works while somebody waits for the answer to another.
type Aside = Arc<dyn Fn(&Request) + Send + Sync>;

/// There is one for as long as the browser runs, whether its program is there or not.
pub struct Vault {
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    /// Whoever talks to the vault takes this out, because it carries one request at a time.
    line: Option<Line>,
    aside: Option<Aside>,
    /// It didn't start or has ended. It isn't started again.
    is_gone: bool,
    /// This browser mustn't have any, so there's nothing in it either.
    is_nobody: bool,
    /// Whether the person can still be asked to open the sign-ins, so that new ones can be saved.
    /// That happens once at most.
    may_ask_to_save: bool,
    /// From then on, nobody asks the person anything.
    is_closing: bool,
    /// The vault may have asked the person something. Until they answer, it does nothing else.
    is_asking: bool,
    /// It did so since the window last looked. The person can answer before that.
    has_asked: bool,
    /// How many requests for a passkey have no answer yet.
    holds: usize,
    /// Called when `has_asked` begins.
    on_question: Option<Box<dyn Fn() + Send>>,
    /// The websites that the vault was asked about because of pages that the person didn't choose, and
    /// when.
    led: Vec<(String, Instant)>,
    /// The same for those that they chose in a page.
    clicked: Vec<(String, Instant)>,
    /// The host of the last address that they opened themselves.
    opened: Option<String>,
    /// Whether the vault's window is dark, if the vault doesn't know it yet.
    theme: Option<Request>,
}

/// Starts the vault on a thread of its own, so that the window doesn't wait for it. Call this once,
/// before Servo starts.
pub fn start() -> &'static Vault {
    let (vault, mut turn) = Vault::new();
    sign_ins::keep_in(Arc::new(vault));
    thread::spawn(move || {
        match open_line() {
            Ok((line, aside)) => {
                turn.line = Some(line);
                vault.state().aside = Some(aside);
            }
            Err(error) => return log(&format!("The vault didn't start: {error}")),
        }
        drop(turn);
        loop {
            let works = vault.save(sign_ins::changes, sign_ins::not_saved);
            thread::sleep(if works { SAVE_EVERY } else { TRY_AGAIN });
        }
    });
    vault
}

/// Only takes the program from the browser's own folder, so that no other one can come first.
fn open_line() -> rustybrowser_vault::Result<(Line, Aside)> {
    let program = format!("rustybrowser-vault{}", std::env::consts::EXE_SUFFIX);
    let vault = Arc::new(launch::start(
        &std::env::current_exe()?.with_file_name(program),
    )?);
    // The program ends with the line.
    let other = Arc::downgrade(&vault);
    let aside = move |request: &Request| {
        if let (Some(vault), Ok(message)) = (Weak::upgrade(&other), encode(request)) {
            let _ = vault.connection.send(&message);
        }
    };
    let line = move |message: &[u8]| {
        // All of it moves in here, not only the connection. Otherwise the program ends right away.
        let vault = &vault;
        vault.connection.send(message).ok()?;
        vault.connection.receive().ok()?
    };
    Ok((Box::new(line), Arc::new(aside)))
}

impl Vault {
    /// The turn belongs to whoever starts the program. Until it's dropped, all others wait.
    fn new() -> (&'static Self, Turn) {
        let vault = Box::leak(Box::new(Self {
            state: Mutex::new(State {
                line: None,
                aside: None,
                is_gone: false,
                is_nobody: false,
                may_ask_to_save: true,
                is_closing: false,
                is_asking: false,
                has_asked: false,
                holds: 0,
                on_question: None,
                led: vec![],
                clicked: vec![],
                opened: None,
                theme: None,
            }),
            changed: Condvar::new(),
        }));
        (vault, Turn { vault, line: None })
    }

    /// One that is gone from the start, for a browser that mustn't have any.
    pub fn nobody() -> &'static Self {
        let vault = Self::new().0;
        vault.state().is_nobody = true;
        vault
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until nobody else talks to the vault, and tells it the theme if that has changed. Nothing
    /// if it's gone, or if it waits for the person. That ends soon if the browser closes.
    fn turn(&'static self) -> Option<Turn> {
        self.turn_after(false)
    }

    /// The same, but with `question` also waits until the person has answered what the vault has
    /// asked them.
    fn turn_after(&'static self, question: bool) -> Option<Turn> {
        let mut state = self.state();
        loop {
            if let Some(line) = state.line.take() {
                let line = Some(line);
                let mut turn = Turn { vault: self, line };
                let theme = state.theme.take();
                drop(state);
                // Before anything that opens a window. If the vault ends here, the next request fails.
                if let Some(theme) = theme {
                    turn.ask(&theme);
                }
                return Some(turn);
            }
            if state.is_gone || (state.is_asking && !question && !state.is_closing) {
                return None;
            }
            let waited = self.changed.wait(state);
            state = waited.unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Saves the changes, or gives their domains to `not_saved` if they have to wait. False if they
    /// have to.
    fn save(
        &'static self,
        changes: impl FnOnce() -> Vec<Change>,
        not_saved: impl FnOnce(Vec<String>),
    ) -> bool {
        // This comes first, so that the browser doesn't end while another thread still saves.
        let Some(mut turn) = self.turn() else {
            return true;
        };
        let changes = changes();
        if changes.is_empty() {
            return true;
        }
        let domains = changes.iter().map(|change| change.domain.clone()).collect();
        let works = turn.save(changes).is_some();
        if !works {
            not_saved(domains);
        }
        works
    }

    /// The browser closes, so nobody has to answer a question any more, also not one that is open.
    pub fn close(&self) {
        self.state().is_closing = true;
        self.send_aside(Request::EndQuestions);
    }

    /// On a thread of its own, because the vault may not read it at once.
    fn send_aside(&self, request: Request) {
        if let Some(aside) = self.state().aside.clone() {
            thread::spawn(move || aside(&request));
        }
    }

    /// Saves what is left when the browser closes. Comes after `close`, and gives up if it takes too
    /// long.
    pub fn finish(&'static self) {
        let (sender, is_done) = mpsc::channel();
        thread::spawn(move || {
            self.save(sign_ins::changes, sign_ins::not_saved);
            sender.send(())
        });
        let _ = is_done.recv_timeout(TIME_TO_FINISH);
    }

    /// The person opens this address themselves, not with a page.
    pub fn person_opens(&self, host: Option<&str>) {
        self.state().opened = host.map(str::to_owned);
    }

    /// Counts a website that a page leads to, if there haven't been too many.
    fn has_room_for(&self, domain: &str, is_chosen: bool) -> bool {
        let state = &mut *self.state();
        let is_opened = (state.opened.as_deref())
            .and_then(|host| host.strip_suffix(domain))
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'));
        if is_chosen && is_opened {
            return true;
        }
        let led = if is_chosen {
            &mut state.clicked
        } else {
            &mut state.led
        };
        led.retain(|(other, when)| other != domain && when.elapsed() < LED_WITHIN);
        let has_room = led.len() < MOST_LED;
        if has_room {
            led.push((domain.into(), Instant::now()));
        }
        has_room
    }

    /// Asks for something about logins. `asks` is whether the person has clicked on it, so that the
    /// vault may ask them too. It has to be done with its last question first then. That can take
    /// minutes, so this needs a thread of its own. Nothing comes back if the vault is gone, if the
    /// browser closes, or without `asks` if the vault waits for the person.
    pub fn ask(&'static self, request: &Request, asks: bool) -> Option<Answer> {
        self.turn_after(asks)?.ask_person(request, asks)
    }

    /// Until this is dropped, no page gets a saved sign-in that it doesn't have yet. While the vault asks
    /// about a passkey, it can't give out any, and a page mustn't see whether it asks.
    pub fn hold(&'static self) -> Hold {
        self.state().holds += 1;
        Hold(self)
    }

    /// Whether its program is there, or may still start.
    pub fn is_there(&self) -> bool {
        !self.state().is_gone
    }

    /// Calls this from any thread whenever the person may have to type the master password.
    pub fn listen_for_questions(&self, listener: impl Fn() + Send + 'static) {
        self.state().on_question = Some(Box::new(listener));
    }

    /// Whether the person may have been asked for the master password since the last call.
    pub fn has_asked(&self) -> bool {
        take(&mut self.state().has_asked)
    }

    /// Whether the person may be typing the master password.
    pub fn is_asking(&self) -> bool {
        self.state().is_asking
    }

    /// The person has chosen whether windows are dark, or leaves it to the system.
    pub fn set_theme(&'static self, is_dark: Option<bool>) {
        self.state().theme = Some(Request::SetTheme { is_dark });
        // It may take until the person has answered a question.
        thread::spawn(move || drop(self.turn_after(true)));
    }

    /// Brings the vault's own window to the front, with the question that it has asked, if there is one.
    pub fn show_window(&'static self) {
        if self.is_asking() {
            self.raise_question();
        } else {
            thread::spawn(move || self.turn()?.ask(&Request::ShowWindow));
        }
    }

    /// Removes the saved sign-in of this registrable domain, or those of all websites. While they are
    /// locked, removing a single one makes the vault ask for the master password. That can take
    /// minutes, so this needs a thread of its own. False if one may still be there.
    pub fn forget_sign_ins(&'static self, domain: Option<&str>) -> bool {
        let Some(mut turn) = self.turn_after(true) else {
            // One that has ended can't remove what's on the disk.
            return self.state().is_nobody;
        };
        let Some(domain) = domain else {
            return matches!(turn.ask(&Request::RemoveSignIns), Some(Answer::Done));
        };
        let site = site(domain);
        let answer = match turn.ask(&Request::MightHaveSignIn { site: site.clone() }) {
            Some(Answer::MightHaveSignIn(false) | Answer::Refused(Reason::Invalid)) => return true,
            Some(_) => turn.load(site.clone(), true),
            None => None,
        };
        matches!(answer, Some(Answer::SignIn(_)))
            && matches!(
                turn.ask(&Request::RemoveSignIn { site }),
                Some(Answer::Done)
            )
    }

    /// Does nothing if the vault hasn't asked anything.
    pub fn raise_question(&self) {
        if self.is_asking() {
            self.send_aside(Request::Raise);
        }
    }
}

impl SignIns for &'static Vault {
    fn load(&self, domain: &str, may_ask: bool) -> Load {
        let site = site(domain);
        let Some(mut turn) = self.turn() else {
            return Load::Locked;
        };
        // It may have waited for its turn until the vault had looked for a passkey.
        if self.state().holds > 0 {
            return Load::Locked;
        }
        let Some(Answer::Status {
            exists,
            sign_ins_open,
            ..
        }) = turn.ask(&Request::Status)
        else {
            return Load::Locked;
        };
        // The person can still make one later. Then all sign-ins of this time are saved.
        if !exists {
            return Load::Nothing;
        }
        let mut asks = !sign_ins_open;
        // This comes before anything that depends on what is saved.
        if (!may_ask && asks) || !self.has_room_for(domain, may_ask) {
            return Load::Locked;
        }
        match turn.ask(&Request::MightHaveSignIn { site: site.clone() }) {
            Some(Answer::MightHaveSignIn(true)) => {}
            // It was asked about too many websites. The person can allow more.
            Some(Answer::Refused(Reason::Locked)) if may_ask => asks = true,
            // It doesn't keep anything for some names, such as those that end in a dot.
            Some(Answer::MightHaveSignIn(false) | Answer::Refused(Reason::Invalid)) => {
                return Load::Nothing;
            }
            _ => return Load::Locked,
        }
        match turn.load(site, asks) {
            Some(Answer::SignIn(Some(cookies))) => {
                Load::Saved(Zeroizing::new(cookies.reveal().to_vec()))
            }
            Some(Answer::SignIn(None)) => Load::Nothing,
            _ => Load::Locked,
        }
    }
}

/// See [`Vault::hold`].
pub struct Hold(&'static Vault);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.state().holds -= 1;
    }
}

/// The right to talk to the vault. Others get it when this is dropped.
struct Turn {
    vault: &'static Vault,
    line: Option<Line>,
}

impl Turn {
    /// If this fails, the vault is gone, because nobody knows what the next answer would be about.
    fn ask(&mut self, request: &Request) -> Option<Answer> {
        let message = encode(request).ok()?;
        let mut line = self.line.take()?;
        let answer = line(&message).and_then(|answer| decode(&answer).ok());
        match answer {
            Some(_) => self.line = Some(line),
            None => {
                log("The vault has ended. Sign-ins aren't saved until the browser starts again")
            }
        }
        answer
    }

    fn load(&mut self, site: String, asks: bool) -> Option<Answer> {
        self.ask_person(&Request::LoadSignIn { site }, asks)
    }

    /// `asks` is whether the vault may ask the person because of this.
    fn ask_person(&mut self, request: &Request, asks: bool) -> Option<Answer> {
        {
            let mut state = self.vault.state();
            if state.is_closing {
                return None;
            }
            state.is_asking = asks;
            state.has_asked |= asks;
            if asks && let Some(tell) = &state.on_question {
                tell();
            }
            // Nobody else waits for the person.
            self.vault.changed.notify_all();
        }
        let answer = self.ask(request);
        self.vault.state().is_asking = false;
        answer
    }

    /// Lets the person open the sign-ins, so that new ones can be saved. The vault only asks if
    /// somebody wants to load one.
    fn open(&mut self, changes: &[Change]) -> Option<()> {
        if !self.vault.state().may_ask_to_save {
            return None;
        }
        for change in changes.iter().filter(|change| change.cookies.is_some()) {
            let answer = self.load(site(&change.domain), true)?;
            // It doesn't ask for a name that it doesn't take.
            if !matches!(answer, Answer::Refused(Reason::Invalid)) {
                self.vault.state().may_ask_to_save = false;
                return matches!(answer, Answer::SignIn(_)).then_some(());
            }
        }
        None
    }

    /// Nothing if not everything was saved, and it's worth trying again later.
    fn save(&mut self, changes: Vec<Change>) -> Option<()> {
        match self.ask(&Request::Status)? {
            Answer::Status {
                sign_ins_open: true,
                ..
            } => {}
            Answer::Status { exists: true, .. } => self.open(&changes)?,
            _ => return None,
        }
        let mut sites = Vec::new();
        let mut size = 0;
        for Change { domain, cookies } in changes {
            let site = site(&domain);
            let Some(mut cookies) = cookies else {
                self.change(&Request::RemoveSignIn { site })?;
                continue;
            };
            let own_size = site.len() + cookies.len() + SPACE_FOR_LENGTHS;
            if own_size > MESSAGE_LIMIT {
                // Far more than the vault takes from one site.
                continue;
            }
            if size + own_size > MESSAGE_LIMIT {
                let sites = take(&mut sites);
                self.change(&Request::SaveSignIns { sites })?;
                size = 0;
            }
            size += own_size;
            sites.push((site, SecretBytes::new(take(&mut *cookies))));
        }
        if !sites.is_empty() {
            self.change(&Request::SaveSignIns { sites })?;
        }
        Some(())
    }

    /// A name that the vault doesn't take counts as done. Everything else can work later, such as
    /// after the person has opened the vault again because its file was gone.
    fn change(&mut self, request: &Request) -> Option<()> {
        match self.ask(request)? {
            Answer::Refused(Reason::Invalid) | Answer::Done | Answer::SignInsSaved { .. } => {
                Some(())
            }
            _ => None,
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut state = self.vault.state();
        state.line = self.line.take();
        state.is_gone = state.line.is_none();
        self.vault.changed.notify_all();
    }
}

/// What the vault calls a registrable domain.
fn site(domain: &str) -> String {
    format!("https://{domain}")
}

#[cfg(test)]
pub mod tests;
