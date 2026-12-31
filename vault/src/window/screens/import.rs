//! Taking passwords from the CSV file of another program, or everything from another RustyBrowser.

use std::path::PathBuf;

use egui::Ui;

use super::export::{Point, counted, show_points};
use crate::backup::Named;
use crate::desk::{Command, Reply};
use crate::recovery::{self, TransferCode};
use crate::sites::Name;
use crate::transfer::{self, FileId, Report};
use crate::window::app::{self, Desk, For, Next};
use crate::window::date::date;
use crate::window::field::{SecretField, Typed};
use crate::window::folders::{FoundFile, file_name, typed_path};
use crate::window::look::{self, Icon, Kind, Look, Tone, button, first_stop};
use crate::window::question;

const WIDTH: f32 = 600.0;
/// The end of the names of files that move everything.
pub const MOVE_ENDING: &str = "rbmove";

/// A list of files to choose from, and a field for a path.
pub struct Chooser {
    files: Vec<FoundFile>,
    /// For backups, whose names say nothing to people.
    is_by_date: bool,
    typed: String,
    problem: Option<&'static str>,
}

impl Chooser {
    pub fn new(files: Vec<FoundFile>) -> Self {
        Self {
            files,
            is_by_date: false,
            typed: String::new(),
            problem: None,
        }
    }

    pub fn of_backups(backups: &[Named]) -> Self {
        let file = |backup: &Named| FoundFile {
            path: backup.path.clone(),
            changed: backup.made,
        };
        Self {
            is_by_date: true,
            ..Self::new(backups.iter().map(file).collect())
        }
    }

    pub fn show(&mut self, ui: &mut Ui, nothing: &str) -> Option<PathBuf> {
        let mut chosen = None;
        look::card(ui, |ui| {
            if self.files.is_empty() {
                look::quiet(ui, nothing);
            }
            for file in &self.files {
                if file_row(ui, file, self.is_by_date).clicked() {
                    chosen = Some(file.path.clone());
                }
            }
        });
        ui.add_space(look::NEAR);
        let hint = "Or type where the file is";
        let field = look::text_field(ui, "Another file", &mut self.typed, hint);
        let entered = field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        look::small(ui, "You can also drop the file on this window.");
        if let Some(problem) = self.problem {
            look::problem(ui, problem);
        }
        let is_typed = !self.typed.trim().is_empty();
        if is_typed && (entered || button(ui, Kind::Quiet, "Open this file").clicked()) {
            match typed_path(&self.typed) {
                Ok(path) => {
                    self.problem = None;
                    chosen = Some(path);
                }
                Err(problem) => self.problem = Some(problem),
            }
        }
        chosen
    }
}

