//! What the person does in the vault's own window, and what others may try at the same time.

use std::fs;
use std::path::{Path, PathBuf};

use super::*;
use crate::backup::Named;
use crate::desk::Overview;
use crate::model::{Address, Contents, Entry, History, Matching};
use crate::store::Keys;

const NEW: &str = "violin dust harbor nine";

impl Setup {
    pub(super) fn done(&mut self, command: Command) {
        match self.session.obey(command) {
            Reply::Done => {}
            Reply::Failed(error) | Reply::Unfinished(error) => panic!("{error}"),
            _ => panic!("another reply"),
        }
    }

    fn error(&mut self, command: Command) -> Error {
        match self.session.obey(command) {
            Reply::Failed(error) => error,
            _ => panic!("no error"),
        }
    }

    fn is_declined(&mut self, command: Command) -> bool {
        matches!(self.session.obey(command), Reply::Declined)
    }

    pub(super) fn overview(&mut self) -> Overview {
        match self.session.obey(Command::Look) {
            Reply::Overview(overview) => *overview,
            _ => panic!("no overview"),
        }
    }

    fn show(&mut self, id: ItemId) -> Login {
        match self.session.obey(Command::Show(id)) {
            Reply::Login(login) => *login,
            _ => panic!("no login"),
        }
    }

    /// What a new start of the vault would find with this password.
    fn on_disk(&self, password: &str) -> crate::Result<(Vec<Entry>, Keys)> {
        let path = self.places.vault();
        let device = self.session.device.as_ref().unwrap();
        let keys = store::unlock(&path, &password.into(), &device.key)?;
        let contents = Store::load(&path, &keys.items)?.contents(&keys.items)?;
        Ok((contents.items, keys))
    }

    pub(super) fn backups(&self) -> Vec<Named> {
        backup::list(&self.places.backups).unwrap()
    }

    /// How many files in the folder for backups have this item, whatever their names are.
    fn backups_with(&self, id: ItemId) -> usize {
        let files = fs::read_dir(&self.places.backups).unwrap();
        let contents = files.map(|file| backup::open(&file.unwrap().path(), &self.code).unwrap());
        contents
            .filter(|it| it.items.iter().any(|entry| entry.id == id))
            .count()
    }

    fn file(&self, name: &str) -> PathBuf {
        self._folder.path().join(name)
    }

    fn change_password(&self, code: Option<RecoveryCode>) -> Command {
        Command::ChangePassword {
            old: PASSWORD.into(),
            new: NEW.into(),
            code,
            although_not_confirmed: false,
        }
    }

    pub(super) fn restore(&self, backup: PathBuf, may_replace_device: bool) -> Command {
        Command::Restore {
            backup,
            code: RecoveryCode::parse(self.code.words().reveal()).unwrap(),
            password: NEW.into(),
            may_replace_device,
        }
    }

    fn with_finger(finger: Finger) -> Self {
        let setup = setup();
        setup.person.finger.set(Some(finger));
        setup
    }

    fn prompts(&self) -> usize {
        self.person.prompts.take().len()
    }
}

fn login(name: &str, password: &str) -> Box<Login> {
    Box::new(Login {
        name: name.into(),
        password: password.into(),
        ..Login::default()
    })
}

fn save_new(name: &str) -> Command {
    Command::Save {
        id: None,
        before: Box::default(),
        login: login(name, "hunter2"),
    }
}

pub(super) fn delete(id: ItemId, also_from_backups: bool) -> Command {
    Command::Delete {
        id,
        also_from_backups,
        although_last_copies: false,
    }
}

fn is_refused(error: &Error) -> bool {
    matches!(error, Error::Refused(_))
}

#[test]
fn every_order_gets_one_reply_even_after_the_end() {
    let setup = setup();
    let orders = setup.session.orders();
    let waiting: Vec<_> = (0..3).map(|_| orders.send(Command::Look)).collect();
    drop(setup);
    let late = orders.clone().send(Command::Unlock);
    for reply in waiting.into_iter().chain([late]) {
        assert!(matches!(reply.recv(), Ok(Reply::Failed(Error::Refused(_)))));
        assert!(reply.recv().is_err());
    }
}

#[test]
fn an_order_is_answered_once() {
    let mut setup = setup();
    let reply = setup.session.orders().send(Command::Unlock);
    // Nobody waits for this one.
    drop(setup.session.orders().send(Command::Look));
    setup.session.follow_orders();
    assert!(matches!(reply.recv(), Ok(Reply::Done)));
    assert!(reply.recv().is_err());
}

#[cfg(unix)]
fn wait_until(mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(10), "nothing happens");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(unix)]
#[test]
fn an_order_waits_for_the_question_of_a_website() {
    serve_browser(|browser, remote, orders| {
        let asked = || remote.0.asked.load(Ordering::Relaxed);
        assert!(matches!(orders.send(Command::Lock).recv(), Ok(Reply::Done)));
        remote.0.thinks.store(true, Ordering::Relaxed);
        let find = Request::FindLogins {
            page: page(SITE),
            ask: true,
        };
        browser.send(&encode(&find).unwrap());
        wait_until(|| asked() == 2);
        let look = orders.send(Command::Look);
        let lock = orders.send(Command::Lock);
        let short = Duration::from_millis(100);
        assert!(look.recv_timeout(short).is_err());
        remote.0.thinks.store(false, Ordering::Relaxed);
        // The website gets its answer, and the orders don't answer its question.
        assert!(matches!(browser.receive(), Answer::Logins { .. }));
        let Ok(Reply::Overview(overview)) = look.recv() else {
            panic!("no overview");
        };
        assert!(overview.items.is_some());
        assert!(matches!(lock.recv(), Ok(Reply::Done)));
        assert_eq!(asked(), 2);
    });
}

#[cfg(unix)]
#[test]
fn a_busy_browser_does_not_hold_up_orders() {
    use std::io::Write;

    const MESSAGES: usize = 3 * MOST_WAITING;
    serve_browser(|browser, remote, orders| {
        // The queue fills up behind this question.
        remote.0.thinks.store(true, Ordering::Relaxed);
        let unlock = orders.send(Command::Unlock);
        wait_until(|| remote.0.asked.load(Ordering::Relaxed) == 2);
        let mut sender = browser.0.try_clone().unwrap();
        let received = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let request = encode(&Request::Status).unwrap();
                let size = (request.len() as u32).to_le_bytes();
                let message = [&size[..], &request].concat();
                sender.write_all(&message.repeat(MESSAGES)).unwrap();
            });
            std::thread::sleep(Duration::from_millis(200));
            let start = Instant::now();
            let replies: Vec<_> = (0..2 * MOST_WAITING)
                .map(|_| orders.send(Command::Look))
                .collect();
            assert!(start.elapsed() < Duration::from_secs(1), "the window waits");
            scope.spawn(|| {
                for _ in 0..MESSAGES {
                    assert!(matches!(browser.receive(), Answer::Status { .. }));
                    received.fetch_add(1, Ordering::Relaxed);
                }
            });
            remote.0.thinks.store(false, Ordering::Relaxed);
            assert!(matches!(unlock.recv(), Ok(Reply::Done)));
            for reply in replies {
                assert!(matches!(reply.recv(), Ok(Reply::Overview(_))));
            }
            assert!(received.load(Ordering::Relaxed) < MOST_WAITING);
        });
    });
}

#[cfg(unix)]
#[test]
fn large_messages_that_wait_take_up_little_memory() {
    use std::io::Write;

    const MESSAGES: usize = 100;
    serve_browser(|browser, remote, orders| {
        remote.0.thinks.store(true, Ordering::Relaxed);
        let unlock = orders.send(Command::Unlock);
        wait_until(|| remote.0.asked.load(Ordering::Relaxed) == 2);
        let mut sender = browser.0.try_clone().unwrap();
        let sent = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let size = crate::launch::MESSAGE_LIMIT;
                let message = [&(size as u32).to_le_bytes()[..], &vec![0xff; size]].concat();
                for _ in 0..MESSAGES {
                    sender.write_all(&message).unwrap();
                    sent.fetch_add(1, Ordering::Relaxed);
                }
            });
            // Until no more are taken.
            let count = || sent.load(Ordering::Relaxed);
            let mut before = 0;
            wait_until(|| {
                std::thread::sleep(Duration::from_millis(500));
                std::mem::replace(&mut before, count()) == count()
            });
            assert!((1..50).contains(&count()), "{} wait", count());
            // Nothing is lost, and orders still come through.
            remote.0.thinks.store(false, Ordering::Relaxed);
            assert!(matches!(unlock.recv(), Ok(Reply::Done)));
            for _ in 0..MESSAGES {
                assert_eq!(browser.receive(), Answer::Refused(Reason::Invalid));
            }
        });
    });
}

#[cfg(unix)]
#[test]
fn the_browser_closes_in_the_middle_of_an_order() {
    let mut replies = Vec::new();
    serve_browser(|browser, remote, orders| {
        remote.0.thinks.store(true, Ordering::Relaxed);
        replies.push(orders.send(Command::ExportCsv("nowhere".into())));
        replies.push(orders.send(Command::Unlock));
        wait_until(|| remote.0.asked.load(Ordering::Relaxed) == 2);
        browser.0.shutdown(std::net::Shutdown::Both).unwrap();
        // The question closes by itself.
        wait_until(|| remote.0.ended.load(Ordering::Relaxed));
        assert_eq!(remote.0.asked.load(Ordering::Relaxed), 2);
    });
    for reply in replies {
        assert!(matches!(reply.recv(), Ok(Reply::Declined)));
        assert!(reply.recv().is_err());
    }
}

#[test]
fn pauses_and_refusals_are_only_for_websites() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    setup.wait(CHECKED_WITHIN);
    setup.person.password.replace(None);
    let path = setup.file("export");
    for _ in 0..20 {
        assert!(setup.is_declined(Command::Unlock));
        assert!(setup.is_declined(Command::Show(id)));
        assert!(setup.is_declined(Command::ExportCsv(path.clone())));
        assert!(setup.is_declined(Command::WriteTransfer(path.clone())));
    }
    assert!(!path.exists());
    assert!(setup.session.refusals.anywhere.is_empty());
    setup.session.lock();
    for number in 0..10 {
        let answer = setup.find(&format!("https://site{number}.com"));
        assert_eq!(answer, Answer::Refused(Reason::Declined));
    }
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Paused));
    assert!(setup.is_declined(Command::Unlock));
    setup.person.password.replace(Some(PASSWORD));
    setup.done(Command::Unlock);
    assert_eq!(setup.found(SITE).len(), 1);
}

#[test]
fn a_locked_vault_does_nothing_but_unlock() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    setup.session.lock();
    setup.questions();
    for command in [
        Command::Show(id),
        save_new("bank"),
        delete(id, false),
        delete(id, true),
        Command::StoreCsv(Box::default()),
        Command::ConfirmRestore,
    ] {
        assert!(matches!(setup.error(command), Error::Locked));
    }
    assert_eq!(setup.questions(), 0);
    let overview = setup.overview();
    assert!(overview.exists && overview.items.is_none() && !overview.restore_not_confirmed);
    assert_eq!(overview.protection, Some(setup.device.protection));
    assert_eq!(overview.backups, setup.backups());
    assert_eq!(overview.method, None);

    setup.done(Command::Unlock);
    setup.done(save_new("bank"));
    setup.done(save_new("Alps"));
    let items = setup.overview().items.unwrap();
    let names: Vec<_> = (items.iter())
        .map(|item| match &item.about {
            About::Login { name, .. } => name.as_str(),
            _ => panic!("not a login"),
        })
        .collect();
    assert_eq!(names, ["Alps", "bank", "example.com"]);
    setup.done(Command::Lock);
    assert!(setup.overview().items.is_none());
}

#[test]
fn seeing_a_password_needs_a_recent_check() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    setup.questions();
    assert_eq!(setup.show(id).password.reveal(), "hunter2");
    assert_eq!(setup.questions(), 0);
    setup.wait(CHECKED_WITHIN);
    setup.show(id);
    let question = Question::ShowPassword {
        login: Name::new("example.com"),
    };
    assert_eq!(setup.person.asked.take(), [question]);
    setup.show(id);
    assert_eq!(setup.questions(), 0);

    let made_up = Command::Show(ItemId::random());
    assert!(matches!(setup.error(made_up), Error::NotFound));
    setup.create_passkey_for(1);
    let passkey = setup.session.items.as_ref().unwrap().store.list()[1].id;
    assert!(is_refused(&setup.error(Command::Show(passkey))));
    let command = Command::Save {
        id: Some(passkey),
        before: Box::default(),
        login: login("x", "y"),
    };
    assert!(is_refused(&setup.error(command)));
}

