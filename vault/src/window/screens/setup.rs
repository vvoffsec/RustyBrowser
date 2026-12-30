//! The first start, and the steps that a new password and a restore need too: choosing a master
//! password, and writing down a recovery code.

use std::time::Instant;

use egui::Ui;

use crate::crypto;
use crate::desk::{Command, Reply};
use crate::recovery::RecoveryCode;
use crate::secret::SecretString;
use crate::strength::{Strength, judge, suggest};
use crate::window::app::{self, Desk, For, Next};
use crate::window::field::{self, SecretField, Typed};
use crate::window::look::{self, Icon, Kind, Look, Tone, button};
use crate::window::motion;

const WIDTH: f32 = 560.0;

pub struct Setup {
    has_backups: bool,
    /// Since when the person sees it.
    since: Option<Instant>,
    step: Step,
    password: NewPassword,
    code: NewCode,
    problem: Option<String>,
}

enum Step {
    Welcome,
    Password,
    Code,
}

impl Setup {
    pub fn new(has_backups: bool) -> Self {
        Self {
            has_backups,
            since: None,
            step: Step::Welcome,
            password: NewPassword::default(),
            code: NewCode::default(),
            problem: None,
        }
    }

    pub fn failed(&mut self, reply: &Reply) {
        self.problem = app::explain_reply(reply);
    }

    pub fn show(&mut self, ui: &mut Ui, typed: &mut Typed, desk: &mut Desk) -> Option<Next> {
        match self.step {
            Step::Welcome => self.welcome(ui, desk),
            Step::Password => look::page(ui, "password", WIDTH, |ui| {
                if app::header(ui, "Choose a master password") {
                    self.step = Step::Welcome;
                    desk.arrive();
                }
                app::draft_goes(ui, desk);
                self.password.show(ui, typed);
                let clicked = look::buttons(ui, |ui| button(ui, Kind::Main, "Continue").clicked());
                if (clicked || self.password.entered)
                    && desk.may_send(typed)
                    && self.password.is_fine()
                {
                    self.step = Step::Code;
                    desk.arrive();
                }
                None
            }),
            Step::Code => look::page(ui, "code", WIDTH, |ui| {
                look::problem_note(ui, self.problem.as_deref());
                match self.code.show(ui, typed) {
                    Some(CodeStep::Back) => {
                        self.step = Step::Password;
                        desk.arrive();
                    }
                    Some(CodeStep::Changed) => desk.arrive(),
                    Some(CodeStep::Confirmed) => {
                        if let Some(code) = app::again(&self.code.code) {
                            let command = Command::Create {
                                password: self.password.secret(),
                                code,
                                although_backups_exist: self.has_backups,
                            };
                            desk.start(command, For::Creating, "Making your vault…");
                        }
                    }
                    None => {}
                }
                None
            }),
        }
    }

    fn welcome(&mut self, ui: &mut Ui, desk: &mut Desk) -> Option<Next> {
        look::page(ui, "welcome", WIDTH, |ui| {
            let since = *self.since.get_or_insert(desk.now);
            let part = motion::part(ui, desk.now, Some(since), look::KEY_TURNS);
            look::cutaway(ui, part);
            ui.add_space(look::APART);
            if self.has_backups {
                look::heading(ui, "Welcome back");
                look::body(
                    ui,
                    "There are backups of a vault on this computer, but the vault itself is gone. \
                     You can get everything back with the 24 words of your recovery code.",
                );
                ui.add_space(look::APART);
                return look::buttons(ui, |ui| {
                    if button(ui, Kind::Main, "Restore a backup").clicked() {
                        return Some(Next::Restore);
                    }
                    if button(ui, Kind::Quiet, "Start with an empty vault").clicked() {
                        self.step = Step::Password;
                        desk.arrive();
                    }
                    None
                });
            }
            look::heading(ui, "A safe place for your passwords");
            look::body(
                ui,
                "The vault keeps your passwords and passkeys encrypted on this computer. It's a \
                 program of its own, so web pages never get near it. RustyBrowser gets one login at \
                 a time, and only after you have unlocked the vault.",
            );
            ui.add_space(look::APART);
            look::card(ui, |ui| {
                look::title(ui, "Good to know about backups");
                ui.add_space(look::NEAR);
                for text in [
                    "The vault makes backups by itself. They stay on this computer only.",
                    "Only your recovery code opens them. You get it in a moment, as 24 words to \
                     write down.",
                    "If you lose both this computer and the code, your passwords are gone. Nobody \
                     can bring them back, and neither can we.",
                ] {
                    point(ui, text);
                }
            });
            ui.add_space(look::APART);
            if look::buttons(ui, |ui| button(ui, Kind::Main, "Create my vault").clicked()) {
                self.step = Step::Password;
                desk.arrive();
            }
            None
        })
    }
}

