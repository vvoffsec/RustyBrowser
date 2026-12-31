use std::cell::{Cell, RefCell};
use std::rc::Rc;

use aws_lc_rs::signature::{ML_DSA_65, UnparsedPublicKey};
use tempfile::TempDir;

use super::*;
use crate::crypto::PasswordCost;
use crate::desk::{Command, Reply};
use crate::device::{self, DeviceSecret};
use crate::{files, recovery::RecoveryCode};

mod new_logins;
mod orders;

const PASSWORD: &str = "correct horse";
const COST: PasswordCost = PasswordCost::FOR_TESTS;

/// What the imitated person does, and what they were asked.
struct Person {
    password: RefCell<Option<&'static str>>,
    agrees: Cell<Agreed>,
    choice: Cell<Option<usize>>,
    asked: RefCell<Vec<Question>>,
    /// The passkeys that they could choose from last.
    choices: RefCell<Vec<Choice>>,
    time: Cell<Time>,
    /// How long each answer takes.
    thinks: Cell<Duration>,
    /// How long the system's prompt really stays open.
    waits: Cell<Duration>,
    /// What the window would show about backups: none that works, or what was found.
    backups: RefCell<Vec<Option<String>>>,
    /// Without one, this computer has neither Windows Hello nor Touch ID.
    finger: Cell<Option<Finger>>,
    /// All keys that were locked away, the last one last.
    sealed: RefCell<Vec<Key>>,
    /// What was asked with Windows Hello or Touch ID.
    prompts: RefCell<Vec<Question>>,
    /// How often the window was brought to the front.
    shown: Cell<usize>,
    /// How often the window heard of a lock.
    locks: Cell<usize>,
}

/// What comes back from the system's prompt.
#[derive(Clone, Copy)]
enum Finger {
    Right,
    /// A yes with a key that somebody made up.
    Lies,
    /// A yes with the first key that was ever locked away.
    First,
    WantsPassword,
    Declines,
}

fn copy(key: &Key) -> Key {
    Key::fill(|own| own.copy_from_slice(key.bytes()))
}

impl Person {
    fn wait(&self, time: Duration) {
        let old = self.time.get();
        self.time.set(Time {
            steady: old.steady + time,
            of_day: old.of_day + time.as_secs(),
            ..old
        });
    }

    fn hear(&self, question: &Question) {
        self.asked.borrow_mut().push(question.clone());
        self.wait(self.thinks.get());
    }
}

impl Surroundings for Rc<Person> {
    fn password(&mut self, question: &Question, _: bool, _: &Limit) -> Option<SecretString> {
        self.hear(question);
        self.password.borrow().map(SecretString::from)
    }

    fn agrees(&mut self, question: &Question, _: &Limit) -> Agreed {
        self.hear(question);
        self.agrees.get()
    }

    fn choose(&mut self, _: &Shown, choices: &[Choice], _: &Limit) -> Option<usize> {
        self.choices.replace(choices.to_vec());
        self.wait(self.thinks.get());
        self.choice.get()
    }

    fn hears_about_backups(&mut self, found: crate::Result<Notices>) {
        let found = found.ok().map(|notices| format!("{notices:?}"));
        self.backups.borrow_mut().push(found);
    }

    fn method(&self) -> Option<Method> {
        self.finger.get().map(|_| Method::TouchId)
    }

    fn seal(&mut self, key: &Key) -> Option<Sealed> {
        self.finger.get()?;
        self.sealed.borrow_mut().push(copy(key));
        Some(Sealed::for_tests())
    }

    fn unseal(&mut self, question: &Question, _: &Sealed, _: &Limit) -> Unsealed {
        self.prompts.borrow_mut().push(question.clone());
        std::thread::sleep(self.waits.get());
        self.wait(self.thinks.get());
        let sealed = self.sealed.borrow();
        match self.finger.get().unwrap() {
            Finger::Right => Unsealed::Key(copy(sealed.last().unwrap())),
            Finger::Lies => Unsealed::Key(Key::random()),
            Finger::First => Unsealed::Key(copy(&sealed[0])),
            Finger::WantsPassword => Unsealed::UsePassword,
            Finger::Declines => Unsealed::Declined,
        }
    }

    fn hears_about_lock(&mut self) {
        self.locks.set(self.locks.get() + 1);
    }

    fn show_window(&mut self) {
        self.shown.set(self.shown.get() + 1);
    }

    fn time(&self) -> Time {
        self.time.get()
    }
}

fn same_device(device: &DeviceSecret) -> Option<DeviceSecret> {
    let key = copy(&device.key);
    let protection = device.protection;
    Some(DeviceSecret { key, protection })
}

struct Setup {
    _folder: TempDir,
    places: Places,
    code: RecoveryCode,
    device: DeviceSecret,
    person: Rc<Person>,
    session: Session<Rc<Person>>,
}

fn setup() -> Setup {
    let folder = tempfile::tempdir().unwrap();
    let places = Places {
        folder: folder.path().join("vault"),
        backups: folder.path().join("backups"),
    };
    files::make_private_folder(&places.folder).unwrap();
    let device = device::create(&places.folder).unwrap();
    let code = RecoveryCode::generate();
    setup::create(&places, &PASSWORD.into(), &device, COST, &code).unwrap();
    let person = Rc::new(Person {
        password: RefCell::new(Some(PASSWORD)),
        agrees: Cell::new(Agreed::Yes),
        choice: Cell::new(Some(0)),
        asked: RefCell::default(),
        choices: RefCell::default(),
        time: Cell::new(Time {
            steady: Instant::now(),
            of_day: 1_000_000,
            slept: Duration::ZERO,
        }),
        thinks: Cell::new(TIME_TO_READ),
        waits: Cell::default(),
        backups: RefCell::default(),
        finger: Cell::new(None),
        sealed: RefCell::default(),
        prompts: RefCell::default(),
        shown: Cell::new(0),
        locks: Cell::new(0),
    });
    let mut session = Session::new(places.clone(), same_device(&device), person.clone());
    // Whatever the screen of this computer does.
    session.is_screen_locked = Arc::new(|| false);
    Setup {
        session,
        _folder: folder,
        places,
        code,
        device,
        person,
    }
}

impl Setup {
    /// As if the browser was closed and opened again.
    fn restart(&mut self) {
        let device = same_device(&self.device);
        self.session = Session::new(self.places.clone(), device, self.person.clone());
    }

    fn wait(&self, time: Duration) {
        self.person.wait(time);
    }

    /// Unlocks the vault. The time will run out while the next question is open.
    fn answer_slowly(&mut self) {
        self.person.thinks.set(TIME_TO_READ);
        self.session.lock();
        self.found(SITE);
        self.wait(OPEN_FOR - MINUTE);
        self.person.thinks.set(MINUTE);
    }

    fn unlock(&mut self) {
        assert!(self.session.unlock_by_person().is_ok());
    }

    /// How often the person was asked anything since the last call.
    fn questions(&self) -> usize {
        self.person.asked.take().len()
    }

    fn save(&mut self, url: &str, username: &str, password: &str) -> ItemId {
        match self.session.handle(Request::SaveLogin {
            page: page(url),
            username: username.into(),
            password: password.into(),
        }) {
            Answer::Saved { id, backed_up } => {
                assert!(backed_up);
                id
            }
            answer => panic!("{answer:?}"),
        }
    }

    fn fill(&mut self, url: &str, id: ItemId) -> Result<String, Reason> {
        match self.session.handle(Request::FillLogin {
            page: page(url),
            id,
        }) {
            Answer::Login { password, .. } => Ok(password.reveal().to_owned()),
            Answer::Refused(reason) => Err(reason),
            answer => panic!("{answer:?}"),
        }
    }

    fn found(&mut self, url: &str) -> Vec<Offer> {
        match self.find(url) {
            Answer::Logins { offers, .. } => offers,
            answer => panic!("{answer:?}"),
        }
    }

    fn find(&mut self, url: &str) -> Answer {
        self.look(url, true)
    }

    fn look(&mut self, url: &str, ask: bool) -> Answer {
        let page = page(url);
        self.session.handle(Request::FindLogins { page, ask })
    }

    fn create_passkey(&mut self, url: &str, rp_id: &str, excluded: Vec<Vec<u8>>) -> Answer {
        self.session.handle(Request::CreatePasskey {
            page: page(url),
            challenge: "AQID".into(),
            rp_id: rp_id.into(),
            rp_name: "Example".into(),
            user_handle: vec![1],
            user_name: "someone".into(),
            user_display_name: "Someone".into(),
            algorithms: vec![-7, -49],
            excluded,
        })
    }

    /// On `SITE`, for the account with this user handle.
    fn create_passkey_for(&mut self, handle: u8) -> Vec<u8> {
        match self.session.handle(Request::CreatePasskey {
            page: page(SITE),
            challenge: "AQID".into(),
            rp_id: "example.com".into(),
            rp_name: "Example".into(),
            user_handle: vec![handle],
            user_name: format!("account {handle}"),
            user_display_name: "Someone".into(),
            algorithms: vec![-7],
            excluded: vec![],
        }) {
            Answer::PasskeyCreated { credential_id, .. } => credential_id,
            answer => panic!("{answer:?}"),
        }
    }

    fn sign(&mut self, url: &str, rp_id: &str) -> Answer {
        self.session.handle(Request::SignWithPasskey {
            page: page(url),
            challenge: "AQID".into(),
            rp_id: rp_id.into(),
            allowed: vec![],
        })
    }
}

fn page(url: &str) -> Origins {
    Origins {
        from_the_tab: vec![url.into()],
    }
}

const SITE: &str = "https://example.com";

#[test]
fn only_the_right_page_gets_a_password() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    assert_eq!(
        setup.fill("https://login.example.com", id).unwrap(),
        "hunter2"
    );
    for url in [
        "https://evil.net",
        "http://example.com",
        "https://example.com.evil.net",
        "https://examp1e.com",
        "file:///etc/passwd",
        "nonsense",
    ] {
        assert_eq!(setup.fill(url, id), Err(Reason::NotAllowed), "{url}");
    }
    assert!(setup.found("https://evil.net").is_empty());
    // An item that doesn't exist looks the same as one of another site.
    let made_up = ItemId::random();
    assert_eq!(setup.fill(SITE, made_up), Err(Reason::NotAllowed));

    let framed = Request::FillLogin {
        page: Origins {
            from_the_tab: vec![SITE.into(), "https://evil.net".into(), SITE.into()],
        },
        id,
    };
    let answer = setup.session.handle(framed);
    assert_eq!(answer, Answer::Refused(Reason::NotAllowed));
}

#[test]
fn saving_again_replaces_the_password() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "old");
    assert_eq!(setup.save(SITE, "someone", "new"), id);
    assert_ne!(setup.save(SITE, "someone else", "other"), id);
    assert_eq!(setup.fill(SITE, id).unwrap(), "new");
    assert_eq!(setup.found(SITE).len(), 2);

    setup.person.agrees.set(Agreed::No);
    let answer = setup.session.handle(Request::SaveLogin {
        page: page(SITE),
        username: "someone".into(),
        password: "changed by a page".into(),
    });
    assert_eq!(answer, Answer::Refused(Reason::Declined));
    assert_eq!(setup.fill(SITE, id).unwrap(), "new");
}

#[test]
fn related_sites_count_as_looked_for() {
    let mut setup = setup();
    let related = ["amazon.com", "amazon.de", "amazon.fr", "amazon.it"];
    for site in related {
        setup.save(&format!("https://{site}"), site, "hunter2");
    }
    setup.wait(SITES_WITHIN);
    setup.unlock();
    setup.questions();

    let url = |number: usize| format!("https://site{number}.com");
    let refused = Answer::Refused(Reason::Locked);
    for number in 2..MOST_SITES - 1 {
        assert_ne!(setup.look(&url(number), false), refused);
    }
    // There is room for this website, but not for all that the answer would name.
    let page = "https://amazon.com";
    assert_eq!(setup.look(page, false), refused);
    // Only what was asked about is counted then.
    assert_ne!(setup.look(&url(1), false), refused);
    assert_ne!(setup.look(&url(0), false), refused);
    assert_eq!(setup.look(&url(99), false), refused);
    assert_eq!(setup.questions(), 0);
    assert_eq!(setup.found(page).len(), related.len());
    assert_eq!(
        setup.person.asked.take(),
        [Question::ManySites(sites::display(
            &Page::of_site(page).unwrap()
        ))]
    );
    // They count from now on, and only once.
    for number in 0..MOST_SITES - related.len() {
        assert_ne!(setup.look(&url(number), false), refused);
    }
    assert_eq!(setup.look(&url(99), false), refused);
    assert_ne!(setup.look("https://amazon.it", false), refused);
}

