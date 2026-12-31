use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

use rustybrowser_vault::protocol::Origins;

use super::*;

/// Longer than anything takes that these tests wait for, on any computer.
pub const LONG: Duration = Duration::from_secs(120);

/// Lets another thread get to where it waits. If it doesn't in time, the test may miss a mistake,
/// but it never fails because of that.
const MOMENT: Duration = Duration::from_millis(200);

/// The other end of the line. The vault ends when this is dropped.
pub struct MadeUpVault {
    requests: Receiver<Vec<u8>>,
    answers: Sender<Vec<u8>>,
}

impl MadeUpVault {
    pub fn start() -> (&'static Vault, Self) {
        let (vault, mut turn) = Vault::new();
        let (to_vault, requests) = channel();
        let (answers, from_vault) = channel();
        let aside = to_vault.clone();
        vault.state().aside = Some(Arc::new(move |request: &Request| {
            let _ = aside.send(encode(request).unwrap().to_vec());
        }));
        turn.line = Some(Box::new(move |message| {
            to_vault.send(message.to_vec()).ok()?;
            from_vault.recv().ok().map(Zeroizing::new)
        }));
        (vault, Self { requests, answers })
    }

    /// Waits for this request, and doesn't answer it.
    #[track_caller]
    pub fn gets(&self, expected: &Request) {
        let request = self.requests.recv_timeout(LONG).expect("no request came");
        let found = decode::<Request>(&request).unwrap();
        // The bytes, because the text form leaves cookies out.
        let expected_bytes = encode(expected).unwrap();
        assert!(
            request == *expected_bytes,
            "{found:?} instead of {expected:?}"
        );
    }

    pub fn says(&self, answer: &Answer) {
        self.answers.send(encode(answer).unwrap().to_vec()).unwrap();
    }

    #[track_caller]
    fn plays(&self, steps: &[(Request, Answer)]) {
        for (request, answer) in steps {
            self.gets(request);
            self.says(answer);
        }
    }

    #[track_caller]
    pub fn got_nothing_else(&self) {
        assert!(self.requests.try_recv().is_err(), "there was a request");
    }
}

const REFUSALS: [Reason; 9] = [
    Reason::Invalid,
    Reason::Locked,
    Reason::Declined,
    Reason::Never,
    Reason::Paused,
    Reason::NotAllowed,
    Reason::NotFound,
    Reason::AlreadyThere,
    Reason::Failed,
];

fn might(domain: &str) -> Request {
    let site = format!("https://{domain}");
    Request::MightHaveSignIn { site }
}

fn load(domain: &str) -> Request {
    let site = format!("https://{domain}");
    Request::LoadSignIn { site }
}

fn status(exists: bool, sign_ins_open: bool) -> (Request, Answer) {
    let answer = Answer::Status {
        exists,
        items_open: false,
        sign_ins_open,
    };
    (Request::Status, answer)
}

const YES: Answer = Answer::MightHaveSignIn(true);

fn text(load: &Load) -> String {
    match load {
        Load::Nothing => "nothing".into(),
        Load::Saved(cookies) => String::from_utf8(cookies.to_vec()).unwrap(),
        Load::Locked => "locked".into(),
    }
}

/// Loads on a thread of its own, like the browser.
fn loading(vault: &'static Vault, domain: &str) -> JoinHandle<String> {
    let domain = domain.to_owned();
    thread::spawn(move || text(&vault.load(&domain, true)))
}

fn change(domain: &str, cookies: Option<&[u8]>) -> Change {
    Change {
        domain: domain.into(),
        cookies: cookies.map(|cookies| Zeroizing::new(cookies.to_vec())),
    }
}

/// Saves on a thread of its own. Returns the domains that have to wait.
fn saving(vault: &'static Vault, changes: Vec<Change>) -> JoinHandle<Vec<String>> {
    thread::spawn(move || {
        let mut waiting = Vec::new();
        let works = vault.save(|| changes, |domains| waiting = domains);
        assert_eq!(works, waiting.is_empty());
        waiting
    })
}