fn point(ui: &mut Ui, text: &str) {
    ui.horizontal_top(|ui| {
        let look = Look::of(ui);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(18.0, 22.0), egui::Sense::hover());
        look::icon(
            ui.painter(),
            Icon::Check,
            rect.center(),
            14.0,
            look.accent_text,
        );
        ui.vertical(|ui| look::body(ui, text));
    });
}

/// Two fields for a new master password, and a suggestion.
pub struct NewPassword {
    suggestion: SecretString,
    first: SecretField,
    second: SecretField,
    problem: Option<&'static str>,
    /// The person pressed Enter in the second field.
    pub entered: bool,
}

impl Default for NewPassword {
    fn default() -> Self {
        let mut new = Self::unfocused();
        new.focus();
        new
    }
}

impl NewPassword {
    /// For after another field.
    pub fn unfocused() -> Self {
        Self {
            suggestion: suggest(),
            first: SecretField::password(),
            second: SecretField::password(),
            problem: None,
            entered: false,
        }
    }

    pub fn focus(&mut self) {
        self.first.focus();
    }

    pub fn secret(&self) -> SecretString {
        self.first.secret()
    }

    /// Whether it can be used. Otherwise the person sees why not.
    pub fn is_fine(&mut self) -> bool {
        self.problem = match judge(&self.first.secret()) {
            Strength::Weak(why) => Some(why),
            Strength::Good if self.first.reveal() != self.second.reveal() => {
                Some("The two passwords aren't the same. Please type them again.")
            }
            Strength::Good => None,
        };
        self.problem.is_none()
    }

    pub fn show(&mut self, ui: &mut Ui, typed: &mut Typed) {
        look::quiet(
            ui,
            "You'll type it whenever you start the browser. Nobody can reset it for you, so keep \
             it on paper until you know it by heart.",
        );
        ui.add_space(look::APART);
        look::card(ui, |ui| {
            // There is no button to fill it in: who hasn't typed it once won't know it tomorrow.
            look::label(ui, "A suggestion: six random words");
            look::secret_text(
                ui,
                "Suggested password",
                Some(self.suggestion.reveal()),
                false,
                1.0,
            );
            ui.add_space(4.0);
            if look::link(ui, "Show me another one").clicked() {
                self.suggestion = suggest();
                look::lose_secrets(ui.ctx());
            }
        });
        ui.add_space(look::APART);
        let first = self.first.show(ui, "New master password", typed);
        ui.add_space(look::NEAR);
        let second = self.second.show(ui, "Type it again", typed);
        if first.changed || second.changed {
            self.problem = None;
        }
        if first.entered {
            self.second.focus();
        }
        self.entered = second.entered;
        if let Some(problem) = self.problem {
            ui.add_space(4.0);
            look::problem(ui, problem);
        }
    }
}

/// Shows a new recovery code, and makes sure that the person has written it down. Until then it's no
/// more than a proposal: whenever the words come to the screen again, they are other ones.
pub struct NewCode {
    pub code: RecoveryCode,
    /// The person has seen other words before.
    is_another: bool,
    /// The numbers of the words to type, once the person has written them down.
    asked: Option<[usize; 3]>,
    fields: [SecretField; 3],
    problem: Option<String>,
}

pub enum CodeStep {
    Back,
    /// The words have left the screen.
    Changed,
    Confirmed,
}

impl Default for NewCode {
    fn default() -> Self {
        Self {
            code: RecoveryCode::generate(),
            is_another: false,
            asked: None,
            fields: std::array::from_fn(|_| SecretField::words(1)),
            problem: None,
        }
    }
}

impl NewCode {
    fn another() -> Self {
        Self {
            is_another: true,
            ..Self::default()
        }
    }

