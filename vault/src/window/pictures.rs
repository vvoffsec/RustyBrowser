//! Goes through every screen as a person does. With a folder for them, it also writes pictures, to
//! look at the screens without a display: `PICTURES=/some/folder cargo test --lib window::pictures`

use std::path::{Path, PathBuf};

use egui::Key;
use egui::accesskit::Action;

use super::person::{Message, What};
use super::tests::{ABOVE_TIME_TO_READ, Stage, login, overview, shown};
use crate::backup::{self, Named};
use crate::desk::{Command, Overview, Reply};
use crate::device::Protection;
use crate::model::{About, Algorithm, Contents, ItemId, Previous, Summary};
use crate::presence::Method;
use crate::recovery::{RecoveryCode, TransferCode};
use crate::secret::Key as SecretKey;
use crate::session::{Choice, Question, Replaced};
use crate::sites::{Name, Shown, Warning};
use crate::transfer::{self, FileId, Report};

/// In September 2026.
const THEN: u64 = 1_790_000_000;

struct Album {
    /// Nothing is written without one.
    folder: Option<PathBuf>,
    is_dark: bool,
    count: usize,
}

impl Album {
    fn add(&mut self, name: &str, stage: &mut Stage) {
        // Everything that moves has come to its place.
        stage.pass(if name.starts_with("welcome") {
            1700
        } else {
            400
        });
        let pixels = stage.pixels();
        let ground = pixels[0];
        assert!(pixels.iter().any(|pixel| *pixel != ground), "{name}");
        if let Some(folder) = &self.folder {
            self.count += 1;
            let ground = if self.is_dark { "dark" } else { "light" };
            let name = format!("{:02}-{name}-{ground}.png", self.count);
            save(&folder.join(name), &pixels, stage.size);
        }
        // For what the person does next.
        stage.pass(ABOVE_TIME_TO_READ);
    }

    fn stage(&self, overview: Overview) -> Stage {
        let mut stage = Stage::new(overview);
        stage.view.set_dark(self.is_dark, stage.now);
        stage
    }

    fn opened(&self, overview: Overview) -> Stage {
        let mut stage = self.stage(overview);
        stage.hear(Message::Show);
        stage.pass(ABOVE_TIME_TO_READ);
        stage
    }

    /// Only with a question.
    fn asked(&self, what: What) -> Stage {
        let mut stage = self.stage(overview(None));
        stage.size = [520, 560];
        stage.view.resize(stage.size, 1.0, stage.now);
        let answers = stage.ask(what);
        // Nobody waits for the answer.
        std::mem::forget(answers);
        stage.size[1] = stage.view.height().clamp(480.0, 760.0) as u32;
        stage.view.resize(stage.size, 1.0, stage.now);
        stage.pass(ABOVE_TIME_TO_READ);
        stage
    }
}

impl Stage {
    /// Uses a button, and reads what comes next.
    fn step(&mut self, name: &str) {
        self.activate(name);
        self.pass(ABOVE_TIME_TO_READ);
    }
}

fn save(path: &Path, pixels: &[u32], size: [u32; 2]) {
    let bytes: Vec<_> = (pixels.iter())
        .flat_map(|pixel| {
            let [_, r, g, b] = pixel.to_be_bytes();
            [r, g, b]
        })
        .collect();
    let file = std::fs::File::create(path).unwrap();
    let mut encoder = png::Encoder::new(file, size[0], size[1]);
    encoder.set_color(png::ColorType::Rgb);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&bytes).unwrap();
}

fn passkey(rp_id: &str, user_name: &str, algorithm: Algorithm) -> Summary {
    Summary {
        id: ItemId::random(),
        about: About::Passkey {
            rp_id: rp_id.into(),
            user_name: user_name.into(),
            credential_id: vec![1],
            algorithm,
        },
        changed: THEN,
    }
}

fn items() -> Vec<Summary> {
    let mut all: Vec<_> = [
        ("bakery.example", "sam@mail.example"),
        ("books.example", "sam"),
        ("cinema.example", "sam@mail.example"),
        ("forum.example", "night_owl_77"),
        ("mail.example", "sam@mail.example"),
        ("maps.example", ""),
        (
            "a-shop-with-a-very-long-name.example",
            "sam.with.a.long.address@mail.example",
        ),
        ("trains.example", "sam@mail.example"),
    ]
    .map(|(name, username)| login(name, username).0)
    .into();
    if let About::Login { approved_sites, .. } = &mut all[4].about {
        approved_sites.push("calendar.example".into());
    }
    all.insert(2, passkey("bank.example", "sam", Algorithm::MlDsa65));
    all.insert(
        5,
        passkey("games.example", "night_owl_77", Algorithm::Es256),
    );
    all
}