/// Otherwise a program that uses the window right after the person unlocked it gets everything.
#[test]
fn one_check_shows_one_login() {
    let mut setup = setup();
    let one = setup.save(SITE, "someone", "hunter2");
    let other = setup.save("https://example.org", "someone", "hunter3");
    setup.done(Command::Lock);
    setup.done(Command::Unlock);
    setup.questions();
    setup.show(one);
    setup.show(one);
    assert_eq!(setup.questions(), 0);
    setup.person.password.replace(None);
    assert!(setup.is_declined(Command::Show(other)));
    // The no takes nothing away.
    setup.show(one);
    assert_eq!(setup.questions(), 1);
    setup.person.password.replace(Some(PASSWORD));
    assert_eq!(setup.show(other).password.reveal(), "hunter3");
    setup.show(other);
    assert_eq!(setup.questions(), 1);
    setup.show(one);
    assert_eq!(setup.questions(), 1);
    // Each check is good for one, also an unlock.
    setup.done(Command::Lock);
    setup.done(Command::Unlock);
    setup.questions();
    setup.show(other);
    assert_eq!(setup.questions(), 0);
}

/// A login that was being edited comes back on the screen with the unlock.
#[test]
fn a_login_that_is_edited_counts_as_the_one_that_is_shown() {
    let mut setup = setup();
    let edited = setup.save(SITE, "someone", "hunter2");
    let other = setup.save("https://example.org", "someone", "hunter3");
    setup.done(Command::Lock);
    assert!(matches!(setup.error(Command::Shown(edited)), Error::Locked));
    setup.done(Command::Unlock);
    setup.done(Command::Shown(edited));
    setup.questions();
    setup.show(other);
    assert_eq!(setup.questions(), 1);
    // Its own password needs no other check.
    setup.done(Command::Shown(edited));
    setup.show(edited);
    assert_eq!(setup.questions(), 0);
}

#[test]
fn the_password_of_another_vault_proves_nothing() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    setup.wait(CHECKED_WITHIN);
    exchange_vault_for(&setup, "something else");
    setup.person.finger.set(Some(Finger::Right));
    let mut damaged = fs::read(setup.places.vault()).unwrap();
    damaged.push(0);
    for is_damaged in [false, true] {
        setup.person.password.replace(Some("something else"));
        let command = if is_damaged {
            fs::write(setup.places.vault(), &damaged).unwrap();
            Command::Unlock
        } else {
            Command::Show(id)
        };
        setup.session.refusals.anywhere = vec![setup.person.time.get().steady];
        setup.error(command);
        assert_eq!(setup.session.refusals.anywhere.len(), 1);
        assert!(setup.person.sealed.borrow().is_empty() && setup.session.sealed.is_none());
        setup.person.password.replace(None);
        setup.questions();
        assert!(setup.is_declined(Command::Show(id)));
        assert_eq!(setup.questions(), 1);
    }
}

#[test]
fn a_changed_login_keeps_its_old_passwords() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "one");
    for password in ["two", "two", "three"] {
        let mut login = setup.show(id);
        let before = Box::new(login.clone());
        login.password = password.into();
        login.note = "a note".into();
        // The window can't lose them.
        login.previous.clear();
        let login = Box::new(login);
        setup.done(Command::Save {
            id: Some(id),
            before,
            login,
        });
    }
    let (items, _) = setup.on_disk(PASSWORD).unwrap();
    let [
        Entry {
            item: Item::Login(login),
            ..
        },
    ] = &items[..]
    else {
        panic!("not one login");
    };
    assert_eq!(login.password.reveal(), "three");
    assert_eq!(login.note.reveal(), "a note");
    let previous = login.previous.iter().map(|it| it.password.reveal());
    assert_eq!(previous.collect::<Vec<_>>(), ["two", "one"]);
    let newest = backup::open(&setup.backups()[0].path, &setup.code).unwrap();
    assert_eq!(newest.items, items);
}

#[test]
fn an_edit_never_brings_back_an_old_password() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "one");
    let before = setup.show(id);
    // A website changes it while the person is editing.
    setup.save(SITE, "someone", "two");
    let save = |before: &Login| Command::Save {
        id: Some(id),
        before: Box::new(before.clone()),
        login: Box::new(Login {
            note: "a note".into(),
            ..before.clone()
        }),
    };
    assert!(is_refused(&setup.error(save(&before))));
    let now = setup.show(id);
    assert_eq!(now.password.reveal(), "two");
    setup.done(save(&now));
    let now = setup.show(id);
    assert_eq!(
        (now.password.reveal(), now.note.reveal()),
        ("two", "a note")
    );

    // A yes for a related website is no reason to refuse the edit, and stays.
    let places = &setup.places;
    let (mut store, key) = {
        let keys = store::unlock(&places.vault(), &PASSWORD.into(), &setup.device.key).unwrap();
        (
            Store::load(&places.vault(), &keys.items).unwrap(),
            keys.items,
        )
    };
    let allowed = Login {
        approved_sites: vec!["related.test".into()],
        ..now.clone()
    };
    store.put(Some(id), &Item::Login(allowed), &key).unwrap();
    setup.restart();
    setup.done(Command::Unlock);
    setup.done(save(&now));
    assert_eq!(setup.show(id).approved_sites, ["related.test"]);
}

#[test]
fn weak_master_passwords_are_refused() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    let backup = setup.backups()[0].path.clone();
    let before = fs::read(setup.places.vault()).unwrap();
    let code = || RecoveryCode::parse(setup.code.words().reveal()).unwrap();
    let commands = [
        Command::Create {
            password: "Password2024!".into(),
            code: code(),
            although_backups_exist: true,
        },
        Command::ChangePassword {
            old: PASSWORD.into(),
            new: "Password2024!".into(),
            code: None,
            although_not_confirmed: true,
        },
        Command::Restore {
            backup,
            code: code(),
            password: "Password2024!".into(),
            may_replace_device: true,
        },
    ];
    for command in commands {
        let error = setup.error(command).to_string();
        assert!(error.contains("most common passwords"), "{error}");
    }
    assert_eq!(fs::read(setup.places.vault()).unwrap(), before);
}

#[test]
fn a_new_vault_is_open_at_once() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    let create = |although_backups_exist| Command::Create {
        password: NEW.into(),
        code: RecoveryCode::generate(),
        although_backups_exist,
    };
    // Never in the place of another one.
    assert!(is_refused(&setup.error(create(true))));
    assert_eq!(setup.on_disk(PASSWORD).unwrap().0.len(), 1);
    fs::remove_file(setup.places.vault()).unwrap();
    setup.restart();
    assert!(matches!(setup.error(Command::Unlock), Error::NotFound));
    assert!(is_refused(&setup.error(create(false))));
    assert!(!setup.places.has_vault());
    setup.questions();
    setup.done(create(true));
    assert_eq!(setup.overview().items, Some(vec![]));
    assert_eq!(setup.session.handle(load(SITE)), Answer::SignIn(None));
    assert_eq!(setup.questions(), 0);
    setup.done(save_new("bank"));
    assert_eq!(setup.on_disk(NEW).unwrap().0.len(), 1);
}

#[test]
fn after_a_new_password_everything_goes_on() {
    for with_code in [false, true] {
        let mut setup = Setup::with_finger(Finger::Right);
        have_everything(&mut setup);
        let new_code = with_code.then(RecoveryCode::generate);
        let words = new_code.as_ref().map(RecoveryCode::words);
        let command = setup.change_password(new_code);
        setup.person.asked.take();
        setup.prompts();
        setup.done(command);
        assert!(setup.on_disk(PASSWORD).is_err());

        let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
        assert_eq!(setup.session.handle(load(SITE)), cookies);
        assert_eq!(
            setup.session.handle(save_sign_in(SITE, b"new")),
            all_saved()
        );
        setup.done(save_new("bank"));
        assert_eq!(setup.on_disk(NEW).unwrap().0.len(), 3);
        assert_eq!(setup.questions(), 0);
        // The sealed key is the new one.
        setup.done(Command::Lock);
        setup.done(Command::Unlock);
        assert_eq!((setup.prompts(), setup.questions()), (1, 0));
        let keys = setup.on_disk(NEW).unwrap().1;
        assert_eq!(setup.person.sealed.borrow().last(), Some(&keys.items));
        if let Some(words) = words {
            let code = RecoveryCode::parse(words.reveal()).unwrap();
            let backups = setup.backups();
            assert!(!backups.is_empty());
            assert!(
                backups
                    .iter()
                    .all(|it| backup::open(&it.path, &code).is_ok())
            );
        }

        setup.restart();
        setup.person.password.replace(Some(NEW));
        let cookies = Answer::SignIn(Some(b"new"[..].into()));
        assert_eq!(setup.session.handle(load(SITE)), cookies);
    }
}

impl Setup {
    /// Changes the master password, and nothing else. Returns the file from before that.
    fn older_password(&mut self) -> Vec<u8> {
        self.done(Command::Unlock);
        let older = fs::read(self.places.vault()).unwrap();
        self.done(self.change_password(None));
        self.person.password.replace(Some(NEW));
        older
    }
}

#[test]
fn an_unlock_opens_the_file_that_the_password_was_for() {
    let mut setup = setup();
    let older = setup.older_password();
    setup.done(Command::Lock);
    files::exchange_once_read(&setup.places.vault(), older);
    setup.done(Command::Unlock);
    assert!(is_refused(&setup.error(save_new("bank"))));
}

/// The key of the items is the same before and after such a change.
#[test]
fn an_older_password_does_not_show_who_is_there() {
    let mut setup = setup();
    let older = setup.older_password();
    fs::write(setup.places.vault(), older).unwrap();
    setup.person.password.replace(Some(PASSWORD));
    let path = setup.file("move");
    assert!(is_refused(&setup.error(Command::WriteTransfer(path))));
}

#[test]
fn a_finger_does_not_open_a_file_with_an_older_password() {
    let mut setup = Setup::with_finger(Finger::Right);
    let older = setup.older_password();
    setup.done(Command::Lock);
    let newer = fs::read(setup.places.vault()).unwrap();
    fs::write(setup.places.vault(), older).unwrap();
    assert!(is_refused(&setup.error(Command::Unlock)));
    fs::write(setup.places.vault(), newer).unwrap();
    setup.person.password.take();
    setup.done(Command::Unlock);
}

#[test]
fn a_new_password_is_for_the_vault_that_was_open() {
    for with_code in [false, true] {
        let mut setup = setup();
        setup.done(Command::Unlock);
        setup.done(save_new("bank"));
        let older = fs::read(setup.places.vault()).unwrap();
        setup.done(save_new("shop"));
        files::exchange_once_read(&setup.places.vault(), older);
        setup.done(setup.change_password(with_code.then(RecoveryCode::generate)));
        assert_eq!(setup.on_disk(NEW).unwrap().0.len(), 2);
    }
}

/// Somebody put back an older vault.
#[test]
fn a_new_code_waits_until_nothing_from_a_newer_backup_is_missing() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_new("bank"));
    let older = fs::read(setup.places.vault()).unwrap();
    setup.done(save_new("shop"));
    let shop = setup.newest("shop");
    setup.done(Command::Lock);
    fs::write(setup.places.vault(), &older).unwrap();
    let new_code = |sure| Command::ChangePassword {
        old: PASSWORD.into(),
        new: NEW.into(),
        code: Some(RecoveryCode::generate()),
        although_not_confirmed: sure,
    };
    let error = setup.error(new_code(false));
    assert!(matches!(error, Error::Refused(setup::NOT_CONFIRMED)));
    assert_eq!(fs::read(setup.places.vault()).unwrap(), older);
    setup.done(Command::Unlock);
    let error = setup.error(new_code(false));
    assert!(matches!(error, Error::Refused(setup::NOT_CONFIRMED)));
    assert_eq!(setup.backups_with(shop), 1);
    setup.done(new_code(true));
}

#[test]
fn a_newer_backup_that_comes_back_stops_a_deletion_for_good() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_new("bank"));
    let older = fs::read(setup.places.vault()).unwrap();
    setup.done(save_new("shop"));
    let newest = setup.backups()[0].path.clone();
    let elsewhere = setup.file("elsewhere");
    fs::rename(&newest, &elsewhere).unwrap();
    setup.done(Command::Lock);
    fs::write(setup.places.vault(), older).unwrap();
    setup.done(Command::Unlock);
    assert!(!setup.overview().restore_not_confirmed);
    fs::rename(elsewhere, newest).unwrap();
    let bank = setup.newest("bank");
    assert!(is_refused(&setup.error(delete_anyway(bank))));
    assert!(setup.overview().restore_not_confirmed);
    setup.done(Command::ConfirmRestore);
    setup.done(delete_anyway(bank));
}

