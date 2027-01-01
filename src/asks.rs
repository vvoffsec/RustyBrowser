//! What pages and servers want from the person, and how the answer gets back to them.

use constellation::dates;
use constellation::logins::Field as LoginField;
use constellation::permissions::Asked;
use constellation::questions::Asker;
use constellation::spelling::Wrong;
use egui::{Color32, Pos2, Rect, pos2};
use rustybrowser_vault::protocol::{ItemId, Offer};
use servo::{
    AuthenticationRequest, ColorPicker, ContextMenu, ContextMenuAction, ContextMenuItem,
    DeviceIntRect, EmbedderControlId, FilePicker, RgbColor, SelectElement,
    SelectElementOptionOrOptgroup, SimpleDialog, WebView,
};
use servo_constellation_traits::Permission;
use servo_constellation_traits::spelling::WrongWord;
use url::Url;

use crate::bar::Order;
use crate::dangers::{Danger, Kind};
use crate::downloads::{self, Download, Keep};
use crate::folders;
use crate::logins;
use crate::over::{
    Answer, Bookmark, Calendar, Choices, Color, Field, Files, Line, List, NameForm, Named, Places,
    Question, Row, What,
};
use crate::passkeys::{Held, Refusal};
use crate::printing;
use crate::shown_text::{self, Address};

/// A page can put any number of letters into a question, and they'd take long to lay out.
const LONGEST_TEXT: usize = 3000;
const MOST_LINES: usize = 200;
const LONGEST_CHOICE: usize = 200;

pub struct Ask {
    /// No other one ever has the same.
    pub number: u64,
    /// The page that has to be in front. Without one, it's a question about the browser itself.
    pub page: Option<WebView>,
    /// What the page calls it. A server's question has none.
    pub id: Option<EmbedderControlId>,
    /// The page or frame that asks. For a server, the page that the tab shows meanwhile.
    pub asker: Option<Asker>,
    pub what: What,
    from: From,
}

/// What ends. An update starts the browser again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Closing {
    Window,
    Browser,
    Update,
}

enum From {
    List(SelectElement),
    Menu(ContextMenu, Option<Wrong>),
    Color(ColorPicker),
    Date(dates::Reply),
    Dialog(SimpleDialog),
    SignIn(AuthenticationRequest),
    Folder(FilePicker),
    /// The field to fill in, and the logins in the order of their keys.
    Logins(LoginField, Vec<ItemId>),
    /// The number of the file, and what keeps it.
    File(u64, Keep),
    Files,
    Permission(Asked),
    /// The host of a page that didn't open.
    Danger(String),
    Places,
    Bookmark,
    Name,
    Settings,
    /// What each line does.
    Browser(Vec<Option<Order>>),
    Tab(Vec<Option<Order>>),
    Marks(Vec<Option<Order>>),
    Print,
    /// Dropping it is the answer to the page.
    Passkey {
        _reply: Held,
    },
    Close(Closing),
    LostSettings,
    /// What the website stored, or all of them.
    Data(Option<String>),
}

/// What is left for the browser to do after an answer.
pub enum Then {
    Nothing,
    /// The page may ask once more.
    MayAskAgain,
    OpenTab(Url),
    OpenWindow(Url),
    OpenPrivate(Url),
    /// Get the file at this address.
    Fetch(Url),
    Do(Order),
    FillLogin(LoginField, ItemId),
    MakeUpPassword(LoginField),
    Print,
    /// The person has decided what a website may do.
    Permit(Asked, bool),
    /// Only while the tab shows the page that has asked.
    PermitForNow(Asked),
    /// The person wants to see a website although it may be dangerous.
    OpenAnyway(String),
    Leave,
    Close(Closing),
    /// This word is right from now on.
    KeepWord(String),
    KeepHistory(bool),
    /// Delete what this registrable domain has stored, or what all websites have.
    ForgetData(Option<String>),
}

