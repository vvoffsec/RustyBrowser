//! Attacks on the real program and its files. The memory of a protected process is attacked in
//! `memory.rs`, the connection in `launch.rs`, and single items of the vault file beside the code.
//!
//! The vault runs with the feature `test-prompts` here, which types the master password for us.

use std::fs;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rustybrowser_vault::crypto::{PasswordCost, password_key};
use rustybrowser_vault::launch::{self, Vault};
use rustybrowser_vault::model::ItemId;
use rustybrowser_vault::protocol::{Answer, Origins, Reason, Request, decode, encode};
use rustybrowser_vault::recovery::RecoveryCode;
use rustybrowser_vault::setup::{self, Places};
use rustybrowser_vault::store::{self, Store};
use rustybrowser_vault::{Error, backup, device};
use tempfile::TempDir;

const PASSWORD: &str = "only for tests";
const SITE: &str = "https://example.com";

/// A computer that `test-prompts` works on. Only one test at a time can have it.
struct Computer {
    places: Places,
    code: RecoveryCode,
    _folder: TempDir,
    _alone: MutexGuard<'static, ()>,
}

fn computer_without_vault() -> Computer {
    static ALONE: Mutex<()> = Mutex::new(());
    let alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);

    let folder = tempfile::tempdir().unwrap();
    for name in ["HOME", "XDG_DATA_HOME", "LOCALAPPDATA"] {
        // SAFETY: every test takes the lock above first, and none of them reads the environment
        // on another thread.
        unsafe { std::env::set_var(name, folder.path()) };
    }
    let places = Places::standard().unwrap();
    fs::write(places.folder.join("test-password"), PASSWORD).unwrap();
    Computer {
        places,
        code: RecoveryCode::generate(),
        _folder: folder,
        _alone: alone,
    }
}

fn computer() -> Computer {
    let computer = computer_without_vault();
    let Computer { places, code, .. } = &computer;
    let device = device::create(&places.folder).unwrap();
    let cost = PasswordCost::FOR_TESTS;
    setup::create(places, &PASSWORD.into(), &device, cost, code).unwrap();
    computer
}

fn start() -> Vault {
    launch::start(Path::new(env!("CARGO_BIN_EXE_rustybrowser-vault"))).unwrap()
}

fn ask(vault: &Vault, request: &Request) -> Answer {
    vault.connection.send(&encode(request).unwrap()).unwrap();
    decode(
        &vault
            .connection
            .receive()
            .unwrap()
            .unwrap_or_else(|| gone()),
    )
    .unwrap()
}

/// The vault has ended. Its notes say how far it got.
fn gone() -> ! {
    let folder = ["LOCALAPPDATA", "HOME"].map(std::env::var_os);
    let folder = folder.into_iter().flatten().next().unwrap();
    let notes = fs::read_to_string(Path::new(&folder).join("test-notes"));
    panic!("the vault has ended, after: {notes:?}");
}

fn page(url: &str) -> Origins {
    Origins {
        from_the_tab: vec![url.into()],
    }
}

fn save(username: &str) -> Request {
    Request::SaveLogin {
        page: page(SITE),
        username: username.into(),
        password: "hunter2".into(),
    }
}

fn saved(answer: Answer) -> ItemId {
    match answer {
        Answer::Saved {
            id,
            backed_up: true,
        } => id,
        answer => panic!("{answer:?}"),
    }
}

fn fill(url: &str, id: ItemId) -> Request {
    Request::FillLogin {
        page: page(url),
        id,
    }
}

#[test]
fn a_page_cannot_ask_as_another_site() {
    let _computer = computer();
    let vault = start();
    let id = saved(ask(&vault, &save("someone")));
    let refused = Answer::Refused(Reason::NotAllowed);
    for url in ["https://evil.net", "https://example.com.evil.net"] {
        assert_eq!(ask(&vault, &fill(url, id)), refused);
    }
    let expected = Answer::Login {
        username: "someone".into(),
        password: "hunter2".into(),
    };
    assert_eq!(ask(&vault, &fill(SITE, id)), expected);
}