#[test]
fn sign_ins_with_an_old_key_are_not_kept() {
    let mut setup = setup();
    have_everything(&mut setup);
    // Something that can't be read is in the way.
    fs::remove_file(setup.places.sign_ins()).unwrap();
    fs::create_dir(setup.places.sign_ins()).unwrap();
    let command = setup.change_password(Some(RecoveryCode::generate()));
    let reply = setup.session.obey(command);
    assert!(matches!(reply, Reply::Unfinished(_)));
    assert!(setup.session.sign_ins.is_none());
    assert_eq!(setup.overview().items.unwrap().len(), 2);
}

#[test]
fn a_new_vault_does_not_need_the_old_device_secret() {
    let mut setup = setup();
    fs::write(setup.places.folder.join(device::FILE_NAME), "broken").unwrap();
    setup.session = Session::new(setup.places.clone(), None, setup.person.clone());
    let create = || Command::Create {
        password: NEW.into(),
        code: RecoveryCode::generate(),
        although_backups_exist: true,
    };
    // There is a vault that may need it.
    assert!(matches!(setup.error(create()), Error::Damaged(_)));
    fs::remove_file(setup.places.vault()).unwrap();
    setup.done(create());
    setup.done(save_new("bank"));
}

#[test]
fn a_new_vault_does_not_keep_the_sign_ins_of_one_that_is_gone() {
    let mut setup = setup();
    have_everything(&mut setup);
    setup.restart();
    fs::remove_file(setup.places.vault()).unwrap();
    setup.done(Command::Create {
        password: NEW.into(),
        code: RecoveryCode::generate(),
        although_backups_exist: true,
    });
    assert!(!setup.overview().sign_ins_do_not_fit);
    let load = Request::LoadSignIn { site: SITE.into() };
    assert_eq!(setup.session.handle(load), Answer::SignIn(None));
}

impl Setup {
    /// The vault's folder is empty at the start. While `written` is made for a new vault, the files
    /// `back` come back, such as from a drive that connects late. Returns where the others are, and why
    /// there is no new vault.
    fn create_while(&mut self, written: &str, back: &'static [&str]) -> (PathBuf, Error) {
        let (folder, away) = (self.places.folder.clone(), self.file("away"));
        fs::rename(&folder, &away).unwrap();
        fs::create_dir(&folder).unwrap();
        self.session = Session::new(self.places.clone(), None, self.person.clone());
        let from = away.clone();
        files::once_read(&folder.join(format!("{written}.new")), move || {
            for name in back {
                fs::rename(from.join(name), folder.join(name)).unwrap();
            }
        });
        (away, self.error(create_anyway()))
    }
}

fn create_anyway() -> Command {
    Command::Create {
        password: NEW.into(),
        code: RecoveryCode::generate(),
        although_backups_exist: true,
    }
}

#[test]
fn files_that_come_back_while_a_new_vault_is_made_stay() {
    const NAMES: [&str; 3] = [device::FILE_NAME, "vault", "sign-ins"];
    // The new device secret is written first, and then the new vault.
    for written in &NAMES[..2] {
        let mut setup = setup();
        have_everything(&mut setup);
        let folder = setup.places.folder.clone();
        let files = || NAMES.map(|name| fs::read(folder.join(name)).unwrap());
        let own = files();
        let (_, error) = setup.create_while(written, &NAMES);
        assert!(is_refused(&error));
        assert!(files() == own);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), NAMES.len());
        let answer = setup.session.handle(hint(SITE));
        assert_eq!(answer, Answer::MightHaveSignIn(true));

        setup.device = device::load(&folder).unwrap();
        setup.restart();
        setup.done(Command::Unlock);
        let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
        assert_eq!(setup.session.handle(load(SITE)), cookies);
    }
}

/// Otherwise the right password would be called wrong.
#[test]
fn a_new_device_secret_does_not_stay_beside_a_vault_that_came_back() {
    let mut setup = setup();
    have_everything(&mut setup);
    let (away, error) = setup.create_while("vault", &["vault"]);
    assert!(is_refused(&error));
    let path = setup.places.folder.join(device::FILE_NAME);
    assert!(!path.exists());
    assert_eq!(set_aside(&setup), 1);
    let error = setup.error(Command::Unlock);
    assert!(error.to_string().contains("missing or doesn't fit"));

    for name in [device::FILE_NAME, "sign-ins"] {
        fs::rename(away.join(name), setup.places.folder.join(name)).unwrap();
    }
    setup.done(Command::Unlock);
    let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
    assert_eq!(setup.session.handle(load(SITE)), cookies);
    let found = device::load(&setup.places.folder).unwrap();
    assert_eq!(found.key, setup.device.key);
}

#[test]
fn a_new_vault_takes_a_device_secret_that_came_back() {
    let mut setup = setup();
    have_everything(&mut setup);
    let (_, error) = setup.create_while(device::FILE_NAME, &[device::FILE_NAME]);
    assert!(error.to_string().contains("have just come back"));
    assert!(!setup.places.has_vault());
    setup.done(create_anyway());
    let found = device::load(&setup.places.folder).unwrap();
    assert_eq!(found.key, setup.device.key);
}

#[test]
fn a_new_vault_opens_again_after_the_device_secret_was_gone() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    fs::remove_file(setup.places.vault()).unwrap();
    fs::remove_file(setup.places.folder.join(device::FILE_NAME)).unwrap();
    setup.done(Command::Create {
        password: NEW.into(),
        code: RecoveryCode::generate(),
        although_backups_exist: true,
    });
    setup.device = device::load(&setup.places.folder).unwrap();
    setup.restart();
    setup.person.password.replace(Some(NEW));
    setup.done(Command::Unlock);
}

#[test]
fn a_device_secret_that_vanishes_is_written_again() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    fs::remove_file(setup.places.folder.join(device::FILE_NAME)).unwrap();
    let command = setup.change_password(None);
    setup.done(command);
    setup.device = device::load(&setup.places.folder).unwrap();
    setup.restart();
    setup.person.password.replace(Some(NEW));
    assert_eq!(setup.found(SITE).len(), 1);
}

/// Windows Hello and Touch ID don't need the device secret, but the next start does.
#[test]
fn a_device_secret_that_vanishes_is_written_again_without_the_password() {
    let mut setup = Setup::with_finger(Finger::Right);
    setup.save(SITE, "someone", "hunter2");
    setup.done(Command::Lock);
    let path = setup.places.folder.join(device::FILE_NAME);
    fs::remove_file(&path).unwrap();
    setup.person.password.replace(None);
    setup.done(Command::Unlock);
    let again = device::load(&setup.places.folder).unwrap();
    assert_eq!(again.key, setup.device.key);
}

#[test]
fn a_device_secret_that_was_exchanged_can_be_repaired() {
    let changes: [fn(&Path); 3] = [
        |path| {
            let other = tempfile::tempdir().unwrap();
            device::create(other.path()).unwrap();
            fs::copy(other.path().join(device::FILE_NAME), path).unwrap();
        },
        |path| fs::write(path, "broken").unwrap(),
        |path| {
            fs::remove_file(path).unwrap();
            fs::create_dir(path).unwrap();
        },
    ];
    for change in changes {
        let mut setup = setup();
        setup.save(SITE, "someone", "hunter2");
        assert!(!setup.overview().device_does_not_fit);
        let path = setup.places.folder.join(device::FILE_NAME);
        change(&path);
        setup.done(Command::Lock);
        setup.person.backups.take();
        setup.done(Command::Unlock);
        let heard = setup.person.backups.take();
        let is_told = |it: &Option<String>| {
            (it.as_ref()).is_some_and(|it| it.contains("device_does_not_fit: true"))
        };
        assert!(heard.iter().any(is_told));
        assert!(setup.overview().device_does_not_fit);
        // It may be of another vault, so only the person decides, and not while the vault is locked.
        setup.done(Command::Lock);
        assert!(matches!(setup.error(Command::RepairDevice), Error::Locked));
        setup.done(Command::Unlock);
        let start = device::load(&setup.places.folder);
        assert!(!start.is_ok_and(|it| it.key == setup.device.key));

        setup.done(Command::RepairDevice);
        assert!(!setup.overview().device_does_not_fit);
        setup.device = device::load(&setup.places.folder).unwrap();
        setup.restart();
        assert_eq!(setup.found(SITE).len(), 1);
        assert!(!setup.overview().device_does_not_fit);
        assert_eq!(set_aside(&setup), 1);
    }
}

/// Such as with a copy of the whole folder. The other vault still needs that secret.
#[test]
fn the_device_secret_of_another_vault_is_not_repaired() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    let folder = tempfile::tempdir().unwrap();
    let other = device::create(folder.path()).unwrap();
    let path = setup.places.folder.join(device::FILE_NAME);
    fs::copy(folder.path().join(device::FILE_NAME), &path).unwrap();
    setup.done(Command::Lock);
    setup.done(Command::Unlock);
    assert!(setup.overview().device_does_not_fit);
    let own = fs::read(setup.places.vault()).unwrap();
    exchange_vault(&setup);
    assert!(is_refused(&setup.error(Command::RepairDevice)));
    let found = device::load(&setup.places.folder).unwrap();
    assert_eq!(found.key, other.key);
    fs::write(setup.places.vault(), own).unwrap();
    setup.done(Command::RepairDevice);
}

#[test]
fn the_device_secret_is_repaired_while_the_vault_file_is_away() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    fs::write(setup.places.folder.join(device::FILE_NAME), "broken").unwrap();
    let own = fs::read(setup.places.vault()).unwrap();
    fs::remove_file(setup.places.vault()).unwrap();
    setup.person.backups.take();
    setup.done(Command::RepairDevice);
    let heard = setup.person.backups.take();
    assert!(matches!(&heard[..], [Some(it)] if it.contains("vault_is_missing: true")));

    fs::write(setup.places.vault(), own).unwrap();
    setup.device = device::load(&setup.places.folder).unwrap();
    setup.restart();
    assert_eq!(setup.found(SITE).len(), 1);
    assert!(!setup.hears_why_not());
}

impl Setup {
    /// Since the last look at what the person heard.
    fn hears_why_not(&self) -> bool {
        let heard = self.person.backups.take();
        (heard.iter().flatten()).any(|it| it.contains("not_usable: Some"))
    }
}

/// Otherwise they may think that they forgot it, and restore a backup.
#[test]
fn the_right_password_is_not_called_wrong_after_an_exchange() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    setup.done(Command::Lock);
    let own = fs::read(setup.places.vault()).unwrap();
    exchange_vault_for(&setup, "something else");
    setup.questions();
    assert!(is_refused(&setup.error(Command::Unlock)));
    assert_eq!(setup.questions(), 1);
    let command = setup.change_password(None);
    assert!(is_refused(&setup.error(command)));
    // The browser doesn't learn why, but the person does.
    setup.person.backups.take();
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Failed));
    assert!(setup.hears_why_not());
    setup.session.sign_ins = None;
    let answer = setup.session.handle(load(SITE));
    assert_eq!(answer, Answer::Refused(Reason::Failed));
    assert!(setup.hears_why_not());

    // A wrong password for the right file is only wrong.
    fs::write(setup.places.vault(), own).unwrap();
    setup.person.password.replace(Some("something else"));
    assert!(setup.is_declined(Command::Unlock));
    assert!(!setup.hears_why_not());
    setup.person.password.replace(Some(PASSWORD));
    setup.done(Command::Unlock);
}

/// Such as from a drive that connects late.
#[test]
fn files_that_come_after_the_start_open_with_the_right_password() {
    let folder = tempfile::tempdir().unwrap();
    let before = device::create(folder.path()).unwrap();
    // Either there was no device secret at the start, or another one.
    for device in [None, Some(before)] {
        let mut setup = setup();
        have_everything(&mut setup);
        setup.questions();
        setup.session = Session::new(setup.places.clone(), device, setup.person.clone());
        // The browser only goes on after a yes.
        if setup.session.device.is_none() {
            let answer = setup.session.handle(hint(SITE));
            assert_eq!(answer, Answer::MightHaveSignIn(true));
        }
        let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
        assert_eq!(setup.session.handle(load(SITE)), cookies);
        setup.done(Command::Unlock);
        assert_eq!(setup.questions(), 2);
        assert!(!setup.overview().device_does_not_fit);
    }
}