fn file_row(ui: &mut Ui, file: &FoundFile, is_by_date: bool) -> egui::Response {
    let look = Look::of(ui);
    let size = egui::vec2(ui.available_width(), 54.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    if response.hovered() {
        ui.painter().rect_filled(rect, 10.0, look.quiet);
    }
    let icon = rect.left_center() + egui::vec2(20.0, 0.0);
    look::icon(ui.painter(), Icon::File, icon, 24.0, look.accent_text);
    let name = file_name(&file.path);
    let folder = file.path.parent().map(file_name).unwrap_or_default();
    let changed = date(file.changed);
    let (name, about) = if is_by_date {
        (changed, name)
    } else {
        (name, format!("{folder}, {changed}"))
    };
    look::two_lines(ui, rect, 46.0, &name, &about);
    look::focus_ring(ui, rect.shrink(3.0), &response, 7);
    response.widget_info(|| {
        let label = format!("{name}, {about}");
        egui::WidgetInfo::labeled(egui::accesskit::Role::Button, true, label)
    });
    response
}

/// The file, once everything that was read from it is in the vault.
struct Stored {
    path: PathBuf,
    file: FileId,
    /// Some of its logins couldn't be read, so it's the only place that has them.
    must_keep: bool,
    left_out: Vec<Point>,
    is_deleted: bool,
}

pub struct Import {
    chooser: Chooser,
    found: Option<Found>,
    /// With the number of logins, once they really are in the vault.
    stored: Option<(Option<usize>, Stored)>,
    problem: Option<String>,
}

struct Found {
    path: PathBuf,
    import: Box<transfer::Import>,
    /// The next of the other websites to ask about, once the person has seen what was found.
    asking: Option<usize>,
}

impl Import {
    pub fn new(desk: &Desk) -> Self {
        Self {
            chooser: Chooser::new(desk.folders.find("csv")),
            found: None,
            stored: None,
            problem: None,
        }
    }

    pub fn read(&mut self, path: PathBuf, desk: &mut Desk) {
        if self.found.is_none() && self.stored.is_none() {
            let command = Command::ReadCsv(path.clone());
            desk.start(command, For::Reading(path), "Reading the file…");
        }
    }

    pub fn replied(&mut self, purpose: For, reply: Reply) {
        self.problem = app::explain_reply(&reply);
        match (purpose, reply) {
            (For::Reading(path), Reply::Csv(import)) => {
                self.found = Some(Found {
                    path,
                    import,
                    asking: None,
                });
            }
            (For::Storing, Reply::CsvStored(count)) => {
                if let Some((stored, _)) = &mut self.stored {
                    *stored = Some(count);
                }
            }
            // Nothing is stored, and the logins went with the command.
            (For::Storing, _) => self.stored = None,
            (For::DeletingFile, Reply::Done) => {
                if let Some((_, stored)) = &mut self.stored {
                    stored.is_deleted = true;
                }
            }
            _ => {}
        }
    }

    pub fn show(&mut self, ui: &mut Ui, desk: &mut Desk) -> Option<Next> {
        look::page(ui, "import", WIDTH, |ui| {
            if let Some((count, stored)) = &self.stored {
                let Some(count) = count else {
                    look::heading(ui, "Storing your logins…");
                    return None;
                };
                look::big_icon(ui, Icon::Check);
                ui.add_space(look::NEAR);
                let what = if *count == 1 {
                    "login is"
                } else {
                    "logins are"
                };
                look::heading(ui, &format!("{count} {what} in your vault"));
                return stored.show(ui, desk, self.problem.as_deref());
            }
            let Some(found) = &mut self.found else {
                return self.choose(ui, desk);
            };
            let before = found.asking;
            match before {
                None => match show_found(ui, found) {
                    Some(true) => found.asking = Some(0),
                    Some(false) => return Some(Next::Import),
                    None => {}
                },
                Some(place) => ask_site(ui, found, place),
            }
            let is_ready = (found.asking).is_some_and(|it| it >= found.import.other_sites.len());
            if found.asking != before {
                // The next question has its buttons at the same place.
                desk.arrive();
            }
            if is_ready && let Some(found) = self.found.take() {
                let mut left_out = left_out(&found.import);
                let sites = found.import.other_sites.iter();
                left_out.extend(counted(
                    sites.filter(|site| !site.confirmed).count(),
                    "website that you said no to",
                    "websites that you said no to",
                    "",
                ));
                let stored = Stored {
                    path: found.path,
                    file: found.import.file.clone(),
                    must_keep: !found.import.unreadable_rows.is_empty(),
                    left_out,
                    is_deleted: false,
                };
                self.stored = Some((None, stored));
                let command = Command::StoreCsv(found.import);
                desk.start(command, For::Storing, "Storing your logins…");
            }
            None
        })
    }

    fn choose(&mut self, ui: &mut Ui, desk: &mut Desk) -> Option<Next> {
        let wants_back = app::header(ui, "Import from another browser");
        look::body(
            ui,
            "First export your passwords there. Most browsers have this in their settings, near the \
             list of passwords. The file ends with .csv.",
        );
        ui.add_space(look::NEAR);
        look::problem_note(ui, self.problem.as_deref());
        let nothing = "There is no such file in your Downloads, Desktop or Documents folder yet.";
        if let Some(path) = self.chooser.show(ui, nothing) {
            self.read(path, desk);
        }
        wants_back.then_some(Next::Settings)
    }
}

/// True to go on, and false to choose another file.
fn show_found(ui: &mut Ui, found: &Found) -> Option<bool> {
    let import = &found.import;
    look::heading(ui, "This is in the file");
    look::small(ui, &file_name(&found.path));
    ui.add_space(look::NEAR);
    if let Some(row) = import.malformed_row {
        let text = format!(
            "Row {row} has a quote or a line break in the wrong place, so nobody can tell where the \
             next passwords begin. Nothing is imported from this file. Please export it again, or \
             with another program."
        );
        look::note(ui, Tone::Problem, &text);
        return look::buttons(ui, |ui| {
            button(ui, Kind::Main, "Choose another file").clicked()
        })
        .then_some(false);
    }
    look::card(ui, |ui| {
        let count = import.logins.len();
        look::title(
            ui,
            &format!("{count} {}", if count == 1 { "login" } else { "logins" }),
        );
        let sites = import.other_sites.len();
        if sites > 0 {
            let text =
                "Some rows have addresses of more than one website. We ask about these next.";
            look::quiet(ui, text);
        }
        let duplicates = counted(
            import.duplicates,
            "row is exactly the same as another one, and is left out",
            "rows are exactly the same as others, and are left out",
            "",
        );
        show_points(ui, duplicates.as_slice());
    });
    let left_out = left_out(import);
    if !left_out.is_empty() {
        ui.add_space(look::NEAR);
        look::card(ui, |ui| {
            look::title(ui, "What isn't imported");
            show_points(ui, &left_out);
        });
    }
    if !import.unreadable_rows.is_empty() {
        ui.add_space(look::NEAR);
        let text = format!(
            "These rows can't be read with certainty: {}. Row 1 has the titles. Keep the file, and \
             add these logins by hand.",
            first_of(&import.unreadable_rows)
        );
        look::note(ui, Tone::Problem, &text);
    }
    look::buttons(ui, |ui| {
        let can_go_on = !import.logins.is_empty();
        let go_on = ui.add_enabled_ui(can_go_on, |ui| button(ui, Kind::Main, "Import"));
        if go_on.inner.clicked() {
            return Some(true);
        }
        (button(ui, Kind::Quiet, "Choose another file").clicked()).then_some(false)
    })
}

fn unreadable(addresses: usize) -> Option<Point> {
    counted(
        addresses,
        "address is left out, because nobody can say where it leads",
        "addresses are left out, because nobody can say where they lead",
        "Add the right ones by hand.",
    )
}

/// What the file has, but the vault won't. Besides rows, which are a reason to keep the file.
fn left_out(import: &transfer::Import) -> Vec<Point> {
    let mut points: Vec<_> = [
        counted(
            import.two_factor_codes,
            "row has a two-factor code",
            "rows have two-factor codes",
            "Next to the password, such a code wouldn't be a second factor. Keep them in an app on \
             your phone, and set that up before you delete the file.",
        ),
        counted(
            import.asked_again,
            "login asked for the master password each time",
            "logins asked for the master password each time",
            "This vault can't do that for a single login.",
        ),
        unreadable(import.unreadable_addresses),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !import.other_columns.is_empty() {
        let titles: Vec<_> = (import.other_columns.iter())
            .map(|title| Name::new(title).text().to_owned())
            .collect();
        points.push((format!("These columns: {}", first_of(&titles)), ""));
    }
    points
}

/// So many fit in a few lines.
pub fn first_of(all: &[impl ToString]) -> String {
    const MOST: usize = 30;
    let first: Vec<_> = all.iter().take(MOST).map(ToString::to_string).collect();
    let more = all.len().saturating_sub(MOST);
    let more = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    first.join(", ") + &more
}

/// Asks about one website that may have got into the file by itself.
fn ask_site(ui: &mut Ui, found: &mut Found, place: usize) {
    let count = found.import.other_sites.len();
    let Some(other) = found.import.other_sites.get_mut(place) else {
        return;
    };
    look::heading(ui, "Is this the same login?");
    look::small(ui, &format!("Question {} of {count}", place + 1));
    ui.add_space(look::NEAR);
    look::card(ui, |ui| {
        question::fact(ui, "Login", &other.name);
        question::fact(ui, "User name", &other.username);
        ui.add_space(4.0);
        look::label(ui, "It's for this website");
        question::address(ui, &other.first_site, 18.0);
        ui.add_space(look::NEAR);
        look::label(ui, "The file has another website in the same row");
        question::site(ui, &other.site);
    });
    ui.add_space(look::NEAR);
    look::body(
        ui,
        "A yes gives the password to this other website too. Only say yes if you know it, and use \
         the same account there.",
    );
    let answer = look::buttons(ui, |ui| {
        if button(ui, Kind::Quiet, "Yes, use it there too").clicked() {
            return Some(true);
        }
        (first_stop(button(ui, Kind::Quiet, "No, leave it out")).clicked()).then_some(false)
    });
    if let Some(answer) = answer {
        other.confirmed = answer;
        found.asking = Some(place + 1);
    }
}

impl Stored {
    /// The end of both ways to bring something here.
    fn show(&self, ui: &mut Ui, desk: &mut Desk, problem: Option<&str>) -> Option<Next> {
        let traces = "Traces can stay on the drive for a while. If the folder is synced or backed \
                      up, there may be more copies, so look there too.";
        let can_delete = !self.is_deleted && !self.must_keep;
        if self.is_deleted {
            look::note(ui, Tone::Good, "The file is overwritten and deleted.");
            look::quiet(ui, traces);
        } else if self.must_keep {
            let text = "Keep the file for now: some of its rows couldn't be read, and aren't in \
                        your vault.";
            look::note(ui, Tone::Warning, text);
        } else if self.left_out.is_empty() {
            look::body(
                ui,
                "Everything in the file is in your vault now, so you can delete it:",
            );
        } else {
            look::note_with(ui, Tone::Warning, |ui, color| {
                let text = "Some of what is in the file isn't in your vault, and is gone once you \
                            delete it:";
                look::colored(ui, color, text);
                show_points(ui, &self.left_out);
            });
            look::body(
                ui,
                "If you don't need that any more, you can delete the file:",
            );
        }
        if can_delete {
            look::small(ui, &self.path.display().to_string());
            look::quiet(ui, traces);
        }
        look::problem_note(ui, problem);
        look::buttons(ui, |ui| {
            if can_delete && button(ui, Kind::Main, "Delete the file").clicked() {
                let command = Command::DeleteFile {
                    path: self.path.clone(),
                    read: self.file.clone(),
                };
                desk.start(command, For::DeletingFile, "Deleting the file…");
            }
            let text = if can_delete { "Keep the file" } else { "Done" };
            first_stop(button(ui, Kind::Quiet, text))
                .clicked()
                .then_some(Next::Home)
        })
    }
}

pub struct MoveIn {
    chooser: Chooser,
    path: Option<PathBuf>,
    words: SecretField,
    arrived: Option<(Report, Stored)>,
    problem: Option<String>,
}

impl MoveIn {
    pub fn new(desk: &Desk) -> Self {
        Self {
            chooser: Chooser::new(desk.folders.find(MOVE_ENDING)),
            path: None,
            words: SecretField::words(recovery::COUNT),
            arrived: None,
            problem: None,
        }
    }

    pub fn choose(&mut self, path: PathBuf, desk: &mut Desk) {
        if self.arrived.is_none() {
            self.path = Some(path);
            self.words.clear();
            self.words.focus();
            self.problem = None;
            desk.arrive();
        }
    }

    pub fn replied(&mut self, purpose: For, reply: Reply) {
        self.problem = match &reply {
            Reply::Failed(crate::Error::WrongKey) => {
                Some("The words don't open this file. Compare them with your paper.".into())
            }
            reply => app::explain_reply(reply),
        };
        match (purpose, reply) {
            (For::MovingIn, Reply::TransferStored { report, file }) => {
                self.words.clear();
                let stored = Stored {
                    path: self.path.clone().unwrap_or_default(),
                    file,
                    must_keep: false,
                    left_out: unreadable(report.unreadable_addresses)
                        .into_iter()
                        .collect(),
                    is_deleted: false,
                };
                self.arrived = Some((report, stored));
            }
            (For::DeletingFile, Reply::Done) => {
                if let Some((_, stored)) = &mut self.arrived {
                    stored.is_deleted = true;
                }
            }
            _ => {}
        }
    }

    pub fn show(&mut self, ui: &mut Ui, typed: &mut Typed, desk: &mut Desk) -> Option<Next> {
        look::page(ui, "bring", WIDTH, |ui| {
            let problem = self.problem.as_deref();
            let Some(path) = &self.path else {
                let wants_back = app::header(ui, "Bring everything from another RustyBrowser");
                look::body(
                    ui,
                    "On the other computer, choose “Move to another RustyBrowser” in the settings, \
                     and copy the file to this one.",
                );
                ui.add_space(look::NEAR);
                let nothing = "There is no such file in your Downloads, Desktop or Documents \
                               folder yet.";
                if let Some(path) = self.chooser.show(ui, nothing) {
                    self.choose(path, desk);
                }
                return wants_back.then_some(Next::Settings);
            };
            if let Some((report, stored)) = &self.arrived {
                look::big_icon(ui, Icon::Check);
                ui.add_space(look::NEAR);
                look::heading(ui, "Everything has arrived");
                let count = report.items;
                look::body(
                    ui,
                    &format!(
                        "All {count} logins and passkeys from the file are in your vault, and were \
                         compared one by one."
                    ),
                );
                if report.never_save > 0 {
                    let count = report.never_save;
                    let websites = if count == 1 { "website" } else { "websites" };
                    let text = format!(
                        "So is your “never” for {count} {websites}, where the browser won't offer \
                         to save a login. You can take that back in the settings."
                    );
                    look::body(ui, &text);
                }
                if report.two_versions > 0 {
                    let count = report.two_versions;
                    let were = if count == 1 { "was" } else { "were" };
                    let text = format!(
                        "{count} of them {were} changed on both computers. Your vault has both \
                         versions now, so look which one is right."
                    );
                    look::note(ui, Tone::Warning, &text);
                }
                return stored.show(ui, desk, problem);
            }
            let wants_back = app::header(ui, "Type the 24 words");
            look::small(ui, &file_name(path));
            look::quiet(
                ui,
                "The other computer showed them when it wrote this file.",
            );
            ui.add_space(look::NEAR);
            look::problem_note(ui, problem);
            let changes = self.words.show(ui, "The 24 words", typed);
            let count = self.words.count_words();
            look::small(ui, &format!("{count} of 24 words"));
            let clicked = look::buttons(ui, |ui| button(ui, Kind::Main, "Continue").clicked());
            if clicked || changes.entered {
                match TransferCode::parse(self.words.reveal()) {
                    Err(error) => self.problem = Some(app::explain(&error)),
                    Ok(code) => {
                        let path = path.clone();
                        let command = Command::ReadTransfer { path, code };
                        desk.start(command, For::MovingIn, "Bringing everything here…");
                    }
                }
            }
            if wants_back {
                self.path = None;
                self.words.clear();
                desk.arrive();
            }
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_lists_of_rows_are_cut() {
        assert_eq!(first_of(&[2, 7]), "2, 7");
        let text = first_of(&(1..=100).collect::<Vec<_>>());
        assert!(text.ends_with("29, 30 and 70 more"), "{text}");
    }
}
