//! What pages and servers want from the person, and how the answer gets back to them.

use constellation::logins::Field as LoginField;
use constellation::questions::Asker;
use egui::{Color32, Pos2, Rect, pos2};
use rustybrowser_vault::protocol::{ItemId, Offer};
use servo::{
    AuthenticationRequest, ColorPicker, ContextMenu, ContextMenuAction, ContextMenuItem,
    DeviceIntRect, EmbedderControlId, FilePicker, RgbColor, SelectElement,
    SelectElementOptionOrOptgroup, SimpleDialog, WebView,
};
use url::Url;

use crate::bar::Order;
use crate::logins;
use crate::over::{Answer, Color, Field, Line, List, Question, What};
use crate::shown_text::{self, Address};

/// A page can put any number of letters into a question, and they'd take long to lay out.
const LONGEST_TEXT: usize = 3000;
const MOST_LINES: usize = 200;
const LONGEST_CHOICE: usize = 200;

pub struct Ask {
    /// No other one ever has the same.
    pub number: u64,
    pub page: WebView,
    /// What the page calls it. A server's question has none.
    pub id: Option<EmbedderControlId>,
    /// The page or frame that asks. For a server, the page that the tab shows meanwhile.
    pub asker: Option<Asker>,
    pub what: What,
    from: From,
}

enum From {
    List(SelectElement),
    Menu(ContextMenu),
    Color(ColorPicker),
    Dialog(SimpleDialog),
    SignIn(AuthenticationRequest),
    Folder(FilePicker),
    /// The field to fill in, and the logins in the order of their keys.
    Logins(LoginField, Vec<ItemId>),
}

/// What is left for the browser to do after an answer.
pub enum Then {
    Nothing,
    /// The page may ask once more.
    MayAskAgain,
    OpenTab(Url),
    Do(Order),
    FillLogin(LoginField, ItemId),
}

impl Ask {
    /// `place` turns a part of the page into one of the window, in points.
    pub fn list(
        number: u64,
        page: WebView,
        list: SelectElement,
        place: impl Fn(DeviceIntRect) -> Rect,
    ) -> Self {
        let mut lines = Vec::new();
        let choice = |option: &servo::SelectElementOption, is_inset| Line::Choice {
            key: option.id,
            text: shown_text::clean(&option.label, LONGEST_CHOICE),
            is_enabled: !option.is_disabled,
            is_inset,
        };
        for option in list.options() {
            match option {
                SelectElementOptionOrOptgroup::Option(option) => lines.push(choice(option, false)),
                SelectElementOptionOrOptgroup::Optgroup { label, options } => {
                    lines.push(Line::Heading(shown_text::clean(label, LONGEST_CHOICE)));
                    lines.extend(options.iter().map(|option| choice(option, true)));
                }
            }
        }
        let several = list.allow_select_multiple();
        let beside = place(list.position());
        let what = What::List(List::new(lines, list.selected_options(), several, beside));
        Self {
            number,
            page,
            id: Some(list.id()),
            asker: None,
            what,
            from: From::List(list),
        }
    }

    /// The menu is where the pointer is, wherever the page says that it belongs.
    pub fn menu(number: u64, page: WebView, menu: ContextMenu, pointer: Pos2) -> Self {
        let lines = menu_lines(&menu, page.can_go_back(), page.can_go_forward());
        let beside = Rect::from_min_max(pointer, pointer);
        Self {
            number,
            page,
            id: Some(menu.id()),
            asker: None,
            what: What::List(List::new(lines, Vec::new(), false, beside)),
            from: From::Menu(menu),
        }
    }

    pub fn color(
        number: u64,
        page: WebView,
        picker: ColorPicker,
        place: impl Fn(DeviceIntRect) -> Rect,
    ) -> Self {
        let color = picker.current_color().map_or(Color32::BLACK, |color| {
            Color32::from_rgb(color.red, color.green, color.blue)
        });
        Self {
            number,
            page,
            id: Some(picker.id()),
            asker: None,
            what: What::Color(Color::new(color, place(picker.position()))),
            from: From::Color(picker),
        }
    }

