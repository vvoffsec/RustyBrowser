//! The card that asks the person something for the session.

use std::borrow::Cow;

use egui::{FontId, Ui, text::LayoutJob, text::TextFormat};

use super::field::{SecretField, Typed};
use super::look::{self, Kind, Look, Tone, button, first_stop, wide_button};
use super::person::{Answer, Ask, What};
use crate::presence::Method;
use crate::session::{Question, Replaced};
use crate::sites::{Name, Shown, Warning};

pub const WIDTH: f32 = 440.0;

pub struct Card {
    ask: Ask,
    password: SecretField,
    /// The system's own prompt is open.
    pub is_waiting: bool,
    /// How often the browser has brought this question to the front.
    pub raised: usize,
    /// The last question has run out, and the person hasn't said yet that they know. What they do
    /// next may be meant for that one.
    is_hidden: bool,
}

/// How the person answered.
pub enum Outcome {
    /// The next question may come at once, or the vault has to check a password first.
    Answered { with_password: bool },
    /// The session goes on with Windows Hello or Touch ID, and the card stays.
    Waiting,
    /// The person knows now that this is another question than the last one.
    Uncovered,
}

pub fn name_of(method: Method) -> &'static str {
    match method {
        Method::WindowsHello => "Windows Hello",
        Method::TouchId => "Touch ID",
    }
}

impl Card {
    pub fn new(ask: Ask, is_hidden: bool) -> Self {
        let mut password = SecretField::password();
        password.focus();
        Self {
            ask,
            password,
            is_waiting: false,
            raised: 0,
            is_hidden,
        }
    }

    pub fn show(&mut self, ui: &mut Ui, typed: &mut Typed, window: isize) -> Option<Outcome> {
        let closed = ui.input(|input| input.key_pressed(egui::Key::Escape));
        look::card(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            if self.is_hidden && !closed {
                // As in `has_run_out`.
                typed.is_wanted = true;
                look::title(ui, "The last question has run out");
                look::body(
                    ui,
                    "Nobody answered it in time, so the answer was no. Now there is another \
                     question.",
                );
                ui.add_space(4.0);
                // On the right, where no question has its yes: a click for the last one could come here,
                // and be repeated.
                let layout = egui::Layout::top_down(egui::Align::Max);
                let show = ui.with_layout(layout, |ui| button(ui, Kind::Main, "Show it"));
                self.is_hidden = !show.inner.clicked();
                return (!self.is_hidden).then_some(Outcome::Uncovered);
            }
            let was_wrong = match &self.ask.what {
                What::Password {
                    question,
                    was_wrong,
                } => {
                    explain(ui, question);
                    *was_wrong
                }
                What::Unseal { question, .. } | What::Agree(question) => {
                    explain(ui, question);
                    false
                }
                What::Choose { page, .. } => {
                    look::title(ui, "Which account do you want to use?");
                    site(ui, page);
                    false
                }
            };
            ui.add_space(4.0);
            let answer = match &self.ask.what {
                What::Password { .. } => self.ask_password(ui, typed, was_wrong),
                What::Unseal {
                    method, was_closed, ..
                } => ask_method(ui, *method, *was_closed, self.is_waiting, window),
                What::Agree(question) => ask_yes(ui, question),
                What::Choose { choices, .. } => {
                    let mut answer = None;
                    for (place, choice) in choices.iter().enumerate() {
                        let name = shown_name(&choice.user_name);
                        if wide_button(ui, Kind::Quiet, &name).clicked() {
                            answer = Some(Answer::Choice(place));
                        }
                        if choice.replaced {
                            look::small(
                                ui,
                                "Older than another passkey for the same account. It may not \
                                 work any more.",
                            );
                        }
                    }
                    if first_stop(button(ui, Kind::Quiet, "Cancel")).clicked() {
                        answer = Some(Answer::No);
                    }
                    answer
                }
            };
            let answer = if closed { Some(Answer::No) } else { answer }?;
            let outcome = match answer {
                Answer::UseMethod(_) => {
                    self.is_waiting = true;
                    Outcome::Waiting
                }
                _ => Outcome::Answered {
                    with_password: matches!(answer, Answer::Password(_)),
                },
            };
            // Has room for the answer. If nobody waits any more, the question is over anyway.
            let _ = self.ask.answer.try_send(answer);
            Some(outcome)
        })
    }

    fn ask_password(&mut self, ui: &mut Ui, typed: &mut Typed, was_wrong: bool) -> Option<Answer> {
        let changes = self.password.show(ui, "Master password", typed);
        if was_wrong && self.password.is_empty() {
            look::problem(ui, "That isn't your master password. Please try again.");
        }
        look::buttons(ui, |ui| {
            let can_go_on = !self.password.is_empty();
            let main = ui.add_enabled_ui(can_go_on, |ui| button(ui, Kind::Main, "Continue"));
            if can_go_on && (main.inner.clicked() || changes.entered) {
                let password = self.password.secret();
                self.password.clear();
                return Some(Answer::Password(password));
            }
            let cancel = button(ui, Kind::Quiet, "Cancel");
            cancel.clicked().then_some(Answer::No)
        })
    }
}

