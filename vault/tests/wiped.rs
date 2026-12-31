//! Looks for secrets in the vault's own memory after it has locked itself. Only Linux makes this
//! easy, but the code that wipes is the same on every system.
#![cfg(target_os = "linux")]

use std::fs::File;
use std::hint::black_box;
use std::io::Read;
use std::os::unix::fs::FileExt;

use rustybrowser_vault::crypto::PasswordCost;
use rustybrowser_vault::desk::{Command, Reply};
use rustybrowser_vault::model::{Algorithm, Contents, Item, ItemId};
use rustybrowser_vault::protocol::{Answer, Origins, Request, decode, encode};
use rustybrowser_vault::recovery::RecoveryCode;
use rustybrowser_vault::secret::{SecretBytes, SecretString};
use rustybrowser_vault::session::{Agreed, Choice, Limit, Question, Session, Surroundings};
use rustybrowser_vault::setup::{self, Notices, Places};
use rustybrowser_vault::sites::Shown;
use rustybrowser_vault::strength::{Strength, judge};
use rustybrowser_vault::{backup, device, files, store};
use zeroize::Zeroizing;

/// A secret, but with every bit flipped, so that this test doesn't find its own copies.
struct Hidden(Vec<u8>);

/// What the search compares at once. A part is enough: memory that was given back without being
/// wiped has other things at its start, and may be in use again elsewhere.
const PIECE: usize = 16;

impl Hidden {
    fn new(secret: &[u8]) -> Self {
        assert!(secret.len() >= PIECE);
        Self(secret.iter().map(|byte| !byte).collect())
    }

    fn reveal(&self) -> SecretString {
        let mut text = String::with_capacity(self.0.len());
        text.extend(self.0.iter().map(|byte| char::from(!byte)));
        SecretString::new(text)
    }

    /// All of it, in pieces. The last two may overlap.
    fn pieces(&self) -> impl Iterator<Item = &[u8]> {
        let last = &self.0[self.0.len() - PIECE..];
        (self.0.as_chunks::<PIECE>().0.iter())
            .map(|piece| piece.as_slice())
            .chain([last])
    }
}

/// Looks for secrets in this process's memory. Has all the memory that it needs from the start, or
/// it could overwrite what it looks for.
struct Search<'a> {
    secrets: Vec<(&'static str, &'a Hidden)>,
    /// The secret that it belongs to, the piece, and how often it was found.
    pieces: Vec<(usize, &'a [u8], usize)>,
    /// Most places in memory are ruled out by their first two bytes.
    is_start: Vec<bool>,
    maps: String,
    part: Zeroizing<Vec<u8>>,
}

fn start(bytes: &[u8]) -> usize {
    usize::from(u16::from_le_bytes([bytes[0], bytes[1]]))
}

impl<'a> Search<'a> {
    fn new(secrets: &[(&'static str, &'a Hidden)]) -> Self {
        let pieces: Vec<_> = (secrets.iter().enumerate())
            .flat_map(|(owner, (_, secret))| secret.pieces().map(move |piece| (owner, piece, 0)))
            .collect();
        let mut is_start = vec![false; 1 << 16];
        for (_, piece, _) in &pieces {
            is_start[start(piece)] = true;
        }
        Self {
            secrets: secrets.to_vec(),
            pieces,
            is_start,
            maps: String::with_capacity(256 * 1024),
            part: Zeroizing::new(vec![0; 64 * 1024]),
        }
    }

    /// How often each secret is there: the number for its most frequent piece.
    fn places(&mut self) -> Vec<(&'static str, usize)> {
        let Self { pieces, part, .. } = self;
        pieces.iter_mut().for_each(|(.., found)| *found = 0);
        self.maps.clear();
        let mut maps = File::open("/proc/self/maps").unwrap();
        maps.read_to_string(&mut self.maps).unwrap();
        let memory = File::open("/proc/self/mem").unwrap();
        for line in self.maps.lines().filter(|line| line.contains(" rw")) {
            let (from, to) = line.split_once(' ').unwrap().0.split_once('-').unwrap();
            let mut at = u64::from_str_radix(from, 16).unwrap();
            let end = u64::from_str_radix(to, 16).unwrap();
            // A part at a time, with every bit flipped at once, so that what this reads doesn't
            // count. It's wiped before the next part, as this memory is searched too.
            while at < end {
                part.fill(0);
                let most = part.len().min((end - at) as usize);
                // Fails if another thread changes the memory at the same time, so there is one test.
                let size = memory.read_at(&mut part[..most], at).unwrap();
                part.iter_mut().for_each(|byte| *byte = !*byte);
                for window in part[..size].windows(PIECE) {
                    if self.is_start[start(window)] {
                        for (_, piece, found) in &mut *pieces {
                            *found += usize::from(window == *piece);
                        }
                    }
                }
                if size < PIECE || at + size as u64 >= end {
                    break;
                }
                // The parts overlap, or a secret on a border would be missed.
                at += (size - PIECE + 1) as u64;
            }
        }
        part.fill(0);
        (self.secrets.iter().enumerate())
            .map(|(own, (name, _))| {
                let found = pieces.iter().filter(|(owner, ..)| *owner == own);
                (*name, found.map(|(.., found)| *found).max().unwrap())
            })
            .collect()
    }
}