    pub fn dialog(
        number: u64,
        page: WebView,
        id: EmbedderControlId,
        dialog: SimpleDialog,
        address: &Address,
        asks_again: bool,
    ) -> Self {
        let warning = if address.is_secure {
            ""
        } else {
            " (not secure)"
        };
        let (no, fields) = match &dialog {
            SimpleDialog::Alert(_) => (None, vec![]),
            SimpleDialog::Confirm(_) => (Some("Cancel"), vec![]),
            SimpleDialog::Prompt(prompt) => {
                let text = shown_text::clean(prompt.current_value(), LONGEST_TEXT);
                (Some("Cancel"), vec![Field::plain("", text)])
            }
        };
        let question = Question {
            title: format!("{}{warning} says", address.site),
            text: page_text(dialog.message()),
            fields,
            yes: "OK",
            no,
            is_last: asks_again.then_some(false),
            ..Question::default()
        };
        Self {
            number,
            page,
            id: Some(id),
            asker: None,
            what: What::Question(question),
            from: From::Dialog(dialog),
        }
    }

    /// A server asks for a name and a password. The page has nothing to do with it.
    pub fn sign_in(
        number: u64,
        page: WebView,
        asker: Option<Asker>,
        request: AuthenticationRequest,
    ) -> Self {
        let host = request.url().host_str().unwrap_or_default();
        let port = request.url().port();
        let port = port.map_or(String::new(), |port| format!(":{port}"));
        let is_secure = request.url().scheme() == "https";
        let warning = "The connection isn't encrypted, so others on the way can read the password.";
        let question = Question {
            title: format!("Sign in to {}{port}", shown_text::clean(host, 254)),
            text: "This server asks for a user name and a password.".into(),
            warning: (!is_secure).then(|| warning.into()),
            fields: vec![
                Field::plain("User name", String::new()),
                Field {
                    name: "Password",
                    text: String::new(),
                    is_secret: true,
                },
            ],
            yes: "Sign in",
            no: Some("Cancel"),
            is_last: None,
        };
        Self {
            number,
            page,
            id: None,
            asker,
            what: What::Question(question),
            from: From::SignIn(request),
        }
    }

    /// The person has picked a folder, but may not know that the page gets all that is in it. `picker`
    /// has it already.
    pub fn folder(number: u64, page: WebView, picker: FilePicker, name: &str, site: &str) -> Self {
        let name = shown_text::clean(name, LONGEST_CHOICE);
        let question = Question {
            title: format!("Upload everything in “{name}”?"),
            text: format!("{site} gets all files in this folder and in the folders inside it."),
            yes: "Upload",
            no: Some("Cancel"),
            ..Question::default()
        };
        Self {
            number,
            page,
            id: Some(picker.id()),
            asker: None,
            what: What::Question(question),
            from: From::Folder(picker),
        }
    }

    pub fn by(self, asker: Asker) -> Self {
        Self {
            asker: Some(asker),
            ..self
        }
    }

    /// The logins for the page with this field, below the button for them. The page doesn't know that
    /// there is a list.
    pub fn logins(
        number: u64,
        page: WebView,
        field: LoginField,
        offers: &[Offer],
        more: bool,
        button: Rect,
    ) -> Self {
        let lines = logins::lines(&field.origins, offers, more);
        let ids = offers.iter().map(|offer| offer.id).collect();
        Self {
            number,
            page,
            id: None,
            asker: None,
            what: What::List(List::new(lines, Vec::new(), false, button)),
            from: From::Logins(field, ids),
        }
    }

    /// Whether the page waits for the answer, so that nothing else can be done in it.
    pub fn is_question(&self) -> bool {
        matches!(self.what, What::Question(_))
    }

