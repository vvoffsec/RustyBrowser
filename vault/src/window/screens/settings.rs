//! Everything that people need only now and then, and what they should know about their vault.

use egui::Ui;

use crate::desk::{Command, Overview};
use crate::device::Protection;
use crate::presence::Method;
use crate::session::{OPEN_FOR, OPEN_FOR_WITH_METHOD};
use crate::window::app::{self, Desk, Effect, For, Next};
use crate::window::date::date;
use crate::window::look::{self, Kind, Tone, button};
use crate::window::question;
use crate::window::screens::items::site_of;

pub fn show(ui: &mut Ui, desk: &mut Desk, overview: &Overview) -> Option<Next> {
    look::page(ui, "settings", 640.0, |ui| {
        let mut next = app::header(ui, "Settings").then_some(Next::Home);
        ui.add_space(look::NEAR);
        if overview.restore_not_confirmed {
            not_confirmed(ui, desk);
            ui.add_space(look::NEAR);
        }
        if overview.sign_ins_do_not_fit {
            let text = "Your saved sign-ins don't fit this vault. If all your logins are here, this is \
                        yours, and you can start again without the old sign-ins. Then you have to sign \
                        in to your websites again. If not, restore your newest backup.";
            repair(ui, desk, text, "Start without them", Command::ForgetSignIns);
        }
        if overview.device_does_not_fit {
            let text = "A part of your key on this computer was changed or is damaged. Without a repair, \
                        only your recovery code opens your vault after you close the browser.";
            repair(ui, desk, text, "Repair it", Command::RepairDevice);
        }
        let backups = backups(overview);
        for (name, entries) in [
            (
                "Import",
                [
                    (
                        "Import from another browser",
                        "Reads the CSV file of another browser or password manager.",
                        "Import…",
                        Next::Import,
                    ),
                    (
                        "Bring everything from another RustyBrowser",
                        "Reads the file that you wrote on the old computer.",
                        "Read a file…",
                        Next::MoveIn,
                    ),
                ],
            ),
            (
                "Export",
                [
                    (
                        "Move to another RustyBrowser",
                        "Writes everything, passkeys too, to an encrypted file.",
                        "Write a file…",
                        Next::MoveOut,
                    ),
                    (
                        "Export all passwords",
                        "Writes a CSV file for other programs. It isn't encrypted.",
                        "Export…",
                        Next::Export,
                    ),
                ],
            ),
            (
                "Safety",
                [
                    (
                        "Change your master password",
                        "With a new recovery code too, if somebody may know the old password.",
                        "Change…",
                        Next::Change,
                    ),
                    ("Restore a backup", &backups, "Restore…", Next::Restore),
                ],
            ),
        ] {
            look::title(ui, name);
            look::card(ui, |ui| {
                for (place, (title, text, action, target)) in entries.into_iter().enumerate() {
                    if place > 0 {
                        look::divide(ui);
                    }
                    if entry(ui, title, text, action) {
                        next = Some(target);
                    }
                }
            });
            ui.add_space(look::APART);
        }
        never_save(ui, desk, overview);
        safety(ui, desk, overview);
        next
    })
}

/// The websites where the person wants no offers to save a login.
fn never_save(ui: &mut Ui, desk: &mut Desk, overview: &Overview) {
    if overview.never_save.is_empty() {
        return;
    }
    look::title(ui, "Never save a login");
    look::card(ui, |ui| {
        look::quiet(
            ui,
            "You don't want to be asked about saving a login on these websites.",
        );
        for (id, site) in &overview.never_save {
            look::divide(ui);
            let site = site_of(site);
            ui.horizontal_top(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    let name = format!("Ask again: {}", site.text);
                    if look::link(ui, "Ask again").accessible_name(name).clicked() {
                        let command = Command::Delete {
                            id: *id,
                            also_from_backups: false,
                            although_last_copies: false,
                        };
                        desk.start(command, For::Deleting, "One moment…");
                    }
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        question::address(ui, &site, 15.0);
                    });
                });
            });
        }
    });
    ui.add_space(look::APART);
}