fn backups() -> Vec<Named> {
    let backup = |days: u64| Named {
        path: format!("/backups/vault-{days}.rbbackup").into(),
        made: THEN - days * 86_400,
    };
    [0, 1, 4, 11].map(backup).into()
}

fn first_start(album: &mut Album) {
    let nothing = || Overview {
        exists: false,
        ..overview(None)
    };
    let mut stage = album.opened(Overview {
        backups: backups(),
        ..nothing()
    });
    album.add("welcome-back", &mut stage);
    let mut stage = album.opened(nothing());
    album.add("welcome", &mut stage);
    stage.step("Create my vault");
    album.add("password", &mut stage);
    stage.write("Summer2026");
    stage.hit(Key::Enter);
    stage.write("Summer2026");
    stage.hit(Key::Enter);
    album.add("password-weak", &mut stage);
    stage.step("Show: New master password");
    stage.act("New master password", Action::Focus);
    let good = "orbit velvet canyon maple tractor lunch";
    let mut fill = |name: &str| {
        stage.act(name, Action::Focus);
        stage.input(super::view::Input::Modifiers(egui::Modifiers::COMMAND));
        stage.hit(Key::A);
        stage.input(super::view::Input::Modifiers(egui::Modifiers::NONE));
        stage.write(good);
    };
    fill("New master password");
    fill("Type it again");
    album.add("password-typed", &mut stage);
    stage.step("Continue");
    album.add("recovery-code", &mut stage);
    stage.step("I have written them down");
    stage.write("wrong");
    stage.hit(Key::Enter);
    album.add("recovery-check", &mut stage);
    stage.step("Back");
    album.add("recovery-code-again", &mut stage);
}

fn main_window(album: &mut Album) {
    let mut stage = album.opened(overview(Some(Vec::new())));
    album.add("empty", &mut stage);
    let mut stage = album.opened(overview(Some(items())));
    album.add("list", &mut stage);
    stage.click("mail.example, sam@mail.example");
    album.add("login", &mut stage);
    stage.step("Show: Password");
    let (_, mut opened) = login("mail.example", "sam@mail.example");
    opened.password = "kW7#vTq2!mZr9pLx_Bd4".into();
    opened.note = "The answer to the security question is made up:\nblue teapot".into();
    opened.previous.push(Previous {
        password: "older-Pa55word".into(),
        replaced: THEN - 40 * 86_400,
    });
    stage.reply(Reply::Login(Box::new(opened)));
    stage.step("Copy: Password");
    album.add("login-shown", &mut stage);
    stage.pass(5000);
    stage.step("Edit");
    album.add("edit", &mut stage);
    stage.step("Cancel");
    stage.step("Delete…");
    stage.step("Also remove it from all backups");
    album.add("delete", &mut stage);
    stage.step("Keep it");
    stage.click("bank.example, Passkey for sam");
    album.add("passkey", &mut stage);
    stage.click("games.example, Passkey for night_owl_77");
    album.add("passkey-old", &mut stage);
    stage.act("Search", Action::Focus);
    stage.write("train");
    album.add("search", &mut stage);
    stage.hear(Message::Backups(Err(crate::Error::Refused(
        "the disk is full",
    ))));
    album.add("news", &mut stage);
    stage.step("New login");
    stage.step("Lock");
    stage.reply(Reply::Done);
    stage.overview.borrow_mut().items = None;
    stage.pass(6000);
    album.add("locked", &mut stage);
    stage.step("Unlock");
    stage.pass(400);
    album.add("working", &mut stage);
}

fn settings(album: &mut Album) {
    let mut stage = album.opened(Overview {
        backups: backups(),
        ..overview(Some(items()))
    });
    stage.step("Settings");
    album.add("settings", &mut stage);
    let mut stage = album.opened(Overview {
        protection: Some(Protection::Account),
        method: None,
        keys_may_be_swapped: true,
        restore_not_confirmed: true,
        sign_ins_do_not_fit: true,
        device_does_not_fit: true,
        never_save: ["bank.example", "xn--pypal-4ve.example"]
            .map(|site| (ItemId::random(), site.into()))
            .into(),
        ..overview(Some(items()))
    });
    stage.size[1] = 1800;
    stage.view.resize(stage.size, 1.0, stage.now);
    stage.step("Settings");
    album.add("settings-warnings", &mut stage);
    let mut stage = album.opened(overview(Some(items())));
    stage.step("Settings");
    stage.step("Change…");
    stage.write("the one from now");
    stage.step("Someone may know my old password");
    album.add("change-password", &mut stage);
}