/// Each line has a text, what it does, and whether it can be done now. Nothing is a gap.
fn menu<'a>(
    lines: impl Iterator<Item = Option<(&'a str, Order, bool)>>,
    beside: Rect,
) -> (What, Vec<Option<Order>>) {
    let lines = lines.enumerate().map(|(key, line)| match line {
        Some((text, order, is_enabled)) => {
            let line = Line::Choice {
                key,
                text: text.into(),
                is_enabled,
                is_inset: false,
            };
            (line, Some(order))
        }
        None => (Line::Gap, None),
    });
    let (lines, orders) = lines.unzip();
    let list = List::new(lines, Vec::new(), false, beside);
    (What::List(list), orders)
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
            page: Some(page),
            id: Some(list.id()),
            asker: None,
            what,
            from: From::List(list),
        }
    }

    /// The menu is where the person pressed, wherever the page says that it belongs. `wrong` is the
    /// word there, if it may be wrong.
    pub fn menu(
        number: u64,
        page: WebView,
        menu: ContextMenu,
        press: Pos2,
        wrong: Option<Wrong>,
    ) -> Self {
        let mut lines = wrong
            .as_ref()
            .map_or(vec![], |wrong| word_lines(&wrong.word));
        lines.extend(menu_lines(&menu, page.can_go_back(), page.can_go_forward()));
        let beside = Rect::from_min_max(press, press);
        Self {
            number,
            page: Some(page),
            id: Some(menu.id()),
            asker: None,
            what: What::List(List::new(lines, Vec::new(), false, beside)),
            from: From::Menu(menu, wrong),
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
            page: Some(page),
            id: Some(picker.id()),
            asker: None,
            what: What::Color(Color::new(color, place(picker.position()))),
            from: From::Color(picker),
        }
    }

    /// `id` is what the page calls the field, so that this goes when the field loses the focus.
    pub fn date(
        number: u64,
        page: WebView,
        id: Option<EmbedderControlId>,
        asked: dates::Asked,
        beside: Rect,
    ) -> Self {
        let what = What::Date(Calendar::new(&asked.request, beside));
        Self {
            id,
            ..Self::own(number, Some(page), what, From::Date(asked.answer)).by(asked.asker)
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
            page: Some(page),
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
            ..Question::default()
        };
        Self {
            number,
            page: Some(page),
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
            page: Some(page),
            id: Some(picker.id()),
            asker: None,
            what: What::Question(question),
            from: From::Folder(picker),
        }
    }

    /// A file arrives under another name, and only gets its own if the person wants that: because it
    /// can do harm, or because nobody has clicked on anything for it.
    pub fn file(
        number: u64,
        page: Option<WebView>,
        file: &Download,
        was_chosen: bool,
        keep: Keep,
    ) -> Self {
        let warning = (file.is_program).then(|| program_warning(&file.site, file.is_secure));
        let question = if was_chosen {
            Question {
                title: format!("Keep “{}”?", file.name),
                text: warning.unwrap_or_default(),
                yes: "Keep",
                no: Some("Delete"),
                is_risky: true,
                ..Question::default()
            }
        } else {
            Question {
                title: format!("Save “{}”?", file.name),
                text: format!(
                    "Do you want this file from {} in your Downloads folder?",
                    file.site
                ),
                warning,
                is_risky: file.is_program,
                yes: "Save",
                no: Some("Cancel"),
                ..Question::default()
            }
        };
        Self::own(
            number,
            page,
            What::Question(question),
            From::File(file.number, keep),
        )
    }

    /// A website wants to do something that the person has to allow. A no only counts for now, unless
    /// they want to hear no more of it. For the camera and the microphone, a yes is the same.
    pub fn permission(number: u64, page: WebView, asked: Asked, site: &str) -> Self {
        let is_capture = is_capture(&asked);
        let (title, text) = match asked.permissions.iter().collect::<Vec<_>>()[..] {
            [Permission::Camera] => (
                format!("Let {site} use your camera?"),
                "It can see you until you leave the page, also while you do something else. A sign \
                 in the tab shows when it does. Click it to turn the camera off.",
            ),
            [Permission::Microphone] => (
                format!("Let {site} use your microphone?"),
                "It can hear you until you leave the page, also while you do something else. A sign \
                 in the tab shows when it does. Click it to turn the microphone off.",
            ),
            [Permission::Location] => (
                format!("Tell {site} where you are?"),
                "It gets the position that your system knows, each time that it asks for it.",
            ),
            [Permission::Notifications] => (
                format!("Show notifications of {site}?"),
                "Your system shows them while a page of this website is open, also when you do \
                 something else.",
            ),
            _ => (
                format!("Let {site} use your camera and microphone?"),
                "It can see and hear you until you leave the page, also while you do something \
                 else. A sign in the tab shows when it does. Click it to turn them off.",
            ),
        };
        let question = Question {
            title,
            text: text.into(),
            yes: "Allow",
            no: Some("Not now"),
            is_last: Some(false),
            box_name: is_capture.then_some("Remember this for this website"),
            is_risky: true,
            ..Question::default()
        };
        let what = What::Question(question);
        let asker = asked.asker.clone();
        Self::own(number, Some(page), what, From::Permission(asked)).by(asker)
    }

    /// Google asks for these words not to sound as if it was sure.
    pub fn danger(number: u64, page: WebView, danger: Danger, site: &str) -> Self {
        let (text, more) = match danger.kind {
            Kind::Phishing => (
                "Google suspects that this website pretends to be another one, to get your \
                 passwords, your money or other personal data.",
                "https://developers.google.com/search/docs/monitor-debug/security/social-engineering",
            ),
            Kind::Malware => (
                "Google suspects that this website puts harmful programs on computers.",
                "https://developers.google.com/search/docs/monitor-debug/security/malware",
            ),
            Kind::UnwantedPrograms => (
                "Google suspects that this website offers programs that change your computer in \
                 ways you may not want.",
                "https://developers.google.com/search/docs/monitor-debug/security/malware",
            ),
        };
        let question = Question {
            title: format!("{site} may be dangerous"),
            text: text.into(),
            links: vec![
                ("What this means", more),
                (
                    "Advisory provided by Google",
                    "https://developers.google.com/safe-browsing/v4/advisory",
                ),
            ],
            yes: "Open anyway",
            no: Some("Go back"),
            is_risky: true,
            ..Question::default()
        };
        let what = What::Question(question);
        Self::own(number, Some(page), what, From::Danger(danger.host))
    }

    pub fn is_about_danger(&self) -> bool {
        matches!(self.from, From::Danger(_))
    }

    /// A page wants to be printed, and nobody has clicked on anything for that.
    pub fn print(number: u64, page: WebView, site: &str) -> Self {
        let question = Question {
            title: "Print this page?".into(),
            text: format!("{site} wants to print it."),
            yes: "Print",
            no: Some("Cancel"),
            ..Question::default()
        };
        Self::own(number, Some(page), What::Question(question), From::Print)
    }

    /// Tells the person why a page gets no passkey. It waits until they have read that. Like the
    /// vault's question, this stays when the page goes. Otherwise the next one could tell them apart.
    pub fn no_passkey(number: u64, refusal: Refusal) -> Self {
        let question = Question {
            title: refusal.title,
            text: refusal.text.into(),
            yes: "OK",
            ..Question::default()
        };
        let from = From::Passkey {
            _reply: refusal.reply,
        };
        Self::own(number, None, What::Question(question), from)
    }

    /// The list of saved files, below its button.
    pub fn files(number: u64, page: Option<WebView>, rows: Vec<Row>, beside: Rect) -> Self {
        Self::own(
            number,
            page,
            What::Files(Files { rows, beside }),
            From::Files,
        )
    }

    /// Something that the browser itself asks or lists, and no page.
    fn own(number: u64, page: Option<WebView>, what: What, from: From) -> Self {
        Self {
            number,
            page,
            id: None,
            asker: None,
            what,
            from,
        }
    }

    /// The history or the bookmarks.
    pub fn places(number: u64, page: Option<WebView>, places: Places) -> Self {
        Self::own(number, page, What::Places(places), From::Places)
    }

    /// It stays when the page goes, because the person can be writing.
    pub fn bookmark(number: u64, bookmark: Bookmark) -> Self {
        Self::own(number, None, What::Bookmark(bookmark), From::Bookmark)
    }

    pub fn name(number: u64, form: NameForm) -> Self {
        Self::own(number, None, What::Name(form), From::Name)
    }

    pub fn settings(number: u64, page: Option<WebView>, choices: Choices) -> Self {
        Self::own(number, page, What::Settings(choices), From::Settings)
    }

    /// The browser's own menu, below its button.
    pub fn browser(
        number: u64,
        page: Option<WebView>,
        can_reopen: bool,
        has_vault: bool,
        beside: Rect,
    ) -> Self {
        let lines = BROWSER.iter().map(|(text, order)| {
            let order = order.clone()?;
            let is_enabled = match order {
                Order::Reopen => can_reopen,
                Order::ShowVault => has_vault,
                Order::Search | Order::Print | Order::Save | Order::SavePdf | Order::ShowSource => {
                    page.is_some()
                }
                _ => true,
            };
            Some((*text, order, is_enabled))
        });
        let (what, orders) = menu(lines, beside);
        Self::own(number, page, what, From::Browser(orders))
    }

    /// The menu of a tab, with lines as for `menu`.
    pub fn tab(
        number: u64,
        page: Option<WebView>,
        lines: Vec<Option<(&str, Order, bool)>>,
        beside: Rect,
    ) -> Self {
        let (what, orders) = menu(lines.into_iter(), beside);
        Self::own(number, page, what, From::Tab(orders))
    }

    /// The same below the bookmark bar.
    pub fn marks(
        number: u64,
        page: Option<WebView>,
        lines: Vec<Option<(&str, Order, bool)>>,
        beside: Rect,
    ) -> Self {
        let (what, orders) = menu(lines.into_iter(), beside);
        Self::own(number, page, what, From::Marks(orders))
    }

    /// How far from the left the menu of the bookmark bar is, if this is one.
    pub fn menu_left(&self) -> Option<i32> {
        match (&self.from, &self.what) {
            (From::Marks(_), What::List(list)) => Some(list.beside.left() as i32),
            _ => None,
        }
    }

    pub fn is_browser_menu(&self) -> bool {
        matches!(self.from, From::Browser(_))
    }

    /// The person closes something while files arrive.
    pub fn close(number: u64, closing: Closing) -> Self {
        let (title, yes) = match closing {
            Closing::Window => ("Close this window?", "Close"),
            Closing::Browser => ("Close RustyBrowser?", "Close"),
            Closing::Update => ("Update RustyBrowser now?", "Update"),
        };
        let question = Question {
            title: title.into(),
            text: "Some files aren't saved yet, and closing loses them.".into(),
            yes,
            no: Some("Go back"),
            ..Question::default()
        };
        Self::own(number, None, What::Question(question), From::Close(closing))
    }

    /// Whether there is a history belongs to the settings, and those can't be opened.
    pub fn lost_settings(number: u64) -> Self {
        let question = Question {
            title: "Your settings couldn't be opened".into(),
            text:
                "All of them are as they were at first. Should RustyBrowser keep a history of the \
                   pages you visit?"
                    .into(),
            yes: "Keep a history",
            no: Some("Keep none"),
            ..Question::default()
        };
        Self::own(number, None, What::Question(question), From::LostSettings)
    }

    /// The person wants to delete what a website has stored, or what all have.
    pub fn data(number: u64, site: Option<String>) -> Self {
        let (title, text) = match &site {
            Some(site) => (
                format!("Delete the data of {}?", shown_text::clean(site, 100)),
                "Its cookies and everything else that it has stored are deleted. That signs you out \
                 there, and its tabs load again.",
            ),
            None => (
                "Delete the data of all websites?".into(),
                "All cookies and everything else that websites have stored are deleted. That signs \
                 you out everywhere, and all tabs load again. Your passwords, history and bookmarks \
                 stay.",
            ),
        };
        let question = Question {
            title,
            text: text.into(),
            yes: "Delete",
            no: Some("Cancel"),
            ..Question::default()
        };
        Self::own(number, None, What::Question(question), From::Data(site))
    }

    pub fn is_about_file(&self) -> bool {
        matches!(self.from, From::File(..))
    }

    pub fn is_sign_in(&self) -> bool {
        matches!(self.from, From::SignIn(_))
    }

    /// Whether it asks if the person wants the file with this number.
    pub fn is_about(&self, file: u64) -> bool {
        matches!(self.from, From::File(number, _) if number == file)
    }

    pub fn closing(&self) -> Option<Closing> {
        match self.from {
            From::Close(closing) => Some(closing),
            _ => None,
        }
    }

    pub fn is_about_settings(&self) -> bool {
        matches!(self.from, From::LostSettings)
    }

    pub fn is_about_passkey(&self) -> bool {
        matches!(self.from, From::Passkey { .. })
    }

    /// Whether the same page or frame wants both.
    pub fn is_same_page(&self, other: &Self) -> bool {
        let page = |ask: &Self| ask.id.map(|id| id.pipeline_id);
        page(self).is_some() && page(self) == page(other)
    }

    /// Whether a page hears the answer, or that there is none.
    pub fn is_from_page(&self) -> bool {
        matches!(
            self.from,
            From::List(_)
                | From::Menu(..)
                | From::Color(_)
                | From::Date(_)
                | From::Dialog(_)
                | From::SignIn(_)
                | From::Folder(_)
                | From::Permission(_)
                | From::Print
        )
    }

    /// Whether it can be seen while this page is in front.
    pub fn fits(&self, front: Option<&WebView>) -> bool {
        self.page.is_none() || self.page.as_ref() == front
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
        let lines = logins::lines(
            &field.origins,
            offers,
            more,
            field.places.longest_new.is_some(),
        );
        let ids = offers.iter().map(|offer| offer.id).collect();
        Self::own(
            number,
            Some(page),
            What::List(List::new(lines, Vec::new(), false, button)),
            From::Logins(field, ids),
        )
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
            (From::Menu(menu, wrong), _, Answer::Picked(keys)) => {
                let Some(key) = keys.first() else {
                    return Then::Nothing;
                };
                if let Some((action, _)) = MENU.get(*key) {
                    return pick(menu, *action);
                }
                menu.dismiss();
                if let Some(wrong) = wrong {
                    if *key == KEEP_WORD {
                        return Then::KeepWord(wrong.word.word);
                    }
                    wrong.correct(*key - MENU.len());
                }
            }
            (From::Menu(menu, _), ..) => menu.dismiss(),
            (
                From::Browser(orders) | From::Tab(orders) | From::Marks(orders),
                _,
                Answer::Picked(keys),
            ) => {
                let order = keys.first().and_then(|key| orders.into_iter().nth(*key));
                if let Some(order) = order.flatten() {
                    return Then::Do(order);
                }
            }
            (From::Bookmark, What::Bookmark(it), Answer::Yes) => {
                return Then::Do(Order::KeepMark(it.address, [it.name, it.folder]));
            }
            (From::Name, What::Name(it), Answer::Yes) => {
                return Then::Do(match it.of {
                    Named::Group { number, color } => Order::KeepGroup(number, it.name, color),
                    // The empty field shows the last name.
                    Named::Folder(last) if folders::name(&it.name).is_empty() => {
                        Order::RenameFolder(last.clone(), last)
                    }
                    Named::Folder(last) => Order::RenameFolder(last, it.name),
                });
            }
            (From::Color(mut picker), What::Color(color), Answer::Yes) => {
                let [red, green, blue, _] = color.chosen().to_array();
                picker.select(Some(RgbColor { red, green, blue }));
                picker.submit();
            }
            (From::Color(picker), ..) => picker.submit(),
            (From::Date(reply), What::Date(calendar), Answer::Yes) => {
                if let Some(date) = calendar.chosen() {
                    reply.send(date);
                }
            }
            (From::Dialog(dialog), What::Question(question), answer) => {
                let is_yes = answer == Answer::Yes;
                let then = if question.is_last == Some(true) {
                    Then::Nothing
                } else {
                    // The page can ask again right after its answer.
                    if let Some(page) = &self.page {
                        constellation::questions::answered(page.id());
                    }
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
                let key = keys.first().copied();
                // As in `logins::lines`.
                return match key.and_then(|key| ids.get(key)) {
                    Some(id) => Then::FillLogin(field, *id),
                    None if key == Some(ids.len()) => Then::MakeUpPassword(field),
                    None => Then::Do(Order::ShowVault),
                };
            }
            (From::File(_, keep), _, Answer::Yes) => keep.yes(),
            (From::Permission(asked), What::Question(question), Answer::Yes) => {
                let is_for_now = is_capture(&asked) && question.is_last != Some(true);
                return if is_for_now {
                    Then::PermitForNow(asked)
                } else {
                    Then::Permit(asked, true)
                };
            }
            (From::Permission(asked), What::Question(question), _)
                if question.is_last == Some(true) =>
            {
                return Then::Permit(asked, false);
            }
            (From::Danger(host), _, Answer::Yes) => return Then::OpenAnyway(host),
            (From::Danger(_), ..) => return Then::Leave,
            (From::Print, _, Answer::Yes) => return Then::Print,
            (From::Print, ..) => {
                if let Some(page) = &self.page {
                    page.evaluate_javascript(printing::DONE, |_| {});
                }
            }
            (From::Close(closing), _, Answer::Yes) => return Then::Close(closing),
            (From::Data(site), _, Answer::Yes) => return Then::ForgetData(site),
            (From::LostSettings, _, answer) => return Then::KeepHistory(answer == Answer::Yes),
            // Dropping these is a no.
            _ => {}
        }
        Then::Nothing
    }
}