#[test]
fn nothing_is_made_before_somebody_makes_a_vault() {
    let mut setup = setup();
    let away = setup.file("away");
    fs::rename(&setup.places.folder, &away).unwrap();
    fs::create_dir(&setup.places.folder).unwrap();
    setup.session = Session::new(setup.places.clone(), None, setup.person.clone());
    setup.person.backups.take();
    let answer = setup.session.handle(hint(SITE));
    assert_eq!(answer, Answer::MightHaveSignIn(false));
    let answer = setup.session.handle(load(SITE));
    assert_eq!(answer, Answer::Refused(Reason::NotFound));
    assert!(matches!(setup.error(Command::Unlock), Error::NotFound));
    assert!(!setup.hears_why_not() && setup.questions() == 0);
    assert_eq!(fs::read_dir(&setup.places.folder).unwrap().count(), 0);

    // The old vault may still come, so a new one takes its secret.
    let path = |folder: &std::path::Path| folder.join(device::FILE_NAME);
    fs::copy(path(&away), path(&setup.places.folder)).unwrap();
    setup.done(Command::Create {
        password: NEW.into(),
        code: RecoveryCode::generate(),
        although_backups_exist: true,
    });
    let found = device::load(&setup.places.folder).unwrap();
    assert_eq!(found.key, setup.device.key);
}

#[test]
fn a_damaged_vault_file_is_named_at_a_question_of_a_website() {
    let mut setup = setup();
    have_everything(&mut setup);
    setup.done(Command::Lock);
    let mut file = fs::read(setup.places.vault()).unwrap();
    *file.last_mut().unwrap() ^= 1;
    fs::write(setup.places.vault(), file).unwrap();
    setup.person.backups.take();
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Failed));
    assert!(setup.hears_why_not());
    // The person knows that they said no.
    setup.person.password.replace(None);
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Declined));
    assert!(!setup.hears_why_not());
}

/// Otherwise the person may think that they forgot their password.
#[test]
fn a_missing_device_secret_is_not_called_a_wrong_password() {
    let mut setup = setup();
    have_everything(&mut setup);
    fs::remove_file(setup.places.folder.join(device::FILE_NAME)).unwrap();
    setup.session = Session::new(setup.places.clone(), None, setup.person.clone());
    setup.questions();
    assert!(
        matches!(setup.error(Command::Unlock), Error::Refused(why) if why.contains("part of your key"))
    );
    let answer = setup.session.handle(hint(SITE));
    assert_eq!(answer, Answer::Refused(Reason::Failed));
    assert_eq!(setup.questions(), 0);
}

/// Otherwise the person may restore a backup for nothing.
#[test]
fn the_window_hears_that_the_vault_opens_again() {
    let mut setup = setup();
    have_everything(&mut setup);
    let (path, away) = (setup.file("vault/device-secret"), setup.file("away"));
    fs::rename(&path, &away).unwrap();
    setup.session = Session::new(setup.places.clone(), None, setup.person.clone());
    setup.person.backups.take();
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Failed));
    assert!(setup.hears_why_not());

    fs::rename(&away, &path).unwrap();
    // This opens only the sign-ins, so nobody looks at the backups.
    let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
    assert_eq!(setup.session.handle(load(SITE)), cookies);
    let heard = setup.person.backups.take();
    assert!(matches!(&heard[..], [Some(it)] if it.contains("has_opened: true")));
}

/// The old vault may have more than its backups.
#[test]
fn a_restore_keeps_the_device_secret_that_was_open() {
    let folder = tempfile::tempdir().unwrap();
    device::create(folder.path()).unwrap();
    let other = fs::read(folder.path().join(device::FILE_NAME)).unwrap();
    for on_disk in [b"broken".to_vec(), other] {
        let mut setup = setup();
        setup.save(SITE, "someone", "hunter2");
        fs::write(setup.places.folder.join(device::FILE_NAME), on_disk).unwrap();
        let command = setup.restore(setup.backups()[0].path.clone(), false);
        assert!(matches!(
            setup.session.obey(command),
            Reply::Restored { .. }
        ));
        let found = device::load(&setup.places.folder).unwrap();
        assert_eq!(found.key, setup.device.key);
        setup.restart();
        setup.person.password.replace(Some(NEW));
        assert_eq!(setup.found(SITE).len(), 1);
    }
}

/// Such as if the person has put their old folder in place while the browser runs.
#[test]
fn a_restore_that_fails_leaves_another_vault_its_device_secret() {
    for was_open in [false, true] {
        let mut setup = setup();
        setup.save(SITE, "someone", "hunter2");
        if !was_open {
            setup.restart();
        }
        exchange_vault_for(&setup, "something else");
        let path = setup.places.folder.join(device::FILE_NAME);
        fs::remove_file(&path).unwrap();
        let other = device::create(&setup.places.folder).unwrap();
        let command = Command::Restore {
            backup: setup.backups()[0].path.clone(),
            code: RecoveryCode::generate(),
            password: NEW.into(),
            may_replace_device: false,
        };
        setup.error(command);
        let found = device::load(&setup.places.folder).unwrap();
        assert_eq!(found.key, other.key);
    }
}

#[test]
fn a_new_code_keeps_sign_ins_whose_file_is_damaged() {
    let mut setup = setup();
    have_everything(&mut setup);
    fs::write(setup.places.sign_ins(), "damaged").unwrap();
    let command = setup.change_password(Some(RecoveryCode::generate()));
    setup.done(command);
    setup.restart();
    setup.person.password.replace(Some(NEW));
    let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
    assert_eq!(setup.session.handle(load(SITE)), cookies);
}

/// The vault may only be away for now, such as with its drive.
#[test]
fn a_new_vault_keeps_the_device_secret_that_was_open() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    let path = setup.places.folder.join(device::FILE_NAME);
    fs::write(&path, "broken").unwrap();
    let own = fs::read(setup.places.vault()).unwrap();
    fs::remove_file(setup.places.vault()).unwrap();
    let create = |although_backups_exist| Command::Create {
        password: NEW.into(),
        code: RecoveryCode::generate(),
        although_backups_exist,
    };
    assert!(is_refused(&setup.error(create(false))));
    assert_eq!(fs::read(&path).unwrap(), b"broken");
    setup.done(create(true));
    let device = device::load(&setup.places.folder).unwrap();
    assert_eq!(device.key, setup.device.key);
    assert_eq!(set_aside(&setup), 1);

    fs::write(setup.places.vault(), own).unwrap();
    setup.device = device;
    setup.restart();
    assert_eq!(setup.found(SITE).len(), 1);
}

/// How many device secrets have another name now.
fn set_aside(setup: &Setup) -> usize {
    let names = fs::read_dir(&setup.places.folder).unwrap();
    let names = names.map(|it| it.unwrap().file_name().into_string().unwrap());
    names
        .filter(|it| it.starts_with("device-secret.old-"))
        .count()
}

/// The next vault may be somebody else's.
#[test]
fn a_restore_takes_no_sign_ins_along() {
    let mut setup = setup();
    have_everything(&mut setup);
    let backup = setup.backups().remove(0).path;
    let restore = setup.restore(backup, false);
    assert!(matches!(
        setup.session.obey(restore),
        Reply::Restored { .. }
    ));
    assert!(!setup.places.sign_ins().exists());
    assert!(!setup.overview().sign_ins_do_not_fit);
    let load = Request::LoadSignIn { site: SITE.into() };
    assert_eq!(setup.session.handle(load), Answer::SignIn(None));
}

#[test]
fn a_wrong_old_password_changes_nothing() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    let before = fs::read(setup.places.vault()).unwrap();
    let wrong = Command::ChangePassword {
        old: "wrong".into(),
        new: NEW.into(),
        code: Some(RecoveryCode::generate()),
        although_not_confirmed: false,
    };
    assert!(matches!(setup.error(wrong), Error::WrongKey));
    let full = files::full_disk();
    let command = setup.change_password(Some(RecoveryCode::generate()));
    assert!(matches!(setup.error(command), Error::Io(_)));
    drop(full);
    assert_eq!(fs::read(setup.places.vault()).unwrap(), before);
    assert_eq!(setup.fill(SITE, id).unwrap(), "hunter2");
}

#[test]
fn a_restored_vault_is_open_at_once() {
    let mut setup = Setup::with_finger(Finger::Right);
    have_everything(&mut setup);
    let backup = setup.backups()[0].path.clone();
    setup.done(save_new("bank"));
    let first_key = copy(&setup.person.sealed.borrow()[0]);
    let command = setup.restore(backup.clone(), false);
    let reply = setup.session.obey(command);
    let Reply::Restored {
        backup: restored,
        other_backups,
        of_unknown_codes,
    } = reply
    else {
        panic!("not restored");
    };
    assert_eq!(restored.path, backup);
    assert_eq!((other_backups.len(), of_unknown_codes.len()), (1, 0));
    let overview = setup.overview();
    assert!(overview.restore_not_confirmed);
    assert_eq!(overview.items.unwrap().len(), 2);
    // The sign-ins had another key, so the person has to sign in again.
    assert_eq!(setup.session.handle(load(SITE)), Answer::SignIn(None));
    assert_eq!(
        setup.session.handle(save_sign_in(SITE, b"new")),
        all_saved()
    );
    setup.done(save_new("other"));
    assert_ne!(*setup.person.sealed.borrow().last().unwrap(), first_key);
    setup.done(Command::Lock);
    setup.done(Command::Unlock);

    setup.done(Command::ConfirmRestore);
    assert!(!setup.overview().restore_not_confirmed);
    assert!(!files::has_old(&setup.places.vault()).unwrap());
    assert_eq!(setup.on_disk(NEW).unwrap().0.len(), 3);
}

#[test]
fn a_broken_device_secret_needs_the_recovery_code() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    let path = setup.places.folder.join(device::FILE_NAME);
    let good = fs::read(&path).unwrap();
    fs::write(&path, "broken").unwrap();
    setup.session = Session::new(setup.places.clone(), None, setup.person.clone());
    setup.questions();
    assert_eq!(setup.overview().protection, None);
    // Nobody types a password that can't work.
    assert!(matches!(setup.error(Command::Unlock), Error::Damaged(_)));
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Failed));
    let answer = setup.session.handle(hint(SITE));
    assert_eq!(answer, Answer::Refused(Reason::Failed));
    assert_eq!(setup.questions(), 0);

    // It may only have failed for now.
    fs::write(&path, good).unwrap();
    setup.done(Command::Unlock);
    fs::write(&path, "broken").unwrap();
    setup.session = Session::new(setup.places.clone(), None, setup.person.clone());
    let backup = setup.backups()[0].path.clone();
    let command = setup.restore(backup.clone(), false);
    assert!(is_refused(&setup.error(command)));
    let command = setup.restore(backup, true);
    assert!(matches!(
        setup.session.obey(command),
        Reply::Restored { .. }
    ));
    setup.device = device::load(&setup.places.folder).unwrap();
    assert_eq!(setup.overview().protection, Some(setup.device.protection));
    setup.restart();
    setup.person.password.replace(Some(NEW));
    assert_eq!(setup.found(SITE).len(), 1);
}

const CSV: &str = "url,username,password\n\
    https://a.test,me,one\n\
    https://b.test,me,two\n";

impl Setup {
    fn read_csv(&mut self, text: &str) -> (PathBuf, Box<crate::transfer::Import>) {
        let path = self.file("passwords.csv");
        fs::write(&path, text).unwrap();
        match self.session.obey(Command::ReadCsv(path.clone())) {
            Reply::Csv(import) => (path, import),
            _ => panic!("not read"),
        }
    }
}

#[test]
fn an_import_is_stored_before_its_file_may_go() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    let (path, import) = setup.read_csv(CSV);
    let read = import.file.clone();
    let delete_file = || Command::DeleteFile {
        path: path.clone(),
        read: read.clone(),
    };
    assert!(setup.on_disk(PASSWORD).unwrap().0.is_empty());
    assert!(is_refused(&setup.error(delete_file())));
    let reply = setup.session.obey(Command::StoreCsv(import));
    assert!(matches!(reply, Reply::CsvStored(2)));
    let items = setup.on_disk(PASSWORD).unwrap().0;
    assert_eq!(items.len(), 2);
    let newest = backup::open(&setup.backups()[0].path, &setup.code).unwrap();
    assert_eq!(newest.items, items);
    // Another file took its name.
    fs::write(&path, "newer").unwrap();
    assert!(is_refused(&setup.error(delete_file())));
    fs::write(&path, CSV).unwrap();
    setup.done(delete_file());
    assert!(!path.exists());
}

