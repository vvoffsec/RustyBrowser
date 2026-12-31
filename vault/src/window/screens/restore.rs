//! Getting everything back with the recovery code.

use std::path::PathBuf;

use egui::Ui;

use super::import::Chooser;
use super::settings;
use super::setup::NewPassword;
use crate::backup::{Backup, Named};
use crate::desk::{Command, Reply};
use crate::recovery::{self, RecoveryCode};
use crate::window::app::{self, Desk, For, Next};
use crate::window::date::date;
use crate::window::field::{SecretField, Typed};
use crate::window::folders::file_name;
use crate::window::look::{self, Icon, Kind, Tone, button, first_stop};
use crate::{Error, setup};

const WIDTH: f32 = 600.0;

pub struct Restore {
    step: Step,
    chooser: Option<Chooser>,
    path: Option<PathBuf>,
    words: SecretField,
    password: NewPassword,
    may_replace_device: bool,
    problem: Option<String>,
}

enum Step {
    File,
    Words,
    Password,
    /// The part of the key that stays on this computer doesn't work any more.
    Device,
    Done {
        backup: Backup,
        others: Vec<Backup>,
        unknown: Vec<PathBuf>,
    },
}

impl Default for Restore {
    fn default() -> Self {
        Self {
            step: Step::File,
            chooser: None,
            path: None,
            words: SecretField::words(recovery::COUNT),
            password: NewPassword::default(),
            may_replace_device: false,
            problem: None,
        }
    }
}

impl Restore {
    pub fn choose(&mut self, path: PathBuf, desk: &mut Desk) {
        if matches!(self.step, Step::File) {
            self.path = Some(path);
            self.step = Step::Words;
            self.words.focus();
            self.problem = None;
            desk.arrive();
        }
    }

    pub fn replied(&mut self, reply: Reply) {
        self.problem = app::explain_reply(&reply);
        self.step = match reply {
            Reply::Restored {
                backup,
                other_backups,
                of_unknown_codes,
            } => {
                self.words.clear();
                self.password = NewPassword::unfocused();
                Step::Done {
                    backup,
                    others: other_backups,
                    unknown: of_unknown_codes,
                }
            }
            Reply::Failed(Error::Refused(setup::DEVICE_LOST)) => Step::Device,
            Reply::Failed(Error::WrongKey) => {
                self.problem = Some(
                    "The words don't open this backup. Compare them with your paper, or try another \
                     backup if you have made a new code since then."
                        .into(),
                );
                Step::Words
            }
            Reply::Failed(Error::NotFound | Error::Damaged(_) | Error::Io(_)) => Step::File,
            _ => Step::Password,
        };
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        typed: &mut Typed,
        desk: &mut Desk,
        backups: &[Named],
    ) -> Option<Next> {
        look::page(ui, "restore", WIDTH, |ui| match &self.step {
            Step::File => self.file(ui, desk, backups),
            Step::Words => {
                self.type_words(ui, typed, desk);
                None
            }
            Step::Password => {
                self.new_password(ui, typed, desk);
                None
            }
            Step::Device => {
                look::heading(ui, "This computer has changed");
                let reason = if cfg!(windows) {
                    ", for example because its security chip or your Windows password was reset"
                } else {
                    ""
                };
                let text = format!(
                    "The part of the key that stays on this computer doesn't work any more{reason}. \
                     The vault can make a new one. The old vault can only be opened again if the old \
                     part comes back, but your backup has everything from the time when it was made."
                );
                look::body(ui, &text);
                look::buttons(ui, |ui| {
                    if button(ui, Kind::Main, "Make a new one and restore").clicked() {
                        self.may_replace_device = true;
                        self.send(desk);
                    }
                    first_stop(button(ui, Kind::Quiet, "Cancel"))
                        .clicked()
                        .then_some(Next::Home)
                })
            }
            Step::Done {
                backup,
                others,
                unknown,
            } => done(ui, desk, backup, others, unknown),
        })
    }