#[test]
fn copied_files_are_useless() {
    let computer = computer();
    let vault = start();
    saved(ask(&vault, &save("someone")));
    drop(vault);

    // The vault file with the right password, on a computer with its own device secret.
    let thief = tempfile::tempdir().unwrap();
    let copy = thief.path().join("vault");
    fs::copy(computer.places.vault(), &copy).unwrap();
    let device = device::create(thief.path()).unwrap();
    let result = store::unlock(&copy, &PASSWORD.into(), &device.key);
    assert!(matches!(result, Err(Error::WrongKey)));

    // A backup with the master password, or with another code.
    let backup = backup::list(&computer.places.backups).unwrap().remove(0);
    let other_code = RecoveryCode::generate();
    let result = backup::open(&backup.path, &other_code);
    assert!(matches!(result, Err(Error::WrongKey)));
    let as_key = password_key(&PASSWORD.into(), &[0; 16], PasswordCost::FOR_TESTS).unwrap();
    assert_ne!(as_key, computer.code.backup_key());
    assert!(RecoveryCode::parse(PASSWORD).is_err());
    let contents = backup::open(&backup.path, &computer.code).unwrap();
    assert_eq!(contents.items.len(), 1);

    // Nothing readable is in any of the files.
    for folder in [&computer.places.folder, &computer.places.backups] {
        for file in fs::read_dir(folder).unwrap() {
            let path = file.unwrap().path();
            // Windows doesn't let anyone read a locked file.
            let data = fs::read(&path).unwrap_or_default();
            for text in ["hunter2", "someone", "example.com"] {
                let found = data.windows(text.len()).any(|part| part == text.as_bytes());
                assert!(!found, "{text} is readable in {}", path.display());
            }
        }
    }
}

#[test]
fn nonsense_does_not_stop_the_vault() {
    let _computer = computer();
    let vault = start();
    let valid = encode(&save("someone")).unwrap();
    for size in 0..valid.len() {
        vault.connection.send(&valid[..size]).unwrap();
        let answer = vault
            .connection
            .receive()
            .unwrap()
            .unwrap_or_else(|| gone());
        let answer: Answer = decode(&answer).unwrap();
        assert_eq!(answer, Answer::Refused(Reason::Invalid));
    }
    vault
        .connection
        .send(&vec![0xff; launch::MESSAGE_LIMIT])
        .unwrap();
    let answer = vault
        .connection
        .receive()
        .unwrap()
        .unwrap_or_else(|| gone());
    let answer: Answer = decode(&answer).unwrap();
    assert_eq!(answer, Answer::Refused(Reason::Invalid));
    saved(ask(&vault, &save("someone")));
}

/// The browser saves sign-ins and closes at once, without waiting for the answers.
#[test]
fn what_was_sent_before_closing_is_saved() {
    let computer = computer();
    let site = |number| format!("https://site{number}.com");
    let vault = start();
    let answer = ask(&vault, &Request::LoadSignIn { site: site(0) });
    assert_eq!(answer, Answer::SignIn(None));
    // The person doesn't answer this one, and the rest still has to be finished in time.
    let password = computer.places.folder.join("test-password");
    fs::remove_file(password).unwrap();
    let request = encode(&save("someone")).unwrap();
    vault.connection.send(&request).unwrap();
    for number in 0..30 {
        let request = Request::SaveSignIns {
            sites: vec![(site(number), b"cookie"[..].into())],
        };
        vault.connection.send(&encode(&request).unwrap()).unwrap();
    }
    // The person would have to agree to this one, but nobody is asked after the browser is gone.
    let request = encode(&save("someone else")).unwrap();
    vault.connection.send(&request).unwrap();
    let Vault {
        connection,
        mut child,
    } = vault;
    // So that the question is open.
    std::thread::sleep(Duration::from_millis(200));
    drop(connection);
    // The browser doesn't wait longer than this.
    assert!(child.wait(Duration::from_secs(2)).unwrap());

    let device = device::load(&computer.places.folder).unwrap();
    let path = computer.places.vault();
    let keys = store::unlock(&path, &PASSWORD.into(), &device.key).unwrap();
    let all = setup::open_sign_ins(&computer.places, &keys.sign_ins, &device.key).unwrap();
    for number in 0..30 {
        let cookies = all.get(&site(number), &keys.sign_ins).unwrap();
        assert!(cookies.is_some(), "{number} is missing");
    }
    let store = Store::load(&path, &keys.items).unwrap();
    assert!(store.list().is_empty());
}

