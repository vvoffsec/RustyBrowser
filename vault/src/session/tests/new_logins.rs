//! Passwords that the vault makes up, and websites where the person wants no offers to save one.

use super::orders::delete;
use super::*;
use crate::passwords;

const EVIL: &str = "https://evil.net";

impl Setup {
    fn new_login(&mut self, url: &str) -> Answer {
        self.session.handle(Request::NewLogin {
            page: page(url),
            longest: 64,
        })
    }

    /// Lets the vault make up a password, and returns it.
    fn made_up(&mut self, url: &str) -> SecretString {
        match self.new_login(url) {
            Answer::Login { username, password } if username.is_empty() => password,
            answer => panic!("{answer:?}"),
        }
    }

    fn name(&mut self, url: &str, username: &str, password: &SecretString) -> Answer {
        self.session.handle(Request::NameLogin {
            page: page(url),
            username: username.into(),
            password: password.clone(),
        })
    }

    fn may_save(&mut self, url: &str) -> Answer {
        self.session
            .handle(Request::MaySaveLogin { page: page(url) })
    }

    fn try_to_save(&mut self, url: &str) -> Answer {
        self.session.handle(Request::SaveLogin {
            page: page(url),
            username: "someone".into(),
            password: "typed".into(),
        })
    }

    /// The person is asked whether to save a login there, and says this.
    fn says(&mut self, agreed: Agreed, url: &str) -> Answer {
        self.person.agrees.set(agreed);
        let answer = self.try_to_save(url);
        self.person.agrees.set(Agreed::Yes);
        answer
    }

    fn never(&mut self, url: &str) {
        let answer = self.says(Agreed::Never, url);
        assert_eq!(answer, Answer::Refused(Reason::Never));
    }

    /// The websites that the vault's window shows.
    fn never_save(&mut self) -> Vec<String> {
        let all = self.overview().never_save;
        all.into_iter().map(|(_, site)| site).collect()
    }

    /// Everything in the vault's own list.
    fn logins(&mut self) -> usize {
        self.overview().items.unwrap().len()
    }

    fn login(&mut self, id: ItemId) -> Login {
        let open = self.session.opened().unwrap();
        match open.store.get(id, &open.key).unwrap() {
            Item::Login(login) => login,
            _ => panic!("not a login"),
        }
    }
}

const REFUSED: Answer = Answer::Refused(Reason::NotFound);

#[test]
fn a_made_up_password_is_saved_before_it_is_given_out() {
    let mut setup = setup();
    let password = setup.made_up("https://login.example.com");
    assert_eq!(password.reveal().len(), 20);
    let question = Question::NewLogin(Shown {
        text: "login.example.com".into(),
        warning: None,
    });
    assert_eq!(setup.person.asked.take().pop(), Some(question));
    let offers = setup.found("https://login.example.com");
    let texts = [&offers[0].name, &offers[0].username].map(String::as_str);
    assert_eq!((offers.len(), texts), (1, ["login.example.com", ""]));
    // On the whole website, like any other login.
    let filled = setup.fill(SITE, offers[0].id).unwrap();
    assert_eq!(filled, password.reveal());
    let newest = setup.backups().remove(0);
    let saved = backup::open(&newest.path, &setup.code).unwrap();
    assert!(matches!(&saved.items[..], [entry] if matches!(&entry.item,
        Item::Login(login) if login.password == password)));
}

#[test]
fn a_made_up_password_always_needs_a_yes() {
    let mut setup = setup();
    setup.unlock();
    setup.questions();
    for agreed in [Agreed::No, Agreed::Never] {
        setup.person.agrees.set(agreed);
        let answer = setup.new_login(SITE);
        assert_eq!(answer, Answer::Refused(Reason::Declined));
        assert_eq!(setup.questions(), 1);
    }
    assert!(setup.found(SITE).is_empty());
    assert!(setup.never_save().is_empty());
}

#[test]
fn a_made_up_password_that_cannot_be_saved_is_not_given_out() {
    let mut setup = setup();
    setup.unlock();
    let _full = files::full_disk();
    assert_eq!(setup.new_login(SITE), Answer::Refused(Reason::Failed));
}

#[test]
fn a_made_up_password_replaces_none() {
    let mut setup = setup();
    let old = setup.save(SITE, "", "typed");
    let first = setup.made_up(SITE);
    let second = setup.made_up(SITE);
    assert_ne!(first, second);
    assert_eq!(setup.logins(), 3);
    assert_eq!(setup.fill(SITE, old).unwrap(), "typed");
}