#[test]
fn a_file_stays_if_another_vault_takes_the_place() {
    for is_restored in [false, true] {
        let mut setup = setup();
        setup.save(SITE, "someone", "hunter2");
        let backup = setup.backups()[0].path.clone();
        let (path, import) = setup.read_csv(CSV);
        let read = import.file.clone();
        setup.session.obey(Command::StoreCsv(import));
        if is_restored {
            let command = setup.restore(backup, false);
            let reply = setup.session.obey(command);
            assert!(matches!(reply, Reply::Restored { .. }));
        } else {
            fs::remove_file(setup.places.vault()).unwrap();
            setup.done(Command::Create {
                password: NEW.into(),
                code: RecoveryCode::generate(),
                although_backups_exist: true,
            });
        }
        let command = Command::DeleteFile {
            path: path.clone(),
            read,
        };
        assert!(is_refused(&setup.error(command)));
        assert!(path.exists());
    }
}

#[test]
fn a_file_that_was_not_understood_has_to_stay() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    let (path, import) = setup.read_csv(&format!("{CSV}https://c.test,me\n"));
    let read = import.file.clone();
    assert_eq!(import.unreadable_rows, [4]);
    let reply = setup.session.obey(Command::StoreCsv(import));
    assert!(matches!(reply, Reply::CsvStored(2)));
    let error = setup.error(Command::DeleteFile { path, read });
    assert!(is_refused(&error));
}

#[test]
fn other_websites_in_a_file_need_a_yes() {
    let text = "login_uri,login_username,login_password\n\
        \"https://a.test,https://evil.net\",me,one\n";
    for confirmed in [false, true] {
        let mut setup = setup();
        setup.done(Command::Unlock);
        let (_, mut import) = setup.read_csv(text);
        assert_eq!(import.other_sites.len(), 1);
        import.other_sites[0].confirmed = confirmed;
        setup.session.obey(Command::StoreCsv(import));
        let found = setup.found("https://evil.net").len();
        assert_eq!(
            (setup.found("https://a.test").len(), found),
            (1, confirmed.into())
        );
    }
}

#[test]
fn a_full_disk_stops_an_import_and_a_deletion() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    let (path, import) = setup.read_csv(CSV);
    let read = import.file.clone();
    let before = fs::read(setup.places.vault()).unwrap();
    let backups = setup.backups();
    let full = files::full_disk();
    let error = setup.error(Command::StoreCsv(import));
    assert!(matches!(error, Error::Io(_)));
    for also_from_backups in [false, true] {
        let error = setup.error(delete(id, also_from_backups));
        assert!(matches!(error, Error::Io(_)));
    }
    drop(full);
    assert!(is_refused(&setup.error(Command::DeleteFile {
        path: path.clone(),
        read
    })));
    assert!(path.exists());
    assert_eq!(fs::read(setup.places.vault()).unwrap(), before);
    assert_eq!(setup.backups(), backups);
    assert_eq!(setup.fill(SITE, id).unwrap(), "hunter2");
    // And it works once there is room.
    setup.done(delete(id, true));
    assert_eq!(setup.backups_with(id), 0);
}

#[test]
fn moves_everything_to_another_computer() {
    let mut old = setup();
    have_everything(&mut old);
    let path = old.file("move");
    old.questions();
    let reply = old.session.obey(Command::WriteTransfer(path.clone()));
    let Reply::TransferWritten(code) = reply else {
        panic!("not written");
    };
    assert_eq!(old.person.asked.take(), [Question::WriteTransfer]);
    let (contents, _, _) = crate::transfer::read_sealed(&path, |salt| code.key(salt)).unwrap();
    assert!(contents.replaced_backup_keys.is_empty() && contents.history == Default::default());

    let mut new = setup();
    new.done(Command::Unlock);
    let wrong = Command::ReadTransfer {
        path: path.clone(),
        code: crate::recovery::TransferCode::generate(),
    };
    assert!(matches!(new.error(wrong), Error::WrongKey));
    let path_there = path.clone();
    let reply = new.session.obey(Command::ReadTransfer {
        path: path_there,
        code,
    });
    let Reply::TransferStored { report, file } = reply else {
        panic!("not stored");
    };
    assert_eq!((report.items, report.two_versions), (2, 0));
    assert_eq!(
        new.on_disk(PASSWORD).unwrap().0,
        old.on_disk(PASSWORD).unwrap().0
    );
    new.done(Command::DeleteFile {
        path: path.clone(),
        read: file,
    });
    assert!(!path.exists());
}

#[test]
fn open_sign_ins_outlast_a_damaged_file_and_a_new_password() {
    let mut setup = setup();
    have_everything(&mut setup);
    fs::write(setup.places.sign_ins(), "damaged").unwrap();
    setup.done(setup.change_password(None));
    let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
    assert_eq!(setup.session.handle(load(SITE)), cookies);
}

#[test]
fn a_file_for_another_computer_has_no_earlier_backup_keys() {
    let mut setup = setup();
    setup.done(setup.change_password(Some(RecoveryCode::generate())));
    setup.person.password.replace(Some(NEW));
    let path = setup.file("move");
    let reply = setup.session.obey(Command::WriteTransfer(path.clone()));
    let Reply::TransferWritten(code) = reply else {
        panic!("not written");
    };
    let (contents, _, _) = crate::transfer::read_sealed(&path, |salt| code.key(salt)).unwrap();
    assert!(contents.replaced_backup_keys.is_empty());
}

impl Setup {
    /// Takes these from a file of another RustyBrowser.
    fn read_transfer(&mut self, items: Vec<Entry>) -> crate::transfer::Report {
        let contents = Contents {
            items,
            ..Contents::default()
        };
        let (path, code) = (
            self.file(&format!("{:?}", ItemId::random())),
            crate::recovery::TransferCode::generate(),
        );
        crate::transfer::write_sealed(&path, &contents, |salt| code.key(salt)).unwrap();
        let reply = self.session.obey(Command::ReadTransfer { path, code });
        let Reply::TransferStored { report, .. } = reply else {
            panic!("not stored");
        };
        report
    }
}

#[test]
fn an_item_from_a_file_only_has_the_id_of_a_deleted_one_if_it_is_the_same() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_again("bank", "someone", "made-up"));
    let bank = setup.newest("bank");
    let deleted = setup.on_disk(PASSWORD).unwrap().0;
    setup.done(delete(bank, false));
    let other = Entry {
        id: bank,
        ..Entry::new(Item::Login(*login("gift", "made-up too")))
    };
    setup.read_transfer(vec![other]);
    let gift = setup.newest("gift");
    assert_ne!(gift, bank);
    // The file may be right that they belong together, so the person decides.
    assert_eq!(setup.last_copies(gift), ["bank someone"]);
    assert_eq!(setup.backups_with(bank), 1);
    // A backup with it still belongs to it.
    setup.read_transfer(deleted);
    assert_eq!(setup.newest("bank"), bank);
}

#[test]
fn a_newer_version_from_a_file_belongs_to_the_older_ones() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_again("bank", "someone", "made-up"));
    let bank = setup.newest("bank");
    let mut items = setup.on_disk(PASSWORD).unwrap().0;
    setup.done(delete(bank, false));
    let Item::Login(login) = &mut items[0].item else {
        panic!("no login");
    };
    login.replace_password("made-up too".into());
    setup.read_transfer(items);
    assert_eq!(setup.newest("bank"), bank);
}

#[test]
fn an_import_does_not_need_the_folder_for_backups() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_again("shop", "someone", "made-up shop"));
    let folder = setup.places.backups.clone();
    fs::rename(&folder, setup.file("elsewhere")).unwrap();
    fs::write(&folder, "").unwrap();
    let item = Entry::new(Item::Login(*login("bank", "made-up")));
    let id = item.id;
    setup.read_transfer(vec![item]);
    // Nobody could look whether a deleted item had this one.
    assert_ne!(setup.newest("bank"), id);
}

#[test]
fn a_computer_with_a_wrong_clock_changes_no_order() {
    let mut setup = setup();
    setup.save(SITE, "someone", "hunter2");
    setup.create_passkey_for(1);
    let (mut entries, _) = setup.on_disk(PASSWORD).unwrap();
    for entry in &mut entries {
        entry.id = ItemId::random();
        entry.changed = u64::MAX;
        match &mut entry.item {
            Item::Login(login) => login.password = "older".into(),
            Item::Passkey(passkey) => passkey.user_name = "older".into(),
            Item::NeverSave { .. } => {}
        }
    }
    setup.read_transfer(entries);
    let items = setup.overview().items.unwrap();
    assert!(items.iter().all(|item| item.changed <= now()));

    setup.create_passkey_for(1);
    setup.sign(SITE, "example.com");
    let choices = setup.person.choices.take();
    let names = choices.iter().map(|it| (it.user_name.text(), it.replaced));
    assert!(names.eq([("account 1", false), ("older", true), ("account 1", true)]));
}

#[test]
fn an_export_always_needs_a_new_check() {
    let mut setup = setup();
    have_everything(&mut setup);
    let path = setup.file("export.csv");
    setup.questions();
    for number in 0..2 {
        let path = setup.file(&format!("export{number}"));
        let reply = setup.session.obey(Command::ExportCsv(path.clone()));
        let Reply::CsvWritten(export) = reply else {
            panic!("not written");
        };
        assert!(export.csv.is_empty());
        assert_eq!(export.passkeys_left_out, 1);
        assert!(fs::read_to_string(&path).unwrap().contains("hunter2"));
        assert_eq!(setup.person.asked.take(), [Question::ExportCsv]);
        // Never over another file.
        for command in [
            Command::ExportCsv(path.clone()),
            Command::WriteTransfer(path.clone()),
        ] {
            assert!(is_refused(&setup.error(command)));
        }
        setup.questions();
    }
    setup.person.password.replace(Some("wrong"));
    assert!(setup.is_declined(Command::ExportCsv(path.clone())));
    // The vault that is on the disk now isn't the open one.
    setup.person.password.replace(Some(PASSWORD));
    exchange_vault(&setup);
    assert!(is_refused(&setup.error(Command::ExportCsv(path.clone()))));
    assert!(!path.exists());
}

#[test]
fn an_exchanged_vault_stops_all_changes() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    let import = setup.read_csv(CSV).1;
    let backups = setup.backups();
    exchange_vault(&setup);
    let exchanged = fs::read(setup.places.vault()).unwrap();
    for command in [
        save_new("bank"),
        delete(id, false),
        delete(id, true),
        Command::StoreCsv(import),
        setup.change_password(None),
        setup.change_password(Some(RecoveryCode::generate())),
        Command::ConfirmRestore,
    ] {
        assert!(is_refused(&setup.error(command)));
    }
    assert_eq!(fs::read(setup.places.vault()).unwrap(), exchanged);
    assert_eq!(setup.backups(), backups);
    assert_eq!(setup.backups_with(id), 1);
}

#[test]
fn an_unlock_never_exchanges_an_open_vault() {
    let mut setup = setup();
    have_everything(&mut setup);
    let summaries = setup.overview().items;
    exchange_vault(&setup);
    assert!(is_refused(&setup.error(Command::Unlock)));
    assert_eq!(setup.overview().items, summaries);
    let cookies = Answer::SignIn(Some(b"cookie"[..].into()));
    assert_eq!(setup.session.handle(load(SITE)), cookies);
    // Nor a locked one. The person can have the other one after the next start.
    setup.done(Command::Lock);
    assert!(is_refused(&setup.error(Command::Unlock)));
    setup.restart();
    setup.done(Command::Unlock);
    assert!(setup.overview().items.unwrap().is_empty());
}

#[test]
fn an_item_can_be_deleted_for_good() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    setup.done(save_new("bank"));
    let newest = setup.backups()[0].path.clone();
    fs::copy(&newest, setup.places.backups.join("a copy")).unwrap();
    setup.done(save_new("other"));
    // Whoever has the code could still read parts of this one.
    let mut damaged = fs::read(&newest).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(setup.places.backups.join("damaged"), damaged).unwrap();
    fs::write(setup.places.backups.join("foreign"), "of someone else").unwrap();

    setup.done(delete(id, true));
    fs::remove_file(setup.places.backups.join("foreign")).unwrap();
    assert_eq!(setup.backups_with(id), 0);
    // The new one, and the first one, from before there was anything.
    assert_eq!(setup.backups().len(), 2);
    let left = setup.on_disk(PASSWORD).unwrap().0;
    assert_eq!(left.len(), 2);
    let newest = backup::open(&setup.backups()[0].path, &setup.code).unwrap();
    assert_eq!(newest.items, left);
    assert!(matches!(setup.error(delete(id, true)), Error::NotFound));

    // Older backups that don't have the item stay, and so does one that was only deleted.
    let before = setup.backups().len();
    setup.done(save_new("later"));
    let summaries = setup.overview().items.unwrap();
    let find = |wanted: &str| {
        let is_it =
            |it: &&Summary| matches!(&it.about, About::Login { name, .. } if name == wanted);
        summaries.iter().find(is_it).unwrap().id
    };
    setup.done(delete(find("bank"), false));
    let newest = backup::open(&setup.backups()[0].path, &setup.code).unwrap();
    assert_eq!(newest.items, setup.on_disk(PASSWORD).unwrap().0);
    assert!(setup.backups_with(find("bank")) > 0);
    setup.done(delete(find("later"), true));
    assert_eq!(setup.backups_with(find("later")), 0);
    assert!(setup.backups().len() > before);
}

