use servo_base::id::{BrowsingContextId, PipelineNamespaceId, TEST_BROWSING_CONTEXT_INDEX};

// Brings the list of domains that are shared by several people.
use servo as _;

use super::*;
use crate::vault::tests::{LONG, MadeUpVault};

/// The field of a page is only a name here.
struct Stage {
    logins: Logins<&'static str>,
    other_end: MadeUpVault,
    /// Something comes each time that the window is called.
    calls: Receiver<()>,
}

const ID: ItemId = ItemId([7; 16]);
const YES: Answer = Answer::MaySaveLogin(true);
const NEVER: Answer = Answer::MaySaveLogin(false);

fn tab(number: u32) -> WebViewId {
    WebViewId::mock_for_testing(BrowsingContextId {
        namespace_id: PipelineNamespaceId(number),
        index: TEST_BROWSING_CONTEXT_INDEX,
    })
}

fn page(number: u32, origin: &str) -> Page {
    Page {
        tab: tab(number),
        origins: vec![origin.into()],
    }
}

fn here() -> Page {
    page(1, "https://example.com")
}

fn origins() -> Origins {
    Origins {
        from_the_tab: here().origins,
    }
}

fn sent(username: &str, password: &str) -> Sent {
    Sent {
        origins: here().origins,
        login: Login {
            username: username.into(),
            password: password.into(),
        },
    }
}

fn offer(username: &str, name: &str, from_related_site: bool) -> Offer {
    Offer {
        id: ID,
        name: name.into(),
        username: username.into(),
        from_related_site,
    }
}

fn find() -> Request {
    Request::FindLogins {
        page: origins(),
        ask: true,
    }
}

fn save(username: &str, password: &str) -> Request {
    Request::SaveLogin {
        page: origins(),
        username: username.into(),
        password: password.into(),
    }
}

fn make_up() -> Request {
    Request::NewLogin {
        page: origins(),
        longest: 20,
    }
}

fn name(username: &str) -> Request {
    Request::NameLogin {
        page: origins(),
        username: username.into(),
        password: "made up".into(),
    }
}

fn may_save() -> Request {
    Request::MaySaveLogin { page: origins() }
}

fn login(username: &str, password: &str) -> Answer {
    Answer::Login {
        username: username.into(),
        password: password.into(),
    }
}

fn found() -> Answer {
    Answer::Logins {
        offers: vec![offer("me", "", false)],
        more: true,
    }
}

fn saved() -> Answer {
    Answer::Saved {
        id: ID,
        backed_up: true,
    }
}

impl Stage {
    fn new() -> Self {
        let (vault, other_end) = MadeUpVault::start();
        let (call, calls) = channel();
        let logins = Logins::new(vault, move || {
            let _ = call.send(());
        });
        Self {
            logins,
            other_end,
            calls,
        }
    }

    /// The vault gets this request and gives this answer, while that page is in front.
    #[track_caller]
    fn answer(
        &mut self,
        request: &Request,
        answer: &Answer,
        front: Option<&Page>,
    ) -> Option<Then<&'static str>> {
        self.other_end.gets(request);
        assert!(self.logins.answered(front).is_none() && self.logins.is_waiting());
        self.other_end.says(answer);
        self.calls.recv_timeout(LONG).expect("nobody was called");
        let then = self.logins.answered(front);
        assert!(!self.logins.is_waiting());
        then
    }

    fn fill(&mut self, username: &str, password: &str) -> Option<Then<&'static str>> {
        self.logins.fill(here(), "field", ID);
        let request = Request::FillLogin {
            page: origins(),
            id: ID,
        };
        self.answer(&request, &login(username, password), Some(&here()))
    }

    fn make_up(&mut self, answer: &Answer, front: Option<&Page>) -> Option<Then<&'static str>> {
        self.logins.make_up(here(), "field", 20);
        self.answer(&make_up(), answer, front)
    }

    /// Sends a login in the first tab. Returns whether the vault is asked about it.
    fn sends(&mut self, username: &str, password: &str) -> bool {
        let sent = sent(username, password);
        self.logins.sent(tab(1), sent, Instant::now());
        self.logins.check();
        assert!(!self.logins.can_save(tab(1)));
        self.logins.checking.is_some()
    }

    /// The vault gets this request without the person, and gives this answer.
    #[track_caller]
    fn checks(&mut self, request: &Request, answer: &Answer) {
        self.other_end.gets(request);
        assert!(!self.logins.check());
        self.other_end.says(answer);
        self.calls.recv_timeout(LONG).expect("nobody was called");
        assert!(self.logins.check());
    }

    /// The person can save this login that they send.
    #[track_caller]
    fn is_offered(&mut self, username: &str, password: &str) {
        assert!(self.sends(username, password));
        self.checks(&may_save(), &YES);
        assert!(self.logins.can_save(tab(1)));
    }
}