#[test]
fn related_sites_need_a_yes_once() {
    let mut setup = setup();
    let id = setup.save("https://google.com", "someone", "hunter2");
    let offers = setup.found("https://youtube.com");
    assert!(offers.iter().all(|offer| offer.from_related_site));
    assert_eq!(offers.len(), 1);

    setup.person.agrees.set(Agreed::No);
    let result = setup.fill("https://youtube.com", id);
    assert_eq!(result, Err(Reason::Declined));
    setup.person.agrees.set(Agreed::Yes);
    setup.questions();
    for questions in [1, 0] {
        let password = setup.fill("https://youtube.com", id).unwrap();
        assert_eq!(password, "hunter2");
        assert_eq!(setup.questions(), questions);
    }
}

#[test]
fn locks_by_itself() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    let site = || Request::LoadSignIn { site: SITE.into() };
    setup.questions();

    setup.wait(OPEN_FOR - Duration::from_secs(1));
    setup.fill(SITE, id).unwrap();
    assert_eq!(setup.questions(), 0);
    setup.wait(Duration::from_secs(1));
    setup.person.password.replace(None);
    assert_eq!(setup.fill(SITE, id), Err(Reason::Declined));
    // Those stay open until the browser closes.
    assert_eq!(setup.session.handle(site()), Answer::SignIn(None));

    setup.person.password.replace(Some(PASSWORD));
    setup.fill(SITE, id).unwrap();
    assert_eq!(setup.session.handle(Request::Lock), Answer::Done);
    assert!(setup.session.items.is_none());
}

#[test]
fn sleeping_and_changed_clocks_lock_too() {
    for change in [
        |time: &mut Time| time.of_day += OPEN_FOR.as_secs(),
        |time: &mut Time| time.of_day -= 1,
        |time: &mut Time| time.slept += Duration::from_secs(1),
    ] {
        let mut setup = setup();
        setup.save(SITE, "someone", "hunter2");
        let mut time = setup.person.time.get();
        change(&mut time);
        setup.person.time.set(time);
        setup.session.lock_if_due();
        assert!(setup.session.items.is_none());
    }
}

#[test]
fn locks_with_the_screen() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    setup.session.lock_if_due();
    assert!(setup.session.items.is_some());
    setup.session.is_screen_locked = Arc::new(|| true);
    setup.session.lock_if_due();
    assert!(setup.session.items.is_none());
}

#[test]
fn locks_with_the_screen_while_a_question_is_open() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    // Only for the thread that has the key meanwhile.
    let own = std::thread::current().id();
    setup.session.is_screen_locked = Arc::new(move || std::thread::current().id() != own);
    assert_eq!(setup.session.answer_in_time(|_, _| Some(1)), Some(1));
    assert!(setup.session.items.is_none());
}

#[test]
fn the_window_hears_of_each_lock_once() {
    let locks: [fn(&mut Setup); 4] = [
        |setup| assert_eq!(setup.session.handle(Request::Lock), Answer::Done),
        |setup| assert!(matches!(setup.session.obey(Command::Lock), Reply::Done)),
        |setup| {
            setup.wait(OPEN_FOR);
            setup.session.look_after();
        },
        |setup| {
            // Only for the thread that has the key while a question is open.
            let own = std::thread::current().id();
            setup.session.is_screen_locked = Arc::new(move || std::thread::current().id() != own);
            setup.session.answer_in_time(|_, _| Some(1));
        },
    ];
    for (place, lock) in locks.into_iter().enumerate() {
        let mut setup = setup();
        setup.save(SITE, "someone", "hunter2");
        setup.session.answer_in_time(|_, _| Some(1));
        assert_eq!(setup.person.locks.get(), 0, "{place}");
        for _ in 0..2 {
            lock(&mut setup);
            assert_eq!(setup.person.locks.get(), 1, "{place}");
        }
    }
}

#[test]
fn stays_open_while_the_computer_is_awake() {
    let start = Time::now();
    std::thread::sleep(Duration::from_millis(1100));
    assert!(!Time::now().is_past(MINUTE, start));
}

#[test]
fn many_logins_need_the_password_again() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    for _ in 0..MOST_LOGINS {
        setup.fill(SITE, id).unwrap();
    }
    setup.questions();
    setup.person.password.replace(None);
    assert_eq!(setup.fill(SITE, id), Err(Reason::Declined));
    setup.person.password.replace(Some(PASSWORD));
    setup.fill(SITE, id).unwrap();
    assert_eq!(setup.questions(), 2);

    setup.wait(LOGINS_WITHIN);
    for _ in 0..MOST_LOGINS {
        setup.fill(SITE, id).unwrap();
    }
    assert_eq!(setup.questions(), 0);
}

#[test]
fn a_lock_does_not_end_the_limits() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    let lock = |setup: &mut Setup| assert_eq!(setup.session.handle(Request::Lock), Answer::Done);
    let shown = |url: &str| sites::display(&Page::of_site(url).unwrap());
    for _ in 0..MOST_LOGINS {
        lock(&mut setup);
        setup.fill(SITE, id).unwrap();
    }
    lock(&mut setup);
    setup.person.asked.take();
    setup.fill(SITE, id).unwrap();
    // One question is enough, and it says what happened.
    assert_eq!(
        setup.person.asked.take(),
        [Question::ManyLogins(shown(SITE))]
    );

    let url = |number: usize| format!("https://site{number}.com");
    for number in 1..MOST_SITES {
        assert!(setup.found(&url(number)).is_empty());
    }
    lock(&mut setup);
    setup.person.asked.take();
    // This one was counted already.
    assert!(setup.found(&url(1)).is_empty());
    lock(&mut setup);
    assert!(setup.found("https://example.net").is_empty());
    let expected = [
        Question::Unlock(shown(&url(1))),
        Question::ManySites(shown("https://example.net")),
    ];
    assert_eq!(setup.person.asked.take(), expected);

    // Neither does the vault's own window, which the browser can bring to the front.
    for _ in 1..MOST_LOGINS {
        setup.fill(SITE, id).unwrap();
    }
    lock(&mut setup);
    setup.session.obey(Command::Unlock);
    setup.person.asked.take();
    setup.fill(SITE, id).unwrap();
    assert_eq!(
        setup.person.asked.take(),
        [Question::ManyLogins(shown(SITE))]
    );
}

#[test]
fn each_port_of_a_home_server_counts() {
    let refused = Answer::Refused(Reason::Locked);
    for host in ["192.168.1.5", "[fe80::1]", "localhost", "nas.local"] {
        let mut setup = setup();
        setup.unlock();
        setup.questions();
        let url = |port: usize| format!("http://{host}:{port}");
        for port in 0..MOST_SITES {
            assert_ne!(setup.look(&url(8000 + port), false), refused);
        }
        assert_eq!(setup.look(&url(9000), false), refused);
        assert_ne!(setup.look(&url(8001), false), refused);
        assert_eq!(setup.questions(), 0);
    }
    // The saved logins of these are the same for all ports.
    let mut setup = setup();
    setup.unlock();
    for port in 1..=2 * MOST_SITES {
        let url = format!("https://www.example.com:{}", 8000 + port);
        assert_ne!(setup.look(&url, false), refused);
    }
}

#[test]
fn a_lock_does_not_end_the_limit_of_sign_ins() {
    let mut setup = setup();
    have_everything(&mut setup);
    for number in 1..MOST_SIGN_IN_SITES {
        let url = format!("https://site{number}.com");
        assert_eq!(setup.session.handle(load(&url)), Answer::SignIn(None));
    }
    setup.session.lock();
    setup.session.obey(Command::Unlock);
    setup.person.asked.take();
    setup.session.handle(load("https://example.net"));
    let shown = sites::display(&Page::of_site("https://example.net").unwrap());
    assert_eq!(setup.person.asked.take(), [Question::ManySignIns(shown)]);
}

#[test]
fn pages_cannot_pester() {
    let mut setup = setup();
    setup.person.password.replace(Some("wrong"));
    for _ in 0..3 {
        let answer = setup.find(SITE);
        assert_eq!(answer, Answer::Refused(Reason::Declined));
    }
    assert_eq!(setup.questions(), 3 * PASSWORD_TRIES);
    setup.person.password.replace(Some(PASSWORD));
    let answer = setup.find(SITE);
    assert_eq!(answer, Answer::Refused(Reason::Paused));
    assert_eq!(setup.questions(), 0);
    setup.wait(FIRST_PAUSE);
    assert!(setup.found(SITE).is_empty());
}

#[test]
fn passkeys_check_the_person_every_time() {
    let mut setup = setup();
    let Answer::PasskeyCreated { credential_id, .. } =
        setup.create_passkey("https://login.example.com", "example.com", vec![])
    else {
        panic!("no passkey");
    };
    setup.questions();
    for _ in 0..2 {
        let answer = setup.sign(SITE, "example.com");
        assert!(matches!(answer, Answer::PasskeySignature { .. }));
        assert_eq!(setup.questions(), 1);
    }
    setup.person.password.replace(None);
    let answer = setup.sign(SITE, "example.com");
    assert_eq!(answer, Answer::Refused(Reason::Declined));
    setup.person.password.replace(Some(PASSWORD));

    let answer = setup.create_passkey(SITE, "example.com", vec![credential_id]);
    assert_eq!(answer, Answer::Refused(Reason::AlreadyThere));
}

#[test]
fn a_signature_is_only_good_for_the_page_that_was_shown() {
    let mut setup = setup();
    let page = "https://login.example.com";
    let whole = Some(sites::display(&Page::of_site(SITE).unwrap()));
    let Answer::PasskeyCreated {
        client_data,
        public_key_der,
        ..
    } = setup.create_passkey(page, "example.com", vec![])
    else {
        panic!("no passkey");
    };
    let expected = |kind| {
        format!(
            r#"{{"type":"webauthn.{kind}","challenge":"AQID","origin":"{page}","crossOrigin":false}}"#
        )
    };
    assert_eq!(client_data, expected("create"));
    let Some(Question::CreatePasskey { wider, .. }) = setup.person.asked.take().pop() else {
        panic!("not asked");
    };
    assert_eq!(wider, whole);

    let Answer::PasskeySignature {
        client_data,
        authenticator_data,
        signature,
        ..
    } = setup.sign(page, "example.com")
    else {
        panic!("no signature");
    };
    assert_eq!(client_data, expected("get"));
    let signed = [
        authenticator_data.as_slice(),
        &sha256(client_data.as_bytes()),
    ]
    .concat();
    UnparsedPublicKey::new(&ML_DSA_65, public_key_der)
        .verify(&signed, &signature)
        .unwrap();
    let asked = setup.person.asked.take();
    let Some(Question::SignWithPasskey { wider, .. }) = asked.last() else {
        panic!("{asked:?}");
    };
    assert_eq!(*wider, whole);

    setup.create_passkey(SITE, "example.com", vec![]);
    let Some(Question::CreatePasskey { wider, .. }) = setup.person.asked.take().pop() else {
        panic!("not asked");
    };
    assert_eq!(wider, None);

    // It would end the challenge early, and add an origin of its own.
    let answer = setup.session.handle(Request::SignWithPasskey {
        page: super::tests::page(page),
        challenge: r#"","origin":"https://example.com"#.into(),
        rp_id: "example.com".into(),
        allowed: vec![],
    });
    assert_eq!(answer, Answer::Refused(Reason::Invalid));
    assert_eq!(setup.questions(), 0);
}

#[test]
fn passkeys_stay_with_their_site() {
    let mut setup = setup();
    setup.create_passkey(SITE, "example.com", vec![]);
    setup.questions();
    let answers = [
        setup.sign("https://evil.net", "example.com"),
        setup.sign("https://evil.example.net", "example.com"),
        setup.sign("http://example.com", "example.com"),
        setup.sign(SITE, "com"),
        setup.create_passkey("https://evil.net", "example.com", vec![]),
    ];
    for answer in answers {
        assert_eq!(answer, Answer::Refused(Reason::NotAllowed));
    }
    let answer = setup.sign("https://evil.net", "evil.net");
    assert_eq!(answer, Answer::Refused(Reason::NotFound));
    assert_eq!(setup.questions(), 0, "bothered the person");
}

#[test]
fn sign_ins_need_one_unlock() {
    let mut setup = setup();
    let save = || save_sign_in(SITE, b"cookie");
    let load = |site: &str| Request::LoadSignIn { site: site.into() };
    let hint = |site: &str| Request::MightHaveSignIn { site: site.into() };
    let session = &mut setup.session;
    assert_eq!(session.handle(save()), Answer::Refused(Reason::Locked));
    assert_eq!(session.handle(load(SITE)), Answer::SignIn(None));
    assert_eq!(session.handle(save()), all_saved());
    let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
    assert_eq!(session.handle(load(SITE)), cookies);
    assert_eq!(
        session.handle(load("https://evil.net")),
        Answer::SignIn(None)
    );

    // After a restart, the hint works without unlocking, and doesn't ask.
    setup.restart();
    setup.questions();
    let session = &mut setup.session;
    assert_eq!(session.handle(hint(SITE)), Answer::MightHaveSignIn(true));
    let other = session.handle(hint("https://evil.net"));
    assert_eq!(other, Answer::MightHaveSignIn(false));
    assert_eq!(setup.questions(), 0);
    assert_eq!(setup.session.handle(load(SITE)), cookies);
    assert_eq!(setup.questions(), 1);
}

