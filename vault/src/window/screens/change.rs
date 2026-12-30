//! A new master password, and a new recovery code with it if somebody may know the old ones.

use egui::Ui;

use super::setup::{CodeStep, NewCode, NewPassword};
use crate::desk::{Command, Reply};
use crate::window::app::{self, Desk, For, Next};
use crate::window::field::{SecretField, Typed};
use crate::window::look::{self, Kind, button, first_stop};
use crate::{Error, setup};

pub struct Change {
    old: SecretField,
    new: NewPassword,
    may_be_known: bool,
    /// Only made if it's needed.
    code: Option<NewCode>,
    step: Step,
    problem: Option<String>,
}

#[derive(PartialEq, Eq)]
enum Step {
    Passwords,
    Code,
    /// The vault was restored, and a new code would remove what is left from before.
    NotConfirmed,
}

impl Default for Change {
    fn default() -> Self {
        let mut old = SecretField::password();
        old.focus();
        Self {
            old,
            new: NewPassword::unfocused(),
            may_be_known: false,
            code: None,
            step: Step::Passwords,
            problem: None,
        }
    }
}

impl Change {
    pub fn failed(&mut self, reply: &Reply) {
        self.step = match reply {
            Reply::Failed(Error::Refused(setup::NOT_CONFIRMED)) => Step::NotConfirmed,
            Reply::Failed(Error::WrongKey) => {
                self.old.clear();
                self.old.focus();
                Step::Passwords
            }
            _ => Step::Passwords,
        };
        self.problem = match reply {
            Reply::Failed(Error::WrongKey) => Some("That isn't your master password.".into()),
            reply => app::explain_reply(reply),
        };
    }

    pub fn show(&mut self, ui: &mut Ui, typed: &mut Typed, desk: &mut Desk) -> Option<Next> {
        look::page(ui, "change", 560.0, |ui| match self.step {
            Step::Passwords => self.passwords(ui, typed, desk),
            Step::Code => {
                let code = self.code.get_or_insert_default();
                match code.show(ui, typed) {
                    Some(CodeStep::Back) => {
                        self.step = Step::Passwords;
                        desk.arrive();
                    }
                    Some(CodeStep::Changed) => desk.arrive(),
                    Some(CodeStep::Confirmed) => self.send(desk, false),
                    None => {}
                }
                None
            }
            Step::NotConfirmed => {
                look::heading(ui, "Is anything missing?");
                look::body(
                    ui,
                    "This vault was restored, or is older than your backups, and you haven't said yet \
                     that everything is there. With a new recovery code, the older vaults and backups are \
                     removed for good.",
                );
                look::buttons(ui, |ui| {
                    if button(ui, Kind::Danger, "Everything is there, go on").clicked() {
                        self.send(desk, true);
                    }
                    (first_stop(button(ui, Kind::Quiet, "I'll look first")).clicked())
                        .then_some(Next::Home)
                })
            }
        })
    }

    fn passwords(&mut self, ui: &mut Ui, typed: &mut Typed, desk: &mut Desk) -> Option<Next> {
        let wants_back = app::header(ui, "Change your master password");
        ui.add_space(look::NEAR);
        look::problem_note(ui, self.problem.as_deref());
        if self.old.show(ui, "Your master password now", typed).entered {
            self.new.focus();
        }
        ui.add_space(look::APART);
        self.new.show(ui, typed);
        ui.add_space(look::APART);
        look::checkbox(
            ui,
            &mut self.may_be_known,
            "Someone may know my old password",
        );
        look::small(
            ui,
            "Then you also get a new recovery code, and everything that the old password or code \
             could open is removed from this computer.",
        );
        let clicked = look::buttons(ui, |ui| button(ui, Kind::Main, "Continue").clicked());
        if (clicked || self.new.entered) && desk.may_send(typed) && self.new.is_fine() {
            if self.old.is_empty() {
                self.problem = Some("Please type your master password from now, too.".into());
            } else if self.may_be_known {
                self.step = Step::Code;
                desk.arrive();
            } else {
                self.code = None;
                self.send(desk, false);
            }
        }
        wants_back.then_some(Next::Settings)
    }

    fn send(&mut self, desk: &mut Desk, although_not_confirmed: bool) {
        self.problem = None;
        let command = Command::ChangePassword {
            old: self.old.secret(),
            new: self.new.secret(),
            code: (self.code.as_ref()).and_then(|code| app::again(&code.code)),
            although_not_confirmed,
        };
        desk.start(command, For::Changing, "Changing your master password…");
    }
}