fn safety(ui: &mut Ui, desk: &mut Desk, overview: &Overview) {
    look::title(ui, "How your vault is protected");
    look::card(ui, |ui| {
        look::body(ui, &locks_after(overview));
        if desk.can_set_up {
            look::body(
                ui,
                "Windows Hello can unlock it with your face, finger or PIN.",
            );
            if button(ui, Kind::Quiet, "Use Windows Hello").clicked() {
                desk.can_set_up = false;
                desk.effects.push(Effect::SetUpMethod);
            }
        }
        if let Some(text) = weaker_protection(overview.protection) {
            look::note(ui, Tone::Warning, text);
        }
        if overview.keys_may_be_swapped {
            look::note(
                ui,
                Tone::Warning,
                "This computer doesn't let the vault lock all of its memory, so parts of your \
                     keys could end up on the disk.",
            );
        }
    });
}

fn locks_after(overview: &Overview) -> String {
    let (time, opens) = match overview.method {
        Some(Method::TouchId) => (OPEN_FOR_WITH_METHOD, "Touch ID or your password opens it."),
        Some(Method::WindowsHello) => (
            OPEN_FOR_WITH_METHOD,
            "Windows Hello or your password opens it.",
        ),
        None if overview.method_needs_password => (
            OPEN_FOR,
            "Once you have typed your master password again, Windows Hello or Touch ID can open \
             it too.",
        ),
        None => (OPEN_FOR, "Your master password opens it again."),
    };
    let minutes = time.as_secs() / 60;
    format!("It locks itself after {minutes} minutes. {opens}")
}

fn weaker_protection(protection: Option<Protection>) -> Option<&'static str> {
    match protection {
        // Neither has a chip that the vault can use yet, so there is nothing to do about it.
        Some(_) if !cfg!(windows) => None,
        Some(Protection::Chip | Protection::ChipAlone) => None,
        Some(_) => Some(
            "This computer has no security chip that works for the vault, so somebody who copies \
             all your files only needs your master password. Even without it, they can find out \
             which websites you stay signed in to.",
        ),
        None => Some(
            "The part of the key that stays on this computer is missing. If you moved the vault's \
             files, put them back. Otherwise start the browser again. Restore a backup only if that \
             doesn't help.",
        ),
    }
}

fn repair(ui: &mut Ui, desk: &mut Desk, text: &str, action: &str, command: Command) {
    look::note_with(ui, Tone::Warning, |ui, color| {
        look::colored(ui, color, text);
        if button(ui, Kind::Quiet, action).clicked() {
            desk.start(command, For::Repairing, "One moment…");
        }
    });
    ui.add_space(look::NEAR);
}

fn not_confirmed(ui: &mut Ui, desk: &mut Desk) {
    look::note_with(ui, Tone::Warning, |ui, color| {
        let text = "This vault was restored, or is older than your backups. Please check that \
                    everything is there. Until you say so, older vaults and backups stay on this \
                    computer.";
        look::colored(ui, color, text);
        if button(ui, Kind::Quiet, "Everything is there").clicked() {
            confirm(desk);
        }
    });
}

pub fn confirm(desk: &mut Desk) {
    desk.start(Command::ConfirmRestore, For::Confirming, "Cleaning up…");
}

fn backups(overview: &Overview) -> String {
    match overview.backups.first() {
        Some(newest) => format!(
            "There are {} on this computer, the newest from {}.",
            overview.backups.len(),
            date(newest.made)
        ),
        None => "There are no backups on this computer yet.".into(),
    }
}

/// True if its button was pressed.
fn entry(ui: &mut Ui, title: &str, text: &str, action: &str) -> bool {
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let clicked = button(ui, Kind::Quiet, action).clicked();
            ui.add_space(look::APART);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(egui::RichText::new(title).font(look::strong(15.0)));
                look::quiet(ui, text);
            });
            clicked
        })
        .inner
    })
    .inner
}