/// What stays after a question that nobody answered in time. True once the person closes it. What they
/// type may be the rest of a password, so it goes past egui and is wiped.
pub fn has_run_out(ui: &mut Ui) -> bool {
    look::card(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 10.0;
        look::title(ui, "The question has run out");
        look::body(
            ui,
            "Nobody answered it in time, so the answer was no. If you were typing your master \
             password: nobody got it. Close this and try again in the browser.",
        );
        let close = look::buttons(ui, |ui| button(ui, Kind::Main, "Close").clicked());
        close || ui.input(|input| input.key_pressed(egui::Key::Escape))
    })
}

fn ask_method(
    ui: &mut Ui,
    method: Method,
    was_closed: bool,
    is_waiting: bool,
    window: isize,
) -> Option<Answer> {
    let name = name_of(method);
    if is_waiting {
        look::quiet(ui, &format!("Waiting for {name}…"));
        return None;
    }
    if was_closed {
        look::problem(ui, &format!("{name} was closed. You can try again."));
    }
    if wide_button(ui, Kind::Main, &format!("Use {name}")).clicked() {
        return Some(Answer::UseMethod(window));
    }
    if wide_button(ui, Kind::Quiet, "Type the master password").clicked() {
        return Some(Answer::UsePassword);
    }
    let cancel = first_stop(wide_button(ui, Kind::Quiet, "Cancel"));
    cancel.clicked().then_some(Answer::No)
}

fn ask_yes(ui: &mut Ui, question: &Question) -> Option<Answer> {
    let yes = match question {
        Question::SaveLogin {
            replaces: Some(_), ..
        } => "Replace password",
        Question::SaveLogin { .. } => "Save login",
        Question::NewLogin(_) => "Make a password",
        Question::CreatePasskey { .. } => "Create passkey",
        Question::SignWithPasskey { .. } => "Sign in",
        Question::FillRelated { .. } => "Fill it in here",
        _ => "Continue",
    };
    look::buttons(ui, |ui| {
        if button(ui, Kind::Main, yes).clicked() {
            return Some(Answer::Yes);
        }
        if first_stop(button(ui, Kind::Quiet, "No")).clicked() {
            return Some(Answer::No);
        }
        if !question.can_be_never() {
            return None;
        }
        // On the right, where no question has its yes.
        let layout = egui::Layout::right_to_left(egui::Align::Center);
        let never = ui.with_layout(layout, |ui| look::link(ui, "Never for this website"));
        never.inner.clicked().then_some(Answer::Never)
    })
}