#[test]
fn backups_of_another_vault_with_the_same_code_are_left_to_the_person() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    let mut contents = backup::open(&setup.backups()[0].path, &setup.code).unwrap();
    contents.history = History::begin();
    let elsewhere = setup.file("elsewhere");
    let foreign = backup::write(&elsewhere, &setup.code.backup_key(), &contents).unwrap();
    let copy = setup.places.backups.join(foreign.file_name().unwrap());
    fs::copy(foreign, &copy).unwrap();
    let name = format!("{:?}", copy.file_name().unwrap());
    let name = name.trim_matches('"');

    let before = setup.backups();
    let Reply::InForeignBackups(files) = setup.session.obey(delete(id, true)) else {
        panic!("deleted");
    };
    assert_eq!(files, std::slice::from_ref(&copy));
    assert_eq!(setup.backups(), before);
    assert_eq!(setup.on_disk(PASSWORD).unwrap().0.len(), 1);

    // The person hears at once that the old code still opens it.
    setup.person.backups.take();
    setup.done(setup.change_password(Some(RecoveryCode::generate())));
    let heard = setup.person.backups.take().pop().unwrap().unwrap();
    let (_, of_earlier_codes) = heard.split_once("foreign_of_earlier_codes").unwrap();
    assert!(of_earlier_codes.contains(name) && copy.exists());
}

/// A login with a user name, as it would be in a file for an import.
fn save_again(name: &str, username: &str, password: &str) -> Command {
    let login = Login {
        username: username.into(),
        ..*login(name, password)
    };
    Command::Save {
        id: None,
        before: Box::default(),
        login: Box::new(login),
    }
}

impl Setup {
    /// The item with this name that was added last.
    fn newest(&mut self, wanted: &str) -> ItemId {
        let open = self.session.opened().unwrap();
        let is_it =
            |it: &&Summary| matches!(&it.about, About::Login { name, .. } if name == wanted);
        open.store.list().iter().rfind(is_it).unwrap().id
    }

    /// How many backups have this password, in whatever item.
    fn backups_with_password(&self, password: &str) -> usize {
        let has_it = |entry: &Entry| match &entry.item {
            Item::Login(login) => {
                let mut previous = login.previous.iter();
                login.password.reveal() == password
                    || previous.any(|it| it.password.reveal() == password)
            }
            _ => false,
        };
        let backups = self.backups().into_iter();
        let contents = backups.map(|it| backup::open(&it.path, &self.code).unwrap());
        contents.filter(|it| it.items.iter().any(has_it)).count()
    }

    fn last_copies(&mut self, id: ItemId) -> Vec<String> {
        let Reply::LastCopies(lost) = self.session.obey(delete(id, true)) else {
            panic!("another reply");
        };
        let name = |about: &About| match about {
            About::Login { name, username, .. } => format!("{name} {username}"),
            other => other.look().1.to_owned(),
        };
        let version = |it: &setup::LastCopy| if it.other_stays { ", a version" } else { "" };
        let all = lost.into_iter();
        all.map(|it| format!("{}{}", name(&it.about), version(&it)))
            .collect()
    }
}

#[test]
fn deleting_for_good_also_finds_the_same_password_in_another_item() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    // Imported, deleted, and imported again. Later the website got a new password.
    setup.done(save_again("bank", "someone", "made-up"));
    let first = setup.newest("bank");
    setup.done(delete(first, false));
    setup.done(save_again("bank", "someone", "made-up"));
    let second = setup.newest("bank");
    // Another account with the same password stays, so the password has to stay too.
    setup.done(save_again("other", "someone", "made-up"));
    let other = setup.newest("other");
    setup.done(delete(second, true));
    assert_eq!(
        (setup.backups_with(first), setup.backups_with(second)),
        (1, 0)
    );

    assert_eq!(setup.last_copies(other), ["bank someone"]);
    setup.done(Command::Delete {
        id: other,
        also_from_backups: true,
        although_last_copies: true,
    });
    assert_eq!(setup.backups_with_password("made-up"), 0);

    // The same goes for one that isn't ours to remove.
    setup.done(save_again("shop", "someone", "made-up too"));
    let mut contents = backup::open(&setup.backups()[0].path, &setup.code).unwrap();
    contents.history = History::begin();
    contents.items = vec![Entry::new(Item::Login(*login("shop", "made-up too")))];
    let elsewhere = setup.file("elsewhere");
    let foreign = backup::write(&elsewhere, &setup.code.backup_key(), &contents).unwrap();
    let copy = setup.places.backups.join(foreign.file_name().unwrap());
    fs::copy(foreign, &copy).unwrap();
    let shop = setup.newest("shop");
    let reply = setup.session.obey(delete(shop, true));
    assert!(matches!(reply, Reply::InForeignBackups(files) if files == [copy]));
}

fn save_note(name: &str, password: &str, note: &str) -> Command {
    let login = Login {
        note: note.into(),
        ..*login(name, password)
    };
    Command::Save {
        id: None,
        before: Box::default(),
        login: Box::new(login),
    }
}

fn delete_anyway(id: ItemId) -> Command {
    Command::Delete {
        id,
        also_from_backups: true,
        although_last_copies: true,
    }
}

#[test]
fn deleting_for_good_also_finds_the_same_note_in_another_item() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_note("door", "", "1234"));
    let first = setup.newest("door");
    setup.done(delete(first, false));
    setup.done(save_note("front door", "", "1234"));
    let second = setup.newest("front door");
    assert_eq!(setup.last_copies(second), ["door "]);
    setup.done(delete_anyway(second));
    assert_eq!(setup.backups_with(first), 0);
}

#[test]
fn deleting_for_good_names_an_older_version_with_another_id() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    for name in ["door", "front door"] {
        setup.done(save_note("door", "", "1234"));
        let first = setup.newest("door");
        let mut items = setup.on_disk(PASSWORD).unwrap().0;
        setup.done(delete(first, false));
        // Changed on another computer.
        let Item::Login(login) = &mut items.last_mut().unwrap().item else {
            panic!("no login");
        };
        login.name = name.into();
        login.note = "5678".into();
        setup.read_transfer(items);
        let second = setup.newest(name);
        assert_ne!(first, second);
        assert_eq!(setup.last_copies(second), ["door "]);
        setup.done(delete_anyway(second));
        assert_eq!(setup.backups_with(first), 0);
    }
    // Typed again by hand.
    setup.done(save_note("door", "made-up", "1234"));
    let first = setup.newest("door");
    setup.done(delete(first, false));
    setup.done(save_note("door", "made-up too", "5678"));
    let second = setup.newest("door");
    assert_eq!(setup.last_copies(second), ["door "]);
}

#[test]
fn a_version_with_another_id_stays_too() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_new("other"));
    setup.done(save_note("door", "", "1234"));
    let first = setup.newest("door");
    let mut items = setup.on_disk(PASSWORD).unwrap().0;
    // Changed on another computer.
    let Item::Login(login) = &mut items[1].item else {
        panic!("no login");
    };
    login.note = "5678".into();
    setup.read_transfer(items);
    assert_ne!(setup.newest("door"), first);
    setup.done(delete(first, false));
    let other = setup.newest("other");
    assert_eq!(setup.last_copies(other), ["door , a version"]);
}

#[test]
fn a_note_of_many_logins_removes_no_backup() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_note("mail", "made-up mail", "work"));
    let mail = setup.newest("mail");
    setup.done(delete(mail, false));
    setup.done(save_note("shop", "made-up shop", "work"));
    let shop = setup.newest("shop");
    setup.done(delete(shop, true));
    assert_eq!((setup.backups_with(mail), setup.backups_with(shop)), (1, 0));
    // The same without a password, as long as the vault has it elsewhere.
    setup.done(save_note("one", "", "work"));
    setup.done(save_note("two", "", "work"));
    let one = setup.newest("one");
    setup.done(delete(one, true));
    assert_eq!((setup.backups_with(mail), setup.backups_with(one)), (1, 0));
}

#[test]
fn deleting_for_good_leaves_older_versions_of_what_stays() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_note("door", "", "1234"));
    let first = setup.newest("door");
    let before = setup.show(first);
    setup.done(Command::Save {
        id: Some(first),
        login: Box::new(Login {
            note: "5678".into(),
            ..before.clone()
        }),
        before: Box::new(before),
    });
    setup.done(save_note("door", "", "of another door"));
    let second = setup.newest("door");
    setup.done(delete(second, true));
    // Two older ones and the new one.
    assert_eq!(
        (setup.backups_with(first), setup.backups_with(second)),
        (3, 0)
    );
}

/// Each item has a host of its own, which all its versions keep, and each secret starts with it.
#[test]
fn nothing_is_left_after_deleting_for_good() {
    fn host(item: &Item) -> &str {
        let Item::Login(login) = item else {
            panic!("no login");
        };
        &login.addresses[0].url
    }
    fn secrets_of(item: &Item) -> Vec<&str> {
        let Item::Login(login) = item else {
            panic!("no login");
        };
        let older = login.previous.iter().map(|it| &it.password);
        let all = older.chain([&login.password, &login.note]);
        all.map(SecretString::reveal)
            .filter(|it| !it.is_empty())
            .collect()
    }
    fn change(login: &mut Login, number: u64) {
        let secret = |what| format!("{} {what} {number}", login.addresses[0].url);
        match number % 4 {
            0 => login.name = secret("name"),
            1 => login.replace_password(secret("password").as_str().into()),
            _ => login.note = secret("note").as_str().into(),
        }
    }

    let mut deleted = 0;
    // Hundreds of others were fine too, but take minutes.
    for seed in [3, 4] {
        let mut state: u64 = seed;
        let mut random = move |below: usize| {
            state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(11);
            (state >> 33) as usize % below
        };
        let mut setup = setup();
        setup.done(Command::Unlock);
        // What another computer has.
        let mut others: Vec<Entry> = Vec::new();
        for number in 0..40 {
            let items = setup.overview().items.unwrap();
            let step = random(9);
            if items.is_empty() || step == 0 {
                let mut login = *login("door", "");
                login.addresses = vec![Address {
                    url: format!("https://a{number}.test/"),
                    matching: Matching::WholeSite,
                }];
                change(&mut login, 2 + random(2) as u64);
                setup.done(Command::Save {
                    id: None,
                    before: Box::default(),
                    login: Box::new(login),
                });
                continue;
            }
            let id = items[random(items.len())].id;
            match step {
                1 | 2 => {
                    let before = setup.show(id);
                    let mut login = before.clone();
                    change(&mut login, number);
                    setup.done(Command::Save {
                        id: Some(id),
                        before: Box::new(before),
                        login: Box::new(login),
                    });
                }
                3 => setup.done(delete(id, false)),
                4 => {
                    let password = setup.person.password.borrow().unwrap();
                    others = setup.on_disk(password).unwrap().0;
                }
                5 | 6 => {
                    for entry in &mut others {
                        if let Item::Login(login) = &mut entry.item {
                            change(login, 100 + number + random(4) as u64);
                        }
                    }
                    setup.read_transfer(others.clone());
                }
                7 => {
                    let backups = setup.backups();
                    let chosen = backups[random(backups.len())].path.clone();
                    let reply = setup.session.obey(setup.restore(chosen, false));
                    assert!(matches!(reply, Reply::Restored { .. }));
                    setup.person.password.replace(Some(NEW));
                    setup.done(Command::ConfirmRestore);
                }
                _ => {
                    let password = setup.person.password.borrow().unwrap();
                    let before = setup.on_disk(password).unwrap().0;
                    let gone = before.iter().find(|it| it.id == id).unwrap();
                    if !matches!(setup.session.obey(delete(id, true)), Reply::Done) {
                        setup.done(delete_anyway(id));
                    }
                    deleted += 1;
                    let left = setup.on_disk(password).unwrap().0;
                    let known: Vec<_> = left.iter().flat_map(|it| secrets_of(&it.item)).collect();
                    for backup in setup.backups() {
                        let contents = backup::open(&backup.path, &setup.code).unwrap();
                        for entry in &contents.items {
                            // Another version that the person still has.
                            let stays = left.iter().any(|it| it.id == entry.id);
                            let is_left = host(&entry.item) == host(&gone.item)
                                && secrets_of(&entry.item).iter().any(|it| !known.contains(it));
                            assert!(stays || !is_left, "seed {seed}, step {number}");
                        }
                    }
                }
            }
        }
    }
    assert!(deleted > 5, "only {deleted}");
}