struct Person(Hidden);

impl Surroundings for Person {
    fn password(&mut self, _: &Question, _: bool, _: &Limit) -> Option<SecretString> {
        Some(self.0.reveal())
    }

    fn agrees(&mut self, _: &Question, _: &Limit) -> Agreed {
        std::thread::sleep(rustybrowser_vault::session::TIME_TO_READ);
        Agreed::Yes
    }

    fn choose(&mut self, _: &Shown, _: &[Choice], _: &Limit) -> Option<usize> {
        Some(0)
    }

    fn hears_about_backups(&mut self, _: rustybrowser_vault::Result<Notices>) {}
}

/// Sends a request the way it arrives from the browser.
fn ask(session: &mut Session<Person>, request: Request) -> Answer {
    let message = encode(&request).unwrap();
    drop(request);
    let answer = session.handle(decode(&message).unwrap());
    decode(&encode(&answer).unwrap()).unwrap()
}

const PAGE: &str = "https://example.com";
const COOKIE: &[u8] = b"session=the saved cookie, which keeps the person signed in 5520";

fn page() -> Origins {
    Origins {
        from_the_tab: vec![PAGE.into()],
    }
}

fn save_login(session: &mut Session<Person>, password: &Hidden) -> ItemId {
    let request = Request::SaveLogin {
        page: page(),
        username: "someone".into(),
        password: password.reveal(),
    };
    let Answer::Saved { id, backed_up } = ask(session, request) else {
        panic!("not saved");
    };
    assert!(backed_up);
    id
}

/// Makes a passkey and signs with it. Returns its id at the website.
fn use_passkey(session: &mut Session<Person>, algorithm: i32) -> Vec<u8> {
    let request = Request::CreatePasskey {
        page: page(),
        challenge: "AQID".into(),
        rp_id: "example.com".into(),
        rp_name: "Example".into(),
        user_handle: algorithm.to_le_bytes().to_vec(),
        user_name: "someone".into(),
        user_display_name: "Someone".into(),
        algorithms: vec![algorithm],
        excluded: Vec::new(),
    };
    let Answer::PasskeyCreated { credential_id, .. } = ask(session, request) else {
        panic!("no passkey");
    };
    let request = Request::SignWithPasskey {
        page: page(),
        challenge: "AQID".into(),
        rp_id: "example.com".into(),
        allowed: vec![credential_id.clone()],
    };
    let answer = ask(session, request);
    assert!(matches!(answer, Answer::PasskeySignature { .. }));
    credential_id
}

/// The random number that the words of a recovery code stand for.
fn number(words: &str) -> Hidden {
    let list = bip39::Language::English.word_list();
    let mut number = Zeroizing::new([0_u8; 33]);
    for (place, word) in words.split(' ').enumerate() {
        let index = list.iter().position(|known| *known == word).unwrap();
        for bit in (0..11).filter(|bit| index >> (10 - bit) & 1 == 1) {
            let bit = place * 11 + bit;
            number[bit / 8] |= 0x80 >> (bit % 8);
        }
    }
    Hidden::new(&number[..32])
}

/// The private key of a passkey, without what is the same in all of them.
fn private_key(contents: &Contents, id: &[u8]) -> Hidden {
    let key = (contents.items.iter()).find_map(|entry| match &entry.item {
        Item::Passkey(passkey) if passkey.credential_id == id => Some(passkey),
        _ => None,
    });
    let key = key.unwrap();
    match key.algorithm {
        // In PKCS#8, the number itself comes after 36 bytes that say what it is.
        Algorithm::Es256 => Hidden::new(&key.private_key.reveal()[36..68]),
        _ => Hidden::new(key.private_key.reveal()),
    }
}

fn check_the_search() {
    let secret = Hidden::new(b"something that nobody wiped, to check the search itself 4406");
    let mut search = Search::new(&[("it", &secret)]);
    assert_eq!(search.places(), [("it", 0)]);
    drop(black_box(String::from(secret.reveal().reveal())));
    assert_ne!(search.places(), [("it", 0)]);
}