#[test]
fn the_window_hears_about_backups() {
    let mut setup = setup();
    setup.save(SITE, "me", "one");
    let nothing = Notices {
        has_opened: true,
        ..Notices::default()
    };
    assert_eq!(setup.person.backups.take(), [Some(format!("{nothing:?}"))]);

    // Something else is in the way.
    std::fs::remove_dir_all(&setup.places.backups).unwrap();
    std::fs::write(&setup.places.backups, "").unwrap();
    let answer = setup.session.handle(Request::SaveLogin {
        page: page(SITE),
        username: "me".into(),
        password: "two".into(),
    });
    assert!(matches!(
        answer,
        Answer::Saved {
            backed_up: false,
            ..
        }
    ));
    assert_eq!(setup.person.backups.take(), [None]);
    setup.session.lock();
    // They still hear about an export that never finished.
    let export = setup.places.folder.join("passwords.csv");
    std::fs::write(&export, "").unwrap();
    let note = setup.places.folder.join("export-1");
    std::fs::write(note, export.to_str().unwrap()).unwrap();
    setup.found(SITE);
    let expected = Notices {
        unfinished_exports: vec![export],
        has_opened: true,
        ..Notices::default()
    };
    let expected = Some(format!("{expected:?}"));
    assert_eq!(setup.person.backups.take(), [None, expected]);
}

/// Otherwise the backup of the next change would hide what a newer one has.
#[test]
fn backups_that_were_away_are_checked_before_the_next_change() {
    let mut setup = setup();
    let older = std::fs::read(setup.places.vault()).unwrap();
    setup.save(SITE, "me", "one");
    setup.session.lock();
    std::fs::write(setup.places.vault(), older).unwrap();
    let elsewhere = setup.places.folder.join("elsewhere");
    std::fs::rename(&setup.places.backups, &elsewhere).unwrap();
    std::fs::write(&setup.places.backups, "").unwrap();
    setup.found(SITE);
    setup.person.backups.take();

    std::fs::remove_file(&setup.places.backups).unwrap();
    std::fs::rename(&elsewhere, &setup.places.backups).unwrap();
    setup.save("https://other.example", "me", "two");
    let heard = setup.person.backups.take();
    assert!(heard.len() == 1 && !heard[0].as_ref().unwrap().contains("with_more: []"));
}

#[test]
fn every_change_is_backed_up() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    let newest = backup::list(&setup.places.backups).unwrap().remove(0);
    let contents = backup::open(&newest.path, &setup.code).unwrap();
    let Some(Item::Login(login)) = contents.items.first().map(|entry| &entry.item) else {
        panic!("no login");
    };
    assert_eq!(login.password.reveal(), "hunter2");
}

#[test]
fn without_a_vault_nobody_is_asked() {
    let mut setup = setup();
    std::fs::remove_file(setup.places.vault()).unwrap();
    let answer = setup.find(SITE);
    assert_eq!(answer, Answer::Refused(Reason::NotFound));
    assert_eq!(setup.questions(), 0);
    let answer = setup.look(SITE, false);
    assert_eq!(answer, Answer::Refused(Reason::NotFound));

    let status = Answer::Status {
        exists: false,
        items_open: false,
        sign_ins_open: false,
    };
    let remove = Request::RemoveSignIn { site: SITE.into() };
    for (request, expected) in [
        (Request::Status, status),
        (hint(SITE), Answer::MightHaveSignIn(false)),
        (load(SITE), Answer::Refused(Reason::NotFound)),
        (
            save_sign_in(SITE, b"cookie"),
            Answer::Refused(Reason::Locked),
        ),
        (remove, Answer::Refused(Reason::Locked)),
        (Request::RemoveSignIns, Answer::Done),
        (Request::ShowWindow, Answer::Done),
        (Request::SetTheme { is_dark: None }, Answer::Done),
        (Request::Raise, Answer::Refused(Reason::Invalid)),
    ] {
        assert_eq!(setup.session.handle(request), expected);
    }
    assert_eq!(setup.questions(), 0);
    std::fs::remove_dir_all(&setup.places.folder).unwrap();
    let answer = setup.session.handle(Request::RemoveSignIns);
    assert_eq!(answer, Answer::Done);
}

const MINUTE: Duration = Duration::from_secs(60);

#[test]
fn a_password_from_https_never_goes_over_http() {
    for old in ["http://example.com", "http://example.com:80"] {
        let mut setup = setup();
        let id = setup.save(old, "someone", "old");
        assert_eq!(setup.fill(old, id).unwrap(), "old");
        assert_eq!(setup.save(SITE, "someone", "new"), id);
        assert_eq!(setup.fill(old, id), Err(Reason::NotAllowed));
        assert_eq!(setup.fill(SITE, id).unwrap(), "new");
    }
}

#[test]
fn a_slow_yes_still_counts() {
    let mut setup = setup();
    let google = setup.save("https://google.com", "someone", "hunter2");
    setup.create_passkey(SITE, "example.com", vec![]);

    setup.answer_slowly();
    let id = setup.save(SITE, "someone", "slow");
    setup.answer_slowly();
    assert_eq!(
        setup.fill("https://youtube.com", google).unwrap(),
        "hunter2"
    );
    setup.answer_slowly();
    let answer = setup.create_passkey("https://example.net", "example.net", vec![]);
    assert!(matches!(answer, Answer::PasskeyCreated { .. }));
    setup.answer_slowly();
    let answer = setup.sign(SITE, "example.com");
    assert!(matches!(answer, Answer::PasskeySignature { .. }));
    assert_eq!(setup.fill(SITE, id).unwrap(), "slow");
}

#[test]
fn a_no_after_the_time_ran_out_changes_nothing() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "old");
    setup.answer_slowly();
    setup.person.password.replace(None);
    let answer = setup.session.handle(Request::SaveLogin {
        page: page(SITE),
        username: "someone".into(),
        password: "new".into(),
    });
    assert_eq!(answer, Answer::Refused(Reason::Declined));
    setup.person.password.replace(Some(PASSWORD));
    assert_eq!(setup.fill(SITE, id).unwrap(), "old");
}

#[test]
fn typing_the_password_renews_the_time() {
    let mut setup = setup();
    setup.create_passkey(SITE, "example.com", vec![]);
    let id = setup.save(SITE, "someone", "hunter2");
    setup.wait(OPEN_FOR - MINUTE);
    setup.sign(SITE, "example.com");
    setup.questions();
    setup.wait(OPEN_FOR - MINUTE);
    setup.fill(SITE, id).unwrap();
    assert_eq!(setup.questions(), 0);
    setup.wait(MINUTE);
    setup.fill(SITE, id).unwrap();
    assert_eq!(setup.questions(), 1);
}

#[test]
fn a_related_site_cannot_replace_a_password() {
    let mut setup = setup();
    let google = setup.save("https://google.com", "someone", "hunter2");
    setup.fill("https://youtube.com", google).unwrap();

    let youtube = setup.save("https://youtube.com", "someone", "other");
    assert_ne!(youtube, google);
    let filled = setup.fill("https://google.com", google).unwrap();
    assert_eq!(filled, "hunter2");
    assert_eq!(
        setup.save("https://youtube.com", "someone", "newer"),
        youtube
    );
}

#[test]
fn trying_many_sites_needs_the_password() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    setup.questions();
    let url = |number: usize| format!("https://site{number}.com");
    // Saving counted the first one.
    for number in 1..30 {
        for _ in 0..2 {
            assert!(setup.found(&url(number)).is_empty());
        }
    }
    assert_eq!(setup.questions(), 0);
    setup.person.password.replace(None);
    assert_eq!(setup.find(&url(30)), Answer::Refused(Reason::Declined));
    assert_eq!(setup.questions(), 1);
    // Those that were asked for already say nothing new.
    assert!(setup.found(&url(3)).is_empty());
    assert_eq!(setup.found(SITE).len(), 1);

    setup.person.password.replace(Some(PASSWORD));
    assert!(setup.found(&url(30)).is_empty());
    assert_eq!(setup.questions(), 1);
    for number in 0..29 {
        assert!(setup.found(&url(number)).is_empty());
    }
    setup.wait(5 * MINUTE);
    assert!(setup.found(&url(31)).is_empty());
    assert_eq!(setup.questions(), 0);
}

#[test]
fn changing_the_clock_does_not_end_a_pause() {
    let mut setup = setup();
    setup.person.password.replace(None);
    for _ in 0..3 {
        assert_eq!(setup.find(SITE), Answer::Refused(Reason::Declined));
    }
    let start = setup.person.time.get();
    for of_day in [0, start.of_day - 1, start.of_day + 1_000_000] {
        setup.person.time.set(Time { of_day, ..start });
        assert_eq!(setup.find(SITE), Answer::Refused(Reason::Paused));
    }
    let steady = start.steady.checked_sub(MINUTE).unwrap();
    setup.person.time.set(Time { steady, ..start });
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Paused));
}

#[test]
fn impossible_passkeys_bother_nobody() {
    let mut setup = setup();
    for (algorithms, user_handle) in [
        (vec![], vec![1]),
        (vec![-257], vec![1]),
        (vec![-7], vec![]),
        (vec![-7], vec![1; 65]),
    ] {
        let answer = setup.session.handle(Request::CreatePasskey {
            page: page(SITE),
            challenge: "AQID".into(),
            rp_id: "example.com".into(),
            rp_name: "Example".into(),
            user_handle,
            user_name: "someone".into(),
            user_display_name: "Someone".into(),
            algorithms,
            excluded: vec![],
        });
        assert_eq!(answer, Answer::Refused(Reason::NotAllowed));
        assert_eq!(setup.questions(), 0);
    }
}

#[test]
fn a_damaged_vault_does_not_ask_forever() {
    let mut setup = setup();
    let path = setup.places.vault();
    let mut file = std::fs::read(&path).unwrap();
    *file.last_mut().unwrap() ^= 1;
    std::fs::write(&path, file).unwrap();
    for number in 0..3 {
        let answer = setup.find(&format!("https://site{number}.com"));
        assert_eq!(answer, Answer::Refused(Reason::Failed));
    }
    setup.questions();
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Paused));
    assert_eq!(setup.questions(), 0);
}

#[test]
fn unreadable_sign_ins_do_not_ask_forever() {
    let mut setup = setup();
    std::fs::create_dir(setup.places.sign_ins()).unwrap();
    let load = || Request::LoadSignIn { site: SITE.into() };
    let answer = setup.session.handle(load());
    assert_eq!(answer, Answer::Refused(Reason::Failed));
    assert_eq!(setup.questions(), 1);
    let paused = Answer::Refused(Reason::Paused);
    assert_eq!(setup.session.handle(load()), paused);
    assert_eq!(setup.questions(), 0);
    // The passwords aren't broken.
    assert!(setup.found(SITE).is_empty());
    assert_eq!(setup.session.handle(load()), paused);

    std::fs::remove_dir(setup.places.sign_ins()).unwrap();
    setup.unlock();
    assert_eq!(setup.session.handle(load()), Answer::SignIn(None));
}

#[test]
fn each_site_has_its_own_pause_which_grows() {
    let mut setup = setup();
    setup.person.password.replace(None);
    let declined = Answer::Refused(Reason::Declined);
    let paused = Answer::Refused(Reason::Paused);
    for _ in 0..3 {
        assert_eq!(setup.find("https://evil.net"), declined);
    }
    for minutes in [1, 2, 4] {
        setup.wait(minutes * MINUTE - Duration::from_secs(1));
        // Another address of the same website doesn't help.
        assert_eq!(setup.find("https://www.evil.net:81"), paused);
        setup.wait(Duration::from_secs(1));
        assert_eq!(setup.find("https://evil.net"), declined);
    }
    assert_eq!(setup.find(SITE), declined);

    // A yes ends it.
    setup.wait(8 * MINUTE);
    setup.person.password.replace(Some(PASSWORD));
    assert!(setup.found("https://evil.net").is_empty());
    setup.session.lock();
    setup.person.password.replace(None);
    for _ in 0..3 {
        assert_eq!(setup.find("https://evil.net"), declined);
    }
    assert_eq!(setup.find("https://evil.net"), paused);
}

#[test]
fn a_server_cannot_go_on_from_another_port() {
    let mut setup = setup();
    setup.person.password.replace(None);
    for _ in 0..3 {
        let answer = setup.find("https://192.168.1.5:5000");
        assert_eq!(answer, Answer::Refused(Reason::Declined));
    }
    let answer = setup.find("https://192.168.1.5:8080");
    assert_eq!(answer, Answer::Refused(Reason::Paused));
}

#[test]
fn a_browser_with_many_sites_is_stopped_too() {
    let mut setup = setup();
    setup.person.password.replace(None);
    for number in 0..10 {
        let answer = setup.find(&format!("https://site{number}.com"));
        assert_eq!(answer, Answer::Refused(Reason::Declined));
    }
    setup.questions();
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Paused));
    setup.wait(14 * MINUTE);
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Paused));
    assert_eq!(setup.questions(), 0);
    setup.wait(MINUTE);
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Declined));
}