fn save(sites: &[(&str, &[u8])]) -> Request {
    let sites = sites
        .iter()
        .map(|(domain, cookies)| (format!("https://{domain}"), SecretBytes::from(*cookies)));
    Request::SaveSignIns {
        sites: sites.collect(),
    }
}

fn saved(refused: &[&str]) -> Answer {
    let refused = refused.iter().map(|site| (*site).into()).collect();
    Answer::SignInsSaved { refused }
}

#[test]
fn every_answer_of_the_vault_has_a_meaning() {
    let refused = Answer::Refused;
    let (open, locked) = (status(true, true).1, status(true, false).1);
    let mut cases = vec![
        // What the vault says, and what comes out.
        (vec![status(false, false).1], "nothing"),
        (
            vec![locked.clone(), Answer::MightHaveSignIn(false)],
            "nothing",
        ),
        // Answers to something else.
        (vec![Answer::Done], "locked"),
        (vec![open.clone(), Answer::Done], "locked"),
        (vec![open.clone(), YES, Answer::Done], "locked"),
    ];
    for reason in REFUSALS {
        cases.push((vec![refused(reason)], "locked"));
        let expected = match reason {
            // It never has anything for such a name.
            Reason::Invalid => "nothing",
            // Too many websites. It asks the person about that.
            Reason::Locked => continue,
            _ => "locked",
        };
        cases.push((vec![locked.clone(), refused(reason)], expected));
        cases.push((vec![locked.clone(), YES, refused(reason)], "locked"));
    }
    for status in [open, locked] {
        for (cookies, expected) in [(Some(&b"cookies"[..]), "cookies"), (None, "nothing")] {
            let answer = Answer::SignIn(cookies.map(SecretBytes::from));
            cases.push((vec![status.clone(), YES, answer], expected));
        }
    }

    let (vault, other_end) = MadeUpVault::start();
    let requests = [Request::Status, might("example.com"), load("example.com")];
    for (answers, expected) in cases {
        let loading = loading(vault, "example.com");
        for (request, answer) in requests.iter().zip(&answers) {
            other_end.gets(request);
            other_end.says(answer);
        }
        assert_eq!(loading.join().unwrap(), expected, "{answers:?}");
        other_end.got_nothing_else();
    }
}

/// Otherwise a page that leads through many websites could switch off all sign-ins, and nobody would
/// notice.
#[test]
fn the_person_can_allow_more_websites() {
    let (vault, other_end) = MadeUpVault::start();
    let page = loading(vault, "example.com");
    let too_many = Answer::Refused(Reason::Locked);
    other_end.plays(&[status(true, true), (might("example.com"), too_many)]);
    other_end.gets(&load("example.com"));
    // The sign-ins are open, but this is a question.
    vault.finish();
    other_end.says(&Answer::SignIn(Some(b"cookies"[..].into())));
    assert_eq!(page.join().unwrap(), "cookies");
}

/// The page that leads there would see how long the person thinks, and with it whether there is
/// something.
#[test]
fn nobody_is_asked_because_of_a_page_that_they_did_not_choose() {
    let (vault, other_end) = MadeUpVault::start();
    let led = || thread::spawn(move || text(&vault.load("example.com", false)));
    // Locked: the vault doesn't even hear which website it is.
    let page = led();
    other_end.plays(&[status(true, false)]);
    assert_eq!(page.join().unwrap(), "locked");
    other_end.got_nothing_else();
    // Too many websites.
    let page = led();
    let too_many = Answer::Refused(Reason::Locked);
    other_end.plays(&[status(true, true), (might("example.com"), too_many)]);
    assert_eq!(page.join().unwrap(), "locked");
    other_end.got_nothing_else();
    // Open, so it doesn't need to ask.
    let page = led();
    let cookies = Answer::SignIn(Some(b"cookies"[..].into()));
    other_end.plays(&[
        status(true, true),
        (might("example.com"), YES),
        (load("example.com"), cookies),
    ]);
    assert_eq!(page.join().unwrap(), "cookies");
}