    pub fn show(&mut self, ui: &mut Ui, typed: &mut Typed) -> Option<CodeStep> {
        let Some(asked) = self.asked else {
            return self.words(ui);
        };
        if app::header(ui, "Check your paper") {
            *self = Self::another();
            return Some(CodeStep::Changed);
        }
        look::quiet(
            ui,
            "Please type these three words from it, so that we know it's right.",
        );
        ui.add_space(look::APART);
        let mut entered = false;
        for (place, number) in asked.iter().enumerate() {
            let changes = self.fields[place].show(ui, &format!("Word {number}"), typed);
            if changes.changed {
                self.problem = None;
            }
            if changes.entered {
                match self.fields.get_mut(place + 1) {
                    Some(next) => next.focus(),
                    None => entered = true,
                }
            }
        }
        if let Some(problem) = &self.problem {
            look::problem(ui, problem);
        }
        let clicked = look::buttons(ui, |ui| button(ui, Kind::Main, "Finish").clicked());
        if !clicked && !entered {
            return None;
        }
        let wrong = (asked.iter().zip(&mut self.fields))
            .find(|(number, field)| !self.code.confirms(**number, field.reveal()));
        if let Some((number, field)) = wrong {
            field.focus();
            self.problem = Some(format!(
                "Word {number} isn't right. Please look at your paper again. If the words on it are \
                 wrong, go back, and you get new ones to write down."
            ));
            return None;
        }
        Some(CodeStep::Confirmed)
    }

    fn words(&mut self, ui: &mut Ui) -> Option<CodeStep> {
        let wants_back = app::header(ui, "Write down your recovery code");
        if self.is_another {
            let text =
                "These are new words. If you have written down others, throw that paper away.";
            look::note(ui, Tone::Warning, text);
            ui.add_space(look::NEAR);
        }
        look::quiet(
            ui,
            "Write these 24 words on paper, with their numbers, and keep the paper in a safe place. \
             They open all your backups, and nothing else does. Don't take a photo, and don't save \
             them in a file.",
        );
        ui.add_space(look::APART);
        look::card(ui, |ui| {
            code_words(ui, "Recovery code", self.code.words().reveal())
        });
        ui.add_space(look::NEAR);
        if look::buttons(ui, |ui| {
            button(ui, Kind::Main, "I have written them down").clicked()
        }) {
            self.asked = Some(three_of(24));
            self.fields[0].focus();
            return Some(CodeStep::Changed);
        }
        if !wants_back {
            return None;
        }
        *self = Self::another();
        Some(CodeStep::Back)
    }
}

/// The words of a code with their numbers, in three columns that are read from top to bottom.
pub fn code_words(ui: &mut Ui, name: &str, words: &str) {
    let look = Look::of(ui);
    let rows = words.split(' ').count().div_ceil(3);
    let size = egui::vec2(ui.available_width(), rows as f32 * 31.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter();
    let step = look::secret_width(painter);
    for (place, word) in words.split(' ').enumerate() {
        let x = (place / rows) as f32 * rect.width() / 3.0;
        let y = ((place % rows) as f32 + 0.5) * 31.0;
        let at = rect.min + egui::vec2(x, y);
        field::number(painter, at, place + 1, look);
        for (letter_place, letter) in word.chars().enumerate() {
            let at = at + egui::vec2(32.0 + letter_place as f32 * step, 0.0);
            look::secret_letter(painter, at, letter, look);
        }
    }
    // Any program can ask for what screen readers get, so the words aren't there.
    let text = format!("{name}: on the screen, not read aloud");
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::accesskit::Role::Label, true, text.as_str())
    });
}

/// Three different numbers from 1 to `most`, in order.
fn three_of(most: usize) -> [usize; 3] {
    loop {
        let mut numbers = crypto::random_array::<3>().map(|byte| usize::from(byte) % most + 1);
        numbers.sort_unstable();
        if numbers[0] < numbers[1] && numbers[1] < numbers[2] {
            return numbers;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_for_three_different_words() {
        let mut seen = [false; 25];
        for _ in 0..500 {
            let numbers = three_of(24);
            assert!(numbers[0] < numbers[1] && numbers[1] < numbers[2]);
            for number in numbers {
                seen[number] = true;
            }
        }
        assert!(!seen[0] && seen[1..].iter().all(|seen| *seen));
    }
}