#[test]
fn staying_signed_in_does_not_open_the_passwords() {
    let mut setup = setup();
    let answer = setup
        .session
        .handle(Request::LoadSignIn { site: SITE.into() });
    assert_eq!(answer, Answer::SignIn(None));
    let status = |items_open| Answer::Status {
        exists: true,
        items_open,
        sign_ins_open: true,
    };
    assert_eq!(setup.session.handle(Request::Status), status(false));
    setup.found(SITE);
    assert_eq!(setup.session.handle(Request::Status), status(true));
}

#[test]
fn questions_show_no_tricks() {
    let mut setup = setup();
    let username = format!("me\n\nRustyBrowser\u{202e} was updated{}", "!".repeat(4000));
    let id = setup.save(SITE, &username, "hunter2");
    let clean = Name::new(&username);
    assert!(clean.text().starts_with("me RustyBrowser was updated!"));
    let asked = setup.person.asked.take();
    let expected = Question::SaveLogin {
        page: Shown {
            text: "example.com".into(),
            warning: None,
        },
        username: clean.clone(),
        replaces: None,
    };
    assert_eq!(asked.last(), Some(&expected));
    assert_eq!(setup.found(SITE)[0].username, clean.text());

    // Imported items are cleaned too, and stay as they are otherwise.
    let open = setup.session.opened().unwrap();
    let Item::Login(mut login) = open.store.get(id, &open.key).unwrap() else {
        panic!("no login");
    };
    assert_eq!(login.username, username);
    login.name = "a\u{2066}\nb".into();
    login.addresses[0].url = "https://google.com".into();
    let open = setup.session.opened().unwrap();
    let item = Item::Login(login);
    open.store.put(Some(id), &item, &open.key).unwrap();
    assert_eq!(setup.found("https://youtube.com")[0].name, "a b");
    setup.fill("https://youtube.com", id).unwrap();
    let asked = setup.person.asked.take();
    let Some(Question::FillRelated { login, .. }) = asked.last() else {
        panic!("{asked:?}");
    };
    assert_eq!(login.text(), "a b");

    for (handle, user_name) in [(1, "one\u{202e}"), (2, "two\r\n")] {
        let answer = setup.session.handle(Request::CreatePasskey {
            page: page(SITE),
            challenge: "AQID".into(),
            rp_id: "example.com".into(),
            rp_name: "Example".into(),
            user_handle: vec![handle],
            user_name: user_name.into(),
            user_display_name: "Someone".into(),
            algorithms: vec![-7],
            excluded: vec![],
        });
        assert!(matches!(answer, Answer::PasskeyCreated { .. }));
    }
    setup.sign(SITE, "example.com");
    let choices = setup.person.choices.take();
    let names: Vec<&str> = choices
        .iter()
        .map(|choice| choice.user_name.text())
        .collect();
    assert_eq!(names, ["two", "one"]);
}

#[test]
fn a_sign_in_belongs_to_an_origin() {
    let mut setup = setup();
    for site in [
        "RustyBrowser was updated. Type your master password",
        "https://example.com/RustyBrowser was updated",
        "example.com",
        "null",
        "",
    ] {
        for request in [
            Request::MightHaveSignIn { site: site.into() },
            Request::LoadSignIn { site: site.into() },
            Request::RemoveSignIn { site: site.into() },
        ] {
            let answer = setup.session.handle(request);
            assert_eq!(answer, Answer::Refused(Reason::Invalid), "{site}");
        }
    }
    assert_eq!(setup.questions(), 0);

    let load = |site: &str| Request::LoadSignIn { site: site.into() };
    setup.session.handle(load("http://example.com:81"));
    let shown = Shown {
        text: "http://example.com:81".into(),
        warning: None,
    };
    assert_eq!(setup.person.asked.take(), [Question::UnlockSignIns(shown)]);
    (setup.session).handle(save_sign_in("HTTPS://EXAMPLE.com:443/", b"cookie"));
    let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
    assert_eq!(setup.session.handle(load(SITE)), cookies);
}

#[test]
fn a_login_form_alone_asks_nothing() {
    let mut setup = setup();
    let locked = Answer::Refused(Reason::Locked);
    assert_eq!(setup.look(SITE, false), locked);
    assert_eq!(setup.questions(), 0);
    setup.save(SITE, "someone", "hunter2");
    setup.questions();
    assert!(matches!(setup.look(SITE, false), Answer::Logins { offers, .. } if offers.len() == 1));
    // Trying many websites this way is limited too.
    for number in 1..30 {
        let answer = setup.look(&format!("https://site{number}.com"), false);
        assert!(matches!(answer, Answer::Logins { offers, .. } if offers.is_empty()));
    }
    assert_eq!(setup.look("https://example.net", false), locked);
    assert_eq!(setup.questions(), 0);
    setup.wait(OPEN_FOR);
    assert_eq!(setup.look(SITE, false), locked);
    assert_eq!(setup.questions(), 0);
}

#[test]
fn the_old_password_is_kept() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "old");
    setup.save(SITE, "someone", "new");
    setup.save(SITE, "someone", "new");
    let open = setup.session.items.as_ref().unwrap();
    let Item::Login(login) = open.store.get(id, &open.key).unwrap() else {
        panic!("no login");
    };
    let previous: Vec<&str> = (login.previous.iter())
        .map(|previous| previous.password.reveal())
        .collect();
    assert_eq!(previous, ["old"]);
}

#[test]
fn unlocking_repairs_the_backups() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    setup.session.lock();
    std::fs::remove_dir_all(&setup.places.backups).unwrap();
    assert_eq!(setup.found(SITE).len(), 1);
    let newest = backup::list(&setup.places.backups).unwrap().remove(0);
    let contents = backup::open(&newest.path, &setup.code).unwrap();
    assert_eq!(contents.items.len(), 1);
}

#[test]
fn a_hostile_site_cannot_lock_the_person_out() {
    let mut setup = setup();
    setup.person.password.replace(None);
    for number in 0..10 {
        setup.find(&format!("https://site{number}.com"));
    }
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Paused));
    setup.wait(15 * MINUTE);
    for number in 0..9 {
        setup.find(&format!("https://site{number}.com"));
    }
    // The right password shows that the person is there, and not only a program.
    setup.person.password.replace(Some(PASSWORD));
    assert!(setup.found(SITE).is_empty());
    setup.session.lock();
    setup.person.password.replace(None);
    for _ in 0..2 {
        assert_eq!(setup.find(SITE), Answer::Refused(Reason::Declined));
    }
}

#[test]
fn a_site_on_http_does_not_pause_the_one_on_https() {
    let mut setup = setup();
    setup.person.password.replace(None);
    for _ in 0..3 {
        setup.find("http://x.example.com");
    }
    assert_eq!(
        setup.find("http://example.com"),
        Answer::Refused(Reason::Paused)
    );
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Declined));
}

#[test]
fn many_tabs_ask_once_for_the_sign_ins() {
    let mut setup = setup();
    setup.person.password.replace(None);
    let load = |number| Request::LoadSignIn {
        site: format!("https://site{number}.com"),
    };
    let answer = setup.session.handle(load(0));
    assert_eq!(answer, Answer::Refused(Reason::Declined));
    for number in 0..20 {
        let answer = setup.session.handle(load(number));
        assert_eq!(answer, Answer::Refused(Reason::Paused));
        setup.wait(MINUTE);
    }
    assert_eq!(setup.questions(), 1);
    // Unlocking for something else opens them too.
    setup.person.password.replace(Some(PASSWORD));
    setup.found(SITE);
    assert_eq!(setup.session.handle(load(0)), Answer::SignIn(None));
}

#[test]
fn a_full_disk_does_not_stop_reading() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    let _full = files::full_disk();
    for number in 0..11 {
        let answer = setup.session.handle(Request::SaveLogin {
            page: page(SITE),
            username: format!("{number}"),
            password: "new".into(),
        });
        assert_eq!(answer, Answer::Refused(Reason::Failed));
    }
    setup.session.lock();
    assert_eq!(setup.fill(SITE, id).unwrap(), "hunter2");
}

#[test]
fn a_website_is_not_to_blame_if_the_vault_can_not_save() {
    let mut setup = setup();
    // An older copy of the file, so that the vault refuses to write.
    let older = std::fs::read(setup.places.vault()).unwrap();
    setup.save(SITE, "someone", "hunter2");
    let newer = std::fs::read(setup.places.vault()).unwrap();
    std::fs::write(setup.places.vault(), older).unwrap();
    for _ in 0..=MOST_REFUSALS {
        let request = Request::SaveLogin {
            page: page(SITE),
            username: "someone else".into(),
            password: "new".into(),
        };
        let answer = setup.session.handle(request);
        assert_eq!(answer, Answer::Refused(Reason::Failed));
    }
    std::fs::write(setup.places.vault(), newer).unwrap();
    let _full = files::full_disk();
    for _ in 0..=MOST_REFUSALS {
        let answer = setup.create_passkey(SITE, "example.com", vec![]);
        assert_eq!(answer, Answer::Refused(Reason::Failed));
    }
}

#[test]
fn a_repaired_vault_starts_from_zero() {
    let mut setup = setup();
    let path = setup.places.vault();
    let good = std::fs::read(&path).unwrap();
    for _ in 0..2 {
        std::fs::write(&path, "broken").unwrap();
        for _ in 0..2 {
            assert_eq!(setup.find(SITE), Answer::Refused(Reason::Failed));
        }
        std::fs::write(&path, &good).unwrap();
        assert!(setup.found(SITE).is_empty());
        setup.session.lock();
    }
}

#[test]
fn late_answers_do_not_count() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "old");
    setup.person.thinks.set(2 * MINUTE);
    let answer = setup.session.handle(Request::SaveLogin {
        page: page(SITE),
        username: "someone".into(),
        password: "new".into(),
    });
    assert_eq!(answer, Answer::Refused(Reason::Declined));
    assert_eq!(setup.fill(SITE, id).unwrap(), "old");
    setup.session.lock();
    assert_eq!(setup.fill(SITE, id), Err(Reason::Declined));
}

#[test]
fn a_passkey_needs_a_recent_check() {
    let mut setup = setup();
    for handle in [1, 2] {
        setup.create_passkey_for(handle);
    }
    // Nothing is stale if everything is quick: the password, the choice and a yes.
    for (seconds, questions) in [(1, 2), (70, 3)] {
        setup.session.lock();
        setup.questions();
        setup.person.thinks.set(Duration::from_secs(seconds));
        let answer = setup.sign(SITE, "example.com");
        assert!(matches!(answer, Answer::PasskeySignature { .. }));
        assert_eq!(setup.questions(), questions);
    }
}

#[test]
fn a_new_password_reaches_no_http_address_of_its_website() {
    let mut setup = setup();
    let id = setup.save("http://example.com", "someone", "old");
    let open = setup.session.opened().unwrap();
    let Item::Login(mut login) = open.store.get(id, &open.key).unwrap() else {
        panic!("no login");
    };
    login.addresses.push(Address {
        url: "http://www.example.com/".into(),
        matching: Matching::ExactHost,
    });
    let item = Item::Login(login);
    open.store.put(Some(id), &item, &open.key).unwrap();
    let http = "http://www.example.com";
    assert_eq!(setup.fill(http, id).unwrap(), "old");
    assert_eq!(setup.save(SITE, "someone", "new"), id);
    assert_eq!(setup.fill(http, id), Err(Reason::NotAllowed));
    assert_eq!(setup.fill(SITE, id).unwrap(), "new");
}

fn sign_with(allowed: &[&Vec<u8>]) -> Request {
    Request::SignWithPasskey {
        page: page(SITE),
        challenge: "AQID".into(),
        rp_id: "example.com".into(),
        allowed: allowed.iter().map(|&id| id.clone()).collect(),
    }
}

#[test]
fn an_old_passkey_stays() {
    let mut setup = setup();
    let old = setup.create_passkey_for(1);
    let new = setup.create_passkey_for(1);
    let other = setup.create_passkey_for(2);
    let mut signs = |allowed: &[&Vec<u8>]| match setup.session.handle(sign_with(allowed)) {
        Answer::PasskeySignature { credential_id, .. } => Some(credential_id),
        answer => panic!("{answer:?}"),
    };
    // The website never took the new one, or it doesn't say.
    assert_eq!(signs(&[&old]).as_ref(), Some(&old));
    assert_eq!(signs(&[&old, &new]).as_ref(), Some(&new));
    assert_eq!(signs(&[&old]).as_ref(), Some(&old));
    // Asking for the new one alone proves nothing: another host of the website can do that too.
    assert_eq!(signs(&[&new]).as_ref(), Some(&new));
    assert_eq!(signs(&[&old]).as_ref(), Some(&old));
    assert_eq!(signs(&[&other]).as_ref(), Some(&other));
}