/// Otherwise a page could use up all websites that the vault may be asked about, and the person
/// would have to prove who they are.
#[test]
fn pages_that_nobody_chose_leave_room_for_the_person() {
    let (vault, other_end) = MadeUpVault::start();
    let led = |domain: String| thread::spawn(move || text(&vault.load(&domain, false)));
    // While the sign-ins are locked, the vault doesn't hear of them.
    for number in 0..=MOST_LED {
        let page = led(format!("{number}.example"));
        other_end.plays(&[status(true, false)]);
        assert_eq!(page.join().unwrap(), "locked");
    }
    let no = Answer::MightHaveSignIn(false);
    for number in 0..MOST_LED {
        let domain = format!("{number}.example");
        let request = might(&domain);
        let page = led(domain);
        other_end.plays(&[status(true, true), (request, no.clone())]);
        assert_eq!(page.join().unwrap(), "nothing");
    }
    let page = led("example.com".into());
    other_end.plays(&[status(true, true)]);
    let request = other_end.requests.recv_timeout(MOMENT);
    assert!(request.is_err(), "the vault was asked");
    assert_eq!(page.join().unwrap(), "locked");
    let page = loading(vault, "example.com");
    other_end.plays(&[status(true, true), (might("example.com"), no)]);
    assert_eq!(page.join().unwrap(), "nothing");
}

/// A page could tell from its saved sign-ins at other websites whether the vault asks the person about a
/// passkey, or has none.
#[test]
fn a_request_for_a_passkey_holds_back_sign_ins() {
    let (vault, other_end) = MadeUpVault::start();
    let first = loading(vault, "one.example");
    other_end.gets(&Request::Status);
    let waits = loading(vault, "two.example");
    thread::sleep(MOMENT);
    let holds = [vault.hold(), vault.hold()];
    other_end.says(&status(true, true).1);
    other_end.plays(&[(might("one.example"), Answer::MightHaveSignIn(false))]);
    assert_eq!(first.join().unwrap(), "nothing");
    assert_eq!(waits.join().unwrap(), "locked");
    for hold in holds {
        assert_eq!(loading(vault, "two.example").join().unwrap(), "locked");
        drop(hold);
    }
    other_end.got_nothing_else();
    let page = loading(vault, "two.example");
    other_end.plays(&[
        status(true, true),
        (might("two.example"), Answer::MightHaveSignIn(false)),
    ]);
    assert_eq!(page.join().unwrap(), "nothing");
}

/// The page decides where a click leads.
#[test]
fn clicks_leave_room_for_addresses_that_are_typed() {
    let (vault, other_end) = MadeUpVault::start();
    let no = Answer::MightHaveSignIn(false);
    let answers = |domain: &str, is_asked: bool| {
        let page = loading(vault, domain);
        other_end.plays(&[status(true, true)]);
        if is_asked {
            other_end.plays(&[(might(domain), no.clone())]);
        }
        let expected = if is_asked { "nothing" } else { "locked" };
        assert_eq!(page.join().unwrap(), expected, "{domain}");
    };
    // The same website again doesn't count.
    for number in (0..MOST_LED).chain(0..MOST_LED) {
        answers(&format!("{number}.example"), true);
    }
    answers("example.com", false);
    // The page that the person opens may be on any host of the website, and no other one counts.
    vault.person_opens(Some("www.example.com"));
    answers("example.com", true);
    answers("ample.com", false);
    answers("www.example.com.example", false);
    vault.person_opens(None);
    answers("example.com", false);
}