    /// Gives the answer to whoever asked.
    pub fn answer(self, answer: Answer) -> Then {
        match (self.from, self.what, answer) {
            (From::List(mut list), _, Answer::Picked(keys)) => {
                list.select(keys);
                list.submit();
            }
            // As it was before.
            (From::List(list), ..) => list.submit(),
            (From::Menu(menu), _, Answer::Picked(keys)) => {
                let action = keys.first().and_then(|key| MENU.get(*key));
                if let Some((action, _)) = action {
                    return pick(menu, *action);
                }
            }
            (From::Menu(menu), ..) => menu.dismiss(),
            (From::Color(mut picker), What::Color(color), Answer::Yes) => {
                let [red, green, blue, _] = color.chosen().to_array();
                picker.select(Some(RgbColor { red, green, blue }));
                picker.submit();
            }
            (From::Color(picker), ..) => picker.submit(),
            (From::Dialog(dialog), What::Question(question), answer) => {
                let is_yes = answer == Answer::Yes;
                let then = if question.is_last == Some(true) {
                    Then::Nothing
                } else {
                    // The page can ask again right after its answer.
                    constellation::questions::answered(self.page.id());
                    Then::MayAskAgain
                };
                match dialog {
                    SimpleDialog::Alert(alert) => alert.confirm(),
                    SimpleDialog::Confirm(confirm) if is_yes => confirm.confirm(),
                    SimpleDialog::Confirm(confirm) => confirm.dismiss(),
                    SimpleDialog::Prompt(mut prompt) if is_yes => {
                        let text = question.fields.first().map(|field| field.text.as_str());
                        prompt.set_current_value(text.unwrap_or_default());
                        prompt.confirm();
                    }
                    SimpleDialog::Prompt(prompt) => prompt.dismiss(),
                }
                return then;
            }
            (From::SignIn(request), What::Question(question), Answer::Yes) => {
                let mut texts = question.fields.into_iter().map(|field| field.text);
                let name = texts.next().unwrap_or_default();
                request.authenticate(name, texts.next().unwrap_or_default());
            }
            (From::Folder(picker), _, Answer::Yes) => picker.submit(),
            (From::Logins(field, ids), _, Answer::Picked(keys)) => {
                let id = keys.first().and_then(|key| ids.get(*key));
                return match id {
                    Some(id) => Then::FillLogin(field, *id),
                    None => Then::Do(Order::ShowVault),
                };
            }
            // Dropping these is a no.
            (From::SignIn(_) | From::Dialog(_) | From::Folder(_) | From::Logins(..), ..) => {}
        }
        Then::Nothing
    }
}

impl Field {
    fn plain(name: &'static str, text: String) -> Self {
        Self {
            name,
            text,
            is_secret: false,
        }
    }
}

/// All that can be in the menu, in the browser's own words. The key of a line is its place here.
const MENU: [(ContextMenuAction, &str); 11] = [
    (
        ContextMenuAction::OpenLinkInNewWebView,
        "Open link in new tab",
    ),
    (ContextMenuAction::CopyLink, "Copy link address"),
    (
        ContextMenuAction::OpenImageInNewView,
        "Open image in new tab",
    ),
    (ContextMenuAction::CopyImageLink, "Copy image address"),
    (ContextMenuAction::Cut, "Cut"),
    (ContextMenuAction::Copy, "Copy"),
    (ContextMenuAction::Paste, "Paste"),
    (ContextMenuAction::SelectAll, "Select all"),
    (ContextMenuAction::GoBack, "Back"),
    (ContextMenuAction::GoForward, "Forward"),
    (ContextMenuAction::Reload, "Reload"),
];

fn menu_lines(menu: &ContextMenu, can_go_back: bool, can_go_forward: bool) -> Vec<Line> {
    let offers = |wanted: ContextMenuAction| {
        menu.items().iter().any(|item| {
            matches!(item, ContextMenuItem::Item { action, enabled: true, .. } if *action == wanted)
        })
    };
    lines_for(offers, can_go_back, can_go_forward)
}