fn explain(ui: &mut Ui, question: &Question) {
    match question {
        Question::UnlockByPerson => {
            look::lock_mark(ui, 52.0, 0.0);
            look::title(ui, "Unlock your vault");
        }
        Question::ExportCsv => {
            look::title(ui, "Write all passwords to a file?");
            look::note(
                ui,
                Tone::Warning,
                "The file isn't encrypted. Everybody who gets it can read all your passwords.",
            );
        }
        Question::WriteTransfer => {
            look::title(ui, "Move everything to another RustyBrowser?");
            look::body(
                ui,
                "This writes all passwords and passkeys to an encrypted file. Only the 24 words \
                 that you see next can open it.",
            );
        }
        Question::ShowPassword { login } => {
            look::title(ui, "Open this login?");
            look::quiet(
                ui,
                "The vault makes sure that it's you before it shows a password.",
            );
            fact(ui, "Login", login);
        }
        Question::Unlock(page) => {
            look::title(ui, "Unlock your vault");
            look::quiet(ui, "To look for passwords and passkeys for this website:");
            site(ui, page);
        }
        Question::UnlockSignIns(page) => {
            look::title(ui, "Stay signed in?");
            look::quiet(
                ui,
                "Your saved sign-ins are locked. The first one is needed here:",
            );
            site(ui, page);
        }
        Question::ManyLogins(page) => {
            look::title(ui, "Is that you?");
            look::quiet(
                ui,
                "Many passwords were filled in within a few minutes. If that wasn't you, don't go on. \
                 The last one is for this website:",
            );
            site(ui, page);
        }
        Question::ManySites(page) => {
            look::title(ui, "Is that you?");
            look::quiet(
                ui,
                "The browser looked for passwords for many websites within a few minutes. If you \
                 didn't open that many, don't go on. The last one is this website:",
            );
            site(ui, page);
        }
        Question::ManySignIns(page) => {
            look::title(ui, "Is that you?");
            look::quiet(
                ui,
                "The browser looked for sign-ins for very many websites within a few minutes. If \
                 you didn't open that many, don't go on. The last one is this website:",
            );
            site(ui, page);
        }
        Question::FillRelated { page, login } => {
            look::title(ui, "Use this login on another website?");
            look::quiet(ui, "You are on this website:");
            site(ui, page);
            look::quiet(
                ui,
                "The login was saved for another website of the same organization. A yes gives this \
                 website your password.",
            );
            fact(ui, "Login", login);
        }
        Question::NewLogin(page) => {
            look::title(ui, "Make up a password for this website?");
            site(ui, page);
            look::quiet(ui, "It's saved in your vault and filled in here.");
        }
        Question::SaveLogin {
            page,
            username,
            replaces,
        } => explain_save(ui, page, username, replaces.as_ref()),
        Question::CreatePasskey {
            page,
            wider,
            user_name,
            replaces,
        } => {
            look::title(ui, "Create a passkey?");
            look::quiet(
                ui,
                "You can then sign in without a password on this website:",
            );
            site(ui, page);
            passkey_for(ui, wider.as_ref());
            fact(ui, "Account", user_name);
            if let Some(old) = replaces {
                look::quiet(
                    ui,
                    "You have a passkey for this account already. The website may stop accepting \
                     that one. It stays in your vault until you delete it.",
                );
                fact(ui, "Older passkey", old);
            }
        }
        Question::SignWithPasskey {
            page,
            wider,
            user_name,
        } => {
            look::title(ui, "Sign in with your passkey?");
            site(ui, page);
            passkey_for(ui, wider.as_ref());
            fact(ui, "Account", user_name);
        }
    }
}

fn passkey_for(ui: &mut Ui, wider: Option<&Shown>) {
    if let Some(wider) = wider {
        look::label(ui, "The passkey is for all of");
        address(ui, wider, 15.5);
    }
}