#[test]
fn a_file_that_is_read_twice_changed_nothing_on_both_computers() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_note("door", "", "1234"));
    let door = setup.newest("door");
    let older = setup.on_disk(PASSWORD).unwrap().0;
    let before = setup.show(door);
    setup.done(Command::Save {
        id: Some(door),
        login: Box::new(Login {
            note: "5678".into(),
            ..before.clone()
        }),
        before: Box::new(before),
    });
    let newer = setup.on_disk(PASSWORD).unwrap().0;
    setup.done(delete(door, false));
    for _ in 0..2 {
        assert_eq!(setup.read_transfer(older.clone()).two_versions, 0);
    }
    assert_eq!(setup.overview().items.unwrap().len(), 1);
    // Now it was.
    assert_eq!(setup.read_transfer(newer).two_versions, 1);
}

#[test]
fn deleting_for_good_also_finds_the_same_passkey_in_another_item() {
    let mut setup = setup();
    setup.create_passkey(SITE, "example.com", vec![]);
    let open = setup.session.opened().unwrap();
    let first = open.store.list()[0].id;
    let passkey = open.store.get(first, &open.key).unwrap();
    open.store.remove(first, &open.key).unwrap();
    let second = open.store.put(None, &passkey, &open.key).unwrap();
    setup.done(save_new("bank"));
    assert_eq!(setup.backups_with(first), 1);
    setup.done(delete(second, true));
    assert_eq!(
        (setup.backups_with(first), setup.backups_with(second)),
        (0, 0)
    );
}

#[test]
fn a_login_without_a_password_is_not_the_same_as_another_one() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_again("one", "", ""));
    let one = setup.newest("one");
    setup.done(delete(one, false));
    setup.done(save_again("two", "", ""));
    let two = setup.newest("two");
    setup.done(delete(two, true));
    assert_eq!((setup.backups_with(one), setup.backups_with(two)), (1, 0));
}

#[test]
fn the_last_copies_of_other_deleted_logins_are_named_first() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    for name in ["bank", "shop", "mail"] {
        setup.done(save_again(name, "someone", &format!("made-up {name}")));
    }
    let (bank, shop, mail) = (
        setup.newest("bank"),
        setup.newest("shop"),
        setup.newest("mail"),
    );
    // Every backup with something in it has the bank too, but the vault still has the shop.
    setup.done(delete(mail, false));
    let before = (setup.backups(), fs::read(setup.places.vault()).unwrap());
    assert_eq!(setup.last_copies(bank), ["mail someone"]);
    let after = (setup.backups(), fs::read(setup.places.vault()).unwrap());
    assert!(before == after);
    assert_eq!(setup.backups_with(mail), 1);
    // What is in the vault under another number isn't lost.
    setup.done(save_again("mail", "someone", "made-up mail"));
    setup.done(delete(bank, true));
    assert_eq!((setup.backups_with(bank), setup.backups_with(mail)), (0, 0));
    assert!(setup.backups_with(shop) > 0);

    // The person knows.
    let mail = setup.newest("mail");
    setup.done(delete(mail, false));
    assert_eq!(setup.last_copies(shop), ["mail someone"]);
    setup.done(Command::Delete {
        id: shop,
        also_from_backups: true,
        although_last_copies: true,
    });
    assert_eq!((setup.backups_with(shop), setup.backups_with(mail)), (0, 0));
}

#[test]
fn deleting_for_good_pushes_out_no_other_backup() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_again("mail", "someone", "made-up mail"));
    let mail = setup.newest("mail");
    setup.done(delete(mail, false));
    for name in ["one", "two", "bank"] {
        setup.done(save_again(name, "someone", &format!("made-up {name}")));
    }
    assert_eq!((setup.backups().len(), setup.backups_with(mail)), (5, 1));
    let bank = setup.newest("bank");
    setup.done(delete(bank, true));
    assert_eq!((setup.backups_with(bank), setup.backups_with(mail)), (0, 1));
}

#[test]
fn a_late_backup_does_not_hide_what_is_lost() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_again("mail", "someone", "made-up mail"));
    setup.done(save_again("bank", "someone", "made-up bank"));
    let (mail, bank) = (setup.newest("mail"), setup.newest("bank"));
    setup.done(delete(mail, false));
    for name in ["one", "two"] {
        setup.done(save_again(name, "someone", &format!("made-up {name}")));
    }
    // This one has no backup yet, and that will push out the first one with only the mail.
    let open = setup.session.opened().unwrap();
    let item = Item::Login(*login("three", "made-up three"));
    open.store.put(None, &item, &open.key).unwrap();
    assert_eq!(setup.last_copies(bank), ["mail someone"]);
}

#[test]
fn deleting_for_good_also_finds_older_passwords_in_another_item() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_again("bank", "someone", "made-up old"));
    let first = setup.newest("bank");
    setup.done(delete(first, false));
    setup.done(save_again("bank", "someone", "made-up old"));
    let second = setup.newest("bank");
    let before = Box::new(setup.show(second));
    let login = Box::new(Login {
        password: "made-up new".into(),
        ..*before.clone()
    });
    setup.done(Command::Save {
        id: Some(second),
        before,
        login,
    });
    // The vault still has the newer password, but that says nothing about the older one.
    setup.done(save_again("other", "someone", "made-up new"));
    setup.done(delete(second, true));
    assert_eq!(setup.backups_with_password("made-up old"), 0);
}

#[test]
fn a_login_is_not_named_as_lost_with_itself() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_again("bank", "someone", "made-up bank"));
    let bank = setup.newest("bank");
    let before = Box::new(setup.show(bank));
    let login = Box::new(Login {
        username: "someone else".into(),
        ..*before.clone()
    });
    setup.done(Command::Save {
        id: Some(bank),
        before,
        login,
    });
    let newest = setup.backups()[0].path.clone();
    let mut damaged = fs::read(&newest).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(newest, damaged).unwrap();
    setup.done(delete(bank, true));
}

#[test]
fn only_what_is_really_lost_is_named() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_again("early", "someone", "made-up early"));
    setup.done(save_again("shop", "someone", "made-up shop"));
    let (early, shop) = (setup.newest("early"), setup.newest("shop"));
    setup.done(delete(early, false));
    // The first backup keeps the other one.
    setup.done(delete(shop, true));
    assert_eq!(
        (setup.backups_with(early), setup.backups_with(shop)),
        (1, 0)
    );

    setup.done(save_again("bank", "someone", "made-up bank"));
    let bank = setup.newest("bank");
    setup.done(save_again("changed", "someone", "made-up changed"));
    let changed = setup.newest("changed");
    let before = Box::new(setup.show(changed));
    let login = Box::new(Login {
        username: "someone else".into(),
        ..*before.clone()
    });
    setup.done(Command::Save {
        id: Some(changed),
        before,
        login,
    });
    setup.done(save_again("mail", "someone", "made-up mail"));
    let mail = setup.newest("mail");
    // More than one backup has it.
    setup.done(save_again("other", "someone", "made-up other"));
    setup.done(delete(mail, false));
    // The vault still has the changed one, but not with this user name.
    assert_eq!(
        setup.last_copies(bank),
        ["mail someone", "changed someone, a version"]
    );
}

#[test]
fn an_older_version_that_stays_is_no_copy() {
    let changes = [("someone", "made-up 2"), ("else", "made-up 3")];
    // Without a change, the backup that stays has all of it.
    for changes in [&[][..], &changes[..1], &changes] {
        let mut setup = setup();
        setup.done(Command::Unlock);
        setup.done(save_again("bank", "someone", "made-up 1"));
        let bank = setup.newest("bank");
        setup.done(save_again("shop", "someone", "made-up shop"));
        let shop = setup.newest("shop");
        for (username, password) in changes {
            let before = Box::new(setup.show(bank));
            let login = Box::new(Login {
                username: (*username).into(),
                password: (*password).into(),
                ..*before.clone()
            });
            let id = Some(bank);
            setup.done(Command::Save { id, before, login });
        }
        setup.done(delete(bank, false));
        if let Some((username, _)) = changes.last() {
            let newest = format!("bank {username}, a version");
            assert_eq!(setup.last_copies(shop), [newest]);
        } else {
            setup.done(delete(shop, true));
        }
    }
}

#[test]
fn another_login_with_the_same_details_is_no_copy() {
    // What the deleted login shares with the bank, which is in the vault or goes itself.
    for (username, password) in [("someone", ""), ("", "made-up"), ("someone", "made-up")] {
        for deleted in ["shop", "bank"] {
            let mut setup = setup();
            setup.done(Command::Unlock);
            setup.done(save_again("bank", "someone", "made-up"));
            setup.done(save_again("shop", "someone", "made-up shop"));
            setup.done(save_again("mail", username, password));
            let (mail, id) = (setup.newest("mail"), setup.newest(deleted));
            setup.done(delete(mail, false));
            assert_eq!(setup.last_copies(id), [format!("mail {username}")]);
        }
    }
}

#[test]
fn what_was_only_added_to_a_login_is_no_loss() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    setup.done(save_again("shop", "someone", "made-up shop"));
    let shop = setup.newest("shop");
    let address = |url: &str| Address {
        url: url.into(),
        matching: Matching::ExactHost,
    };
    let mut first = login("bank", "");
    first.addresses.push(address(SITE));
    setup.done(Command::Save {
        id: None,
        before: Box::default(),
        login: first,
    });
    let bank = setup.newest("bank");
    let before = Box::new(setup.show(bank));
    let mut login = login("bank", "made-up bank");
    login.username = "someone".into();
    login.note = "made-up".into();
    login.addresses = vec![address("https://example.org"), address(SITE)];
    let id = Some(bank);
    setup.done(Command::Save { id, before, login });
    setup.done(delete(shop, true));
}

#[test]
fn deleting_for_good_finds_what_an_interrupted_restore_left() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    let left_over = setup.places.folder.join("restored");
    files::make_private_folder(&left_over).unwrap();
    fs::copy(setup.places.vault(), left_over.join("vault")).unwrap();
    setup.done(delete(id, true));
    assert!(!left_over.exists());
}

#[test]
fn nothing_is_deleted_for_good_before_a_restore_is_confirmed() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    let command = setup.restore(setup.backups()[0].path.clone(), false);
    assert!(matches!(
        setup.session.obey(command),
        Reply::Restored { .. }
    ));
    let before = setup.backups_with(id);
    assert!(is_refused(&setup.error(delete(id, true))));
    assert_eq!(setup.backups_with(id), before);
    assert_eq!(setup.on_disk(NEW).unwrap().0.len(), 1);
    setup.done(Command::ConfirmRestore);
    setup.done(delete(id, true));
    assert_eq!(setup.backups_with(id), 0);
    assert!(setup.on_disk(NEW).unwrap().0.is_empty());
}

#[test]
fn the_vault_opens_again_without_the_master_password() {
    let mut setup = Setup::with_finger(Finger::Right);
    let id = setup.save(SITE, "someone", "hunter2");
    let overview = setup.overview();
    assert_eq!(overview.method, Some(Method::TouchId));
    assert!(!overview.method_needs_password);
    // The first time needs the master password.
    assert_eq!((setup.questions(), setup.prompts()), (2, 0));
    setup.wait(OPEN_FOR_WITH_METHOD - Duration::from_secs(1));
    setup.fill(SITE, id).unwrap();
    assert_eq!((setup.questions(), setup.prompts()), (0, 0));
    setup.wait(Duration::from_secs(1));
    assert_eq!(setup.look(SITE, false), Answer::Refused(Reason::Locked));
    assert!(setup.session.items.is_none());
    setup.fill(SITE, id).unwrap();
    assert_eq!((setup.questions(), setup.prompts()), (0, 1));
    setup.done(Command::Lock);
    setup.done(Command::Unlock);
    assert_eq!(setup.person.prompts.take(), [Question::UnlockByPerson]);

    // Each passkey and each export needs a new one, and so do many logins.
    setup.create_passkey(SITE, "example.com", vec![]);
    setup.sign(SITE, "example.com");
    assert_eq!((setup.questions(), setup.prompts()), (0, 2));
    setup.session.obey(Command::ExportCsv(setup.file("export")));
    for _ in 0..=MOST_LOGINS {
        setup.fill(SITE, id).unwrap();
    }
    assert_eq!((setup.questions(), setup.prompts()), (0, 2));

    // A new start of the browser needs the master password.
    setup.restart();
    setup.fill(SITE, id).unwrap();
    assert_eq!((setup.questions(), setup.prompts()), (1, 0));
}

