//! Looks for secrets in the vault's own memory after it has locked itself. Only Linux makes this
//! easy, but the code that wipes is the same on every system.
#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::os::unix::fs::FileExt;

use rustybrowser_vault::crypto::PasswordCost;
use rustybrowser_vault::protocol::{Answer, Origins, Request, decode, encode};
use rustybrowser_vault::recovery::RecoveryCode;
use rustybrowser_vault::secret::SecretString;
use rustybrowser_vault::session::{Choice, Limit, Question, Session, Surroundings};
use rustybrowser_vault::setup::{self, Places};
use rustybrowser_vault::sites::Shown;
use rustybrowser_vault::{device, files, store};

/// Secrets, but with every bit flipped, so that this test doesn't find its own copies.
struct Hidden(Vec<u8>);

impl Hidden {
    fn new(secret: &[u8]) -> Self {
        Self(secret.iter().map(|byte| !byte).collect())
    }

    fn reveal(&self) -> SecretString {
        let mut text = String::with_capacity(self.0.len());
        text.extend(self.0.iter().map(|byte| char::from(!byte)));
        SecretString::new(text)
    }

    fn places(&self) -> usize {
        let maps = fs::read_to_string("/proc/self/maps").unwrap();
        let memory = File::open("/proc/self/mem").unwrap();
        let mut found = 0;
        for line in maps.lines().filter(|line| line.contains(" rw")) {
            let (start, end) = line.split_once(' ').unwrap().0.split_once('-').unwrap();
            let start = u64::from_str_radix(start, 16).unwrap();
            let end = u64::from_str_radix(end, 16).unwrap();
            // A part at a time, with every bit flipped at once, so that what this reads doesn't
            // count. The parts overlap, or a secret on a border would be missed.
            let mut part = vec![0; 64 * 1024];
            let mut at = start;
            while at < end {
                let Ok(size) = memory.read_at(&mut part, at) else {
                    break;
                };
                part.iter_mut().for_each(|byte| *byte = !*byte);
                let part = &part[..size];
                found += part
                    .windows(self.0.len())
                    .filter(|own| *own == self.0)
                    .count();
                if size <= self.0.len() {
                    break;
                }
                at += (size - self.0.len() + 1) as u64;
            }
        }
        found
    }
}

struct Person(Hidden);

impl Surroundings for Person {
    fn password(&mut self, _: &Question, _: bool, _: &Limit) -> Option<SecretString> {
        Some(self.0.reveal())
    }

    fn agrees(&mut self, _: &Question, _: &Limit) -> bool {
        true
    }

    fn choose(&mut self, _: &Shown, _: &[Choice], _: &Limit) -> Option<usize> {
        Some(0)
    }
}

/// Sends a request the way it arrives from the browser.
fn ask(session: &mut Session<Person>, request: Request) -> Answer {
    let message = encode(&request).unwrap();
    drop(request);
    let answer = session.handle(decode(&message).unwrap());
    decode(&encode(&answer).unwrap()).unwrap()
}

#[test]
fn nothing_is_left_after_locking() {
    let master = Hidden::new(b"the master password 8261");
    let saved = Hidden::new(b"the saved password 9377");
    let folder = tempfile::tempdir().unwrap();
    let places = Places {
        folder: folder.path().join("vault"),
        backups: folder.path().join("backups"),
    };
    files::make_private_folder(&places.folder).unwrap();
    let device = device::load_or_create(&places.folder, false).unwrap();
    let (cost, code) = (PasswordCost::MINIMUM, RecoveryCode::generate());
    setup::create(&places, &master.reveal(), &device, cost, &code, false).unwrap();
    let keys = store::unlock(&places.vault(), &master.reveal(), &device.key).unwrap();
    let item_key = Hidden::new(keys.items.bytes());
    drop(keys);

    let person = Person(Hidden::new(master.reveal().reveal().as_bytes()));
    let mut session = Session::new(places, device.key, person);
    let page = Origins {
        from_the_tab: vec!["https://example.com".into()],
    };
    let request = Request::SaveLogin {
        page: page.clone(),
        username: "someone".into(),
        password: saved.reveal(),
    };
    let Answer::Saved { id, .. } = ask(&mut session, request) else {
        panic!("not saved");
    };
    let answer = ask(&mut session, Request::FillLogin { page, id });
    // Proves that the search works, in ordinary memory and in the pages for keys.
    assert!(matches!(&answer, Answer::Login { .. }));
    assert!(saved.places() > 0, "the search finds no password");
    assert!(item_key.places() > 0, "the search finds no key");
    drop(answer);

    assert_eq!(ask(&mut session, Request::Lock), Answer::Done);
    let left = [&master, &saved, &item_key].map(Hidden::places);
    assert_eq!(left, [0; 3], "master password, saved password, item key");
}