#[test]
fn a_vault_that_ends_holds_up_nobody() {
    let steps = [
        status(true, false),
        (might("example.com"), YES),
        (load("example.com"), Answer::Done),
    ];
    for answered in 0..steps.len() {
        // It ends without an answer, or its answer makes no sense.
        for is_nonsense in [false, true] {
            let (vault, other_end) = MadeUpVault::start();
            let asking = loading(vault, "example.com");
            other_end.plays(&steps[..answered]);
            other_end.gets(&steps[answered].0);
            let waiting = loading(vault, "example.org");
            if is_nonsense {
                other_end.answers.send(vec![0xff; 20]).unwrap();
            } else {
                drop(other_end);
            }
            assert_eq!(asking.join().unwrap(), "locked");
            assert_eq!(waiting.join().unwrap(), "locked");

            assert_eq!(text(&vault.load("example.com", true)), "locked");
            vault.save(|| panic!("they would be lost"), |_| ());
            vault.show_window();
            vault.finish();
        }
    }
}

#[test]
fn a_vault_that_does_not_start_holds_up_nobody() {
    let (vault, turn) = Vault::new();
    let waiting = loading(vault, "example.com");
    drop(turn);
    assert_eq!(waiting.join().unwrap(), "locked");
}

#[test]
fn nobody_waits_for_the_question_of_a_page() {
    let (vault, other_end) = MadeUpVault::start();
    let asking = loading(vault, "example.com");
    other_end.plays(&[status(true, false)]);
    other_end.gets(&might("example.com"));
    // This one waits for the line already when the question opens.
    let early = thread::spawn(|| vault.save(|| panic!("nobody can save them"), |_| ()));
    thread::sleep(MOMENT);
    other_end.says(&YES);
    other_end.gets(&load("example.com"));
    early.join().unwrap();
    vault.save(|| panic!("nobody can save them"), |_| ());
    vault.finish();
    other_end.got_nothing_else();

    other_end.says(&Answer::SignIn(Some(b"cookies"[..].into())));
    assert_eq!(asking.join().unwrap(), "cookies");

    // Everything works again.
    let saving = saving(vault, vec![change("example.com", Some(b"new"))]);
    let request = save(&[("example.com", b"new")]);
    other_end.plays(&[status(true, true), (request, saved(&[]))]);
    assert!(saving.join().unwrap().is_empty());
}

#[test]
fn a_new_sign_in_opens_the_vault_and_everything_is_saved() {
    let (vault, other_end) = MadeUpVault::start();
    let changes = vec![
        change("a.example", None),
        // The vault doesn't take such a name, so it doesn't ask for it.
        change("b.example.", Some(b"dot")),
        change("c.example", Some(b"one")),
        change("d.example", Some(b"two")),
    ];
    let saving = saving(vault, changes);
    let remove = Request::RemoveSignIn {
        site: "https://a.example".into(),
    };
    let all: [(&str, &[u8]); 3] = [
        ("b.example.", b"dot"),
        ("c.example", b"one"),
        ("d.example", b"two"),
    ];
    other_end.plays(&[
        status(true, false),
        (load("b.example."), Answer::Refused(Reason::Invalid)),
        (load("c.example"), Answer::SignIn(None)),
        (remove, Answer::Done),
        (save(&all), saved(&["https://b.example."])),
    ]);
    assert!(saving.join().unwrap().is_empty());
    other_end.got_nothing_else();
}

/// The person thinks about something that no page needs.
#[test]
fn nobody_waits_for_the_question_about_a_new_sign_in() {
    let (vault, other_end) = MadeUpVault::start();
    let saving = saving(vault, vec![change("example.com", Some(b"new"))]);
    other_end.gets(&Request::Status);
    let early = loading(vault, "example.org");
    thread::sleep(MOMENT);
    other_end.says(&status(true, false).1);
    other_end.gets(&load("example.com"));
    assert_eq!(early.join().unwrap(), "locked");
    assert_eq!(text(&vault.load("example.net", true)), "locked");
    vault.finish();
    other_end.got_nothing_else();
    other_end.says(&Answer::Refused(Reason::Declined));
    assert_eq!(saving.join().unwrap(), ["example.com"]);

    // The next page tries again.
    let page = loading(vault, "example.net");
    let no = Answer::MightHaveSignIn(false);
    other_end.plays(&[status(true, false), (might("example.net"), no)]);
    assert_eq!(page.join().unwrap(), "nothing");
}