fn explain_save(ui: &mut Ui, page: &Shown, username: &Name, replaces: Option<&Replaced>) {
    let Some(replaced) = replaces else {
        look::title(ui, "Save this login?");
        site(ui, page);
        fact(ui, "User name", username);
        return;
    };
    look::title(ui, "Replace the saved password?");
    site(ui, page);
    fact(ui, "User name", username);
    fact(ui, "Saved login", &replaced.login);
    look::label(ui, "Its address");
    address(ui, &replaced.address, 15.5);
    if !replaced.also_for.is_empty() {
        look::note_with(ui, Tone::Warning, |ui, color| {
            let text = "This login is also for other websites. They get the new password too:";
            look::colored(ui, color, text);
            for other in &replaced.also_for {
                address(ui, other, 15.5);
            }
        });
    }
}

/// The website that asks, as large as possible, because everything depends on it.
pub fn site(ui: &mut Ui, page: &Shown) {
    let look = Look::of(ui);
    egui::Frame::new()
        .fill(look.quiet)
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            address(ui, page, 23.0);
        });
}

/// A website with everything that is suspicious about it. Never cut off: an address can be long just
/// to hide its end.
pub fn address(ui: &mut Ui, page: &Shown, size: f32) {
    let look = Look::of(ui);
    let mut job = LayoutJob::single_section(
        address_text(ui, page),
        TextFormat::simple(FontId::proportional(size), look.text),
    );
    job.wrap.break_anywhere = true;
    ui.label(job);
    warn(ui, page);
}

/// A website as this window can show it.
pub fn address_text(ui: &Ui, page: &Shown) -> String {
    match look::readable(ui, &page.text) {
        Cow::Borrowed(text) => text.into(),
        Cow::Owned(codes) => plain_form(&page.text).unwrap_or(codes),
    }
}

/// With `xn--` and only simple letters, as computers write it.
fn plain_form(text: &str) -> Option<String> {
    let (scheme, address) = match text.strip_prefix("http://") {
        Some(_) => ("http://", text.to_owned()),
        None => ("", format!("https://{text}")),
    };
    let url = url::Url::parse(&address).ok()?;
    let port = url.port().map(|port| format!(":{port}"));
    let (host, port) = (url.host_str()?, port.unwrap_or_default());
    Some(format!("{scheme}{host}{port}"))
}

/// Everything that is suspicious about a website.
pub fn warn(ui: &mut Ui, page: &Shown) {
    let warnings = [
        (page.warning.is_none() && address_text(ui, page) != page.text).then_some(
            "Careful: this address has letters that this window can't draw, so you see the form that \
             computers use. If you know the website with ordinary letters, this is another one.",
        ),
        page.warning.map(|warning| match warning {
            Warning::MixedScripts => {
                "Careful: this address mixes letters of different alphabets. That is a common trick \
                 to imitate another website."
            }
            Warning::Lookalikes => {
                "Careful: some letters in this address look like others. It may be an imitation of \
                 another website."
            }
            Warning::Unreadable => "Careful: nobody can say where this address leads.",
        }),
        (page.text.starts_with("http://")).then_some(
            "The connection to this website isn't encrypted. Others in the same network can read \
             what you send, and can pretend to be this website.",
        ),
    ];
    for warning in warnings.into_iter().flatten() {
        look::note(ui, Tone::Warning, warning);
    }
}

/// Something that a website or a file has chosen. It stands apart, so that nobody takes it for our
/// own words.
pub fn fact(ui: &mut Ui, what: &str, name: &Name) {
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        look::label(ui, what);
        look::plain(ui, &shown_name(name));
        if matches!(look::readable(ui, name.text()), Cow::Owned(_)) {
            look::small(
                ui,
                "This window can't draw some of its letters, so you see their codes.",
            );
        }
    });
}

fn shown_name(name: &Name) -> String {
    match name.text() {
        "" => "(no name)".into(),
        text => format!("“{text}”"),
    }
}