#[test]
fn a_login_is_found_and_filled_in() {
    let mut stage = Stage::new();
    stage.logins.find(here());
    let then = stage.answer(&find(), &found(), Some(&here()));
    let Some(Then::Show(offers, true)) = then else {
        panic!("no list");
    };
    assert_eq!(offers, [offer("me", "", false)]);
    let Some(Then::Fill("field", filled)) = stage.fill("me", "secret") else {
        panic!("nothing was filled in");
    };
    let Login { username, password } = &filled.login;
    assert_eq!((&**username, &**password), ("me", "secret"));
    assert!(!filled.is_new);
}

/// The person may be somewhere else by the time that the vault is open.
#[test]
fn an_answer_for_another_page_is_dropped() {
    let parent = Page {
        origins: vec!["https://example.com".into(); 2],
        ..here()
    };
    let others = [
        None,
        Some(page(2, "https://example.com")),
        Some(page(1, "https://example.org")),
        Some(parent),
    ];
    let mut stage = Stage::new();
    for front in others {
        for answer in [found(), Answer::Refused(Reason::Failed)] {
            stage.logins.find(here());
            let then = stage.answer(&find(), &answer, front.as_ref());
            assert!(then.is_none());
        }
        stage.logins.fill(here(), "field", ID);
        let request = Request::FillLogin {
            page: origins(),
            id: ID,
        };
        let login = login("me", "secret");
        assert!(stage.answer(&request, &login, front.as_ref()).is_none());
    }
}

#[test]
fn the_vault_gets_one_request_at_a_time() {
    let mut stage = Stage::new();
    stage.is_offered("me", "secret");
    stage.logins.find(here());
    stage.logins.find(here());
    stage.logins.fill(here(), "field", ID);
    stage.logins.make_up(here(), "field", 20);
    stage.logins.save(tab(1));
    // It can still be saved later.
    assert!(stage.logins.can_save(tab(1)));
    assert!(stage.answer(&find(), &found(), Some(&here())).is_some());
    stage.other_end.got_nothing_else();
    stage.logins.save(tab(1));
    assert!(!stage.logins.can_save(tab(1)));
    // The person may look at any tab when it's saved.
    let then = stage.answer(&save("me", "secret"), &saved(), None);
    assert!(then.is_none());
    stage.logins.save(tab(1));
    assert!(!stage.logins.is_waiting());
}

#[test]
fn only_the_last_new_login_can_be_saved() {
    let mut stage = Stage::new();
    assert!(!stage.logins.can_save(tab(1)));
    stage.is_offered("me", "old");
    stage.is_offered("me", "new");
    assert!(!stage.logins.can_save(tab(2)));
    stage.logins.save(tab(1));
    stage.answer(&save("me", "new"), &saved(), None);
    // The vault has it now.
    assert!(!stage.sends("me", "new"));
    assert!(!stage.sends("", "new"));

    stage.is_offered("me", "old");
    assert!(stage.fill("me", "secret").is_some());
    // The vault has this one, and the one before is of no use any more.
    assert!(!stage.sends("me", "secret"));
    assert!(!stage.sends("", "secret"));
    assert!(!stage.logins.can_save(tab(1)));
    stage.is_offered("me", "other");
    stage.is_offered("other", "secret");
    let elsewhere = Sent {
        origins: vec!["https://example.org".into()],
        ..sent("me", "secret")
    };
    let from_the_tab = elsewhere.origins.clone();
    stage.logins.sent(tab(1), elsewhere, Instant::now());
    assert!(!stage.logins.check());
    let page = Origins { from_the_tab };
    stage.checks(&Request::MaySaveLogin { page }, &YES);
    assert!(stage.logins.can_save(tab(1)));
    stage.logins.forget(tab(1));
    assert!(!stage.logins.can_save(tab(1)));
    stage.is_offered("me", "secret");
}