#[test]
fn a_made_up_password_fits_the_field() {
    let mut setup = setup();
    setup.unlock();
    setup.questions();
    let mut length = |longest| {
        let page = page(SITE);
        match setup.session.handle(Request::NewLogin { page, longest }) {
            Answer::Login { password, .. } => Ok(password.reveal().len()),
            Answer::Refused(reason) => Err(reason),
            answer => panic!("{answer:?}"),
        }
    };
    let shortest = passwords::SHORTEST as u32;
    assert_eq!(length(shortest), Ok(12));
    assert_eq!(length(19), Ok(19));
    assert_eq!(length(u32::MAX), Ok(20));
    for short in [0, shortest - 1] {
        assert_eq!(length(short), Err(Reason::Invalid));
    }
    assert_eq!(setup.questions(), 3);
}

#[test]
fn a_new_login_gets_its_name_once_and_without_a_question() {
    let mut setup = setup();
    let password = setup.made_up(SITE);
    let id = setup.found(SITE)[0].id;
    setup.questions();
    let answer = setup.name(SITE, "someone", &password);
    let backed_up = true;
    assert_eq!(answer, Answer::Saved { id, backed_up });
    assert_eq!(setup.questions(), 0);
    let login = setup.login(id);
    assert_eq!(login.username, "someone");
    assert!(login.password == password && login.previous.is_empty());
    assert_eq!(setup.name(SITE, "other", &password), REFUSED);
    // Also if the person takes the name away again.
    let before = Box::new(setup.login(id));
    let login = Box::new(Login {
        username: String::new(),
        ..(*before).clone()
    });
    let id = Some(id);
    let save = Command::Save { id, before, login };
    setup.done(save);
    assert_eq!(setup.name(SITE, "other", &password), REFUSED);
}

#[test]
fn only_a_login_that_was_just_made_gets_a_name() {
    let mut setup = setup();
    let typed = "typed".into();
    setup.save(SITE, "", "typed");
    assert_eq!(setup.name(SITE, "someone", &typed), REFUSED);
    let password = setup.made_up(SITE);
    for url in [
        "https://login.example.com",
        "http://example.com",
        "https://example.com:8443",
        EVIL,
    ] {
        assert_eq!(setup.name(url, "someone", &password), REFUSED, "{url}");
    }
    assert_eq!(setup.name(SITE, "someone", &typed), REFUSED);
    let long = "a".repeat(MOST_IN_TEXT + 1);
    for bad in ["", &long] {
        let answer = setup.name(SITE, bad, &password);
        assert_eq!(answer, Answer::Refused(Reason::Invalid));
    }
    // None of that took its turn away, and neither does a lock.
    setup.session.lock();
    let answer = setup.name(SITE, "someone", &password);
    assert_eq!(answer, Answer::Refused(Reason::Locked));
    setup.unlock();
    let answer = setup.name(SITE, "someone", &password);
    assert!(matches!(answer, Answer::Saved { .. }));

    let password = setup.made_up(SITE);
    setup.restart();
    setup.session.is_screen_locked = Arc::new(|| false);
    setup.unlock();
    assert_eq!(setup.name(SITE, "someone", &password), REFUSED);
}

/// Otherwise the browser could try passwords that it doesn't know, without a question.
#[test]
fn a_login_that_the_person_has_changed_gets_no_name() {
    let mut setup = setup();
    setup.made_up(SITE);
    let id = setup.found(SITE)[0].id;
    let before = Box::new(setup.login(id));
    let login = Box::new(Login {
        password: "their own".into(),
        ..(*before).clone()
    });
    let id = Some(id);
    let save = Command::Save { id, before, login };
    setup.done(save);
    let answer = setup.name(SITE, "someone", &"their own".into());
    assert_eq!(answer, REFUSED);
}

/// The vault may have been locked when the person sent it.
#[test]
fn a_missing_name_can_be_saved_with_a_question() {
    let mut setup = setup();
    let password = setup.made_up(SITE);
    let id = setup.found(SITE)[0].id;
    let save = |setup: &mut Setup, url: &str, username: &str| {
        setup.questions();
        let answer = setup.session.handle(Request::SaveLogin {
            page: page(url),
            username: username.into(),
            password: password.clone(),
        });
        assert_eq!(setup.questions(), 1);
        let Answer::Saved { id, .. } = answer else {
            panic!("{answer:?}");
        };
        id
    };
    assert_ne!(save(&mut setup, "https://login.example.com", "someone"), id);
    assert_eq!(setup.logins(), 2);
    assert_eq!(save(&mut setup, SITE, "someone"), id);
    let login = setup.login(id);
    assert_eq!(login.username, "someone");
    assert!(login.password == password && login.previous.is_empty());
    assert_eq!(setup.logins(), 2);

    // A name that is there never gets lost, because the question doesn't say so.
    assert_eq!(setup.name(SITE, "other", &password), REFUSED);
    for other in ["other", ""] {
        assert_ne!(save(&mut setup, SITE, other), id);
        assert_eq!(setup.login(id), login);
    }
}