/// Whether it's about the camera or the microphone.
fn is_capture(asked: &Asked) -> bool {
    let captures = [Permission::Camera, Permission::Microphone];
    captures.iter().any(|it| asked.permissions.contains(it))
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

/// The browser's own menu. The key of a line is its place here.
const BROWSER: [(&str, Option<Order>); 19] = [
    ("New tab", Some(Order::NewTab)),
    ("New window", Some(Order::OpenWindow)),
    ("New private window", Some(Order::OpenPrivate)),
    ("Reopen closed tab", Some(Order::Reopen)),
    ("Search tabs", Some(Order::ShowTabs)),
    ("", None),
    ("History", Some(Order::ShowHistory)),
    ("Bookmarks", Some(Order::ShowBookmarks)),
    ("Downloads", Some(Order::ShowFiles)),
    ("Passwords", Some(Order::ShowVault)),
    ("", None),
    ("Find in page", Some(Order::Search)),
    ("Reading mode", Some(Order::Read)),
    ("Print", Some(Order::Print)),
    ("Save page", Some(Order::Save)),
    ("Save as PDF", Some(Order::SavePdf)),
    ("Show page source", Some(Order::ShowSource)),
    ("", None),
    ("Settings", Some(Order::ShowSettings)),
];

/// All that can be in the menu, in the browser's own words. The key of a line is its place here.
const MENU: [(Action, &str); 17] = [
    (
        Action::Page(ContextMenuAction::OpenLinkInNewWebView),
        "Open link in new tab",
    ),
    (Action::OpenWindow, "Open link in new window"),
    (Action::OpenPrivate, "Open link in private window"),
    (Action::SaveLink, "Save link"),
    (
        Action::Page(ContextMenuAction::CopyLink),
        "Copy link address",
    ),
    (
        Action::Page(ContextMenuAction::OpenImageInNewView),
        "Open image in new tab",
    ),
    (Action::SaveImage, "Save image"),
    (
        Action::Page(ContextMenuAction::CopyImageLink),
        "Copy image address",
    ),
    (Action::Page(ContextMenuAction::Cut), "Cut"),
    (Action::Page(ContextMenuAction::Copy), "Copy"),
    (Action::Page(ContextMenuAction::Paste), "Paste"),
    (Action::Page(ContextMenuAction::SelectAll), "Select all"),
    (Action::Page(ContextMenuAction::GoBack), "Back"),
    (Action::Page(ContextMenuAction::GoForward), "Forward"),
    (Action::Page(ContextMenuAction::Reload), "Reload"),
    (Action::SavePage, "Save page"),
    (Action::Print, "Print"),
];

/// The suggestions for a word have the keys between those of the menu and this one.
const KEEP_WORD: usize = MENU.len() + WrongWord::MOST_SUGGESTIONS;

#[derive(Clone, Copy, PartialEq)]
enum Action {
    /// Servo has these too.
    Page(ContextMenuAction),
    OpenWindow,
    OpenPrivate,
    SaveLink,
    SaveImage,
    SavePage,
    Print,
}

fn word_lines(wrong: &WrongWord) -> Vec<Line> {
    let line = |key, text: &str, is_enabled| Line::Choice {
        key,
        text: text.into(),
        is_enabled,
        is_inset: false,
    };
    let suggestions = wrong.suggestions.iter().zip(MENU.len()..);
    let mut lines: Vec<Line> = suggestions
        .map(|(word, key)| line(key, word, true))
        .collect();
    if lines.is_empty() {
        lines.push(line(MENU.len(), "No suggestions", false));
    }
    lines.push(line(KEEP_WORD, "Add to dictionary", true));
    lines.push(Line::Gap);
    lines
}

fn menu_lines(menu: &ContextMenu, can_go_back: bool, can_go_forward: bool) -> Vec<Line> {
    let info = menu.element_info();
    let is_there = |url: &Option<Url>| url.as_ref().is_some_and(downloads::can_fetch);
    let offers = |wanted: Action| {
        match wanted {
        Action::Page(wanted) => menu.items().iter().any(|item| {
            matches!(item, ContextMenuItem::Item { action, enabled: true, .. } if *action == wanted)
        }),
        Action::OpenWindow | Action::OpenPrivate | Action::SaveLink => is_there(&info.link_url),
        Action::SaveImage => is_there(&info.image_url),
        Action::SavePage | Action::Print => true,
    }
    };
    lines_for(offers, can_go_back, can_go_forward)
}

fn lines_for(
    offers: impl Fn(Action) -> bool,
    can_go_back: bool,
    can_go_forward: bool,
) -> Vec<Line> {
    let mut lines = Vec::new();
    let groups = [0..5, 5..8, 8..12, 12..17];
    let is_editable = offers(Action::Page(ContextMenuAction::Paste));
    for (number, group) in groups.into_iter().enumerate() {
        // Whoever points at something wants to do something with it.
        if number == 3 && !lines.is_empty() && !matches!(lines[..], [Line::Choice { key: 11, .. }])
        {
            break;
        }
        let first = lines.len();
        for key in group {
            let (action, text) = MENU[key];
            let is_enabled = match action {
                Action::Page(ContextMenuAction::GoBack) => can_go_back,
                Action::Page(ContextMenuAction::GoForward) => can_go_forward,
                Action::Page(ContextMenuAction::Reload) => true,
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

fn pick(menu: ContextMenu, action: Action) -> Then {
    let info = menu.element_info();
    let go = |url: &Option<Url>, then: fn(Url) -> Then| url.clone().map_or(Then::Nothing, then);
    let then = match action {
        Action::Page(ContextMenuAction::OpenLinkInNewWebView) => go(&info.link_url, Then::OpenTab),
        Action::Page(ContextMenuAction::OpenImageInNewView) => go(&info.image_url, Then::OpenTab),
        Action::Page(ContextMenuAction::GoBack) => Then::Do(Order::Back),
        Action::Page(ContextMenuAction::GoForward) => Then::Do(Order::Forward),
        Action::Page(ContextMenuAction::Reload) => Then::Do(Order::Reload),
        Action::OpenWindow => go(&info.link_url, Then::OpenWindow),
        Action::OpenPrivate => go(&info.link_url, Then::OpenPrivate),
        Action::SaveLink => go(&info.link_url, Then::Fetch),
        Action::SaveImage => go(&info.image_url, Then::Fetch),
        Action::SavePage => Then::Do(Order::Save),
        Action::Print => Then::Print,
        // The page does the others itself.
        Action::Page(action) => {
            menu.select(action);
            return Then::Nothing;
        }
    };
    menu.dismiss();
    then
}

fn program_warning(site: &str, is_secure: bool) -> String {
    let way = if is_secure {
        ""
    } else {
        " It didn't come encrypted, so others on the way could have changed it."
    };
    format!(
        "Files of this kind can do anything on your computer once they are opened. Only keep it if \
         you trust {site}.{way}"
    )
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

    #[test]
    fn closing_for_an_update_is_asked_like_any_other() {
        for closing in [Closing::Window, Closing::Browser, Closing::Update] {
            let ask = |answer| Ask::close(1, closing).answer(answer);
            assert_eq!(Ask::close(1, closing).closing(), Some(closing));
            assert!(matches!(ask(Answer::Yes), Then::Close(it) if it == closing));
            assert!(matches!(ask(Answer::No), Then::Nothing));
        }
    }

    #[test]
    fn only_a_yes_brings_the_history_back() {
        for (answer, expected) in [(Answer::Yes, true), (Answer::No, false)] {
            let then = Ask::lost_settings(1).answer(answer);
            assert!(matches!(then, Then::KeepHistory(it) if it == expected));
        }
    }

    fn texts(offered: &[ContextMenuAction], can_go_back: bool) -> Vec<String> {
        use ContextMenuAction::*;
        let offers = |action| match action {
            Action::Page(action) => offered.contains(&action),
            Action::OpenWindow | Action::OpenPrivate | Action::SaveLink => {
                offered.contains(&CopyLink)
            }
            Action::SaveImage => offered.contains(&CopyImageLink),
            Action::SavePage | Action::Print => true,
        };
        let lines = lines_for(offers, can_go_back, false);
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
        assert_eq!(
            texts(&[], true),
            ["Back", "no Forward", "Reload", "Save page", "Print"]
        );
        assert_eq!(
            texts(&[SelectAll], false),
            [
                "Select all",
                "-",
                "no Back",
                "no Forward",
                "Reload",
                "Save page",
                "Print"
            ]
        );
        assert_eq!(
            texts(&[OpenLinkInNewWebView, CopyLink, Copy, SelectAll], true),
            [
                "Open link in new tab",
                "Open link in new window",
                "Open link in private window",
                "Save link",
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