#[test]
fn a_login_can_be_saved_for_two_minutes() {
    let mut stage = Stage::new();
    let start = Instant::now();
    let later = |seconds| start + Duration::from_secs(seconds);
    assert_eq!(stage.logins.end_offers(start), (false, None));
    // The time that the vault takes counts too.
    stage.logins.sent(tab(1), sent("me", "secret"), start);
    stage.logins.sent(tab(2), sent("me", "secret"), later(60));
    assert!(!stage.logins.check());
    stage.checks(&may_save(), &YES);
    stage.checks(&may_save(), &YES);
    assert_eq!(
        stage.logins.end_offers(later(119)),
        (false, Some(later(120)))
    );
    assert!(stage.logins.can_save(tab(1)));
    assert_eq!(
        stage.logins.end_offers(later(120)),
        (true, Some(later(180)))
    );
    assert!(!stage.logins.can_save(tab(1)) && stage.logins.can_save(tab(2)));
    assert_eq!(stage.logins.end_offers(later(180)), (true, None));
}

#[test]
fn a_name_from_the_page_before_belongs_to_the_password() {
    let mut stage = Stage::new();
    let start = Instant::now();
    let later = |seconds| start + Duration::from_secs(seconds);
    // Returns the user name of the login that can be saved then.
    let send = |stage: &mut Stage, username: &str, password: &str| {
        (stage.logins).sent(tab(1), sent(username, password), later(60));
        let unsaved = stage.logins.tabs.get_mut(&tab(1)).unwrap().unsaved.take();
        unsaved.map(|it| it.sent.login.username.clone())
    };

    // A name alone isn't a login to save.
    stage.logins.sent(tab(1), sent("me", ""), start);
    assert!(!stage.logins.check());
    assert!(!stage.logins.can_save(tab(1)));
    // It stays for the next try, after a wrong password.
    assert_eq!(send(&mut stage, "", "wrong").as_deref(), Some("me"));
    assert_eq!(send(&mut stage, "", "secret").as_deref(), Some("me"));
    // The page with the password knows better.
    assert_eq!(
        send(&mut stage, "other", "secret").as_deref(),
        Some("other")
    );
    // It may be somebody else who only types the password then.
    assert_eq!(send(&mut stage, "", "secret").as_deref(), Some(""));
    // Only the last name counts.
    assert_eq!(send(&mut stage, "me", ""), None);
    assert_eq!(send(&mut stage, "you", ""), None);
    assert_eq!(send(&mut stage, "", "secret").as_deref(), Some("you"));

    // Neither another host, nor one that the connection isn't safe to, nor another tab gets it.
    for (number, origin) in [
        (1, "https://example.org"),
        (1, "https://blog.example.com"),
        (1, "http://example.com"),
        (2, "https://example.com"),
    ] {
        let mut elsewhere = sent("", "secret");
        elsewhere.origins = vec![origin.into()];
        (stage.logins).sent(tab(number), elsewhere, later(60));
        let unsaved = stage.logins.tabs[&tab(number)].unsaved.as_ref();
        assert_eq!(unsaved.unwrap().sent.login.username, "", "{origin}");
    }
    stage.logins.forget(tab(1));
    stage.logins.forget(tab(2));

    // It's forgotten after two minutes, also if nobody has wiped it yet.
    stage.logins.sent(tab(1), sent("me", ""), start);
    (stage.logins).sent(tab(1), sent("", "secret"), later(120));
    let unsaved = stage.logins.tabs.get_mut(&tab(1)).unwrap().unsaved.take();
    assert_eq!(unsaved.unwrap().sent.login.username, "");
    send(&mut stage, "you", "");
    assert_eq!(
        stage.logins.end_offers(later(179)),
        (false, Some(later(180)))
    );
    assert_eq!(stage.logins.end_offers(later(180)), (false, None));
    assert_eq!(send(&mut stage, "", "secret").as_deref(), Some(""));
}