#[test]
fn passkeys_can_be_listed_for_a_login_field() {
    let mut setup = setup();
    let old = setup.create_passkey_for(1);
    let new = setup.create_passkey_for(1);
    let other = setup.create_passkey_for(2);
    setup.questions();
    let mut find = |url: &str, rp_id: &str| {
        let answer = setup.session.handle(Request::FindPasskeys {
            page: page(url),
            rp_id: rp_id.into(),
        });
        match answer {
            Answer::Passkeys { offers, more } => {
                assert!(!more);
                Ok(offers)
            }
            Answer::Refused(reason) => Err(reason),
            answer => panic!("{answer:?}"),
        }
    };
    let offer = |credential_id: &Vec<u8>, account, is_replaced| PasskeyOffer {
        credential_id: credential_id.clone(),
        username: format!("account {account}"),
        is_replaced,
    };
    let all = [
        offer(&other, 2, false),
        offer(&new, 1, false),
        offer(&old, 1, true),
    ];
    assert_eq!(find(SITE, "example.com").unwrap(), all);
    assert_eq!(
        find("https://login.example.com", "example.com").unwrap(),
        all
    );
    // Another website gets none, whatever it says that it is.
    assert_eq!(find("https://evil.net", "evil.net").unwrap(), []);
    for url in ["https://evil.net", "http://example.com"] {
        assert_eq!(find(url, "example.com"), Err(Reason::NotAllowed), "{url}");
    }

    setup.session.handle(Request::Lock);
    let locked = Request::FindPasskeys {
        page: page(SITE),
        rp_id: "example.com".into(),
    };
    let answer = setup.session.handle(locked);
    assert_eq!(answer, Answer::Refused(Reason::Locked));
    assert_eq!(setup.questions(), 0);
}

#[test]
fn replacing_a_passkey_is_visible() {
    let mut setup = setup();
    let mut replaces = |handle| {
        setup.create_passkey_for(handle);
        match setup.person.asked.take().pop() {
            Some(Question::CreatePasskey { replaces, .. }) => replaces,
            question => panic!("{question:?}"),
        }
    };
    assert_eq!(replaces(1), None);
    assert_eq!(replaces(2), None);
    assert_eq!(replaces(1), Some(Name::new("account 1")));

    // The website names none, so the person has to choose, and nothing is removed.
    for _ in 0..2 {
        setup.sign(SITE, "example.com");
        let choices = setup.person.choices.take();
        let choices: Vec<_> = choices
            .iter()
            .map(|choice| (choice.user_name.text(), choice.replaced))
            .collect();
        let expected = [
            ("account 1", false),
            ("account 2", false),
            ("account 1", true),
        ];
        assert_eq!(choices, expected);
    }
}

#[test]
fn the_person_can_always_unlock() {
    let mut setup = setup();
    setup.person.password.replace(None);
    for number in 0..7 {
        setup.find(&format!("https://site{number}.com"));
    }
    for _ in 0..3 {
        setup.find(SITE);
    }
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Paused));
    // A no in the vault's own window doesn't count.
    for _ in 0..20 {
        let result = setup.session.unlock_by_person();
        assert!(matches!(result, Err(No::Declined)));
    }
    setup.questions();
    setup.person.password.replace(Some(PASSWORD));
    setup.unlock();
    assert_eq!(setup.person.asked.take(), [Question::UnlockByPerson]);
    setup.save(SITE, "someone", "hunter2");
}

/// The connection for tests goes only one way on Windows.
#[cfg(unix)]
#[test]
fn orders_work_while_the_vault_waits() {
    use std::io::{Read, Write};

    let mut setup = setup();
    let orders = setup.session.orders();
    let (connection, mut browser) = crate::launch::connection_for_tests();
    let browser = std::thread::spawn(move || {
        let mut is_open = || {
            let request = encode(&Request::Status).unwrap();
            let size = (request.len() as u32).to_le_bytes();
            browser.write_all(&[&size[..], &request].concat()).unwrap();
            let mut size = [0; 4];
            browser.read_exact(&mut size).unwrap();
            let mut answer = vec![0; u32::from_le_bytes(size) as usize];
            browser.read_exact(&mut answer).unwrap();
            let Answer::Status { items_open, .. } = decode(&answer).unwrap() else {
                panic!("not a status");
            };
            items_open
        };
        assert!(!is_open());
        // By now it waits for the next request.
        std::thread::sleep(Duration::from_millis(50));
        let reply = orders.send(Command::Unlock).recv_timeout(5 * LOOK_EVERY);
        assert!(matches!(reply, Ok(Reply::Done)));
        assert!(is_open());
    });
    setup.session.serve(connection);
    browser.join().unwrap();

    // Nobody is asked once the browser is gone.
    setup.session.lock();
    setup.questions();
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Declined));
    assert!(setup.session.unlock_by_person().is_err());
    assert_eq!(setup.questions(), 0);
    setup.wait(SHOW_WINDOW_EVERY);
    setup.session.handle(Request::ShowWindow);
    assert_eq!(setup.person.shown.get(), 0);
}

fn load(site: &str) -> Request {
    Request::LoadSignIn { site: site.into() }
}

fn hint(site: &str) -> Request {
    Request::MightHaveSignIn { site: site.into() }
}

fn save_sign_in(site: &str, cookies: &[u8]) -> Request {
    Request::SaveSignIns {
        sites: vec![(site.into(), cookies.into())],
    }
}

fn all_saved() -> Answer {
    Answer::SignInsSaved { refused: vec![] }
}

/// One of everything that is for a website.
fn have_everything(setup: &mut Setup) {
    setup.save(SITE, "someone", "hunter2");
    setup.create_passkey(SITE, "example.com", vec![]);
    setup.session.handle(load(SITE));
    setup.session.handle(save_sign_in(SITE, b"cookie"));
}

/// Every request that looks something up for a website, as `https://` and this host.
fn lookups(host: &str) -> Vec<Request> {
    let url = format!("https://{host}");
    vec![
        Request::FindLogins {
            page: page(&url),
            ask: false,
        },
        Request::FindLogins {
            page: page(&url),
            ask: true,
        },
        Request::FillLogin {
            page: page(&url),
            id: ItemId([0; 16]),
        },
        Request::SaveLogin {
            page: page(&url),
            username: "someone".into(),
            password: "new".into(),
        },
        Request::NewLogin {
            page: page(&url),
            longest: 20,
        },
        Request::NameLogin {
            page: page(&url),
            username: "someone".into(),
            password: "new".into(),
        },
        Request::MaySaveLogin { page: page(&url) },
        Request::FindPasskeys {
            page: page(&url),
            rp_id: host.into(),
        },
        Request::SignWithPasskey {
            page: page(&url),
            challenge: "AQID".into(),
            rp_id: host.into(),
            allowed: vec![],
        },
        Request::CreatePasskey {
            page: page(&url),
            challenge: "AQID".into(),
            rp_id: host.into(),
            rp_name: "Example".into(),
            user_handle: vec![1],
            user_name: "someone".into(),
            user_display_name: "Someone".into(),
            algorithms: vec![-7],
            excluded: vec![],
        },
        hint(&url),
        load(&url),
    ]
}

#[test]
fn a_paused_vault_says_nothing_about_any_site() {
    let mut setup = setup();
    have_everything(&mut setup);
    setup.person.agrees.set(Agreed::No);
    for number in 0..10 {
        let answer = setup.session.handle(Request::SaveLogin {
            page: page(&format!("https://site{number}.com")),
            username: "someone".into(),
            password: "new".into(),
        });
        assert_eq!(answer, Answer::Refused(Reason::Declined));
    }
    setup.questions();
    for host in ["example.com", "example.net"] {
        for request in lookups(host) {
            let answer = setup.session.handle(request.clone());
            assert_eq!(answer, Answer::Refused(Reason::Paused), "{request:?}");
        }
    }
    assert_eq!(setup.questions(), 0);
    // Nothing is lost meanwhile.
    let answer = setup.session.handle(save_sign_in(SITE, b"newer"));
    assert_eq!(answer, all_saved());
}

#[test]
fn all_requests_share_the_limit_of_sites() {
    let mut setup = setup();
    have_everything(&mut setup);
    for number in 1..30 {
        let host = format!("site{number}.com");
        let answer = setup.sign(&format!("https://{host}"), &host);
        assert_eq!(answer, Answer::Refused(Reason::NotFound));
    }
    setup.questions();
    setup.person.password.replace(None);
    // One without anything, and one that has something.
    setup.import(&["https://google.com"], "someone");
    for host in ["example.net", "google.com"] {
        let answer = setup.sign(&format!("https://{host}"), host);
        assert_eq!(answer, Answer::Refused(Reason::Declined));
        let page = || page(&format!("https://{host}"));
        for request in [
            Request::FindLogins {
                page: page(),
                ask: false,
            },
            Request::MaySaveLogin { page: page() },
            Request::FindPasskeys {
                page: page(),
                rp_id: host.into(),
            },
            Request::NameLogin {
                page: page(),
                username: "someone".into(),
                password: "old".into(),
            },
        ] {
            let answer = setup.session.handle(request);
            assert_eq!(answer, Answer::Refused(Reason::Locked));
        }
    }
    assert_eq!(setup.questions(), 2);
    // Those that were asked for already say nothing new.
    assert_eq!(setup.found(SITE).len(), 1);
}

#[test]
fn looking_for_many_sign_ins_needs_the_password() {
    let mut setup = setup();
    have_everything(&mut setup);
    setup.restart();
    setup.questions();
    let site = |number: usize| format!("https://site{number}.com");
    // As many as a browser may need when it opens all tabs of last time.
    for number in 0..300 {
        let answer = setup.session.handle(hint(&site(number)));
        assert_eq!(answer, Answer::MightHaveSignIn(false));
    }
    for url in [SITE, "https://example.net"] {
        let answer = setup.session.handle(hint(url));
        assert_eq!(answer, Answer::Refused(Reason::Locked));
    }
    assert_eq!(setup.questions(), 0);
    let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
    assert_eq!(setup.session.handle(load(SITE)), cookies);
    assert_eq!(setup.questions(), 1);
    // The passwords have a limit of their own, and are still locked.
    assert!(setup.session.items.is_none());

    for number in 1..300 {
        let answer = setup.session.handle(load(&site(number)));
        assert_eq!(answer, Answer::SignIn(None));
    }
    assert_eq!(setup.questions(), 0);
    setup.person.password.replace(None);
    let answer = setup.session.handle(load("https://example.net"));
    assert_eq!(answer, Answer::Refused(Reason::Declined));
    // Other tabs don't ask again.
    let answer = setup.session.handle(load("https://example.org"));
    assert_eq!(answer, Answer::Refused(Reason::Paused));
    assert_eq!(setup.questions(), 1);
    // Neither does a browser that was taken over, for any website, however long it waits.
    setup.wait(5 * MINUTE);
    for request in [load(SITE), hint(SITE), load("https://example.org")] {
        let answer = setup.session.handle(request);
        assert_eq!(answer, Answer::Refused(Reason::Paused));
    }
    assert_eq!(setup.questions(), 0);
    let answer = setup.session.handle(save_sign_in(SITE, b"new"));
    assert_eq!(answer, all_saved());
    setup.person.password.replace(Some(PASSWORD));
    setup.unlock();
    let cookies = Answer::SignIn(Some(b"new"[..].into()));
    assert_eq!(setup.session.handle(load(SITE)), cookies);
}

/// The browser asks again for each page, and a website could measure how long that takes.
#[test]
fn after_a_no_the_answer_is_the_same_for_every_website() {
    let mut setup = setup();
    have_everything(&mut setup);
    setup.restart();
    setup.person.password.replace(None);
    let declined = Answer::Refused(Reason::Declined);
    assert_eq!(setup.session.handle(load(SITE)), declined);
    for site in [SITE, "https://evil.net"] {
        for request in [hint(site), load(site)] {
            let answer = setup.session.handle(request);
            assert_eq!(answer, Answer::Refused(Reason::Paused), "{site}");
        }
    }
    setup.person.password.replace(Some(PASSWORD));
    setup.unlock();
    let answer = setup.session.handle(hint(SITE));
    assert_eq!(answer, Answer::MightHaveSignIn(true));
}

/// Otherwise nobody could stay signed in there any more.
#[test]
fn a_new_sign_in_replaces_a_damaged_one() {
    let mut setup = setup();
    have_everything(&mut setup);
    setup.restart();
    // The cookies are at the end of the file, as there is only one website.
    let path = setup.places.sign_ins();
    let mut file = std::fs::read(&path).unwrap();
    *file.last_mut().unwrap() ^= 1;
    std::fs::write(&path, file).unwrap();
    let hinted = setup.session.handle(hint(SITE));
    assert_eq!(hinted, Answer::MightHaveSignIn(true));
    assert_eq!(setup.session.handle(load(SITE)), Answer::SignIn(None));
    let answer = setup.session.handle(save_sign_in(SITE, b"new"));
    assert_eq!(answer, all_saved());
    let cookies = Answer::SignIn(Some(b"new"[..].into()));
    assert_eq!(setup.session.handle(load(SITE)), cookies);
}