/// Also shows that the tests of the browser get a vault from `test-new-vault`, and only one.
#[test]
fn sign_ins_come_back_after_a_restart() {
    let computer = computer_without_vault();
    let status = |vault: &Vault| match ask(vault, &Request::Status) {
        Answer::Status {
            exists,
            items_open: false,
            sign_ins_open,
        } => (exists, sign_ins_open),
        answer => panic!("{answer:?}"),
    };
    assert_eq!(status(&start()), (false, false));
    // It may be a vault whose folder isn't there yet, so nothing gets in its way.
    assert!(!computer.places.folder.join(device::FILE_NAME).exists());
    fs::write(computer.places.folder.join("test-new-vault"), "").unwrap();

    let might_have = |site: &str| Request::MightHaveSignIn { site: site.into() };
    let load = |site: &str| Request::LoadSignIn { site: site.into() };
    let sites = [
        SITE,
        "https://localhost",
        "https://127.0.0.1",
        "https://[::1]",
    ];
    let vault = start();
    assert_eq!(status(&vault), (true, false));
    for site in sites {
        let answer = ask(&vault, &might_have(site));
        assert_eq!(answer, Answer::MightHaveSignIn(false), "{site}");
    }
    assert_eq!(ask(&vault, &load(SITE)), Answer::SignIn(None));
    assert_eq!(status(&vault), (true, true));
    let cookies = |site: &str| format!("cookies of {site}").into_bytes().as_slice().into();
    let request = Request::SaveSignIns {
        sites: sites.map(|site| (site.into(), cookies(site))).into(),
    };
    let answer = ask(&vault, &request);
    assert_eq!(answer, Answer::SignInsSaved { refused: vec![] });
    drop(vault);

    let vault = start();
    assert_eq!(status(&vault), (true, false));
    for site in sites {
        let answer = ask(&vault, &might_have(site));
        assert_eq!(answer, Answer::MightHaveSignIn(true), "{site}");
        let answer = ask(&vault, &load(site));
        assert_eq!(answer, Answer::SignIn(Some(cookies(site))), "{site}");
    }
    // The second time there is nothing left to remove.
    for site in sites.into_iter().chain(sites) {
        let request = Request::RemoveSignIn { site: site.into() };
        assert_eq!(ask(&vault, &request), Answer::Done, "{site}");
        let answer = ask(&vault, &might_have(site));
        assert_eq!(answer, Answer::MightHaveSignIn(false), "{site}");
    }
}

#[test]
fn a_second_vault_does_not_start() {
    let _computer = computer();
    let first = start();
    saved(ask(&first, &save("someone")));
    let second = start();
    assert!(second.connection.receive().unwrap().is_none());
    saved(ask(&first, &save("someone else")));
}

/// Ends the vault at many different moments while it saves. That's a crash and not a power cut,
/// which a test can't imitate.
#[cfg(unix)]
#[test]
fn a_crash_while_saving_loses_nothing() {
    use std::thread;

    let computer = computer();
    let vault = start();
    saved(ask(&vault, &save("first")));
    drop(vault);

    let device = device::load(&computer.places.folder).unwrap();
    let mut before = 1;
    for round in 0..25_u64 {
        let vault = start();
        let id = i32::try_from(vault.child.id()).unwrap();
        // So that it's unlocked, and the time below is spent saving.
        let page = page(SITE);
        ask(&vault, &Request::FindLogins { page, ask: true });
        let answered = thread::scope(|scope| {
            scope.spawn(move || {
                thread::sleep(Duration::from_micros(700 * round));
                // SAFETY: the vault is still our child, so nobody else can have this id.
                unsafe { libc::kill(id, libc::SIGKILL) };
            });
            (0..)
                .take_while(|number| {
                    let request = encode(&save(&format!("{round} {number}"))).unwrap();
                    vault.connection.send(&request).is_ok()
                        && matches!(vault.connection.receive(), Ok(Some(_)))
                })
                .count()
        });
        drop(vault);

        let path = computer.places.vault();
        let keys = store::unlock(&path, &PASSWORD.into(), &device.key).unwrap();
        let store = Store::load(&path, &keys.items).unwrap();
        let now = store.contents(&keys.items).unwrap().items.len();
        // The one that was being saved may be there or not.
        assert!([before + answered, before + answered + 1].contains(&now));
        before = now;
    }
}