#[test]
fn a_login_on_two_pages_can_be_saved() {
    let mut stage = Stage::new();
    assert!(!stage.sends("me", ""));
    assert!(stage.sends("", "secret"));
    stage.checks(&may_save(), &YES);
    stage.logins.save(tab(1));
    stage.answer(&save("me", "secret"), &saved(), None);
}

#[test]
fn a_login_that_was_filled_in_on_two_pages_is_not_offered() {
    let mut stage = Stage::new();
    assert!(stage.fill("me", "secret").is_some());
    assert!(!stage.sends("me", ""));
    assert!(!stage.sends("", "secret"));
    // The person has written the name in another way.
    assert!(!stage.sends("ME", ""));
    assert!(!stage.sends("", "secret"));
    assert!(!stage.logins.can_save(tab(1)));
}

#[test]
fn a_made_up_password_gets_the_name_from_the_page_before() {
    let mut stage = Stage::new();
    assert!(!stage.sends("me", ""));
    stage.make_up(&login("", "made up"), Some(&here()));
    assert!(stage.sends("", "made up"));
    stage.checks(&name("me"), &saved());
    assert!(!stage.logins.can_save(tab(1)));
}

#[test]
fn the_person_hears_why_there_is_no_login() {
    let mut stage = Stage::new();
    for (reason, words) in [
        (Reason::Declined, None),
        (Reason::Paused, Some("paused")),
        (Reason::NotFound, Some("no vault yet")),
        (Reason::Failed, Some("couldn't fill in")),
        (Reason::NotAllowed, Some("couldn't fill in")),
        (Reason::Failed, Some("couldn't make up")),
        (Reason::Invalid, Some("short passwords")),
    ] {
        let refused = Answer::Refused(reason);
        let then = if matches!(words, Some("couldn't make up" | "short passwords")) {
            stage.make_up(&refused, Some(&here()))
        } else {
            stage.logins.find(here());
            stage.answer(&find(), &refused, Some(&here()))
        };
        let text = match then {
            Some(Then::Tell(text)) => Some(text),
            _ => None,
        };
        assert_eq!(text.is_some(), words.is_some(), "{reason:?}");
        assert!(text.unwrap_or_default().contains(words.unwrap_or_default()));
    }
    stage.is_offered("me", "secret");
    stage.logins.save(tab(1));
    let failed = Answer::Refused(Reason::Failed);
    let then = stage.answer(&save("me", "secret"), &failed, None);
    assert!(matches!(then, Some(Then::Tell("The login wasn't saved."))));
    assert!(stage.logins.can_save(tab(1)), "the person can't try again");

    // A newer one, or a no, ends that. The vault can't say anything about that one meanwhile.
    stage.logins.save(tab(1));
    while !stage.logins.vault.is_asking() {
        thread::yield_now();
    }
    assert!(stage.sends("me", "newer"));
    stage.calls.recv_timeout(LONG).unwrap();
    assert!(stage.logins.check() && stage.logins.can_save(tab(1)));
    stage.answer(&save("me", "secret"), &failed, None);
    stage.logins.save(tab(1));
    let declined = Answer::Refused(Reason::Declined);
    stage.answer(&save("me", "newer"), &declined, None);
    assert!(!stage.logins.can_save(tab(1)));

    // So does closing the tab.
    stage.is_offered("me", "secret");
    stage.logins.save(tab(1));
    stage.logins.forget(tab(1));
    stage.answer(&save("me", "secret"), &failed, None);
    assert!(!stage.logins.can_save(tab(1)));
}

#[test]
fn a_vault_that_ends_takes_the_offers_with_it() {
    let mut stage = Stage::new();
    stage.is_offered("me", "secret");
    stage.logins.find(here());
    stage.other_end.gets(&find());
    drop(stage.other_end);
    stage.calls.recv_timeout(LONG).unwrap();
    let then = stage.logins.answered(Some(&here()));
    assert!(matches!(then, Some(Then::Tell(_))));
    assert!(!stage.logins.can_save(tab(1)));
    stage
        .logins
        .sent(tab(2), sent("me", "secret"), Instant::now());
    // Not even kept.
    assert!(stage.logins.tabs[&tab(2)].unsaved.is_none());
}

