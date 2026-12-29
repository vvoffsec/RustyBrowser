use std::cell::{Cell, RefCell};
use std::rc::Rc;

use tempfile::TempDir;

use super::*;
use crate::crypto::PasswordCost;
use crate::device::{self, DeviceSecret};
use crate::{files, recovery::RecoveryCode};

const PASSWORD: &str = "correct horse";
const COST: PasswordCost = PasswordCost::FOR_TESTS;

/// What the imitated person does, and what they were asked.
struct Person {
    password: RefCell<Option<&'static str>>,
    agrees: Cell<bool>,
    choice: Cell<Option<usize>>,
    asked: RefCell<Vec<Question>>,
    /// The passkeys that they could choose from last.
    choices: RefCell<Vec<Choice>>,
    time: Cell<Time>,
    /// How long each answer takes.
    thinks: Cell<Duration>,
}

impl Person {
    fn wait(&self, time: Duration) {
        let old = self.time.get();
        self.time.set(Time {
            steady: old.steady + time,
            of_day: old.of_day + time.as_secs(),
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

    fn agrees(&mut self, question: &Question, _: &Limit) -> bool {
        self.hear(question);
        self.agrees.get()
    }

    fn choose(&mut self, _: &Shown, choices: &[Choice], _: &Limit) -> Option<usize> {
        self.choices.replace(choices.to_vec());
        self.wait(self.thinks.get());
        self.choice.get()
    }

    fn time(&self) -> Time {
        self.time.get()
    }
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
    let device = device::load_or_create(&places.folder, false).unwrap();
    let code = RecoveryCode::generate();
    setup::create(&places, &PASSWORD.into(), &device, COST, &code, false).unwrap();
    let person = Rc::new(Person {
        password: RefCell::new(Some(PASSWORD)),
        agrees: Cell::new(true),
        choice: Cell::new(Some(0)),
        asked: RefCell::default(),
        choices: RefCell::default(),
        time: Cell::new(Time {
            steady: Instant::now(),
            of_day: 1_000_000,
        }),
        thinks: Cell::default(),
    });
    let key = Key::fill(|own| own.copy_from_slice(device.key.bytes()));
    Setup {
        session: Session::new(places.clone(), key, person.clone()),
        _folder: folder,
        places,
        code,
        device,
        person,
    }
}

impl Setup {
    fn wait(&self, time: Duration) {
        self.person.wait(time);
    }

    /// Unlocks the vault. The time will run out while the next question is open.
    fn answer_slowly(&mut self) {
        self.person.thinks.set(Duration::ZERO);
        self.session.lock();
        self.found(SITE);
        self.wait(OPEN_FOR - MINUTE);
        self.person.thinks.set(MINUTE);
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
            Answer::Logins(offers) => offers,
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
            rp_id: rp_id.into(),
            rp_name: "Example".into(),
            user_handle: vec![1],
            user_name: "someone".into(),
            user_display_name: "Someone".into(),
            algorithms: vec![-7, -49],
            excluded,
            client_data_hash: [1; 32],
        })
    }

    /// On `SITE`, for the account with this user handle.
    fn create_passkey_for(&mut self, handle: u8) -> Vec<u8> {
        match self.session.handle(Request::CreatePasskey {
            page: page(SITE),
            rp_id: "example.com".into(),
            rp_name: "Example".into(),
            user_handle: vec![handle],
            user_name: format!("account {handle}"),
            user_display_name: "Someone".into(),
            algorithms: vec![-7],
            excluded: vec![],
            client_data_hash: [1; 32],
        }) {
            Answer::PasskeyCreated { credential_id, .. } => credential_id,
            answer => panic!("{answer:?}"),
        }
    }

    fn sign(&mut self, url: &str, rp_id: &str) -> Answer {
        self.session.handle(Request::SignWithPasskey {
            page: page(url),
            rp_id: rp_id.into(),
            allowed: vec![],
            client_data_hash: [1; 32],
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

    setup.person.agrees.set(false);
    let answer = setup.session.handle(Request::SaveLogin {
        page: page(SITE),
        username: "someone".into(),
        password: "changed by a page".into(),
    });
    assert_eq!(answer, Answer::Refused(Reason::Declined));
    assert_eq!(setup.fill(SITE, id).unwrap(), "new");
}

#[test]
fn related_sites_need_a_yes_once() {
    let mut setup = setup();
    let id = setup.save("https://google.com", "someone", "hunter2");
    let offers = setup.found("https://youtube.com");
    assert!(offers.iter().all(|offer| offer.from_related_site));
    assert_eq!(offers.len(), 1);

    setup.person.agrees.set(false);
    let result = setup.fill("https://youtube.com", id);
    assert_eq!(result, Err(Reason::Declined));
    setup.person.agrees.set(true);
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
    let save = || Request::SaveSignIn {
        site: SITE.into(),
        cookies: b"cookie"[..].into(),
    };
    let load = |site: &str| Request::LoadSignIn { site: site.into() };
    let hint = |site: &str| Request::MightHaveSignIn { site: site.into() };
    let session = &mut setup.session;
    assert_eq!(session.handle(save()), Answer::Refused(Reason::Locked));
    assert_eq!(session.handle(load(SITE)), Answer::SignIn(None));
    assert_eq!(session.handle(save()), Answer::Done);
    let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
    assert_eq!(session.handle(load(SITE)), cookies);
    assert_eq!(
        session.handle(load("https://evil.net")),
        Answer::SignIn(None)
    );

    // After a restart, the hint works without unlocking, and doesn't ask.
    let key = Key::fill(|own| own.copy_from_slice(setup.device.key.bytes()));
    setup.session = Session::new(setup.places.clone(), key, setup.person.clone());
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
}

const MINUTE: Duration = Duration::from_secs(60);

#[test]
fn a_password_from_https_never_goes_over_http() {
    for old in ["http://example.com", "http://www.example.com:8080"] {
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
    for number in 0..30 {
        for _ in 0..2 {
            assert!(setup.found(&url(number)).is_empty());
        }
    }
    assert_eq!(setup.questions(), 0);
    setup.person.password.replace(None);
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Declined));
    assert_eq!(setup.questions(), 1);
    // Those that were asked for already say nothing new.
    assert!(setup.found(&url(3)).is_empty());

    setup.person.password.replace(Some(PASSWORD));
    assert_eq!(setup.found(SITE).len(), 1);
    assert_eq!(setup.questions(), 1);
    for number in 0..29 {
        assert!(setup.found(&url(number)).is_empty());
    }
    setup.wait(5 * MINUTE);
    assert!(setup.found(&url(30)).is_empty());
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
            rp_id: "example.com".into(),
            rp_name: "Example".into(),
            user_handle,
            user_name: "someone".into(),
            user_display_name: "Someone".into(),
            algorithms,
            excluded: vec![],
            client_data_hash: [1; 32],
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
    setup.session.unlock_by_person().unwrap();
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
        replaces: false,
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
            rp_id: "example.com".into(),
            rp_name: "Example".into(),
            user_handle: vec![handle],
            user_name: user_name.into(),
            user_display_name: "Someone".into(),
            algorithms: vec![-7],
            excluded: vec![],
            client_data_hash: [1; 32],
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
    setup.session.handle(Request::SaveSignIn {
        site: "HTTPS://EXAMPLE.com:443/".into(),
        cookies: b"cookie"[..].into(),
    });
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
    assert!(matches!(setup.look(SITE, false), Answer::Logins(offers) if offers.len() == 1));
    // Trying many websites this way is limited too.
    for number in 1..30 {
        let answer = setup.look(&format!("https://site{number}.com"), false);
        assert_eq!(answer, Answer::Logins(vec![]));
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
    // Nothing can be written if this isn't a file.
    let new_file = setup.places.folder.join("vault.new");
    std::fs::create_dir_all(new_file.join("in the way")).unwrap();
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
fn a_new_password_reaches_no_http_address_at_all() {
    let mut setup = setup();
    let id = setup.save("http://example.com", "someone", "old");
    let open = setup.session.opened().unwrap();
    let Item::Login(mut login) = open.store.get(id, &open.key).unwrap() else {
        panic!("no login");
    };
    login.addresses.push(Address {
        url: "http://other.net/".into(),
        matching: Matching::ExactHost,
    });
    let item = Item::Login(login);
    open.store.put(Some(id), &item, &open.key).unwrap();
    assert_eq!(setup.fill("http://other.net", id).unwrap(), "old");
    setup.save(SITE, "someone", "new");
    assert_eq!(setup.fill("http://other.net", id), Err(Reason::NotAllowed));
    assert_eq!(setup.fill("https://other.net", id).unwrap(), "new");
}

fn sign_with(allowed: &[&Vec<u8>]) -> Request {
    Request::SignWithPasskey {
        page: page(SITE),
        rp_id: "example.com".into(),
        allowed: allowed.iter().map(|&id| id.clone()).collect(),
        client_data_hash: [1; 32],
    }
}

#[test]
fn an_old_passkey_stays_until_the_site_knows_the_new_one() {
    let mut setup = setup();
    let old = setup.create_passkey_for(1);
    let new = setup.create_passkey_for(1);
    let other = setup.create_passkey_for(2);
    let mut signs = |allowed: &[&Vec<u8>]| match setup.session.handle(sign_with(allowed)) {
        Answer::PasskeySignature { credential_id, .. } => Some(credential_id),
        Answer::Refused(Reason::NotFound) => None,
        answer => panic!("{answer:?}"),
    };
    // The website never took the new one, or it doesn't say.
    assert_eq!(signs(&[&old]).as_ref(), Some(&old));
    assert_eq!(signs(&[&old, &new]).as_ref(), Some(&new));
    assert_eq!(signs(&[&old]).as_ref(), Some(&old));
    // Now it asks for the new one alone.
    assert_eq!(signs(&[&new]).as_ref(), Some(&new));
    assert_eq!(signs(&[&old]), None);
    assert_eq!(signs(&[&other]).as_ref(), Some(&other));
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
        assert_eq!(result, Err(Reason::Declined));
    }
    setup.questions();
    setup.person.password.replace(Some(PASSWORD));
    setup.session.unlock_by_person().unwrap();
    assert_eq!(setup.person.asked.take(), [Question::UnlockByPerson]);
    setup.save(SITE, "someone", "hunter2");
}

/// The connection for tests goes only one way on Windows.
#[cfg(unix)]
#[test]
fn the_button_works_while_the_vault_waits() {
    use std::io::{Read, Write};

    let mut setup = setup();
    let button = setup.session.unlock_button();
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
        button.press();
        let start = Instant::now();
        while button.pressed.load(Ordering::Relaxed) && start.elapsed() < 5 * LOOK_EVERY {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(is_open());
    });
    setup.session.serve(&connection);
    browser.join().unwrap();

    // Nobody is asked once the browser is gone.
    setup.session.lock();
    setup.questions();
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Declined));
    assert!(setup.session.unlock_by_person().is_err());
    assert_eq!(setup.questions(), 0);
}