#[test]
fn nothing_is_left_after_locking() {
    check_the_search();
    // Long enough that much is left if memory is given back without being wiped.
    let master = Hidden::new(b"the master password, which is long enough to be found 8261");
    let old = Hidden::new(b"the saved password that was replaced by another one 1754");
    let saved = Hidden::new(b"the saved password, which is long enough to be found 9377");
    let cookie = Hidden::new(COOKIE);
    let folder = tempfile::tempdir().unwrap();
    let places_of_files = Places {
        folder: folder.path().join("vault"),
        backups: folder.path().join("backups"),
    };
    let backups = places_of_files.backups.clone();
    files::make_private_folder(&places_of_files.folder).unwrap();
    let device = device::create(&places_of_files.folder).unwrap();
    let (cost, code) = (PasswordCost::MINIMUM, RecoveryCode::generate());
    let code_words = Hidden::new(code.words().reveal().as_bytes());
    let code_number = number(code.words().reveal());
    let backup_key = Hidden::new(code.backup_key().bytes());
    setup::create(&places_of_files, &master.reveal(), &device, cost, &code).unwrap();
    drop(code);
    let vault = places_of_files.vault();
    let keys = store::unlock(&vault, &master.reveal(), &device.key).unwrap();
    let items_key = Hidden::new(keys.items.bytes());
    let sign_ins_key = Hidden::new(keys.sign_ins.bytes());
    drop(keys);

    let person = Person(Hidden::new(master.reveal().reveal().as_bytes()));
    let mut session = Session::new(places_of_files, Some(device), person);
    save_login(&mut session, &old);
    let id = save_login(&mut session, &saved);
    let request = Request::NewLogin {
        page: page(),
        longest: 20,
    };
    let new = ask(&mut session, request);
    let Answer::Login { password, .. } = &new else {
        panic!("no password");
    };
    let made_up = Hidden::new(password.reveal().as_bytes());
    let request = Request::NameLogin {
        page: page(),
        username: "someone else".into(),
        password: password.clone(),
    };
    assert!(matches!(ask(&mut session, request), Answer::Saved { .. }));
    let [ml_dsa, es256] = [-49, -7].map(|algorithm| use_passkey(&mut session, algorithm));
    let site = || PAGE.to_owned();
    let cookies = SecretBytes::from(cookie.reveal().reveal().as_bytes());
    let request = Request::SaveSignIns {
        sites: vec![(site(), cookies)],
    };
    let answer = ask(&mut session, request);
    assert!(matches!(answer, Answer::SignInsSaved { refused } if refused.is_empty()));
    let sign_in = ask(&mut session, Request::LoadSignIn { site: site() });
    let login = ask(&mut session, Request::FillLogin { page: page(), id });
    assert!(matches!(&sign_in, Answer::SignIn(Some(_))));
    assert!(matches!(&login, Answer::Login { .. }));

    // What the person does in the vault's own window.
    let [export, moved] = ["export", "move"].map(|name| folder.path().join(name));
    let reply = session.obey(Command::ExportCsv(export.clone()));
    assert!(matches!(reply, Reply::CsvWritten(_)));
    let reply = session.obey(Command::WriteTransfer(moved.clone()));
    let Reply::TransferWritten(code) = reply else {
        panic!("not written");
    };
    let reply = session.obey(Command::ReadTransfer { path: moved, code });
    assert!(matches!(reply, Reply::TransferStored { .. }));
    let Reply::Csv(import) = session.obey(Command::ReadCsv(export)) else {
        panic!("not read");
    };
    let reply = session.obey(Command::StoreCsv(import));
    assert!(matches!(reply, Reply::CsvStored(_)));
    let shown = session.obey(Command::Show(id));
    assert!(matches!(&shown, Reply::Login(_)));
    let judged = judge(&master.reveal());
    assert_eq!(judged, Strength::Good);

    // As the person would to look into a backup.
    let code = RecoveryCode::parse(code_words.reveal().reveal()).unwrap();
    let newest = &backup::list(&backups).unwrap()[0];
    let contents = backup::open(&newest.path, &code).unwrap();
    let ml_dsa = private_key(&contents, &ml_dsa);
    let es256 = private_key(&contents, &es256);
    // Arithmetic often has the lowest byte first.
    let turned = Hidden(es256.0.iter().rev().copied().collect());
    let typed = (master.reveal(), code.words(), code.backup_key());

    let secrets = [
        // Only used for a moment, so there may be nothing to find even now.
        ("recovery code as a number", &code_number),
        ("ES256 passkey, turned", &turned),
        ("master password", &master),
        ("replaced password", &old),
        ("saved password", &saved),
        ("password that the vault made up", &made_up),
        ("items key", &items_key),
        ("ML-DSA passkey", &ml_dsa),
        ("ES256 passkey", &es256),
        ("cookie", &cookie),
        ("recovery code", &code_words),
        ("backup key", &backup_key),
        ("sign-ins key", &sign_ins_key),
    ];
    // Proves that the search works, in ordinary memory and in the pages for keys.
    let mut search = Search::new(&secrets);
    for (name, found) in search.places().into_iter().skip(2) {
        assert!(found > 0, "the search doesn't find the {name}");
    }
    drop((sign_in, login, new, shown, code, contents, typed));

    assert_eq!(ask(&mut session, Request::Lock), Answer::Done);
    // The sign-ins stay open until the vault ends, but only their key, and only once.
    let expected = secrets.map(|(name, _)| (name, usize::from(name == "sign-ins key")));
    assert_eq!(search.places(), expected);
    drop(session);
    assert_eq!(search.places(), secrets.map(|(name, _)| (name, 0)));
}