#[test]
fn a_method_works_only_after_the_master_password() {
    let mut setup = setup();
    setup.done(Command::Unlock);
    // As if the person has just turned it on.
    setup.person.finger.set(Some(Finger::Right));
    for _ in 0..2 {
        let overview = setup.overview();
        assert_eq!(overview.method, None);
        assert!(overview.method_needs_password);
        setup.wait(OPEN_FOR_WITH_METHOD);
    }
    setup.done(Command::Unlock);
    let overview = setup.overview();
    assert_eq!(overview.method, Some(Method::TouchId));
    assert!(!overview.method_needs_password);
}

#[test]
fn the_vault_locks_itself_behind_an_open_prompt() {
    let short = Duration::from_millis(20);
    for (left, stays_open) in [(short, false), (MINUTE, true)] {
        let mut setup = Setup::with_finger(Finger::Declines);
        setup.save(SITE, "someone", "hunter2");
        setup.wait(OPEN_FOR_WITH_METHOD - TIME_TO_READ - left);
        setup.person.thinks.set(Duration::ZERO);
        // Only the real time passes, so nothing afterwards can have locked it.
        setup.person.waits.set(10 * short);
        assert!(setup.is_declined(Command::ExportCsv(setup.file("export"))));
        assert_eq!(setup.session.items.is_some(), stays_open);
        // Whoever answers opens it again.
        setup.person.finger.set(Some(Finger::Right));
        setup.person.thinks.set(TIME_TO_READ);
        let reply = setup.session.obey(Command::ExportCsv(setup.file("export")));
        assert!(matches!(reply, Reply::CsvWritten(_)));
    }
}

#[test]
fn without_a_method_nothing_changes() {
    let mut setup = setup();
    let id = setup.save(SITE, "someone", "hunter2");
    setup.wait(OPEN_FOR - Duration::from_secs(1));
    setup.fill(SITE, id).unwrap();
    assert_eq!(setup.prompts(), 0);
    assert!(setup.session.sealed.is_none());
}

#[test]
fn a_yes_with_another_key_is_worth_nothing() {
    let mut setup = Setup::with_finger(Finger::Lies);
    let id = setup.save(SITE, "someone", "hunter2");
    setup.create_passkey(SITE, "example.com", vec![]);
    setup.person.password.replace(None);
    setup.questions();
    setup.prompts();
    // For what is open, and for what is locked.
    for _ in 0..2 {
        let answer = setup.sign(SITE, "example.com");
        assert_eq!(answer, Answer::Refused(Reason::Declined));
        assert!(setup.is_declined(Command::ExportCsv(setup.file("export"))));
        assert!(setup.is_declined(Command::Unlock));
        // Each time the master password was asked for instead.
        assert_eq!((setup.questions(), setup.prompts()), (3, 3));
        setup.done(Command::Lock);
        assert!(setup.session.items.is_none());
        setup.wait(CHECKED_WITHIN);
    }
    assert!(!setup.file("export").exists());
    setup.person.password.replace(Some(PASSWORD));
    assert_eq!(setup.fill(SITE, id).unwrap(), "hunter2");
}

/// Somebody puts a vault of their own in place, and the system's prompt returns its key.
#[test]
fn a_key_that_fits_another_vault_does_not_open_it() {
    let mut setup = Setup::with_finger(Finger::First);
    exchange_vault(&setup);
    let (_, theirs) = setup.on_disk(PASSWORD).unwrap();
    setup.person.sealed.borrow_mut().push(theirs.items);
    let theirs = fs::read(setup.places.vault()).unwrap();
    // The person's own one.
    let code = RecoveryCode::generate();
    fs::remove_file(setup.places.vault()).unwrap();
    setup::create(&setup.places, &PASSWORD.into(), &setup.device, COST, &code).unwrap();
    setup.done(Command::Unlock);
    setup.done(Command::Lock);
    fs::write(setup.places.vault(), theirs).unwrap();
    setup.person.password.replace(None);
    assert!(setup.is_declined(Command::Unlock));
    assert!(setup.session.items.is_none());
}

#[test]
fn a_key_from_before_a_new_password_opens_nothing() {
    let mut setup = Setup::with_finger(Finger::First);
    setup.save(SITE, "someone", "hunter2");
    let command = setup.change_password(Some(RecoveryCode::generate()));
    setup.done(command);
    setup.done(Command::Lock);
    setup.person.password.replace(None);
    assert!(setup.is_declined(Command::Unlock));

    // The file changed behind the vault's back, so the kept key is the old one.
    let mut setup = Setup::with_finger(Finger::Right);
    setup.save(SITE, "someone", "hunter2");
    setup.done(Command::Lock);
    let (old, new) = (PASSWORD.into(), NEW.into());
    let code = RecoveryCode::generate();
    let (places, device) = (&setup.places, &setup.device);
    let file = store::read(&places.vault()).unwrap();
    let changed =
        setup::change_password(places, &file, &old, &new, device, COST, Some(&code), false);
    assert!(changed.is_ok());
    assert!(is_refused(&setup.error(Command::Unlock)) && setup.session.items.is_none());
    // It counts as another vault until the next start.
    setup.person.password.replace(Some(NEW));
    assert!(is_refused(&setup.error(Command::Unlock)));
    setup.restart();
    setup.done(Command::Unlock);
}

#[test]
fn a_closed_prompt_is_a_refusal() {
    let mut setup = Setup::with_finger(Finger::Declines);
    setup.save(SITE, "someone", "hunter2");
    setup.session.lock();
    setup.questions();
    for _ in 0..MOST_REFUSALS {
        assert_eq!(setup.find(SITE), Answer::Refused(Reason::Declined));
    }
    assert_eq!(setup.find(SITE), Answer::Refused(Reason::Paused));
    assert_eq!(setup.questions(), 0, "asked again after a no");
    assert_eq!(setup.prompts(), MOST_REFUSALS as usize);

    // One that opens at once was meant for the last question.
    setup.person.finger.set(Some(Finger::Right));
    setup.person.thinks.set(Duration::from_millis(100));
    assert!(setup.is_declined(Command::Unlock));
    // One that comes too late doesn't count either.
    setup.person.thinks.set(QUESTION_LIMIT);
    assert!(setup.is_declined(Command::Unlock));
    setup.person.thinks.set(TIME_TO_READ);
    setup.done(Command::Unlock);
    assert_eq!(setup.found(SITE).len(), 1);
}

#[test]
fn the_person_can_choose_the_master_password() {
    let mut setup = Setup::with_finger(Finger::WantsPassword);
    let id = setup.save(SITE, "someone", "hunter2");
    setup.session.lock();
    setup.questions();
    setup.fill(SITE, id).unwrap();
    assert_eq!((setup.questions(), setup.prompts()), (1, 1));
}

#[test]
fn a_sealed_key_does_not_open_the_sign_ins() {
    let mut setup = Setup::with_finger(Finger::Right);
    setup.save(SITE, "someone", "hunter2");
    setup.session.sign_ins = None;
    setup.done(Command::Lock);
    setup.done(Command::Unlock);
    assert!(setup.session.sign_ins.is_none());
    setup.questions();
    setup.prompts();
    assert_eq!(setup.session.handle(load(SITE)), Answer::SignIn(None));
    assert_eq!((setup.questions(), setup.prompts()), (1, 0));

    // Once they are open, it's enough to show that the person is there.
    for number in 1..=MOST_SIGN_IN_SITES {
        let answer = setup
            .session
            .handle(load(&format!("https://site{number}.com")));
        assert_eq!(answer, Answer::SignIn(None));
    }
    assert_eq!((setup.questions(), setup.prompts()), (0, 1));
    // Typing the password for them locks the other key away too, and opens nothing else.
    setup.restart();
    setup.session.handle(load(SITE));
    assert!(setup.session.items.is_none());
    setup.questions();
    assert_eq!(setup.found(SITE).len(), 1);
    assert_eq!((setup.questions(), setup.prompts()), (0, 1));
}

#[test]
fn an_unlock_without_the_password_ends_the_wait_of_open_sign_ins() {
    let mut setup = Setup::with_finger(Finger::Right);
    setup.found(SITE);
    for number in 0..MOST_SIGN_IN_SITES {
        setup
            .session
            .handle(load(&format!("https://site{number}.com")));
    }
    setup.person.finger.set(Some(Finger::Declines));
    let answer = setup.session.handle(load(SITE));
    assert_eq!(answer, Answer::Refused(Reason::Declined));
    setup.person.finger.set(Some(Finger::Right));
    // Removing them all is nothing that the person answers.
    let removed = setup.session.handle(Request::RemoveSignIns);
    assert_eq!(removed, Answer::Done);
    let answer = setup.session.handle(load(SITE));
    assert_eq!(answer, Answer::Refused(Reason::Paused));
    setup.done(Command::Lock);
    setup.prompts();
    setup.questions();
    setup.done(Command::Unlock);
    assert_eq!(setup.session.handle(load(SITE)), Answer::SignIn(None));
    assert_eq!((setup.questions(), setup.prompts()), (0, 2));

    // Those that couldn't be read need the password, so the next unlock asks for it.
    setup.restart();
    fs::remove_file(setup.places.sign_ins()).unwrap_or_default();
    fs::create_dir(setup.places.sign_ins()).unwrap();
    setup.found(SITE);
    let answer = setup.session.handle(load(SITE));
    assert_eq!(answer, Answer::Refused(Reason::Failed));
    fs::remove_dir(setup.places.sign_ins()).unwrap();
    setup.done(Command::Lock);
    setup.prompts();
    setup.questions();
    setup.done(Command::Unlock);
    assert_eq!(setup.session.handle(load(SITE)), Answer::SignIn(None));
    assert_eq!((setup.questions(), setup.prompts()), (1, 0));

    // A password that was typed for something else is enough too.
    setup.restart();
    fs::remove_file(setup.places.sign_ins()).unwrap_or_default();
    fs::create_dir(setup.places.sign_ins()).unwrap();
    let id = setup.save(SITE, "someone", "hunter2");
    let answer = setup.session.handle(load(SITE));
    assert_eq!(answer, Answer::Refused(Reason::Failed));
    fs::remove_dir(setup.places.sign_ins()).unwrap();
    setup.wait(CHECKED_WITHIN);
    setup.questions();
    assert!(matches!(
        setup.session.obey(Command::Show(id)),
        Reply::Login(_)
    ));
    assert_eq!(setup.session.handle(load(SITE)), Answer::SignIn(None));
    assert_eq!((setup.questions(), setup.prompts()), (1, 0));

    // The same if they are what was opened first.
    setup.restart();
    fs::remove_file(setup.places.sign_ins()).unwrap_or_default();
    fs::create_dir(setup.places.sign_ins()).unwrap();
    let answer = setup.session.handle(load(SITE));
    assert_eq!(answer, Answer::Refused(Reason::Failed));
    fs::remove_dir(setup.places.sign_ins()).unwrap();
    setup.done(Command::Unlock);
    assert_eq!(setup.session.handle(load(SITE)), Answer::SignIn(None));
}

#[test]
fn the_browser_shows_the_window_only_now_and_then() {
    let mut setup = setup();
    let show = |setup: &mut Setup| {
        let answer = setup.session.handle(Request::ShowWindow);
        assert_eq!(answer, Answer::Done);
        setup.person.shown.take()
    };
    let short = Duration::from_millis(999);
    assert_eq!(show(&mut setup), 1);
    for _ in 0..3 {
        assert_eq!(show(&mut setup), 0);
    }
    setup.wait(short);
    assert_eq!(show(&mut setup), 0);
    setup.wait(Duration::from_millis(1));
    assert_eq!(show(&mut setup), 1);
    // What was sent while a question was open comes right after it.
    setup.wait(MINUTE);
    setup.found(SITE);
    assert_eq!(show(&mut setup), 0);
    setup.wait(SHOW_WINDOW_EVERY);
    assert_eq!(show(&mut setup), 1);
    assert_eq!(setup.questions(), 1);
}