#[test]
fn a_new_name_changes_no_other_login() {
    let mut setup = setup();
    let old = setup.save(SITE, "someone", "typed");
    let before = setup.login(old);
    let password = setup.made_up(SITE);
    let Answer::Saved { id, .. } = setup.name(SITE, "someone", &password) else {
        panic!("no name");
    };
    assert!(id != old && setup.login(old) == before);
    assert_eq!(setup.login(id).username, "someone");
}

#[test]
fn a_name_that_cannot_be_saved_can_come_again() {
    let mut setup = setup();
    let password = setup.made_up(SITE);
    let full = files::full_disk();
    let answer = setup.name(SITE, "someone", &password);
    assert_eq!(answer, Answer::Refused(Reason::Failed));
    drop(full);
    let answer = setup.name(SITE, "someone", &password);
    assert!(matches!(answer, Answer::Saved { .. }));
}

#[test]
fn never_covers_the_whole_website_until_the_person_saves_there() {
    let mut setup = setup();
    assert_eq!(setup.may_save(SITE), Answer::Refused(Reason::Locked));
    setup.unlock();
    assert_eq!(setup.may_save(SITE), Answer::MaySaveLogin(true));
    // Once more changes nothing.
    for url in ["https://login.example.com", SITE] {
        setup.never(url);
        setup.questions();
        assert!(setup.found(url).is_empty());
        for url in [
            "https://login.example.com",
            SITE,
            "https://example.com:8443",
        ] {
            assert_eq!(setup.may_save(url), Answer::MaySaveLogin(false), "{url}");
        }
        assert_eq!(setup.may_save(EVIL), Answer::MaySaveLogin(true));
        assert_eq!(setup.questions(), 0);
        assert_eq!(setup.never_save(), ["example.com"]);
    }
    setup.restart();
    setup.session.is_screen_locked = Arc::new(|| false);
    setup.unlock();
    assert_eq!(setup.may_save(SITE), Answer::MaySaveLogin(false));

    // A no isn't a yes.
    setup.says(Agreed::No, SITE);
    assert_eq!(setup.may_save(SITE), Answer::MaySaveLogin(false));
    setup.save("https://www.example.com", "someone", "typed");
    assert_eq!(setup.may_save(SITE), Answer::MaySaveLogin(true));
    assert!(setup.never_save().is_empty());

    setup.never(EVIL);
    setup.made_up(EVIL);
    assert_eq!(setup.may_save(EVIL), Answer::MaySaveLogin(true));
}

#[test]
fn never_covers_one_port_of_a_home_server() {
    let mut setup = setup();
    setup.unlock();
    setup.never("http://192.168.1.5:5000");
    let may_save = |setup: &mut Setup, url| setup.may_save(url) == Answer::MaySaveLogin(true);
    assert!(!may_save(&mut setup, "http://192.168.1.5:5000"));
    assert!(!may_save(&mut setup, "https://192.168.1.5:5000"));
    assert!(may_save(&mut setup, "http://192.168.1.5:8080"));
    assert!(may_save(&mut setup, "http://192.168.1.5"));
    assert_eq!(setup.never_save(), ["192.168.1.5:5000"]);
    // As with the logins there, a website that moves to https stays the same one.
    setup.never("http://192.168.1.5");
    assert!(!may_save(&mut setup, "https://192.168.1.5"));

    // An answer for each of them is no reason for a pause.
    for port in [5001, 5002, 5003] {
        setup.never(&format!("http://192.168.1.5:{port}"));
    }
    setup.save("http://192.168.1.5:8080", "someone", "typed");
}

#[test]
fn never_counts_as_a_refusal_for_all_websites_together() {
    let mut setup = setup();
    setup.unlock();
    for number in 0..MOST_REFUSALS_ANYWHERE {
        setup.never(&format!("https://site{number}.com"));
    }
    assert_eq!(setup.try_to_save(SITE), Answer::Refused(Reason::Paused));
}

#[test]
fn never_is_only_an_answer_where_it_was_offered() {
    let mut setup = setup();
    let id = setup.save("https://google.com", "someone", "typed");
    setup.person.agrees.set(Agreed::Never);
    for url in ["https://google.com", "https://youtube.com"] {
        let declined = Answer::Refused(Reason::Declined);
        if url == "https://google.com" {
            // It would replace a password.
            assert_eq!(setup.try_to_save(url), declined);
        }
        assert_eq!(setup.new_login(url), declined);
    }
    let result = setup.fill("https://youtube.com", id);
    assert_eq!(result, Err(Reason::Declined));
    assert!(setup.never_save().is_empty());
}