#[test]
fn the_person_is_asked_only_once_and_only_for_new_sign_ins() {
    let locked = || status(true, false);
    for reason in REFUSALS {
        let (vault, other_end) = MadeUpVault::start();
        let saves = |cookies, steps: &[_]| {
            let saving = saving(vault, vec![change("example.com", cookies)]);
            other_end.plays(steps);
            assert_eq!(saving.join().unwrap(), ["example.com"], "{reason:?}");
            other_end.got_nothing_else();
        };
        let new = Some(&b"new"[..]);
        let refused = (load("example.com"), Answer::Refused(reason));
        saves(None, &[locked()]);
        // Without a vault, there is nothing to open.
        saves(new, &[status(false, false)]);
        saves(new, &[locked(), refused.clone()]);
        let again = match reason {
            // That wasn't a question.
            Reason::Invalid => vec![locked(), refused],
            _ => vec![locked()],
        };
        saves(new, &again);
    }
}

#[test]
fn no_question_opens_while_the_browser_closes() {
    let (vault, other_end) = MadeUpVault::start();
    let page = loading(vault, "example.com");
    other_end.plays(&[status(true, false)]);
    other_end.gets(&might("example.com"));
    vault.close();
    other_end.gets(&Request::EndQuestions);
    other_end.says(&YES);
    assert_eq!(page.join().unwrap(), "locked");
    let saving = saving(vault, vec![change("example.com", Some(b"new"))]);
    other_end.plays(&[status(true, false)]);
    assert_eq!(saving.join().unwrap(), ["example.com"]);
    other_end.got_nothing_else();
}

/// Such as while it does something in its own window.
#[test]
fn closing_does_not_wait_for_a_busy_vault() {
    let (vault, other_end) = MadeUpVault::start();
    let page = loading(vault, "example.com");
    other_end.gets(&Request::Status);
    vault.finish();
    drop(other_end);
    assert_eq!(page.join().unwrap(), "locked");
}

#[test]
fn changes_are_saved_together_and_only_once() {
    let (vault, other_end) = MadeUpVault::start();
    // Nothing has changed, so the vault isn't bothered.
    assert!(saving(vault, vec![]).join().unwrap().is_empty());
    other_end.got_nothing_else();

    let changes = vec![
        change("a.example", Some(b"one")),
        change("b.example", None),
        change("c.example", None),
        change("d.example", Some(b"two")),
    ];
    let saving = saving(vault, changes);
    let remove = |domain| Request::RemoveSignIn {
        site: format!("https://{domain}"),
    };
    other_end.plays(&[
        status(true, true),
        (remove("b.example"), Answer::Done),
        // What the vault refuses, it would refuse again.
        (remove("c.example"), Answer::Refused(Reason::Invalid)),
        (
            save(&[("a.example", b"one"), ("d.example", b"two")]),
            saved(&["https://d.example"]),
        ),
    ]);
    assert!(saving.join().unwrap().is_empty());
    other_end.got_nothing_else();
}

#[test]
fn changes_wait_until_they_can_be_saved() {
    let changes = || vec![change("a.example", Some(b"one")), change("b.example", None)];
    let remove = Request::RemoveSignIn {
        site: "https://b.example".into(),
    };
    let (vault, other_end) = MadeUpVault::start();
    let mut cases = vec![
        vec![status(false, false)],
        vec![(Request::Status, Answer::Done)],
    ];
    // `NotAllowed` is what it says if its file is gone.
    for reason in [Reason::Locked, Reason::Failed, Reason::NotAllowed] {
        cases.push(vec![
            status(true, true),
            (remove.clone(), Answer::Refused(reason)),
        ]);
        cases.push(vec![
            status(true, true),
            (remove.clone(), Answer::Done),
            (save(&[("a.example", b"one")]), Answer::Refused(reason)),
        ]);
    }
    for steps in cases {
        let saving = saving(vault, changes());
        other_end.plays(&steps);
        assert_eq!(saving.join().unwrap(), ["a.example", "b.example"]);
        other_end.got_nothing_else();
    }

    let saving = saving(vault, changes());
    other_end.gets(&Request::Status);
    drop(other_end);
    assert_eq!(saving.join().unwrap(), ["a.example", "b.example"]);
}