fn lines_for(
    offers: impl Fn(ContextMenuAction) -> bool,
    can_go_back: bool,
    can_go_forward: bool,
) -> Vec<Line> {
    let mut lines = Vec::new();
    let groups = [0..2, 2..4, 4..8, 8..11];
    let is_editable = offers(ContextMenuAction::Paste);
    for (number, group) in groups.into_iter().enumerate() {
        // Whoever points at something wants to do something with it.
        if number == 3 && !lines.is_empty() && !matches!(lines[..], [Line::Choice { key: 7, .. }]) {
            break;
        }
        let first = lines.len();
        for key in group {
            let (action, text) = MENU[key];
            let is_enabled = match action {
                ContextMenuAction::GoBack => can_go_back,
                ContextMenuAction::GoForward => can_go_forward,
                ContextMenuAction::Reload => true,
                _ => offers(action),
            };
            if is_enabled || number == 3 || (number == 2 && is_editable) {
                lines.push(Line::Choice {
                    key,
                    text: text.into(),
                    is_enabled,
                    is_inset: false,
                });
            }
        }
        if first > 0 && lines.len() > first {
            lines.insert(first, Line::Gap);
        }
    }
    lines
}

fn pick(menu: ContextMenu, action: ContextMenuAction) -> Then {
    let info = menu.element_info();
    let open = |url: &Option<Url>| url.clone().map_or(Then::Nothing, Then::OpenTab);
    let then = match action {
        ContextMenuAction::OpenLinkInNewWebView => open(&info.link_url),
        ContextMenuAction::OpenImageInNewView => open(&info.image_url),
        ContextMenuAction::GoBack => Then::Do(Order::Back),
        ContextMenuAction::GoForward => Then::Do(Order::Forward),
        ContextMenuAction::Reload => Then::Do(Order::Reload),
        // The page does the others itself.
        _ => {
            menu.select(action);
            return Then::Nothing;
        }
    };
    menu.dismiss();
    then
}

/// The text of a question from a page. It keeps its lines.
fn page_text(text: &str) -> String {
    let mut room = LONGEST_TEXT;
    let mut lines = Vec::new();
    for line in text.lines().take(MOST_LINES) {
        let line = shown_text::clean(line, room);
        room = room.saturating_sub(line.chars().count());
        lines.push(line);
        if room == 0 {
            break;
        }
    }
    lines.join("\n").trim().into()
}

/// From pixels of the page to points of the window.
pub fn in_window(place: DeviceIntRect, bar: u32, scale: f32) -> Rect {
    let point = |x: i32, y: i32| pos2(x as f32, y as f32 + bar as f32) / scale;
    Rect::from_min_max(
        point(place.min.x, place.min.y),
        point(place.max.x, place.max.y),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(offered: &[ContextMenuAction], can_go_back: bool) -> Vec<String> {
        let lines = lines_for(|action| offered.contains(&action), can_go_back, false);
        let text = |line: &Line| match line {
            Line::Choice {
                text, is_enabled, ..
            } => format!("{}{text}", if *is_enabled { "" } else { "no " }),
            Line::Heading(text) => text.clone(),
            Line::Gap => "-".into(),
        };
        lines.iter().map(text).collect()
    }

    #[test]
    fn the_menu_fits_what_is_under_the_mouse() {
        use ContextMenuAction::*;
        assert_eq!(texts(&[], true), ["Back", "no Forward", "Reload"]);
        assert_eq!(
            texts(&[SelectAll], false),
            ["Select all", "-", "no Back", "no Forward", "Reload"]
        );
        assert_eq!(
            texts(&[OpenLinkInNewWebView, CopyLink, Copy, SelectAll], true),
            [
                "Open link in new tab",
                "Copy link address",
                "-",
                "Copy",
                "Select all"
            ]
        );
        assert_eq!(
            texts(&[Paste, SelectAll], true),
            ["no Cut", "no Copy", "Paste", "Select all"]
        );
    }

    #[test]
    fn a_question_keeps_its_lines_but_nothing_that_misleads() {
        assert_eq!(
            page_text("One\n\n  two \u{202e}three\r\n"),
            "One\n\ntwo three"
        );
        let long = page_text(&"word ".repeat(10_000));
        assert!(long.chars().count() <= LONGEST_TEXT + 1);
        assert_eq!(page_text(&"a\n".repeat(1000)).lines().count(), MOST_LINES);
    }
}