    fn file(&mut self, ui: &mut Ui, desk: &mut Desk, backups: &[Named]) -> Option<Next> {
        let wants_back = app::header(ui, "Restore a backup");
        look::body(
            ui,
            "You need the 24 words of your recovery code. Choose the newest backup, unless you know \
             that something went wrong after an older one.",
        );
        ui.add_space(look::NEAR);
        look::problem_note(ui, self.problem.as_deref());
        let chooser = (self.chooser).get_or_insert_with(|| Chooser::of_backups(backups));
        let nothing = "There are no backups on this computer.";
        if let Some(path) = chooser.show(ui, nothing) {
            self.choose(path, desk);
        }
        wants_back.then_some(Next::Home)
    }

    fn type_words(&mut self, ui: &mut Ui, typed: &mut Typed, desk: &mut Desk) {
        let wants_back = app::header(ui, "Type your recovery code");
        look::quiet(
            ui,
            "All 24 words from your paper, in the right order, with spaces between them.",
        );
        ui.add_space(look::NEAR);
        look::problem_note(ui, self.problem.as_deref());
        let changes = self.words.show(ui, "The 24 words", typed);
        let count = self.words.count_words();
        look::small(ui, &format!("{count} of 24 words"));
        let clicked = look::buttons(ui, |ui| button(ui, Kind::Main, "Continue").clicked());
        if clicked || changes.entered {
            self.problem = RecoveryCode::parse(self.words.reveal())
                .err()
                .map(|error| app::explain(&error));
            if self.problem.is_none() {
                self.step = Step::Password;
                self.password.focus();
                desk.arrive();
            }
        } else if wants_back {
            self.step = Step::File;
            desk.arrive();
        }
    }

    fn new_password(&mut self, ui: &mut Ui, typed: &mut Typed, desk: &mut Desk) {
        if app::header(ui, "Choose a new master password") {
            self.step = Step::Words;
            desk.arrive();
            return;
        }
        look::problem_note(ui, self.problem.as_deref());
        app::draft_goes(ui, desk);
        look::quiet(
            ui,
            "After this, you have to sign in to your websites again.",
        );
        self.password.show(ui, typed);
        let clicked = look::buttons(ui, |ui| button(ui, Kind::Main, "Restore").clicked());
        if (clicked || self.password.entered) && desk.may_send(typed) && self.password.is_fine() {
            self.send(desk);
        }
    }

    fn send(&mut self, desk: &mut Desk) {
        let code = RecoveryCode::parse(self.words.reveal());
        if let (Some(backup), Ok(code)) = (self.path.clone(), code) {
            let command = Command::Restore {
                backup,
                code,
                password: self.password.secret(),
                may_replace_device: self.may_replace_device,
            };
            desk.start(command, For::Restoring, "Restoring your vault…");
        }
    }
}

fn done(
    ui: &mut Ui,
    desk: &mut Desk,
    backup: &Backup,
    others: &[Backup],
    unknown: &[PathBuf],
) -> Option<Next> {
    look::big_icon(ui, Icon::Check);
    ui.add_space(look::NEAR);
    look::heading(ui, "Your vault is back");
    look::body(
        ui,
        &format!(
            "It has everything from the backup of {}.",
            date(backup.made)
        ),
    );
    if backup.is_renamed {
        let text = "Somebody renamed or copied this backup. Its real date is the one above.";
        look::note(ui, Tone::Warning, text);
    }
    if !others.is_empty() {
        ui.add_space(look::NEAR);
        look::card(ui, |ui| {
            look::title(ui, "These backups have something that is missing now");
            for other in others {
                look::body(ui, &format!("•  From {}", date(other.made)));
                look::small(ui, &file_name(&other.path));
            }
        });
    }
    if !unknown.is_empty() {
        ui.add_space(look::NEAR);
        let text = format!(
            "These backups need another recovery code: {}. If you have made a newer code, restore \
             one of them with it.",
            app::names(unknown)
        );
        look::note(ui, Tone::Warning, &text);
    }
    ui.add_space(look::APART);
    look::card(ui, |ui| {
        look::title(ui, "Is anything missing?");
        ui.add_space(4.0);
        look::body(
            ui,
            "Look through your vault first. The old vault and all older backups stay on this \
             computer until you say that everything is there. Then the vault cleans up, and what was \
             only in them is gone.",
        );
        look::buttons(ui, |ui| {
            if button(ui, Kind::Quiet, "Decide later").clicked() {
                return Some(Next::Home);
            }
            if button(ui, Kind::Quiet, "Everything is there").clicked() {
                settings::confirm(desk);
            }
            None
        })
    })
}