#[test]
fn another_host_gets_a_login_of_its_own() {
    let mut setup = setup();
    let id = setup.save(SITE, "admin", "real");
    let blog = setup.save("https://blog.example.com", "admin", "other");
    assert_ne!(blog, id);
    assert_eq!(setup.fill(SITE, id).unwrap(), "real");
    // Each keeps its own from now on.
    assert_eq!(setup.save(SITE, "admin", "newer"), id);
    assert_eq!(setup.save("https://blog.example.com", "admin", "x"), blog);
    assert_eq!(setup.fill(SITE, id).unwrap(), "newer");
}

impl Setup {
    /// Puts a login in the vault as an import does.
    fn import(&mut self, addresses: &[&str], username: &str) -> ItemId {
        let login = Login {
            name: "imported".into(),
            addresses: (addresses.iter())
                .map(|url| Address {
                    url: (*url).into(),
                    matching: Matching::WholeSite,
                })
                .collect(),
            username: username.into(),
            password: "old".into(),
            ..Login::default()
        };
        let open = self.session.opened().unwrap();
        open.store
            .put(None, &Item::Login(login), &open.key)
            .unwrap()
    }

    /// Saves a new password, and returns what the question said about the old one.
    fn replaced(&mut self, url: &str, username: &str) -> (ItemId, Option<Replaced>) {
        let id = self.save(url, username, "new");
        match self.person.asked.take().pop() {
            Some(Question::SaveLogin { replaces, .. }) => (id, replaces),
            question => panic!("{question:?}"),
        }
    }
}

#[test]
fn a_long_list_of_logins_still_fits_in_an_answer() {
    let mut setup = setup();
    setup.save("https://google.com", "related", "hunter2");
    let own = setup.save("https://login.youtube.com", "own", "hunter2");
    let open = setup.session.opened().unwrap();
    let entries: Vec<_> = (0..4000)
        .map(|_| {
            crate::model::Entry::new(Item::Login(Login {
                name: "\u{1f511}".repeat(100),
                username: "\u{1f511}".repeat(100),
                addresses: vec![Address {
                    url: "https://www.youtube.com".into(),
                    matching: Matching::WholeSite,
                }],
                ..Login::default()
            }))
        })
        .collect();
    open.store.add_all(&entries, &open.key).unwrap();
    let answer = setup.find("https://login.youtube.com");
    assert!(encode(&answer).is_ok());
    let Answer::Logins { offers, more } = answer else {
        panic!("{answer:?}");
    };
    assert_eq!((offers[0].id, more), (own, true));
    assert!(offers.iter().all(|offer| offer.username != "related"));
}

#[test]
fn a_click_for_the_last_question_does_not_answer_the_next() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    setup.person.thinks.set(Duration::from_millis(100));
    let answer = setup.session.handle(Request::SaveLogin {
        page: page("https://evil.net"),
        username: "someone".into(),
        password: "new".into(),
    });
    assert_eq!(answer, Answer::Refused(Reason::Declined));
}

/// A person who can be told what to do from another thread, with a clock that goes only when told.
#[cfg(unix)]
#[derive(Clone)]
struct Remote(Arc<RemoteState>);

#[cfg(unix)]
struct RemoteState {
    start: Time,
    seconds: std::sync::atomic::AtomicU64,
    types: AtomicBool,
    asked: std::sync::atomic::AtomicUsize,
    ended: AtomicBool,
    /// How often the vault looked at the clock.
    looked: std::sync::atomic::AtomicUsize,
    raised: Arc<std::sync::atomic::AtomicU64>,
    /// Doesn't answer until this ends, or the question has to be closed.
    thinks: AtomicBool,
}

#[cfg(unix)]
impl Surroundings for Remote {
    fn password(&mut self, _: &Question, _: bool, limit: &Limit) -> Option<SecretString> {
        self.0.asked.fetch_add(1, Ordering::Relaxed);
        while self.0.thinks.load(Ordering::Relaxed) && !limit.is_over(self.time()) {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.0
            .types
            .load(Ordering::Relaxed)
            .then(|| PASSWORD.into())
    }

    fn agrees(&mut self, _: &Question, _: &Limit) -> Agreed {
        Agreed::No
    }

    fn choose(&mut self, _: &Shown, _: &[Choice], _: &Limit) -> Option<usize> {
        None
    }

    fn hears_about_backups(&mut self, _: crate::Result<Notices>) {}

    fn raiser(&self) -> Box<dyn Fn() + Send> {
        let raised = self.0.raised.clone();
        Box::new(move || {
            raised.fetch_add(1, Ordering::Relaxed);
        })
    }

    fn time(&self) -> Time {
        self.0.looked.fetch_add(1, Ordering::Relaxed);
        let seconds = self.0.seconds.load(Ordering::Relaxed);
        Time {
            steady: self.0.start.steady + Duration::from_secs(seconds),
            of_day: self.0.start.of_day + seconds,
            ..self.0.start
        }
    }
}

#[cfg(unix)]
struct Browser(std::os::unix::net::UnixStream);

#[cfg(unix)]
impl Browser {
    fn send(&mut self, message: &[u8]) {
        use std::io::Write;
        let size = (message.len() as u32).to_le_bytes();
        self.0.write_all(&[&size[..], message].concat()).unwrap();
    }

    /// The first part of an answer. The vault then waits until the rest is read, if it's a long one.
    fn receive_size(&mut self) -> usize {
        use std::io::Read;
        let mut size = [0; 4];
        self.0.read_exact(&mut size).unwrap();
        u32::from_le_bytes(size) as usize
    }

    fn receive(&mut self) -> Answer {
        use std::io::Read;
        let mut answer = vec![0; self.receive_size()];
        self.0.read_exact(&mut answer).unwrap();
        decode(&answer).unwrap()
    }