#[test]
fn large_changes_are_split_into_messages_that_fit() {
    let (vault, other_end) = MadeUpVault::start();
    let half = vec![1; MESSAGE_LIMIT / 2];
    let too_much = vec![2; MESSAGE_LIMIT];
    // As much as fits: a message has two more numbers, and the site and its cookies one each.
    let most = vec![3; MESSAGE_LIMIT - "https://d.example".len() - SPACE_FOR_LENGTHS];
    let changes = vec![
        change("a.example", Some(&half)),
        change("b.example", Some(&half)),
        change("c.example", Some(&too_much)),
        change("d.example", Some(&most)),
        change("e.example", Some(b"small")),
        change("f.example", Some(b"small")),
    ];
    let saving = saving(vault, changes);
    other_end.plays(&[
        status(true, true),
        (save(&[("a.example", &half)]), saved(&[])),
        (save(&[("b.example", &half)]), saved(&[])),
        (save(&[("d.example", &most)]), saved(&[])),
        (
            save(&[("e.example", b"small"), ("f.example", b"small")]),
            saved(&[]),
        ),
    ]);
    assert!(saving.join().unwrap().is_empty());
}

#[test]
fn the_window_comes_when_the_vault_is_free() {
    let (vault, other_end) = MadeUpVault::start();
    let page = loading(vault, "example.com");
    other_end.gets(&Request::Status);
    vault.show_window();
    other_end.says(&status(false, false).1);
    other_end.plays(&[(Request::ShowWindow, Answer::Done)]);
    assert_eq!(page.join().unwrap(), "nothing");
}

#[test]
fn an_open_question_comes_back_to_the_front() {
    let (vault, other_end) = MadeUpVault::start();
    let page = loading(vault, "example.com");
    other_end.gets(&Request::Status);
    vault.raise_question();
    other_end.says(&status(true, false).1);
    other_end.plays(&[(might("example.com"), YES)]);
    other_end.gets(&load("example.com"));
    for raise in [Vault::show_window, |vault: &'static Vault| {
        vault.raise_question()
    }] {
        raise(vault);
        other_end.gets(&Request::Raise);
    }
    other_end.says(&Answer::SignIn(None));
    assert_eq!(page.join().unwrap(), "nothing");
    other_end.got_nothing_else();
}

#[test]
fn the_vault_hears_about_the_theme_before_anything_else() {
    let (vault, other_end) = MadeUpVault::start();
    let theme = |is_dark| (Request::SetTheme { is_dark }, Answer::Done);
    let page = loading(vault, "example.com");
    other_end.gets(&Request::Status);
    // Only the last one counts.
    vault.set_theme(Some(false));
    vault.set_theme(Some(true));
    vault.show_window();
    other_end.says(&status(false, false).1);
    other_end.plays(&[theme(Some(true)), (Request::ShowWindow, Answer::Done)]);
    assert_eq!(page.join().unwrap(), "nothing");
    vault.set_theme(None);
    other_end.plays(&[theme(None)]);
    other_end.got_nothing_else();
}

/// Two threads do the last save if the window closes and Servo takes long to shut down. Whoever is
/// done first ends the browser.
#[test]
fn the_browser_does_not_end_while_another_thread_saves() {
    let (vault, other_end) = MadeUpVault::start();
    let first = saving(vault, vec![change("example.com", Some(b"new"))]);
    other_end.plays(&[
        status(true, false),
        (load("example.com"), Answer::SignIn(None)),
    ]);
    // The question is over now.
    other_end.gets(&save(&[("example.com", b"new")]));
    let second = saving(vault, vec![]);
    thread::sleep(MOMENT);
    assert!(!second.is_finished());
    other_end.says(&saved(&[]));
    assert!(first.join().unwrap().is_empty());
    second.join().unwrap();
}