#[test]
fn a_never_that_comes_at_once_does_not_count() {
    let mut setup = setup();
    setup.unlock();
    setup.person.thinks.set(TIME_TO_READ / 2);
    let answer = setup.says(Agreed::Never, SITE);
    assert_eq!(answer, Answer::Refused(Reason::Declined));
    assert!(setup.never_save().is_empty());
}

#[test]
fn a_never_that_cannot_be_saved_is_told() {
    let mut setup = setup();
    setup.unlock();
    let _full = files::full_disk();
    let answer = setup.says(Agreed::Never, SITE);
    assert_eq!(answer, Answer::Refused(Reason::Failed));
}

#[test]
fn the_person_can_take_never_back() {
    let mut setup = setup();
    setup.never(SITE);
    setup.never(EVIL);
    let all = setup.overview().never_save;
    assert_eq!(setup.never_save(), ["evil.net", "example.com"]);
    // It's nothing that anybody would look for among the logins.
    assert_eq!(setup.logins(), 0);
    setup.done(delete(all[1].0, false));
    assert_eq!(setup.never_save(), ["evil.net"]);
    assert_eq!(setup.may_save(SITE), Answer::MaySaveLogin(true));
    setup.session.lock();
    assert!(setup.never_save().is_empty());
}

#[test]
fn never_comes_along_to_another_computer_and_back_from_a_backup() {
    let mut setup = setup();
    setup.save(SITE, "someone", "typed");
    setup.never(EVIL);
    let path = setup.places.folder.join("moved");
    let Reply::TransferWritten(code) = setup.session.obey(Command::WriteTransfer(path.clone()))
    else {
        panic!("no file");
    };
    let mut other = super::setup();
    other.unlock();
    // There already, and nobody wants it twice.
    other.never(EVIL);
    let Reply::TransferStored { report, .. } =
        other.session.obey(Command::ReadTransfer { path, code })
    else {
        panic!("not stored");
    };
    // The window says how many of both arrived.
    assert_eq!((report.items, report.never_save), (1, 1));
    assert_eq!(report.two_versions, 0);
    assert_eq!(other.never_save(), ["evil.net"]);

    let backup = setup.backups().remove(0).path;
    let command = setup.restore(backup, false);
    let reply = setup.session.obey(command);
    assert!(matches!(reply, Reply::Restored { .. }));
    assert_eq!(setup.never_save(), ["evil.net"]);
}

#[test]
fn only_the_browser_of_this_vault_can_name_a_login() {
    let mut setup = setup();
    let password = setup.made_up(SITE);
    let path = setup.places.folder.join("moved");
    let Reply::TransferWritten(code) = setup.session.obey(Command::WriteTransfer(path.clone()))
    else {
        panic!("no file");
    };
    let reply = (setup.session).obey(Command::ReadTransfer { path, code });
    assert!(matches!(reply, Reply::TransferStored { .. }));
    assert_eq!(setup.name(SITE, "someone", &password), REFUSED);

    let password = setup.made_up(SITE);
    let backup = setup.backups().remove(0).path;
    let reply = setup.session.obey(setup.restore(backup, false));
    assert!(matches!(reply, Reply::Restored { .. }));
    assert_eq!(setup.name(SITE, "someone", &password), REFUSED);
}

/// Nobody has to look through older backups for it.
#[test]
fn never_is_nothing_that_can_be_missing() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "typed");
    let backup = setup.backups().remove(0).path;
    let older = std::fs::read(setup.places.vault()).unwrap();
    setup.never(EVIL);
    let with_never = std::fs::read(setup.places.vault()).unwrap();
    setup.session.lock();
    std::fs::write(setup.places.vault(), older).unwrap();
    setup.unlock();
    assert!(!setup.overview().restore_not_confirmed);

    // The same if it's only in a backup that goes with a login.
    std::fs::write(setup.places.vault(), with_never).unwrap();
    setup.session.lock();
    setup.unlock();
    let never = setup.overview().never_save[0].0;
    setup.done(delete(never, false));
    let reply = setup.session.obey(setup.restore(backup, false));
    let Reply::Restored { other_backups, .. } = reply else {
        panic!("not restored");
    };
    assert!(other_backups.is_empty());
    setup.done(Command::ConfirmRestore);
    setup.done(delete(id, true));
}