#[test]
fn a_password_is_made_up() {
    let mut stage = Stage::new();
    let made_up = login("", "made up");
    let then = stage.make_up(&made_up, Some(&here()));
    let Some(Then::Fill("field", filled)) = then else {
        panic!("nothing was filled in");
    };
    assert!(filled.is_new && filled.login.password == "made up");

    // The vault has saved it, so the person has to know if it went nowhere.
    for front in [None, Some(page(2, "https://example.com"))] {
        let then = stage.make_up(&made_up, front.as_ref());
        assert!(matches!(then, Some(Then::Tell(NOT_FILLED_IN))));
        let refused = Answer::Refused(Reason::Failed);
        assert!(stage.make_up(&refused, front.as_ref()).is_none());
    }
}

#[test]
fn a_password_that_was_made_up_gets_its_user_name() {
    let mut stage = Stage::new();
    let refused = Answer::Refused(Reason::NotFound);
    stage.make_up(&login("", "made up"), Some(&here()));
    // Some websites ask for the user name on another page.
    assert!(!stage.sends("", "made up"));
    // The person has changed it.
    stage.is_offered("me", "made up too");

    // It could still be saved in the usual way, or never.
    for (may_save_it, can_save) in [(YES, true), (NEVER, false)] {
        assert!(stage.sends("me", "made up"));
        stage.checks(&name("me"), &refused);
        stage.checks(&may_save(), &may_save_it);
        assert_eq!(stage.logins.can_save(tab(1)), can_save);
    }

    assert!(stage.sends("me", "made up"));
    stage.checks(&name("me"), &saved());
    assert!(!stage.logins.can_save(tab(1)));
    assert!(!stage.sends("me", "made up"));
    assert!(!stage.sends("", "made up"));

    // Another one that the vault knows already is no reason for that.
    stage.fill("", "made up");
    stage.is_offered("me", "made up");
    stage.other_end.got_nothing_else();
}

#[test]
fn a_login_that_the_person_never_saves_is_not_offered() {
    let mut stage = Stage::new();
    assert!(stage.sends("me", "secret"));
    stage.checks(&may_save(), &NEVER);
    assert!(!stage.logins.can_save(tab(1)));
    assert!(stage.logins.tabs[&tab(1)].unsaved.is_none());
    // If the vault can't say it, what it said last counts.
    let no_answers = [
        Answer::Refused(Reason::Locked),
        Answer::Refused(Reason::Paused),
        Answer::Done,
    ];
    for (last, can_save) in [(None, false), (Some(YES), true)] {
        if let Some(last) = last {
            assert!(stage.sends("me", "secret"));
            stage.checks(&may_save(), &last);
        }
        for answer in &no_answers {
            assert!(stage.sends("me", "secret"));
            stage.checks(&may_save(), answer);
            assert_eq!(stage.logins.can_save(tab(1)), can_save, "{answer:?}");
        }
    }

    // The person says it now, and the vault is locked soon after.
    stage.logins.save(tab(1));
    let never = Answer::Refused(Reason::Never);
    assert!(stage.answer(&save("me", "secret"), &never, None).is_none());
    assert!(stage.sends("me", "other"));
    stage.checks(&may_save(), &no_answers[0]);
    assert!(!stage.logins.can_save(tab(1)));
}