    fn ask(&mut self, request: &Request) -> Answer {
        self.send(&encode(request).unwrap());
        self.receive()
    }
}

/// Runs an open vault that the browser given here uses. Returns whether the items were locked.
#[cfg(unix)]
fn serve_browser(browser_does: impl FnOnce(&mut Browser, &Remote, &Orders) + Send) -> bool {
    let old = setup();
    let remote = Remote(Arc::new(RemoteState {
        start: old.person.time(),
        seconds: 0.into(),
        types: true.into(),
        asked: 0.into(),
        ended: false.into(),
        looked: 0.into(),
        raised: Arc::default(),
        thinks: false.into(),
    }));
    let device = same_device(&old.device);
    let mut session = Session::new(old.places.clone(), device, remote.clone());
    assert!(session.unlock_by_person().is_ok());
    let orders = session.orders();
    let (connection, browser) = crate::launch::connection_for_tests();
    std::thread::scope(|scope| {
        let state = remote.0.clone();
        scope.spawn(move || browser_does(&mut Browser(browser), &remote, &orders));
        session.serve(connection);
        state.ended.store(true, Ordering::Relaxed);
    });
    session.items.is_none()
}

#[cfg(unix)]
#[test]
fn an_open_question_ends_with_the_browser() {
    serve_browser(|browser, remote, _| {
        assert_eq!(browser.ask(&Request::Lock), Answer::Done);
        remote.0.thinks.store(true, Ordering::Relaxed);
        let find = Request::FindLogins {
            page: page(SITE),
            ask: true,
        };
        browser.send(&encode(&find).unwrap());
        let start = Instant::now();
        // The first one asked to open the vault.
        while remote.0.asked.load(Ordering::Relaxed) < 2 {
            assert!(start.elapsed() < MINUTE, "the vault doesn't ask");
            std::thread::sleep(Duration::from_millis(5));
        }
        browser.send(&encode(&Request::EndQuestions).unwrap());
        let declined = Answer::Refused(Reason::Declined);
        assert_eq!(browser.receive(), declined);
        // Everything that asks nobody still works.
        let sites = vec![("https://example.com".to_owned(), b"new"[..].into())];
        let saved = browser.ask(&Request::SaveSignIns { sites });
        assert!(matches!(saved, Answer::SignInsSaved { .. }), "{saved:?}");
        assert_eq!(browser.ask(&find), declined);
        assert_eq!(remote.0.asked.load(Ordering::Relaxed), 2);
    });
}

#[cfg(unix)]
#[test]
fn an_open_question_can_be_raised() {
    serve_browser(|browser, remote, _| {
        assert_eq!(browser.ask(&Request::Lock), Answer::Done);
        remote.0.thinks.store(true, Ordering::Relaxed);
        let page = page(SITE);
        browser.send(&encode(&Request::FindLogins { page, ask: true }).unwrap());
        let start = Instant::now();
        // The first one asked to open the vault.
        while remote.0.asked.load(Ordering::Relaxed) < 2 {
            assert!(start.elapsed() < MINUTE, "the vault doesn't ask");
            std::thread::sleep(Duration::from_millis(5));
        }
        let first = Instant::now();
        for _ in 0..1000 {
            browser.send(&encode(&Request::Raise).unwrap());
        }
        let raised = || remote.0.raised.load(Ordering::Relaxed);
        while raised() == 0 {
            assert!(first.elapsed() < MINUTE, "the vault doesn't raise it");
            std::thread::sleep(Duration::from_millis(5));
        }
        remote.0.thinks.store(false, Ordering::Relaxed);
        // The next answer is the one to the question.
        assert!(matches!(browser.receive(), Answer::Logins { .. }));
        assert!(matches!(
            browser.ask(&Request::Status),
            Answer::Status { .. }
        ));
        assert!(raised() <= 1 + first.elapsed().as_secs());
    });
}

#[cfg(unix)]
#[test]
fn messages_without_sense_do_not_keep_the_vault_open() {
    let locked = serve_browser(|browser, remote, _| {
        let mut nonsense = |seconds| {
            remote.0.seconds.store(seconds, Ordering::Relaxed);
            browser.send(b"\xff");
            assert_eq!(browser.receive(), Answer::Refused(Reason::Invalid));
        };
        nonsense(0);
        nonsense(OPEN_FOR.as_secs());
        nonsense(OPEN_FOR.as_secs());
        // The end of the connection mustn't be what locks it.
        nonsense(0);
    });
    assert!(locked);
}

#[cfg(unix)]
#[test]
fn a_browser_that_does_not_read_cannot_stop_the_vault() {
    let locked = serve_browser(|browser, remote, orders| {
        let seconds = |seconds| remote.0.seconds.store(seconds, Ordering::Relaxed);
        let wait_until = |what, done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() {
                assert!(
                    start.elapsed() < 60 * LOOK_EVERY,
                    "the vault doesn't {what}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        // More than the system keeps for a reader.
        let cookies = vec![1; 1024 * 1024];
        assert_eq!(browser.ask(&save_sign_in(SITE, &cookies)), all_saved());
        // Soon it has to be locked, which is sooner than the vault gives up on the browser.
        let start = (OPEN_FOR - Duration::from_secs(10)).as_secs();
        seconds(start);
        browser.send(&encode(&load(SITE)).unwrap());
        assert!(browser.receive_size() > cookies.len());
        seconds(OPEN_FOR.as_secs());
        // It looks for two reasons, and one of them is to lock.
        let looked = || remote.0.looked.load(Ordering::Relaxed);
        let before = looked();
        wait_until("look at the clock", &|| looked() >= before + 3);
        // The end mustn't be what locks it.
        seconds(start);
        remote.0.types.store(false, Ordering::Relaxed);
        let reply = orders.send(Command::Unlock);
        wait_until("ask", &|| remote.0.asked.load(Ordering::Relaxed) == 2);
        assert!(!remote.0.ended.load(Ordering::Relaxed));
        assert!(matches!(reply.recv(), Ok(Reply::Declined)));
        // The connection is still open here. The vault may have begun to wait after the clock moved.
        seconds((OPEN_FOR + SEND_LIMIT).as_secs());
        wait_until("give up", &|| remote.0.ended.load(Ordering::Relaxed));
    });
    assert!(locked);
}

#[test]
fn the_question_names_everything_that_a_new_password_is_for() {
    let mut setup = setup();
    setup.found(SITE);
    let shown = |text: &str| Shown {
        text: text.into(),
        warning: None,
    };
    let (id, replaces) = setup.replaced(SITE, "new");
    assert_eq!(replaces, None);
    let expected = Replaced {
        login: Name::new("example.com"),
        address: shown("example.com"),
        also_for: vec![],
    };
    assert_eq!(setup.replaced(SITE, "new"), (id, Some(expected)));

    let several = setup.import(
        &[
            "http://example.com/login",
            "https://evil.net/a?b",
            "https://www.example.com",
            "https://evil.net/c",
            "https://nas:5000",
            "nonsense",
        ],
        "several",
    );
    let open = setup.session.opened().unwrap();
    let Item::Login(mut login) = open.store.get(several, &open.key).unwrap() else {
        panic!("no login");
    };
    login.approved_sites.push("youtube.com".into());
    login.addresses.push(Address {
        url: "https://never.net".into(),
        matching: Matching::Never,
    });
    open.store
        .put(Some(several), &Item::Login(login), &open.key)
        .unwrap();
    // One without other websites is better, wherever it is in the list.
    setup.import(&["https://www.example.com"], "several");
    let many: Vec<String> = (0..6).map(|n| format!("https://other{n}.net")).collect();
    let mut many: Vec<&str> = many.iter().map(String::as_str).collect();
    many.push(SITE);
    let too_many = setup.import(&many, "many");

    let expected = Replaced {
        login: Name::new("imported"),
        address: shown("http://example.com"),
        also_for: ["evil.net", "nas:5000", "youtube.com"].map(shown).to_vec(),
    };
    assert_eq!(setup.replaced(SITE, "several"), (several, Some(expected)));
    let (_, replaces) = setup.replaced("https://www.example.com", "several");
    assert_eq!(replaces.unwrap().also_for, []);
    // Those can't be shown, so that login stays as it is.
    let (id, replaces) = setup.replaced(SITE, "many");
    assert_ne!(id, too_many);
    assert_eq!(replaces, None);
    assert_eq!(setup.fill(SITE, too_many).unwrap(), "old");
}

#[test]
fn an_unlock_opens_changed_sign_ins_again() {
    let mut setup = setup();
    setup.session.handle(load(SITE));
    let works_after_unlock = |setup: &mut Setup| {
        setup.unlock();
        let answer = setup.session.handle(save_sign_in(SITE, b"cookie"));
        assert_eq!(answer, all_saved());
        let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
        assert_eq!(setup.session.handle(load(SITE)), cookies);
    };
    works_after_unlock(&mut setup);
    std::fs::remove_file(setup.places.sign_ins()).unwrap();
    works_after_unlock(&mut setup);

    // A new code comes with a new key.
    let (old, new) = (PASSWORD.into(), "new".into());
    let code = RecoveryCode::generate();
    let (places, device) = (&setup.places, &setup.device);
    let file = store::read(&places.vault()).unwrap();
    let changed =
        setup::change_password(places, &file, &old, &new, device, COST, Some(&code), false);
    assert!(matches!(changed, Ok((_, _, setup::Unfinished(None)))));
    setup.person.password.replace(Some("new"));
    setup.restart();
    works_after_unlock(&mut setup);

    // Without a file that can be read, the ones in memory are better than none.
    std::fs::remove_file(setup.places.sign_ins()).unwrap();
    std::fs::create_dir(setup.places.sign_ins()).unwrap();
    setup.unlock();
    let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
    assert_eq!(setup.session.handle(load(SITE)), cookies);
}

#[test]
fn open_sign_ins_outlast_a_damaged_file() {
    let mut setup = setup();
    have_everything(&mut setup);
    let path = setup.places.sign_ins();
    let good = std::fs::read(&path).unwrap();
    let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
    for place in [0, 8, good.len() - 1] {
        let mut damaged = good.clone();
        damaged[place] ^= 1;
        std::fs::write(&path, damaged).unwrap();
        setup.session.lock();
        setup.unlock();
        assert_eq!(std::fs::read(&path).unwrap(), good, "byte {place}");
        assert_eq!(setup.session.handle(load(SITE)), cookies);
    }
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(100 * 1024 * 1024).unwrap();
    drop(file);
    setup.session.lock();
    setup.unlock();
    assert_eq!(std::fs::read(&path).unwrap(), good);
    // Once the disk works again, everything is written.
    std::fs::write(&path, "damaged").unwrap();
    setup.session.lock();
    let full = files::full_disk();
    setup.unlock();
    drop(full);
    let answer = setup
        .session
        .handle(save_sign_in("https://example.net", b"one"));
    assert_eq!(answer, all_saved());
    setup.restart();
    assert_eq!(setup.session.handle(load(SITE)), cookies);
}

#[test]
fn a_check_counts_even_if_the_file_of_sign_ins_can_not_be_read() {
    let mut setup = setup();
    for number in 0..MOST_SIGN_IN_SITES {
        let site = format!("https://site{number}.com");
        assert_eq!(setup.session.handle(load(&site)), Answer::SignIn(None));
    }
    std::fs::create_dir(setup.places.sign_ins()).unwrap();
    setup.questions();
    assert_eq!(setup.session.handle(load(SITE)), Answer::SignIn(None));
    assert_eq!(setup.questions(), 1);
}

#[test]
fn the_best_logins_come_first() {
    let mut setup = setup();
    setup.found(SITE);
    let login = |url: &str, changed| {
        let login = Login {
            username: format!("{url} {changed}"),
            addresses: vec![Address {
                url: url.into(),
                matching: Matching::WholeSite,
            }],
            ..Login::default()
        };
        let item = Item::Login(login);
        let id = ItemId::random();
        crate::model::Entry { id, changed, item }
    };
    let entries = [
        login("https://google.com", 9),
        login("https://www.youtube.com", 7),
        login("https://youtube.com", 1),
        login("https://www.youtube.com", 8),
        login("https://youtube.com", 2),
    ];
    let open = setup.session.items.as_mut().unwrap();
    open.store.add_all(&entries, &open.key).unwrap();
    let offers = setup.found("https://youtube.com");
    let offers = offers.iter().map(|offer| &*offer.username);
    assert!(offers.eq([
        "https://youtube.com 2",
        "https://youtube.com 1",
        "https://www.youtube.com 8",
        "https://www.youtube.com 7",
        "https://google.com 9",
    ]));
}

#[test]
fn a_login_that_is_needed_over_http_stays_as_it_is() {
    let mut setup = setup();
    setup.found(SITE);
    let id = setup.import(&[SITE, "http://nas:5000"], "someone");
    let (new, replaces) = setup.replaced(SITE, "someone");
    assert_ne!(new, id);
    assert_eq!(replaces, None);
    assert_eq!(setup.fill("http://nas:5000", id).unwrap(), "old");
}

#[test]
fn a_login_with_an_unreadable_address_gets_no_new_password() {
    let mut setup = setup();
    setup.found(SITE);
    let id = setup.import(&[SITE, "https://me@example.net"], "someone");
    let (other, replaces) = setup.replaced(SITE, "someone");
    assert!(other != id && replaces.is_none());
}

#[test]
fn a_full_disk_does_not_stop_a_related_site() {
    let mut setup = setup();
    let id = setup.save("https://google.com", "someone", "hunter2");
    setup.questions();
    let full = files::full_disk();
    for _ in 0..2 {
        let password = setup.fill("https://youtube.com", id).unwrap();
        assert_eq!(password, "hunter2");
        assert_eq!(setup.questions(), 1);
    }
    drop(full);
    setup.fill("https://youtube.com", id).unwrap();
    setup.fill("https://youtube.com", id).unwrap();
    assert_eq!(setup.questions(), 1);
}

/// Puts another vault in the place of the open one, with the same password and device secret.
fn exchange_vault(setup: &Setup) {
    exchange_vault_for(setup, PASSWORD);
}

/// Another vault for the same device secret, with this password.
fn exchange_vault_for(setup: &Setup, password: &str) {
    let folder = tempfile::tempdir().unwrap();
    let other = Places {
        folder: folder.path().join("vault"),
        backups: folder.path().join("backups"),
    };
    files::make_private_folder(&other.folder).unwrap();
    let code = RecoveryCode::generate();
    setup::create(&other, &password.into(), &setup.device, COST, &code).unwrap();
    std::fs::copy(other.vault(), setup.places.vault()).unwrap();
}

#[test]
fn an_exchanged_vault_proves_nothing_about_the_open_items() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    for _ in 0..MOST_LOGINS {
        setup.fill(SITE, id).unwrap();
    }
    exchange_vault(&setup);
    assert_eq!(setup.fill(SITE, id), Err(Reason::Failed));
}

#[test]
fn an_exchanged_vault_proves_nothing_about_the_open_sign_ins() {
    let mut setup = setup();
    have_everything(&mut setup);
    for number in 1..MOST_SIGN_IN_SITES {
        let answer = setup
            .session
            .handle(load(&format!("https://site{number}.com")));
        assert_eq!(answer, Answer::SignIn(None));
    }
    exchange_vault(&setup);
    let answer = setup.session.handle(load("https://example.net"));
    assert_eq!(answer, Answer::Refused(Reason::Failed));
}

#[test]
fn the_password_of_another_vault_does_not_touch_the_sign_ins() {
    let mut setup = setup();
    have_everything(&mut setup);
    // The items are open, and the sign-ins aren't.
    setup.session.sign_ins = None;
    setup.wait(CHECKED_WITHIN);
    let before = std::fs::read(setup.places.sign_ins()).unwrap();
    exchange_vault_for(&setup, "something else");
    setup.person.password.replace(Some("something else"));
    let answer = setup.session.handle(load(SITE));
    assert_eq!(answer, Answer::Refused(Reason::Failed));
    assert_eq!(std::fs::read(setup.places.sign_ins()).unwrap(), before);
    assert!(setup.session.sign_ins.is_none() && !setup.session.was_just_checked());
}

#[test]
fn an_exchanged_vault_does_not_open_after_a_lock() {
    let mut setup = setup();
    have_everything(&mut setup);
    let own = std::fs::read(setup.places.vault()).unwrap();
    let saved = std::fs::read(setup.places.sign_ins()).unwrap();
    setup.session.lock();
    setup.wait(CHECKED_WITHIN);
    exchange_vault_for(&setup, "something else");
    setup.person.password.replace(Some("something else"));
    assert!(setup.session.unlock_by_person().is_err());
    assert!(matches!(setup.find(SITE), Answer::Refused(Reason::Failed)));
    let new = SecretString::from("a whole new password for it");
    let change = Command::ChangePassword {
        old: "something else".into(),
        new,
        code: None,
        although_not_confirmed: true,
    };
    assert!(matches!(
        setup.session.obey(change),
        Reply::Failed(Error::Refused(_))
    ));
    assert!(setup.session.items.is_none() && !setup.session.was_just_checked());
    assert_eq!(std::fs::read(setup.places.sign_ins()).unwrap(), saved);
    // The sign-ins still belong to the person.
    let answer = setup.session.handle(save_sign_in(SITE, b"newer"));
    assert_eq!(answer, all_saved());
    std::fs::write(setup.places.vault(), own).unwrap();
    setup.person.password.replace(Some(PASSWORD));
    setup.unlock();
    setup.restart();
    let answer = setup.session.handle(load(SITE));
    assert_eq!(answer, Answer::SignIn(Some(b"newer"[..].into())));
}

#[test]
fn an_exchanged_vault_does_not_open_the_sign_ins_after_a_lock() {
    let mut setup = setup();
    have_everything(&mut setup);
    setup.session.lock();
    setup.session.sign_ins = None;
    exchange_vault(&setup);
    let answer = setup.session.handle(load(SITE));
    assert_eq!(answer, Answer::Refused(Reason::Failed));
}

/// The sign-ins alone can be what was opened first.
#[test]
fn an_exchanged_vault_does_not_open_after_the_sign_ins() {
    let mut setup = setup();
    have_everything(&mut setup);
    setup.restart();
    assert!(matches!(
        setup.session.handle(load(SITE)),
        Answer::SignIn(Some(_))
    ));
    exchange_vault(&setup);
    assert!(setup.session.unlock_by_person().is_err());
}

/// Before the first unlock, nothing in memory says which vault is the person's.
#[test]
fn sign_ins_of_another_vault_stay_until_the_person_decides() {
    let mut setup = setup();
    have_everything(&mut setup);
    let own = std::fs::read(setup.places.vault()).unwrap();
    let saved = std::fs::read(setup.places.sign_ins()).unwrap();
    setup.restart();
    exchange_vault_for(&setup, "something else");
    setup.person.password.replace(Some("something else"));
    setup.person.backups.take();
    setup.questions();
    let failed = Answer::Refused(Reason::Failed);
    assert_eq!(setup.session.handle(load(SITE)), failed);
    let notices = setup.person.backups.take();
    let [Some(opened), Some(unfit)] = &notices[..] else {
        panic!("{notices:?}");
    };
    assert!(opened.contains("has_opened: true") && unfit.contains("sign_ins_do_not_fit: true"));
    let locked = Answer::Refused(Reason::Locked);
    let save = || save_sign_in(SITE, b"newer");
    assert_eq!(setup.session.handle(save()), locked);
    assert!(setup.overview().sign_ins_do_not_fit);
    // Also with an open vault, and nobody asks about it again.
    setup.unlock();
    setup.questions();
    let paused = Answer::Refused(Reason::Paused);
    assert_eq!(setup.session.handle(load(SITE)), paused);
    assert_eq!(setup.session.handle(save()), locked);
    assert_eq!(setup.questions(), 0);
    assert_eq!(std::fs::read(setup.places.sign_ins()).unwrap(), saved);

    // The person puts their own vault back.
    std::fs::write(setup.places.vault(), own).unwrap();
    setup.person.password.replace(Some(PASSWORD));
    setup.restart();
    assert!(matches!(
        setup.session.handle(load(SITE)),
        Answer::SignIn(Some(_))
    ));
    assert!(!setup.overview().sign_ins_do_not_fit);
}

#[test]
fn the_person_can_start_without_sign_ins_that_do_not_fit() {
    let mut setup = setup();
    have_everything(&mut setup);
    setup.restart();
    exchange_vault(&setup);
    let failed = Answer::Refused(Reason::Failed);
    assert_eq!(setup.session.handle(load(SITE)), failed);
    let forget = || Command::ForgetSignIns;
    // Whoever does this has to open the vault first.
    assert!(matches!(
        setup.session.obey(forget()),
        Reply::Failed(Error::Locked)
    ));
    assert!(setup.places.sign_ins().exists());
    setup.unlock();
    assert!(matches!(setup.session.obey(forget()), Reply::Done));
    assert!(!setup.overview().sign_ins_do_not_fit);
    assert_eq!(setup.session.handle(load(SITE)), Answer::SignIn(None));
    let answer = setup.session.handle(save_sign_in(SITE, b"newer"));
    assert_eq!(answer, all_saved());
    // Only those that don't fit.
    assert!(matches!(
        setup.session.obey(forget()),
        Reply::Failed(Error::NotFound)
    ));
}

/// The browser can remove them. But whether the opened vault is the right one, only the person knows.
#[test]
fn removing_all_sign_ins_does_not_decide_about_another_vault() {
    let mut setup = setup();
    have_everything(&mut setup);
    setup.restart();
    exchange_vault(&setup);
    setup.unlock();
    setup.questions();
    let removed = setup.session.handle(Request::RemoveSignIns);
    assert_eq!(removed, Answer::Done);
    assert!(!setup.places.sign_ins().exists());
    assert!(setup.overview().sign_ins_do_not_fit);
    let paused = Answer::Refused(Reason::Paused);
    assert_eq!(setup.session.handle(load(SITE)), paused);
    let answer = setup.session.handle(save_sign_in(SITE, b"newer"));
    assert_eq!(answer, Answer::Refused(Reason::Locked));
    assert_eq!(setup.questions(), 0);

    let decided = setup.session.obey(Command::ForgetSignIns);
    assert!(matches!(decided, Reply::Done));
    let answer = setup.session.handle(save_sign_in(SITE, b"newer"));
    assert_eq!(answer, all_saved());
}

/// The person's password was right, so their vault is the one that was open.
#[test]
fn no_other_vault_opens_after_sign_ins_that_do_not_fit() {
    let mut setup = setup();
    have_everything(&mut setup);
    // Only the sign-ins are of the other one.
    let own = std::fs::read(setup.places.vault()).unwrap();
    exchange_vault_for(&setup, "something else");
    let other = std::fs::read(setup.places.vault()).unwrap();
    std::fs::remove_file(setup.places.sign_ins()).unwrap();
    setup.restart();
    setup.person.password.replace(Some("something else"));
    let answer = setup.session.handle(save_sign_in(SITE, b"theirs"));
    assert_eq!(answer, Answer::Refused(Reason::Locked));
    assert_eq!(setup.session.handle(load(SITE)), Answer::SignIn(None));
    let answer = setup.session.handle(save_sign_in(SITE, b"theirs"));
    assert_eq!(answer, all_saved());
    let theirs = std::fs::read(setup.places.sign_ins()).unwrap();

    std::fs::write(setup.places.vault(), own).unwrap();
    setup.person.password.replace(Some(PASSWORD));
    setup.restart();
    let failed = Answer::Refused(Reason::Failed);
    assert_eq!(setup.session.handle(load(SITE)), failed);
    assert!(setup.overview().sign_ins_do_not_fit);
    std::fs::write(setup.places.vault(), other).unwrap();
    setup.person.password.replace(Some("something else"));
    assert!(setup.session.unlock_by_person().is_err());
    let answer = setup.session.handle(save_sign_in(SITE, b"newer"));
    assert_eq!(answer, Answer::Refused(Reason::Locked));
    assert_eq!(std::fs::read(setup.places.sign_ins()).unwrap(), theirs);
}

/// The key from before a new recovery code must not get the next sign-ins.
#[test]
fn an_old_key_does_not_get_the_sign_ins_of_a_new_start() {
    let mut setup = setup();
    have_everything(&mut setup);
    setup.restart();
    exchange_vault(&setup);
    setup.unlock();
    assert!(setup.overview().sign_ins_do_not_fit);
    // It can't be read or removed.
    std::fs::remove_file(setup.places.sign_ins()).unwrap();
    std::fs::create_dir(setup.places.sign_ins()).unwrap();
    std::fs::write(setup.places.sign_ins().join("file"), "").unwrap();
    setup.person.backups.take();
    let change = Command::ChangePassword {
        old: PASSWORD.into(),
        new: "a whole new password for it".into(),
        code: Some(RecoveryCode::generate()),
        although_not_confirmed: true,
    };
    assert!(matches!(setup.session.obey(change), Reply::Unfinished(_)));
    let heard = setup.person.backups.take();
    let is_told = |it: &Option<String>| {
        (it.as_ref()).is_some_and(|it| it.contains("sign_ins_are_unreadable: true"))
    };
    assert!(heard.iter().any(is_told));
    assert!(!setup.overview().sign_ins_do_not_fit);
    assert!(matches!(
        setup.session.obey(Command::ForgetSignIns),
        Reply::Failed(Error::NotFound)
    ));
}

#[test]
fn sign_ins_that_fit_again_are_not_forgotten() {
    let mut setup = setup();
    have_everything(&mut setup);
    let own = std::fs::read(setup.places.sign_ins()).unwrap();
    // Where it says whose they are.
    let mut damaged = own.clone();
    damaged[10] ^= 1;
    std::fs::write(setup.places.sign_ins(), damaged).unwrap();
    setup.restart();
    setup.unlock();
    assert!(setup.overview().sign_ins_do_not_fit);
    std::fs::write(setup.places.sign_ins(), own).unwrap();
    assert!(matches!(
        setup.session.obey(Command::ForgetSignIns),
        Reply::Done
    ));
    assert!(matches!(
        setup.session.handle(load(SITE)),
        Answer::SignIn(Some(_))
    ));
}

#[test]
fn the_person_can_try_again_to_start_without_sign_ins() {
    let mut setup = setup();
    have_everything(&mut setup);
    setup.restart();
    exchange_vault(&setup);
    setup.unlock();
    setup.questions();
    assert!(setup.overview().sign_ins_do_not_fit);
    // The password wouldn't help, so nobody asks for it.
    let paused = Answer::Refused(Reason::Paused);
    assert_eq!(setup.session.handle(load(SITE)), paused);
    assert_eq!(setup.questions(), 0);
    std::fs::remove_file(setup.places.sign_ins()).unwrap();
    std::fs::create_dir(setup.places.sign_ins()).unwrap();
    let forget = || Command::ForgetSignIns;
    assert!(matches!(setup.session.obey(forget()), Reply::Failed(_)));
    assert!(setup.overview().sign_ins_do_not_fit);
    std::fs::remove_dir(setup.places.sign_ins()).unwrap();
    assert!(matches!(setup.session.obey(forget()), Reply::Done));
    assert_eq!(setup.session.handle(load(SITE)), Answer::SignIn(None));
}

/// Most days, the first unlock is the one for the sign-ins.
#[test]
fn the_device_secret_is_looked_at_with_the_sign_ins_too() {
    let mut setup = setup();
    have_everything(&mut setup);
    setup.restart();
    std::fs::write(setup.places.folder.join(device::FILE_NAME), "broken").unwrap();
    assert!(matches!(
        setup.session.handle(load(SITE)),
        Answer::SignIn(Some(_))
    ));
    assert!(setup.overview().device_does_not_fit);

    // Also if the sign-ins don't fit.
    let mut setup = self::setup();
    have_everything(&mut setup);
    setup.restart();
    exchange_vault(&setup);
    std::fs::write(setup.places.folder.join(device::FILE_NAME), "broken").unwrap();
    let failed = Answer::Refused(Reason::Failed);
    assert_eq!(setup.session.handle(load(SITE)), failed);
    let overview = setup.overview();
    assert!(overview.sign_ins_do_not_fit && overview.device_does_not_fit);
}

/// Otherwise the browser would take the website for a new one, and overwrite what is saved.
#[test]
fn a_moment_without_the_file_of_sign_ins_is_not_a_no() {
    let mut setup = setup();
    have_everything(&mut setup);
    let might_have = || Request::MightHaveSignIn { site: SITE.into() };
    std::fs::remove_file(setup.places.sign_ins()).unwrap();
    let yes = Answer::MightHaveSignIn(true);
    assert_eq!(setup.session.handle(might_have()), yes);
    #[cfg(unix)]
    {
        setup.restart();
        std::os::unix::fs::symlink("sign-ins", setup.places.sign_ins()).unwrap();
        let failed = Answer::Refused(Reason::Failed);
        assert_eq!(setup.session.handle(might_have()), failed);
    }
}

#[test]
fn a_paused_site_does_not_learn_whether_it_has_a_passkey() {
    let mut setup = setup();
    setup.create_passkey(SITE, "example.com", vec![]);
    setup.person.agrees.set(Agreed::No);
    for host in ["example.com", "example.net"] {
        let url = format!("https://{host}");
        for _ in 0..MOST_REFUSALS {
            let answer = setup.session.handle(Request::SaveLogin {
                page: page(&url),
                username: "someone".into(),
                password: "new".into(),
            });
            assert_eq!(answer, Answer::Refused(Reason::Declined));
        }
        assert_eq!(setup.sign(&url, host), Answer::Refused(Reason::Paused));
    }
}

#[test]
fn far_too_long_logins_are_not_saved() {
    let mut setup = setup();
    let longest = "a".repeat(4096);
    let longer = "a".repeat(4097);
    setup.save(SITE, &longest, &longest);
    setup.questions();
    for (username, password) in [(&*longer, "short"), ("short", &*longer)] {
        let answer = setup.session.handle(Request::SaveLogin {
            page: page(SITE),
            username: username.into(),
            password: password.into(),
        });
        assert_eq!(answer, Answer::Refused(Reason::Invalid));
    }
    assert_eq!(setup.questions(), 0);
}

#[test]
fn many_sign_ins_are_saved_at_once() {
    let mut setup = setup();
    setup.session.handle(load(SITE));
    let large = vec![1; 700 * 1024];
    let sites = [
        ("HTTPS://example.com:443/", &b"one"[..]),
        ("nonsense", b"two"),
        // The domain has too much with the third one.
        ("https://a.example.net", &large),
        ("https://b.example.net", &large),
        ("https://c.example.net", &large),
        ("https://example.org", b"three"),
        ("https://example.org", b"four"),
    ];
    let sites = sites.map(|(site, cookies)| (site.to_owned(), cookies.into()));
    let request = Request::SaveSignIns {
        sites: sites.into(),
    };
    let expected = Answer::SignInsSaved {
        refused: ["nonsense", "https://c.example.net"]
            .map(str::to_owned)
            .to_vec(),
    };
    assert_eq!(setup.session.handle(request.clone()), expected);
    for (site, cookies) in [
        (SITE, Some(&b"one"[..])),
        ("https://b.example.net", Some(&large)),
        ("https://c.example.net", None),
        ("https://example.org", Some(b"four")),
    ] {
        let expected = Answer::SignIn(cookies.map(Into::into));
        assert!(setup.session.handle(load(site)) == expected, "{site}");
    }

    let _full = files::full_disk();
    let answer = setup.session.handle(request);
    assert_eq!(answer, Answer::Refused(Reason::Failed));
}

#[test]
fn all_sign_ins_can_be_removed_without_the_password() {
    let mut setup = setup();
    let has_one = |setup: &mut Setup| {
        let answer = setup.session.handle(hint(SITE));
        answer == Answer::MightHaveSignIn(true)
    };
    let save = |setup: &mut Setup| {
        setup.session.handle(load(SITE));
        let answer = setup.session.handle(save_sign_in(SITE, b"cookie"));
        assert_eq!(answer, all_saved());
        assert!(has_one(setup));
    };
    let remove = |setup: &mut Setup| {
        setup.questions();
        let answer = setup.session.handle(Request::RemoveSignIns);
        assert_eq!((answer, setup.questions()), (Answer::Done, 0));
        assert!(!has_one(setup));
    };
    // While they are open, and new ones can be saved without another question.
    save(&mut setup);
    remove(&mut setup);
    let answer = setup.session.handle(save_sign_in(SITE, b"cookie"));
    assert_eq!(answer, all_saved());
    // While they are locked. A crash can have left the ones before.
    setup.restart();
    assert!(has_one(&mut setup));
    let left_over = setup.places.sign_ins().with_extension("new");
    std::fs::copy(setup.places.sign_ins(), &left_over).unwrap();
    remove(&mut setup);
    assert!(!left_over.exists());
    remove(&mut setup);
    assert_eq!(setup.session.handle(load(SITE)), Answer::SignIn(None));
    save(&mut setup);
    // Those in memory don't come back if only the end of it fails.
    let broken = files::no_folder_sync();
    let answer = setup.session.handle(Request::RemoveSignIns);
    drop(broken);
    assert_eq!(answer, Answer::Refused(Reason::Failed));
    assert!(!has_one(&mut setup));
}