fn import(album: &mut Album) {
    let mut stage = album.opened(overview(Some(items())));
    let folder = stage.folder.path().join("Downloads");
    let csv = "name,login_uri,login_username,login_password,note,login_totp\n\
        Books,https://books.example/,sam,made-up-1,,\n\
        Books,https://books.example/,sam,made-up-1,,\n\
        Trains,https://trains.example/,sam,made-up-2,,otpauth://totp/x\n\
        Shop,\"https://shop.example/,https://p\u{430}y.example/\",sam,made-up-3,,\n\
        ,,,,,\n";
    let path = folder.join("Passwords.csv");
    std::fs::write(&path, csv).unwrap();
    std::fs::write(folder.join("addresses.csv"), "name\n").unwrap();
    stage.step("Settings");
    stage.step("Import…");
    album.add("import", &mut stage);
    stage
        .view
        .input(super::view::Input::Dropped(path.clone()), stage.now);
    stage.reply(Reply::Csv(Box::new(transfer::read_csv(&path).unwrap())));
    album.add("import-found", &mut stage);
    stage.step("Import");
    album.add("import-question", &mut stage);
    stage.step("No, leave it out");
    let command = stage.reply(Reply::CsvStored(3));
    assert!(matches!(command, Command::StoreCsv(import) if !import.other_sites[0].confirmed));
    album.add("import-stored", &mut stage);

    let whole = "name,login_uri,login_username,login_password\nBooks,https://books.example/,sam,made-up-1\n";
    std::fs::write(&path, whole).unwrap();
    let mut stage = album.opened(overview(Some(items())));
    stage.input(super::view::Input::Dropped(path.clone()));
    stage.reply(Reply::Csv(Box::new(transfer::read_csv(&path).unwrap())));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.step("Import");
    stage.reply(Reply::CsvStored(1));
    album.add("import-delete", &mut stage);
    stage.step("Delete the file");
    stage.reply(Reply::Done);
    album.add("import-deleted", &mut stage);
}

fn export(album: &mut Album) {
    let mut stage = album.opened(overview(Some(items())));
    stage.step("Settings");
    stage.step("Export…");
    album.add("export", &mut stage);
    stage.step("I understand that anyone can read this file");
    stage.step("Write the file");
    stage.reply(Reply::CsvWritten(Box::new(transfer::Export {
        csv: Vec::new().into(),
        passkeys_left_out: 2,
        previous_passwords_left_out: 1,
        approved_sites_left_out: 1,
        matching_left_out: 1,
        never_left_out: vec!["https://pay.example.com (My shop)".into()],
        formulas: 1,
    })));
    album.add("export-done", &mut stage);

    let mut stage = album.opened(overview(Some(items())));
    stage.step("Settings");
    stage.step("Write a file…");
    album.add("move-out", &mut stage);
    stage.step("Write the file");
    stage.reply(Reply::TransferWritten(TransferCode::generate()));
    album.add("move-out-words", &mut stage);

    let mut stage = album.opened(overview(Some(items())));
    let path = stage
        .folder
        .path()
        .join("Downloads/RustyBrowser move.rbmove");
    std::fs::write(&path, "encrypted").unwrap();
    stage.step("Settings");
    stage.step("Read a file…");
    album.add("move-in", &mut stage);
    stage.input(super::view::Input::Dropped(path));
    stage.write("abandon ability able about");
    album.add("move-in-words", &mut stage);
    stage.step("The 24 words");
    stage.input(super::view::Input::Modifiers(egui::Modifiers::COMMAND));
    stage.hit(Key::A);
    stage.input(super::view::Input::Modifiers(egui::Modifiers::NONE));
    stage.write(TransferCode::generate().words().reveal());
    stage.hit(Key::Enter);
    stage.reply(Reply::TransferStored {
        report: Report {
            items: 10,
            never_save: 2,
            two_versions: 1,
            unreadable_addresses: 0,
        },
        file: FileId::default(),
    });
    album.add("move-in-done", &mut stage);
}

fn restore(album: &mut Album) {
    let mut stage = album.opened(Overview {
        exists: false,
        backups: backups(),
        ..overview(None)
    });
    stage.step("Restore a backup");
    album.add("restore", &mut stage);
    let path = backups().remove(0).path;
    stage.input(super::view::Input::Dropped(path));
    let code = RecoveryCode::generate();
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write(code.words().reveal());
    album.add("restore-words", &mut stage);
    stage.hit(Key::Enter);
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("orbit velvet canyon maple tractor lunch");
    stage.hit(Key::Enter);
    stage.write("orbit velvet canyon maple tractor lunch");
    stage.hit(Key::Enter);

    let folder = tempfile::tempdir().unwrap();
    let key = SecretKey::random();
    let made = |at| {
        let path = backup::write(folder.path(), &key, &Contents::default()).unwrap();
        let mut backup = backup::read(&path, &key).unwrap().0;
        backup.made = at;
        backup
    };
    let backup = made(1_790_000_000);
    let command = stage.reply(Reply::Restored {
        backup,
        other_backups: vec![made(1_789_000_000)],
        of_unknown_codes: vec!["/backups/2026-09-21.rbbackup".into()],
    });
    assert!(matches!(command, Command::Restore { .. }));
    album.add("restored", &mut stage);
}

