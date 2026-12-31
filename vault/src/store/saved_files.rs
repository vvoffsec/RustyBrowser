//! Files that an earlier build saved have to stay readable. They have no names for what is in them,
//! so even a changed order of two fields in `model.rs` would make them unreadable, or mix them up.
//!
//! If the test here fails, and the format wasn't meant to change, undo what changed it. If it was,
//! give the file a new version number, so that older ones are recognized, and decide what happens
//! to those that people have. Then make the files here again, and commit them:
//!
//!     cargo test --lib make_the_saved_files -- --ignored
//!
//! Everything in them is made up.

use std::fs;

use super::*;
use crate::backup;
use crate::model::{Address, Algorithm, Login, Matching, Passkey, Previous};
use crate::recovery::RecoveryCode;
use crate::sign_ins::{SignIns, might_have};

const PASSWORD: &str = "a made-up password";
const SITES: [(&str, &[u8]); 2] = [
    ("https://example.com", b"session=1"),
    ("https://login.example.org:8443", b"session=2"),
];
/// Made from what is in the backup, so it's the right name only as long as that is read right.
const BACKUP: &str = "backup-000000000007-000000000005-09090909.rbvault";

fn device() -> Key {
    Key::fill(|own| own.fill(3))
}

fn code() -> RecoveryCode {
    RecoveryCode::parse(&format!("{}art", "abandon ".repeat(23))).unwrap()
}

/// Every field, and every choice where there is one, with a value of its own.
fn contents() -> Contents {
    let address = |url: &str, matching| Address {
        url: url.into(),
        matching,
    };
    let previous = |password: &str, replaced| Previous {
        password: password.into(),
        replaced,
    };
    let login = Item::Login(Login {
        name: "Example".into(),
        addresses: vec![
            address("https://example.com/login", Matching::WholeSite),
            address("https://example.org:8443", Matching::ExactHost),
            address("https://example.net", Matching::Never),
        ],
        approved_sites: vec!["one.example".into(), "two.example".into()],
        username: "someone".into(),
        password: "the password".into(),
        note: "the note".into(),
        previous: vec![previous("the last one", 12), previous("the first one", 11)],
    });
    let algorithms = [
        Algorithm::MlDsa44,
        Algorithm::MlDsa65,
        Algorithm::MlDsa87,
        Algorithm::Es256,
    ];
    let passkeys = algorithms.into_iter().zip(1..).map(|(algorithm, number)| {
        Item::Passkey(Passkey {
            rp_id: format!("{number}.example"),
            rp_name: "Example Shop".into(),
            user_handle: vec![number, 1],
            user_name: "me".into(),
            user_display_name: "Some One".into(),
            credential_id: vec![number, 2],
            algorithm,
            private_key: [number; 32][..].into(),
        })
    });
    Contents {
        made: 5,
        items: ([login].into_iter().chain(passkeys).zip(1..))
            .map(|(item, number)| Entry {
                id: ItemId([number; 16]),
                changed: 100 + u64::from(number),
                item,
            })
            .collect(),
        replaced_backup_keys: vec![[21; 32][..].into(), [22; 32][..].into()],
        history: History {
            line: [23; 16],
            before: vec![[24; 32], [25; 32]],
            keeps_before: true,
        },
    }
}

/// Where a file is kept, as lines of hexadecimal digits.
fn kept(name: &str) -> PathBuf {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/store/saved_files");
    folder.join(name).with_extension("hex")
}

#[test]
fn files_of_earlier_builds_open() {
    let folder = tempfile::tempdir().unwrap();
    let [vault, backup, sign_ins] = ["vault", BACKUP, "sign-ins"].map(|name| {
        let text = fs::read_to_string(kept(name)).unwrap();
        let digits: Vec<_> = text
            .chars()
            .filter_map(|digit| digit.to_digit(16))
            .collect();
        let bytes: Vec<_> = (digits.chunks(2))
            .map(|pair| (pair[0] << 4 | pair[1]) as u8)
            .collect();
        let path = folder.path().join(name);
        fs::write(&path, bytes).unwrap();
        path
    });
    let expected = contents();

    let keys = unlock(&vault, &PASSWORD.into(), &device()).unwrap();
    let mut store = Store::load(&vault, &keys.items).unwrap();
    let found = Contents {
        made: expected.made,
        ..store.contents(&keys.items).unwrap()
    };
    assert_eq!(found, expected);
    let abouts = store.list().iter().map(|summary| &summary.about);
    assert!(
        abouts.eq(&(expected.items.iter())
            .map(|entry| entry.item.about())
            .collect::<Vec<_>>())
    );
    // What only later builds save has a place in it too, and keeps its form as well.
    let site = "example.com".into();
    let later = Item::NeverSave { site };
    assert_eq!(encode(&later, 100).unwrap()[..], *b"\x02\x0bexample.com");
    let about = encode(&later.about(), 100).unwrap();
    assert_eq!(about[..], *b"\x02\x0bexample.com");
    let id = store.put(None, &later, &keys.items).unwrap();
    let store = Store::load(&vault, &keys.items).unwrap();
    assert_eq!(store.get(id, &keys.items).unwrap(), later);
    assert_eq!(store.backup_key(&keys.items).unwrap(), code().backup_key());
    assert_eq!((store.made(), store.old_vaults_must_go()), (4, true));

    assert_eq!(backup::open(&backup, &code()).unwrap(), expected);
    let stamp = backup::read(&backup, &code().backup_key()).unwrap().0;
    assert_eq!((stamp.number, stamp.made), (7, 5));
    assert!(!stamp.is_renamed);

    let mut all = SignIns::open(&sign_ins, &keys.sign_ins, &device()).unwrap();
    // This leaves out those whose domain can't be read.
    let new_key = Key::random();
    all.change_key(&keys.sign_ins, &new_key).unwrap();
    for (site, cookies) in SITES {
        assert!(might_have(&sign_ins, site, &device()).unwrap());
        let found = all.get(site, &new_key).unwrap().unwrap();
        assert_eq!(found.reveal(), cookies);
    }
}

#[test]
#[ignore = "replaces the files that the other test opens"]
fn make_the_saved_files() {
    let folder = tempfile::tempdir().unwrap();
    let path = |name: &str| folder.path().join(name);
    // Different numbers, so that none can take the place of another.
    let cost = PasswordCost {
        memory_kib: 64,
        passes: 2,
        lanes: 3,
    };
    let (password, code) = (PASSWORD.into(), code().backup_key());
    let vault = path("vault");
    let (mut store, keys) = create(&vault, &password, &device(), cost, &code, &contents()).unwrap();
    let change = |next: &mut Store| {
        next.list.made = 4;
        next.list.old_vaults_must_go = true;
        Ok(())
    };
    store.change(&keys.items, change).unwrap();

    let backup = backup::encode(&code, &contents(), 7, &[9; 32]).unwrap();
    fs::write(path(BACKUP), backup).unwrap();

    let mut sign_ins = SignIns::open(&path("sign-ins"), &keys.sign_ins, &device()).unwrap();
    for (site, cookies) in SITES {
        sign_ins.put(site, cookies, &keys.sign_ins).unwrap();
    }

    for name in ["vault", BACKUP, "sign-ins"] {
        let bytes = fs::read(path(name)).unwrap();
        let line = |bytes: &[u8]| -> String {
            let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            digits + "\n"
        };
        let text: String = bytes.chunks(48).map(line).collect();
        fs::write(kept(name), text).unwrap();
    }
}