#[test]
fn never_covers_the_whole_website_until_a_password_is_made_up_there() {
    let mut stage = Stage::new();
    let locked = Answer::Refused(Reason::Locked);
    let never = |stage: &mut Stage| {
        assert!(stage.sends("me", "secret"));
        stage.checks(&may_save(), &NEVER);
    };
    let can_save = |stage: &mut Stage, origin: &str| {
        let origins = vec![origin.to_owned()];
        let page = Origins {
            from_the_tab: origins.clone(),
        };
        let sent = Sent {
            origins,
            ..sent("me", "other")
        };
        stage.logins.sent(tab(1), sent, Instant::now());
        stage.logins.check();
        stage.checks(&Request::MaySaveLogin { page }, &locked);
        stage.logins.can_save(tab(1))
    };

    // This one is offered already when the person says never about another one.
    assert!(can_save(&mut stage, "https://example.com"));
    stage.logins.save(tab(1));
    let request = save("me", "other");
    stage.other_end.gets(&request);
    assert!(stage.sends("me", "newer"));
    stage.calls.recv_timeout(LONG).unwrap();
    assert!(stage.logins.check() && stage.logins.can_save(tab(1)));
    stage.other_end.says(&Answer::Refused(Reason::Never));
    stage.calls.recv_timeout(LONG).unwrap();
    assert!(stage.logins.answered(None).is_none());
    assert!(!stage.logins.can_save(tab(1)));

    for origin in ["https://login.example.com", "http://example.com"] {
        assert!(!can_save(&mut stage, origin), "{origin}");
    }
    assert!(can_save(&mut stage, "https://example.org"));

    // The person may have left the page when the password comes.
    for front in [Some(here()), None] {
        never(&mut stage);
        assert!(!can_save(&mut stage, "https://example.com"));
        stage.make_up(&login("", "made up"), front.as_ref());
        assert!(can_save(&mut stage, "https://example.com"));
    }
}

/// The vault only gets one question about them at a time, and each answer only counts for its login.
#[test]
fn many_logins_are_sent_while_the_vault_is_busy() {
    let mut stage = Stage::new();
    let start = Instant::now();
    stage.make_up(&login("", "made up"), Some(&here()));
    assert!(stage.sends("me", "made up"));
    stage.other_end.gets(&name("me"));
    // Nor does the person wait for it.
    assert!(!stage.logins.is_waiting());
    for number in 2..4 {
        let later = start + Duration::from_secs(number.into());
        stage.logins.sent(tab(number), sent("me", "secret"), later);
    }
    for password in ["newer", "newest"] {
        stage.logins.sent(tab(1), sent("me", password), start);
        stage.logins.check();
    }
    stage.other_end.got_nothing_else();
    stage.logins.forget(tab(3));

    stage.other_end.says(&saved());
    stage.calls.recv_timeout(LONG).unwrap();
    assert!(stage.logins.check());
    assert!(!stage.logins.can_save(tab(1)) && !stage.logins.can_save(tab(2)));
    // The oldest comes first, so that no tab can hold up the others. Now one tab closes before the
    // answer.
    stage.checks(&may_save(), &YES);
    assert!(stage.logins.can_save(tab(1)) && !stage.logins.can_save(tab(2)));
    stage.logins.forget(tab(2));
    stage.other_end.gets(&may_save());
    stage.other_end.says(&YES);
    stage.calls.recv_timeout(LONG).unwrap();
    stage.logins.check();
    assert!(!stage.logins.can_save(tab(2)) && stage.logins.checking.is_none());
    stage.other_end.got_nothing_else();
}

fn texts(origins: &[&str], offers: &[Offer], more: bool, can_make_up: bool) -> Vec<String> {
    let origins: Vec<_> = origins.iter().map(|origin| (*origin).into()).collect();
    let text = |line: &Line| match line {
        Line::Choice { key, text, .. } => format!("{key}: {text}"),
        Line::Heading(text) => text.clone(),
        Line::Gap => "-".into(),
    };
    let lines = lines(&origins, offers, more, can_make_up);
    lines.iter().map(text).collect()
}

#[test]
fn the_list_says_whose_logins_these_are() {
    let page = ["https://www.example.com"];
    let offers = [
        offer("me", "www.example.com", false),
        offer("you", "example.com", false),
        offer("us", "us", false),
        offer("me", "Work", false),
        offer("", "", false),
        offer("a\u{202e}b", "one\ntwo", true),
        offer("them", "example.co.uk", true),
    ];
    assert_eq!(
        texts(&page, &offers, true, true),
        [
            "Logins for example.com",
            "0: me",
            "1: you",
            "2: us",
            "3: me (Work)",
            "4: No user name",
            "Saved for a related website",
            "5: ab (one two)",
            "6: them (example.co.uk)",
            "There are more in the vault",
            "-",
            "7: Make up a new password",
            "8: Open the vault",
        ]
    );
    assert_eq!(
        texts(&page, &[], false, false),
        [
            "Logins for example.com",
            "There is no saved login for this website.",
            "-",
            "1: Open the vault",
        ]
    );
}
