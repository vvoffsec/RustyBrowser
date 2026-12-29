//! Writing everything to a file: for other programs, or for another RustyBrowser.

use std::path::PathBuf;

use egui::Ui;

use super::import::first_of;
use super::setup::code_words;
use crate::desk::{Command, Reply};
use crate::recovery::TransferCode;
use crate::transfer;
use crate::window::app::{self, Desk, For, Next};
use crate::window::folders::file_name;
use crate::window::look::{self, Icon, Kind, Look, Tone, button};

const WIDTH: f32 = 600.0;
const NO_FOLDER: &str = "The folder for downloads can't be found on this computer.";

pub struct Export {
    path: Option<PathBuf>,
    is_understood: bool,
    problem: Option<String>,
    written: Option<Box<transfer::Export>>,
}

impl Export {
    pub fn new(desk: &Desk) -> Self {
        Self {
            path: desk.folders.new_file("RustyBrowser passwords", "csv"),
            is_understood: false,
            problem: None,
            written: None,
        }
    }

    pub fn replied(&mut self, reply: Reply) {
        self.problem = app::explain_reply(&reply);
        if let Reply::CsvWritten(written) = reply {
            self.written = Some(written);
        }
    }

    pub fn show(&mut self, ui: &mut Ui, desk: &mut Desk) -> Option<Next> {
        look::page(ui, "export", WIDTH, |ui| {
            if let Some(written) = &self.written {
                return self.done(ui, written);
            }
            let wants_back = app::header(ui, "Export all passwords");
            ui.add_space(look::NEAR);
            look::note_with(ui, Tone::Warning, |ui, color| {
                ui.horizontal_top(|ui| {
                    let size = egui::vec2(26.0, 24.0);
                    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                    look::icon(ui.painter(), Icon::Warning, rect.center(), 20.0, color);
                    ui.vertical(|ui| {
                        let text = "The file isn't encrypted. Every program and every person who \
                                    gets it can read all your passwords. Only do this if another \
                                    program needs the file, and delete it right afterwards.";
                        look::colored(ui, color, text);
                    });
                });
            });
            ui.add_space(look::APART);
            let Some(path) = &self.path else {
                look::note(ui, Tone::Problem, NO_FOLDER);
                return wants_back.then_some(Next::Settings);
            };
            place(ui, path);
            ui.add_space(look::NEAR);
            let text = "I understand that anyone can read this file";
            look::checkbox(ui, &mut self.is_understood, text);
            if let Some(problem) = &self.problem {
                look::note(ui, Tone::Problem, problem);
            }
            let write = look::buttons(ui, |ui| {
                let is_ready = self.is_understood;
                ui.add_enabled_ui(is_ready, |ui| button(ui, Kind::Danger, "Write the file"))
                    .inner
            });
            if write.clicked() {
                let command = Command::ExportCsv(path.clone());
                desk.start(command, For::Exporting, "Writing the file…");
            }
            wants_back.then_some(Next::Settings)
        })
    }