fn find() -> Request {
    let page = Origins {
        from_the_tab: vec!["https://example.com".into()],
    };
    Request::FindLogins { page, ask: true }
}

/// A click on the button for logins.
fn finding(vault: &'static Vault) -> JoinHandle<Option<Answer>> {
    thread::spawn(move || vault.ask(&find(), true))
}

#[test]
fn nobody_waits_for_the_question_about_a_login() {
    let (vault, other_end) = MadeUpVault::start();
    let asking = finding(vault);
    other_end.gets(&find());
    assert_eq!(text(&vault.load("example.com", true)), "locked");
    assert!(vault.ask(&Request::Status, false).is_none());
    vault.save(|| panic!("nobody can save them"), |_| ());
    other_end.got_nothing_else();

    // When the browser closes, the question ends, and what waited is saved. Nobody is asked any more.
    vault.close();
    other_end.gets(&Request::EndQuestions);
    let saving = saving(vault, vec![change("example.com", Some(b"new"))]);
    thread::sleep(MOMENT);
    other_end.got_nothing_else();
    other_end.says(&Answer::Refused(Reason::Declined));
    let answer = asking.join().unwrap();
    assert!(matches!(answer, Some(Answer::Refused(Reason::Declined))));
    let request = save(&[("example.com", b"new")]);
    other_end.plays(&[status(true, true), (request, saved(&[]))]);
    assert!(saving.join().unwrap().is_empty());
    assert!(vault.ask(&find(), true).is_none());
    other_end.got_nothing_else();
}

/// Such as the one about the new sign-in, which comes at the same time as the offer to save its
/// login.
#[test]
fn a_login_waits_for_the_question_before_it() {
    let (vault, other_end) = MadeUpVault::start();
    let page = loading(vault, "example.com");
    other_end.plays(&[status(true, false), (might("example.com"), YES)]);
    other_end.gets(&load("example.com"));
    let asking = finding(vault);
    thread::sleep(MOMENT);
    other_end.got_nothing_else();
    other_end.says(&Answer::SignIn(None));
    assert_eq!(page.join().unwrap(), "nothing");
    other_end.gets(&find());
    drop(other_end);
    assert!(asking.join().unwrap().is_none());
    assert!(vault.ask(&find(), true).is_none());
}

#[test]
fn saved_sign_ins_can_be_removed() {
    let forgetting =
        |vault: &'static Vault, domain| thread::spawn(move || vault.forget_sign_ins(domain));
    let remove = Request::RemoveSignIn {
        site: "https://example.com".into(),
    };
    let locked = || Answer::Refused(Reason::Paused);
    let cookies = Answer::SignIn(Some(b"cookies"[..].into()));
    let one = "example.com";
    for (domain, steps, is_gone) in [
        (None, vec![(Request::RemoveSignIns, Answer::Done)], true),
        (
            None,
            vec![(Request::RemoveSignIns, Answer::Refused(Reason::Failed))],
            false,
        ),
        (
            Some(one),
            vec![(might(one), Answer::MightHaveSignIn(false))],
            true,
        ),
        (
            Some(one),
            vec![
                (might(one), YES),
                (load(one), cookies),
                (remove, Answer::Done),
            ],
            true,
        ),
        // The person doesn't want to unlock them.
        (
            Some(one),
            vec![(might(one), YES), (load(one), locked())],
            false,
        ),
    ] {
        let (vault, other_end) = MadeUpVault::start();
        let result = forgetting(vault, domain);
        other_end.plays(&steps);
        assert_eq!(result.join().unwrap(), is_gone);
        other_end.got_nothing_else();
    }
    assert!(Vault::nobody().forget_sign_ins(None));
    // What an ended vault has saved comes back with the next start.
    let (ended, made_up) = MadeUpVault::start();
    drop(made_up);
    for domain in [Some("example.com"), None, None] {
        assert!(!ended.forget_sign_ins(domain));
    }
}