fn save_question() -> Question {
    Question::SaveLogin {
        page: Shown {
            text: "p\u{430}yments.example".into(),
            warning: Some(Warning::MixedScripts),
        },
        username: Name::new("sam@mail.example"),
        replaces: Some(Replaced {
            login: Name::new("payments.example"),
            address: shown("payments.example"),
            also_for: vec![shown("shop.example")],
        }),
    }
}

fn questions(album: &mut Album) {
    let password = |was_wrong| What::Password {
        question: Question::Unlock(shown("mail.example")),
        was_wrong,
    };
    let mut stage = album.asked(password(true));
    album.add("question-password-wrong", &mut stage);
    stage.write("typed blindly");
    album.add("question-password", &mut stage);
    stage.hit(Key::Enter);
    album.add("question-checking", &mut stage);
    let mut stage = album.opened(overview(Some(items())));
    stage.click("mail.example, sam@mail.example");
    let answers = stage.ask(What::Unseal {
        question: Question::ShowPassword {
            login: Name::new("mail.example"),
        },
        method: Method::WindowsHello,
        was_closed: false,
    });
    stage.pass(ABOVE_TIME_TO_READ);
    album.add("question-over-main", &mut stage);
    drop(answers);
    let page = || shown("bank.example");
    let user_name = || Name::new("sam");
    for (name, question) in [
        (
            "save-new",
            Question::SaveLogin {
                page: page(),
                username: user_name(),
                replaces: None,
            },
        ),
        ("save", save_question()),
        ("new-password", Question::NewLogin(page())),
        (
            "create-passkey",
            Question::CreatePasskey {
                page: page(),
                wider: None,
                user_name: user_name(),
                replaces: Some(user_name()),
            },
        ),
        (
            "sign-in",
            Question::SignWithPasskey {
                page: shown("login.bank.example"),
                wider: Some(page()),
                user_name: user_name(),
            },
        ),
        (
            "related",
            Question::FillRelated {
                page: shown("calendar.example"),
                login: Name::new("mail.example"),
            },
        ),
        ("many", Question::ManyLogins(page())),
        (
            "other-letters",
            Question::SignWithPasskey {
                page: Shown {
                    text: "\u{9280}\u{884c}.example".into(),
                    warning: Some(Warning::Lookalikes),
                },
                wider: None,
                user_name: Name::new("\u{5f20}\u{4f1f}"),
            },
        ),
    ] {
        let mut stage = album.asked(What::Agree(question));
        album.add(&format!("question-{name}"), &mut stage);
    }
    let mut stage = album.asked(What::Unseal {
        question: Question::Unlock(shown("mail.example")),
        method: Method::TouchId,
        was_closed: true,
    });
    album.add("question-touch-id", &mut stage);
    let choice = |name, replaced| Choice {
        user_name: Name::new(name),
        replaced,
    };
    let mut stage = album.asked(What::Choose {
        page: page(),
        choices: vec![
            choice("sam", false),
            choice("sam", true),
            choice("work", false),
        ],
    });
    album.add("question-choose", &mut stage);
    stage.hear(Message::Close);
    album.add("question-that-ran-out", &mut stage);
    let _answers = stage.ask(password(false));
    album.add("question-after-one-that-ran-out", &mut stage);
}

/// The same as before, at other scales.
fn scales(album: &mut Album) {
    for (name, scale) in [("scale-150", 1.5), ("scale-200", 2.0)] {
        let mut stage = album.stage(overview(Some(items())));
        stage.size = stage.size.map(|side| (side as f32 * scale) as u32);
        stage.view.resize(stage.size, scale, stage.now);
        stage.hear(Message::Show);
        stage.pass(100);
        album.add(name, &mut stage);
    }
}

#[test]
fn every_screen_can_be_used() {
    let folder = std::env::var_os("PICTURES").map(PathBuf::from);
    let grounds: &[bool] = if folder.is_some() {
        &[false, true]
    } else {
        &[false]
    };
    for &is_dark in grounds {
        let mut album = Album {
            folder: folder.clone(),
            is_dark,
            count: 0,
        };
        first_start(&mut album);
        main_window(&mut album);
        settings(&mut album);
        import(&mut album);
        export(&mut album);
        restore(&mut album);
        questions(&mut album);
        if album.folder.is_some() {
            scales(&mut album);
        }
    }
}