    fn done(&self, ui: &mut Ui, written: &transfer::Export) -> Option<Next> {
        look::heading(ui, "Your passwords are in the file");
        ui.add_space(look::NEAR);
        if let Some(path) = &self.path {
            place(ui, path);
        }
        ui.add_space(look::NEAR);
        look::note(
            ui,
            Tone::Warning,
            "Delete it as soon as the other program has read it. If the folder is synced or backed \
             up, delete the copies there too.",
        );
        if written.formulas > 0 {
            let text = "Don't open it in a spreadsheet: some entries look like formulas, and a \
                        formula from a website could read the passwords in the other rows.";
            look::note(ui, Tone::Problem, text);
        }
        let left_out: Vec<_> = [
            counted(written.passkeys_left_out, "passkey", "passkeys", ""),
            counted(
                written.previous_passwords_left_out,
                "older password",
                "older passwords",
                "",
            ),
            counted(
                written.approved_sites_left_out,
                "website that you allowed a login on",
                "websites that you allowed a login on",
                "",
            ),
            (!written.never_left_out.is_empty()).then(|| {
                let addresses = first_of(&written.never_left_out);
                let what = format!("Where a login should never be used: {addresses}");
                (what, "The other program may offer the login there.")
            }),
            counted(
                written.matching_left_out,
                "limit to one exact address",
                "limits to one exact address",
                "The other program will offer these logins on the whole website.",
            ),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !left_out.is_empty() {
            ui.add_space(look::NEAR);
            look::card(ui, |ui| {
                look::title(ui, "What such a file can't hold");
                look::quiet(ui, "These are still in your vault, but not in the file:");
                show_points(ui, &left_out);
            });
        }
        look::buttons(ui, |ui| button(ui, Kind::Main, "Done").clicked()).then_some(Next::Settings)
    }
}

/// Something that is counted, and more about it.
pub type Point = (String, &'static str);

/// Such as "3 passkeys", if there are any.
pub fn counted(count: usize, one: &str, many: &str, more: &'static str) -> Option<Point> {
    let what = if count == 1 { one } else { many };
    (count > 0).then(|| (format!("{count} {what}"), more))
}

pub fn show_points(ui: &mut Ui, points: &[Point]) {
    for (what, more) in points {
        look::body(ui, &format!("•  {what}"));
        if !more.is_empty() {
            look::small(ui, more);
        }
    }
}

fn place(ui: &mut Ui, path: &std::path::Path) {
    look::card(ui, |ui| {
        ui.horizontal(|ui| {
            let look = Look::of(ui);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(32.0, 40.0), egui::Sense::hover());
            look::icon(
                ui.painter(),
                Icon::File,
                rect.center(),
                24.0,
                look.accent_text,
            );
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                look::plain(ui, &file_name(path));
                let folder = path.parent().unwrap_or(path);
                look::small(ui, &format!("in {}", folder.display()));
            });
        });
    });
}

pub struct MoveOut {
    path: Option<PathBuf>,
    problem: Option<String>,
    code: Option<TransferCode>,
}

impl MoveOut {
    pub fn new(desk: &Desk) -> Self {
        Self {
            path: desk
                .folders
                .new_file("RustyBrowser move", super::import::MOVE_ENDING),
            problem: None,
            code: None,
        }
    }

    pub fn replied(&mut self, reply: Reply) {
        self.problem = app::explain_reply(&reply);
        if let Reply::TransferWritten(code) = reply {
            self.code = Some(code);
        }
    }

    pub fn show(&mut self, ui: &mut Ui, desk: &mut Desk) -> Option<Next> {
        look::page(ui, "move", WIDTH, |ui| {
            let Some(path) = &self.path else {
                let wants_back = app::header(ui, "Move to another RustyBrowser");
                look::note(ui, Tone::Problem, NO_FOLDER);
                return wants_back.then_some(Next::Settings);
            };
            let Some(code) = &self.code else {
                let wants_back = app::header(ui, "Move to another RustyBrowser");
                look::body(
                    ui,
                    "This writes everything in your vault to an encrypted file. Copy it to the other \
                     computer, for example with a USB stick, and choose “Bring everything from \
                     another RustyBrowser” in the settings there.",
                );
                look::body(
                    ui,
                    "You get 12 words with it. The file can't be opened without them, and they are \
                     shown only once.",
                );
                ui.add_space(look::NEAR);
                place(ui, path);
                if let Some(problem) = &self.problem {
                    look::note(ui, Tone::Problem, problem);
                }
                if look::buttons(ui, |ui| button(ui, Kind::Main, "Write the file").clicked()) {
                    let command = Command::WriteTransfer(path.clone());
                    desk.start(command, For::MovingOut, "Writing the file…");
                }
                return wants_back.then_some(Next::Settings);
            };
            look::heading(ui, "Write down these 12 words");
            look::quiet(
                ui,
                "You type them on the other computer. They are for this one file only, and nobody \
                 can show them to you again.",
            );
            ui.add_space(look::NEAR);
            look::card(ui, |ui| code_words(ui, "Code", code.words().reveal()));
            ui.add_space(look::NEAR);
            place(ui, path);
            look::small(ui, "Don't send the words together with the file.");
            let text = "I have written them down";
            look::buttons(ui, |ui| button(ui, Kind::Main, text).clicked()).then_some(Next::Settings)
        })
    }
}
