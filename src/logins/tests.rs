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
        let answer = Answer::Login {
            username: username.into(),
            password: password.into(),
        };
        self.answer(&request, &answer, Some(&here()))
    }

    fn sends(&mut self, username: &str, password: &str) -> bool {
        let sent = sent(username, password);
        self.logins.sent(tab(1), sent, Instant::now());
        self.logins.can_save(tab(1))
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
    let Some(Then::Fill("field", login)) = stage.fill("me", "secret") else {
        panic!("nothing was filled in");
    };
    assert_eq!((&*login.username, &*login.password), ("me", "secret"));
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
        let login = Answer::Login {
            username: "me".into(),
            password: "secret".into(),
        };
        assert!(stage.answer(&request, &login, front.as_ref()).is_none());
    }
}

#[test]
fn the_vault_gets_one_request_at_a_time() {
    let mut stage = Stage::new();
    assert!(stage.sends("me", "secret"));
    stage.logins.find(here());
    stage.logins.find(here());
    stage.logins.fill(here(), "field", ID);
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
    assert!(stage.sends("me", "old"));
    assert!(stage.sends("me", "new"));
    assert!(!stage.logins.can_save(tab(2)));
    stage.logins.save(tab(1));
    stage.answer(&save("me", "new"), &saved(), None);

    assert!(stage.sends("me", "old"));
    assert!(stage.fill("me", "secret").is_some());
    // The vault has this one, and the one before is of no use any more.
    assert!(!stage.sends("me", "secret"));
    assert!(!stage.sends("", "secret"));
    assert!(stage.sends("me", "other"));
    assert!(stage.sends("other", "secret"));
    let elsewhere = Sent {
        origins: vec!["https://example.org".into()],
        ..sent("me", "secret")
    };
    stage.logins.sent(tab(1), elsewhere, Instant::now());
    assert!(stage.logins.can_save(tab(1)));
    stage.logins.forget(tab(1));
    assert!(!stage.logins.can_save(tab(1)));
    assert!(stage.sends("me", "secret"));
}

#[test]
fn a_login_can_be_saved_for_two_minutes() {
    let mut stage = Stage::new();
    let start = Instant::now();
    let later = |seconds| start + Duration::from_secs(seconds);
    assert_eq!(stage.logins.end_offers(start), (false, None));
    stage.logins.sent(tab(1), sent("me", "secret"), start);
    stage.logins.sent(tab(2), sent("me", "secret"), later(60));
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
fn the_person_hears_why_there_is_no_login() {
    let mut stage = Stage::new();
    for (reason, words) in [
        (Reason::Declined, None),
        (Reason::Paused, Some("paused")),
        (Reason::NotFound, Some("no vault yet")),
        (Reason::Failed, Some("couldn't fill in")),
        (Reason::NotAllowed, Some("couldn't fill in")),
    ] {
        stage.logins.find(here());
        let refused = Answer::Refused(reason);
        let text = match stage.answer(&find(), &refused, Some(&here())) {
            Some(Then::Tell(text)) => Some(text),
            _ => None,
        };
        assert_eq!(text.is_some(), words.is_some(), "{reason:?}");
        assert!(text.unwrap_or_default().contains(words.unwrap_or_default()));
    }
    stage.sends("me", "secret");
    stage.logins.save(tab(1));
    let failed = Answer::Refused(Reason::Failed);
    let then = stage.answer(&save("me", "secret"), &failed, None);
    assert!(matches!(then, Some(Then::Tell("The login wasn't saved."))));
    assert!(stage.logins.can_save(tab(1)), "the person can't try again");

    // A newer one, or a no, ends that.
    stage.logins.save(tab(1));
    stage.sends("me", "newer");
    stage.answer(&save("me", "secret"), &failed, None);
    stage.logins.save(tab(1));
    let declined = Answer::Refused(Reason::Declined);
    stage.answer(&save("me", "newer"), &declined, None);
    assert!(!stage.logins.can_save(tab(1)));

    // So does closing the tab.
    stage.sends("me", "secret");
    stage.logins.save(tab(1));
    stage.logins.forget(tab(1));
    stage.answer(&save("me", "secret"), &failed, None);
    assert!(!stage.logins.can_save(tab(1)));
}

#[test]
fn a_vault_that_ends_takes_the_offers_with_it() {
    let mut stage = Stage::new();
    assert!(stage.sends("me", "secret"));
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
    assert!(stage.logins.tabs[&tab(2)].offer.is_none());
}

fn texts(origins: &[&str], offers: &[Offer], more: bool) -> Vec<String> {
    let origins: Vec<_> = origins.iter().map(|origin| (*origin).into()).collect();
    let text = |line: &Line| match line {
        Line::Choice { key, text, .. } => format!("{key}: {text}"),
        Line::Heading(text) => text.clone(),
        Line::Gap => "-".into(),
    };
    lines(&origins, offers, more).iter().map(text).collect()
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
        texts(&page, &offers, true),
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
            "7: Open the vault",
        ]
    );
    assert_eq!(
        texts(&page, &[], false),
        [
            "Logins for example.com",
            "There is no saved login for this website.",
            "-",
            "0: Open the vault",
        ]
    );
}
